use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const OUTPUT_LIMIT: usize = 1_048_576;
const POLL_INTERVAL: Duration = Duration::from_millis(5);
const DEFAULT_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

pub fn run_inventory(
    executable: &Path,
    arguments: &[&str],
    cwd: &Path,
    environment: &BTreeMap<String, String>,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<Output> {
    ensure!(cwd.is_absolute(), "Caller directory must be absolute");
    check_budget(deadline, cancelled)?;
    let executable = resolve_executable(executable, cwd, environment)?;
    check_budget(deadline, cancelled)?;
    let mut child = Command::new(&executable)
        .args(arguments)
        .current_dir(cwd)
        .env_clear()
        .envs(environment)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("Unable to run inventory command {}", executable.display()))?;

    collect_output(&mut child, deadline, cancelled)
}

pub(crate) fn collect_output(
    child: &mut std::process::Child,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<Output> {
    let result = (|| {
        let mut stdout_pipe = child.stdout.take().unwrap();
        let mut stderr_pipe = child.stderr.take().unwrap();
        set_nonblocking(&stdout_pipe)?;
        set_nonblocking(&stderr_pipe)?;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut stdout_closed = false;
        let mut stderr_closed = false;
        let mut buffer = [0; 8192];
        loop {
            let time_left = check_budget(deadline, cancelled)?;
            let stdout_progress = read_chunk(
                &mut stdout_pipe,
                &mut stdout,
                &mut stdout_closed,
                &mut buffer,
            )?;
            let stderr_progress = read_chunk(
                &mut stderr_pipe,
                &mut stderr,
                &mut stderr_closed,
                &mut buffer,
            )?;
            if stdout_closed
                && stderr_closed
                && let Some(status) = child.try_wait()?
            {
                return Ok(Output {
                    status,
                    stdout,
                    stderr,
                });
            }
            if !stdout_progress && !stderr_progress {
                std::thread::sleep(POLL_INTERVAL.min(time_left));
            }
        }
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

#[derive(Debug)]
pub(crate) enum InventoryStop {
    Cancelled,
    Timeout,
}

impl std::fmt::Display for InventoryStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Cancelled => "Inventory command cancelled",
            Self::Timeout => "Inventory command deadline exceeded",
        })
    }
}

impl std::error::Error for InventoryStop {}

fn check_budget(deadline: Instant, cancelled: &AtomicBool) -> Result<Duration> {
    ensure!(!cancelled.load(Ordering::Relaxed), InventoryStop::Cancelled);
    deadline
        .checked_duration_since(Instant::now())
        .context(InventoryStop::Timeout)
}

pub(crate) fn resolve_executable(
    executable: &Path,
    cwd: &Path,
    environment: &BTreeMap<String, String>,
) -> Result<PathBuf> {
    if executable.as_os_str().as_bytes().contains(&b'/') {
        return Ok(normalize(&cwd.join(executable)));
    }
    let path = environment.get("PATH").map_or(DEFAULT_PATH, String::as_str);
    for entry in std::env::split_paths(path) {
        let candidate = normalize(&cwd.join(entry)).join(executable);
        if candidate.is_file()
            && let Ok(path) = CString::new(candidate.as_os_str().as_bytes())
            // SAFETY: path is a valid NUL-terminated string for this call.
            && unsafe { libc::access(path.as_ptr(), libc::X_OK) } == 0
        {
            return Ok(candidate);
        }
    }
    bail!(
        "Executable not found in caller PATH: {}",
        executable.display()
    )
}

pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        if component == Component::ParentDir {
            normalized.pop();
        } else {
            normalized.push(component);
        }
    }
    normalized
}

fn set_nonblocking(pipe: &impl AsRawFd) -> io::Result<()> {
    let fd = pipe.as_raw_fd();
    // SAFETY: the pipe owns the descriptor throughout both calls.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn read_chunk(
    pipe: &mut impl Read,
    output: &mut Vec<u8>,
    closed: &mut bool,
    buffer: &mut [u8],
) -> Result<bool> {
    if *closed {
        return Ok(false);
    }
    match pipe.read(buffer) {
        Ok(0) => {
            *closed = true;
            Ok(false)
        }
        Ok(size) => {
            ensure!(
                output.len() + size <= OUTPUT_LIMIT,
                "Inventory command output exceeded size limit"
            );
            output.extend_from_slice(&buffer[..size]);
            Ok(true)
        }
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error.into()),
    }
}
