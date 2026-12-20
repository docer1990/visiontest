use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use std::time::{Duration, Instant};

pub const CONTROL: Duration = Duration::from_secs(15);
const RESPONSE_BUDGET: Duration = Duration::from_secs(7200);
pub const VERSION: u64 = 1;
pub(crate) const FRAME: usize = 8 * 1024 * 1024;
pub(crate) const CHUNK: usize = 64 * 1024;
pub(crate) const OUTPUT: usize = 64 * 1024 * 1024;

// On Linux, poll can miss a Unix stream peer's SHUT_RD. Check for EPIPE
// without writing protocol bytes or blocking on a full send buffer.
#[cfg(target_os = "linux")]
pub(crate) fn check_reply_stream(socket: &socket2::Socket) -> io::Result<()> {
    loop {
        match socket.send_with_flags(&[], libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            result => return result.map(|_| ()),
        }
    }
}

pub struct Connection<'a> {
    stream: UnixStream,
    interrupted: &'a AtomicBool,
}

impl<'a> Connection<'a> {
    pub fn new(stream: UnixStream, interrupted: &'a AtomicBool) -> Result<Self> {
        stream.set_read_timeout(Some(Duration::from_millis(100)))?;
        stream.set_write_timeout(Some(Duration::from_millis(100)))?;
        Ok(Self {
            stream,
            interrupted,
        })
    }

    pub fn handshake(&self, version: &str, build: &str, execution: bool) -> Result<()> {
        self.send(&json!({
            "kind": "hello", "protocol": VERSION, "appVersion": version, "build": build
        }))?;
        let ready = self.receive(Instant::now() + CONTROL, || Ok(()))?;
        let remote_version = ready["appVersion"].as_str().unwrap_or_default();
        let remote_build = ready["build"].as_str().unwrap_or_default();
        ensure!(
            ready["kind"] == "ready"
                && !remote_version.trim().is_empty()
                && remote_version.encode_utf16().count() <= 128
                && valid_build(remote_build),
            "Invalid daemon readiness"
        );
        ensure!(
            ready["protocol"].as_u64() == Some(VERSION),
            "Incompatible daemon protocol; stop it using its original installation before restarting"
        );
        ensure!(
            !execution || (remote_version == version && remote_build == build),
            "Incompatible daemon application build; run 'visiontest daemon stop' then retry explicitly"
        );
        Ok(())
    }

    pub fn control(&self, kind: &str) -> Result<Value> {
        self.send(&json!({"kind": kind}))?;
        let response = self.receive(Instant::now() + CONTROL, || Ok(()))?;
        ensure!(response["kind"] == kind, "Invalid daemon {kind} response");
        Ok(response)
    }

    pub fn execute(&self, request: Value, show_progress: bool) -> Result<u8> {
        self.execute_request(request, show_progress, false)
    }

    pub fn execute_stdin_flow(&self, request: Value) -> Result<u8> {
        self.execute_request(request, false, true)
    }

    fn execute_request(
        &self,
        mut request: Value,
        show_progress: bool,
        mut awaiting_eof: bool,
    ) -> Result<u8> {
        let id = uuid::Uuid::new_v4().to_string();
        request["kind"] = json!("execute");
        request["requestId"] = json!(&id);
        let frame = encode(&request)?;
        let result = self
            .write(&frame, Instant::now() + CONTROL, true)
            .and_then(|()| self.execution_response(&id, show_progress, &mut awaiting_eof));
        if let Err(error) = result {
            // A partial frame may have reached the host. Disconnect also cancels host work.
            if let Ok(cancel) = encode(&json!({"kind": "cancel", "requestId": id})) {
                let _ = self.write(&cancel, Instant::now() + Duration::from_millis(150), false);
            }
            if error.is::<LocalInputError>() {
                let _ = writeln!(io::stderr().lock(), "{error:#}");
                return Ok(2);
            }
            if awaiting_eof {
                return Err(error);
            }
            bail!(
                "{error:#}; dispatch outcome is uncertain, do not replay; cancellation does not confirm native stop"
            );
        }
        result
    }

