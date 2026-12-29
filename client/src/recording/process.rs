use super::{Limit, OperationStop, POLL, stop_reason};
use crate::host_process::{resolve_executable, run_inventory};
use crate::trace::{Span, Stage, trace_result};
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeMap;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

pub(super) struct Tool {
    executable: PathBuf,
    trace: Option<Span>,
    stage: Stage,
    pub args: Vec<String>,
    cwd: PathBuf,
    env: BTreeMap<String, String>,
}

impl Tool {
    pub fn new(
        name: &Path,
        cwd: &Path,
        env: &BTreeMap<String, String>,
        trace: Option<&Span>,
    ) -> Result<Self> {
        Ok(Self {
            executable: resolve_executable(name, cwd, env)?,
            trace: trace.cloned(),
            stage: if name == Path::new("xcrun") {
                Stage::Simctl
            } else {
                Stage::Adb
            },
            args: vec![],
            cwd: cwd.into(),
            env: env.clone(),
        })
    }

    pub fn discover(&self, args: &[&str], limit: Limit<'_>) -> Result<Output> {
        let discovery = self
            .trace
            .as_ref()
            .map(|span| span.child(Stage::DeviceDiscovery));
        let result = self.run_traced(args, limit, discovery.as_ref());
        if let Some(span) = discovery {
            match result.as_ref().err().and_then(stop_reason) {
                Some(OperationStop::Cancelled) => span.cancelled(),
                Some(OperationStop::Timeout) => span.timeout(),
                None => span.finish(u8::from(result.is_err())),
            }
        }
        result
    }

    pub fn run(&self, args: &[&str], limit: Limit<'_>) -> Result<Output> {
        self.run_traced(args, limit, self.trace.as_ref())
    }

    fn run_traced(&self, args: &[&str], limit: Limit<'_>, parent: Option<&Span>) -> Result<Output> {
        limit.check()?;
        let args: Vec<_> = self
            .args
            .iter()
            .map(String::as_str)
            .chain(args.iter().copied())
            .collect();
        let out = crate::management::trace_output(parent, self.stage, || {
            run_inventory(
                &self.executable,
                &args,
                &self.cwd,
                &self.env,
                limit.deadline,
                limit.cancelled,
            )
        })?;
        ensure!(
            out.status.success(),
            "Recording command failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
        Ok(out)
    }

    pub fn spawn(&self, args: &[&str], limit: Limit<'_>) -> Result<Recorder> {
        limit.check()?;
        let mut child = trace_result(self.trace.as_ref(), Stage::ProcessLaunch, |_| {
            Command::new(&self.executable)
                .args(&self.args)
                .args(args)
                .current_dir(&self.cwd)
                .env_clear()
                .envs(&self.env)
                .process_group(0)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
        })
        .context("Unable to start recorder")?;
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let process = Recorder {
            child,
            stdout: Default::default(),
            stderr: Default::default(),
        };
        drain(stdout, &process.stdout, true)?;
        drain(stderr, &process.stderr, false)?;
        Ok(process)
    }
}

const CAPTURE: usize = 65_536;
#[derive(Default)]
struct Stream {
    capture: Vec<u8>,
    notification: Option<String>,
    error: Option<String>,
}

type Shared = Arc<Mutex<Stream>>;

fn drain(
    mut pipe: impl Read + AsRawFd + Send + 'static,
    shared: &Shared,
    stdout: bool,
) -> Result<()> {
    let owner = Arc::downgrade(shared);
    thread::Builder::new()
        .name("recording-output".into())
        .spawn(move || {
            let mut fd = libc::pollfd {
                fd: pipe.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let mut data = [0; 8192];
            let mut line = Vec::new();
            while owner.strong_count() > 0 {
                // SAFETY: this worker owns the pipe and a single valid poll descriptor.
                let ready = unsafe { libc::poll(&mut fd, 1, 50) };
                if ready == 0 {
                    continue;
                }
                let read = if ready < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    pipe.read(&mut data)
                };
                let Some(shared) = owner.upgrade() else { break };
                let mut stream = shared.lock().unwrap();
                let n = match read {
                    Ok(0) => {
                        stream.error = Some("Recorder output closed before readiness".into());
                        break;
                    }
                    Ok(n) => n,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => {
                        stream.error = Some(err.to_string());
                        break;
                    }
                };
                let take = n.min(CAPTURE - stream.capture.len());
                stream.capture.extend_from_slice(&data[..take]);
                if stream.notification.is_some() || stream.error.is_some() {
                    continue;
                }
                for &byte in &data[..n] {
                    if byte == b'\n' {
                        let text = String::from_utf8_lossy(&line);
                        let text = text.trim_end_matches('\r');
                        if stdout || text == "Recording started" {
                            stream.notification = Some(text.to_string());
                            break;
                        }
                        line.clear();
                    } else if line.len() == CAPTURE {
                        stream.error = Some("Recorder readiness line exceeds size limit".into());
                        break;
                    } else {
                        line.push(byte);
                    }
                }
            }
        })?;
    Ok(())
}

pub(super) struct Recorder {
    child: Child,
    stdout: Shared,
    stderr: Shared,
}

impl Recorder {
    pub fn notification(&mut self, android: bool, limit: Limit<'_>) -> Result<String> {
        loop {
            limit.check()?;
            self.live()?;
            {
                let stream = if android { &self.stdout } else { &self.stderr }
                    .lock()
                    .unwrap();
                if let Some(text) = &stream.notification {
                    return Ok(text.clone());
                }
                if let Some(error) = &stream.error {
                    bail!(
                        "{error}: {}",
                        String::from_utf8_lossy(&stream.capture).trim()
                    )
                }
            }
            limit.pause(POLL)?;
        }
    }

    pub fn diagnostics(&self) -> String {
        let mut message = String::new();
        for stream in [&self.stderr, &self.stdout] {
            let stream = stream.lock().unwrap();
            message.push_str(String::from_utf8_lossy(&stream.capture).trim());
        }
        message
    }

    pub fn live(&mut self) -> Result<()> {
        if let Some(status) = self.child.try_wait()? {
            bail!(
                "Recorder exited prematurely ({status}): {}",
                self.diagnostics()
            );
        }
        Ok(())
    }

    pub fn interrupt(&mut self) -> Result<()> {
        self.live()?;
        // SAFETY: the owned child has not been reaped, so its PID cannot be reused.
        if unsafe { libc::kill(self.child.id() as i32, libc::SIGINT) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }

    pub fn wait(&mut self, limit: Limit<'_>) -> Result<ExitStatus> {
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(status);
            }
            limit.pause(POLL)?;
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