    fn execution_response(
        &self,
        id: &str,
        show_progress: bool,
        awaiting_eof: &mut bool,
    ) -> Result<u8> {
        let mut deadline = Instant::now() + RESPONSE_BUDGET;
        let mut progress = show_progress.then(StartupProgress::new);
        let mut total = 0;
        // A failed local sink does not mean we lost the daemon reply.
        let mut stdout_error = None;
        let mut stderr_error = None;
        let mut requested = false;
        let mut input: Option<(mpsc::Receiver<Result<Vec<u8>>>, Instant)> = None;
        loop {
            // EOF can change the deadline while this same frame is being read.
            let frame = self.receive_checked(|| {
                ensure!(Instant::now() < deadline, "Daemon response timed out");
                if let Some(progress) = &mut progress {
                    progress.tick();
                }
                let Some((receiver, expiry)) = &input else {
                    return Ok(());
                };
                if Instant::now() >= *expiry {
                    return Err(
                        anyhow::anyhow!("Timed out reading daemon stdin").context(LocalInputError)
                    );
                }
                match receiver.try_recv() {
                    Ok(bytes) => {
                        self.send_input(id, bytes.context(LocalInputError)?, &mut deadline)?;
                        // A complete EOF frame permits dispatch even if the reply is lost.
                        *awaiting_eof = false;
                        input = None;
                    }
                    Err(TryRecvError::Empty) => (),
                    Err(TryRecvError::Disconnected) => {
                        return Err(anyhow::anyhow!("Reader disconnected").context(LocalInputError));
                    }
                }
                Ok(())
            })?;
            ensure!(
                frame["requestId"] == id,
                "Daemon response request identity mismatch"
            );
            match frame["kind"].as_str() {
                Some(stream @ ("stdout" | "stderr")) => {
                    drop(progress.take());
                    let bytes = STANDARD
                        .decode(frame["data"].as_str().context("Missing output data")?)
                        .context("Invalid base64 output")?;
                    total += bytes.len();
                    ensure!(
                        bytes.len() <= CHUNK && total <= OUTPUT,
                        "Daemon output limit exceeded"
                    );
                    if stream == "stdout" && stdout_error.is_none() {
                        let mut out = io::stdout().lock();
                        stdout_error = out.write_all(&bytes).and_then(|()| out.flush()).err();
                    } else if stream == "stderr" && stderr_error.is_none() {
                        let mut out = io::stderr().lock();
                        stderr_error = out.write_all(&bytes).and_then(|()| out.flush()).err();
                    }
                }
                Some("completion") => {
                    let code = frame["exitCode"]
                        .as_u64()
                        .filter(|code| *code <= 5)
                        .context("Invalid daemon exit code")?;
                    if let Some(error) = stdout_error {
                        let warning = match frame["receivedActionReply"].as_bool() {
                            Some(true) => {
                                "Action reply received. Please do not replay the action to recover output."
                            }
                            Some(false) => "",
                            None => "Check the device before retrying any action.",
                        };
                        let _ = writeln!(
                            io::stderr().lock(),
                            "Cannot write stdout: {error}. {warning}"
                        );
                        return Ok((code as u8).max(1));
                    }
                    if stderr_error.is_some() {
                        return Ok((code as u8).max(1));
                    }
                    return Ok(code as u8);
                }
                Some("stdin-request") => {
                    ensure!(!requested, "Repeated daemon stdin request");
                    requested = true;
                    *awaiting_eof = true;
                    input = Some((
                        read_stdin().context(LocalInputError)?,
                        Instant::now() + Duration::from_secs(3600),
                    ));
                }
                _ => bail!("Unexpected daemon execution response"),
            }
        }
    }

    fn send_input(&self, id: &str, bytes: Vec<u8>, deadline: &mut Instant) -> Result<()> {
        let chunks = bytes
            .chunks(CHUNK)
            .map(|bytes| (bytes, false))
            .chain(std::iter::once((&[][..], true)));
        for (bytes, eof) in chunks {
            let frame = encode(&json!({
                "kind": "input", "requestId": id, "data": STANDARD.encode(bytes), "eof": eof
            }))?;
            self.write(&frame, (*deadline).min(Instant::now() + CONTROL), true)?;
        }
        *deadline = Instant::now() + RESPONSE_BUDGET;
        Ok(())
    }

    pub(crate) fn send(&self, value: &Value) -> Result<()> {
        self.write(&encode(value)?, Instant::now() + CONTROL, true)
    }

    fn write(&self, mut bytes: &[u8], deadline: Instant, check_signal: bool) -> Result<()> {
        while !bytes.is_empty() {
            if check_signal {
                self.check_signal()?;
            }
            ensure!(Instant::now() < deadline, "Daemon write timed out");
            match (&self.stream).write(bytes) {
                Ok(0) => bail!("Daemon connection closed during write"),
                Ok(size) => bytes = &bytes[size..],
                Err(error) if retryable(&error) => (),
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    pub(crate) fn receive(
        &self,
        deadline: Instant,
        mut tick: impl FnMut() -> Result<()>,
    ) -> Result<Value> {
        self.receive_checked(|| {
            ensure!(Instant::now() < deadline, "Daemon response timed out");
            tick()
        })
    }

    fn receive_checked(&self, mut tick: impl FnMut() -> Result<()>) -> Result<Value> {
        let mut header = [0; 4];
        self.read(&mut header, &mut tick)?;
        let size = u32::from_be_bytes(header) as usize;
        ensure!((1..=FRAME).contains(&size), "Invalid daemon frame size");
        let mut payload = vec![0; size];
        self.read(&mut payload, &mut tick)?;
        let value: Value = serde_json::from_slice(&payload).context("Invalid daemon JSON frame")?;
        ensure!(value.is_object(), "Daemon frame must be a JSON object");
        Ok(value)
    }

    fn read(&self, mut bytes: &mut [u8], tick: &mut impl FnMut() -> Result<()>) -> Result<()> {
        while !bytes.is_empty() {
            self.check_signal()?;
            tick()?;
            match (&self.stream).read(bytes) {
                Ok(0) => bail!("Daemon disconnected"),
                Ok(size) => bytes = &mut bytes[size..],
                Err(error) if retryable(&error) => (),
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    fn check_signal(&self) -> Result<()> {
        ensure!(!self.interrupted.load(Ordering::Relaxed), "Interrupted");
        Ok(())
    }
}

struct StartupProgress {
    next_frame: Instant,
    frame: usize,
}

impl StartupProgress {
    fn new() -> Self {
        Self {
            next_frame: Instant::now() + Duration::from_millis(400),
            frame: 0,
        }
    }

    fn tick(&mut self) {
        const FRAMES: [char; 4] = ['|', '/', '-', '\\'];
        let now = Instant::now();
        if now < self.next_frame {
            return;
        }
        let mut stderr = io::stderr().lock();
        let indicator = FRAMES[self.frame % FRAMES.len()];
        let _ = write!(stderr, "\r{indicator} Waiting for the automation server...");
        let _ = stderr.flush();
        self.frame += 1;
        self.next_frame = now + Duration::from_millis(100);
    }
}

impl Drop for StartupProgress {
    fn drop(&mut self) {
        if self.frame > 0 {
            let mut stderr = io::stderr().lock();
            let _ = stderr.write_all(b"\r\x1b[2K");
            let _ = stderr.flush();
        }
    }
}

pub(crate) fn read_stdin() -> Result<mpsc::Receiver<Result<Vec<u8>>>> {
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new()
        .name("visiontest-stdin".into())
        .spawn(move || {
            let result = (|| {
                let mut bytes = Vec::new();
                io::stdin()
                    .lock()
                    .take((FRAME + 1) as u64)
                    .read_to_end(&mut bytes)?;
                ensure!(bytes.len() <= FRAME, "Daemon stdin exceeds 8 MiB");
                Ok(bytes)
            })();
            let _ = sender.send(result);
        })?;
    Ok(receiver)
}

#[derive(Debug)]
struct LocalInputError;
impl std::fmt::Display for LocalInputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Cannot read daemon stdin")
    }
}

fn retryable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

fn encode(value: &Value) -> Result<Vec<u8>> {
    let mut frame = vec![0; 4];
    serde_json::to_writer(&mut frame, value)?;
    let size = frame.len() - 4;
    ensure!((1..=FRAME).contains(&size), "Daemon request exceeds 8 MiB");
    frame[..4].copy_from_slice(&(size as u32).to_be_bytes());
    Ok(frame)
}

pub fn valid_build(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_allows_another_build_only_for_control() {
        for execution in [true, false] {
            let (client, mut host) = UnixStream::pair().unwrap();
            let ready = encode(&json!({
                "kind": "ready", "protocol": VERSION, "appVersion": "1",
                "build": "b".repeat(64)
            }))
            .unwrap();
            // Fragment the header to exercise partial I/O.
            let peer = std::thread::spawn(move || {
                let mut header = [0; 4];
                host.read_exact(&mut header).unwrap();
                let mut hello = vec![0; u32::from_be_bytes(header) as usize];
                host.read_exact(&mut hello).unwrap();
                let hello: Value = serde_json::from_slice(&hello).unwrap();
                assert_eq!(hello["build"], "a".repeat(64));
                for byte in ready {
                    host.write_all(&[byte]).unwrap();
                }
            });
            let flag = AtomicBool::new(false);
            let connection = Connection::new(client, &flag).unwrap();
            assert_eq!(
                connection
                    .handshake("1", &"a".repeat(64), execution)
                    .is_ok(),
                !execution
            );
            peer.join().unwrap();
        }
    }

    #[test]
    fn malformed_frames_and_partial_header_have_bounded_reads() {
        for payload in [
            vec![0, 0],
            0_u32.to_be_bytes().to_vec(),
            ((FRAME + 1) as u32).to_be_bytes().to_vec(),
            [4_u32.to_be_bytes().as_slice(), b"true"].concat(),
            [5_u32.to_be_bytes().as_slice(), b"{bad}"].concat(),
        ] {
            let (client, mut host) = UnixStream::pair().unwrap();
            host.write_all(&payload).unwrap();
            let flag = AtomicBool::new(false);
            let connection = Connection::new(client, &flag).unwrap();
            assert!(
                connection
                    .receive(Instant::now() + Duration::from_millis(150), || Ok(()))
                    .is_err()
            );
        }
    }

    #[test]
    fn interruption_after_submission_sends_cancel_for_the_same_request() {
        let (client, mut host) = UnixStream::pair().unwrap();
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let peer_flag = flag.clone();
        let peer = std::thread::spawn(move || {
            host.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut receive = || {
                let mut header = [0; 4];
                host.read_exact(&mut header).unwrap();
                let mut payload = vec![0; u32::from_be_bytes(header) as usize];
                host.read_exact(&mut payload).unwrap();
                serde_json::from_slice::<Value>(&payload).unwrap()
            };
            let execute = receive();
            peer_flag.store(true, Ordering::Relaxed);
            let cancel = receive();
            assert_eq!(cancel["kind"], "cancel");
            assert_eq!(cancel["requestId"], execute["requestId"]);
        });
        let connection = Connection::new(client, &flag).unwrap();
        let error = connection
            .execute(json!({"arguments": ["flow"]}), false)
            .unwrap_err();
        assert!(error.to_string().contains("Interrupted"));
        peer.join().unwrap();
    }

    #[test]
    fn stdin_eof_starts_a_fresh_response_budget() {
        let (client, host) = UnixStream::pair().unwrap();
        let flag = AtomicBool::new(false);
        let connection = Connection::new(client, &flag).unwrap();
        let host = Connection::new(host, &flag).unwrap();
        let start = Instant::now();
        let mut deadline = start + CONTROL;
        connection
            .send_input("flow", vec![42], &mut deadline)
            .unwrap();
        assert_eq!(
            host.receive(start + CONTROL, || Ok(())).unwrap()["eof"],
            false
        );
        assert_eq!(
            host.receive(start + CONTROL, || Ok(())).unwrap()["eof"],
            true
        );
        assert!(deadline >= start + Duration::from_secs(7200));
    }

    #[test]
    fn disconnect_before_stdin_request_is_not_uncertain() {
        let (client, host) = UnixStream::pair().unwrap();
        let flag = AtomicBool::new(false);
        let peer = std::thread::spawn(move || {
            let flag = AtomicBool::new(false);
            let host = Connection::new(host, &flag).unwrap();
            let request = host.receive(Instant::now() + CONTROL, || Ok(())).unwrap();
            assert_eq!(request["kind"], "execute");
        });
        let error = Connection::new(client, &flag)
            .unwrap()
            .execute_stdin_flow(json!({"arguments":["flow","-p","ios","--stdin"]}))
            .unwrap_err();
        peer.join().unwrap();
        assert!(error.to_string().contains("disconnected"));
        assert!(!error.to_string().contains("uncertain"));
    }

    #[test]
    fn disconnect_after_dispatch_never_retries() {
        let (client, mut host) = UnixStream::pair().unwrap();
        let peer = std::thread::spawn(move || {
            let mut header = [0; 4];
            host.read_exact(&mut header).unwrap();
            let mut payload = vec![0; u32::from_be_bytes(header) as usize];
            host.read_exact(&mut payload).unwrap();
            let execute: Value = serde_json::from_slice(&payload).unwrap();
            assert_eq!(execute["kind"], "execute");
        });
        let flag = AtomicBool::new(false);
        let connection = Connection::new(client, &flag).unwrap();
        let error = connection
            .execute(json!({"arguments": ["flow"]}), false)
            .unwrap_err();
        assert!(error.to_string().contains("dispatch outcome is uncertain"));
        peer.join().unwrap();
    }
}
