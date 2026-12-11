use crate::protocol::{CONTROL, VERSION, valid_build};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use socket2::{Domain, SockAddr, Socket, Type};
use std::ffi::CStr;
use std::fs::{self, DirBuilder, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub struct Runtime {
    directory: PathBuf,
    uid: u32,
}

pub struct HostLease {
    listener: UnixListener,
    socket: PathBuf,
    registration: Option<PathBuf>,
    _lock: File,
}

impl HostLease {
    pub fn listener(&self) -> &UnixListener {
        &self.listener
    }
}

impl Drop for HostLease {
    fn drop(&mut self) {
        if let Some(path) = &self.registration {
            let _ = fs::remove_file(path);
        }
        let _ = fs::remove_file(&self.socket);
    }
}

impl Runtime {
    pub fn new() -> Result<Self> {
        // SAFETY: these libc calls return the current UID and its passwd entry.
        // Copy the entry immediately, before starting any client threads.
        let uid = unsafe { libc::geteuid() };
        let directory = if let Some(path) = std::env::var_os("VISIONTEST_DAEMON_DIR") {
            PathBuf::from(path)
        } else {
            let entry = unsafe { libc::getpwuid(uid) };
            ensure!(
                !entry.is_null(),
                "Cannot determine current user; set VISIONTEST_DAEMON_DIR"
            );
            let name = unsafe { CStr::from_ptr((*entry).pw_name) };
            let digest = Sha256::digest(name.to_bytes());
            let suffix: String = digest[..8]
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            PathBuf::from(format!("/tmp/visiontest-{suffix}"))
        };
        ensure!(
            directory.is_absolute(),
            "VISIONTEST_DAEMON_DIR must be absolute"
        );
        ensure!(
            directory.join("s").as_os_str().len() <= 100,
            "Daemon socket path is too long; set VISIONTEST_DAEMON_DIR to a short private directory"
        );
        Ok(Self { directory, uid })
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn bind_host(&self, version: &str, build: &str) -> Result<Option<HostLease>> {
        ensure!(
            !version.trim().is_empty()
                && version.encode_utf16().count() <= 128
                && valid_build(build),
            "Invalid daemon metadata identity"
        );
        self.prepare_directory()?;
        let lock_path = self.directory.join("lock");
        let file = self.open_private_lock(&lock_path)?;
        let mut lock = host_file_lock();
        // SAFETY: the live descriptor and initialized flock have the required libc layout.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &mut lock) } == -1 {
            let error = io::Error::last_os_error();
            if matches!(error.raw_os_error(), Some(libc::EACCES | libc::EAGAIN)) {
                return Ok(None);
            }
            return Err(error.into());
        }
        let socket = self.directory.join("s");
        let registration = self.directory.join("ready.json");
        let stale_socket = metadata(&socket)?;
        if let Some(attrs) = &stale_socket {
            ensure!(
                attrs.file_type().is_socket() && attrs.uid() == self.uid,
                "Unsafe daemon socket path {}",
                socket.display()
            );
        }
        let stale_registration = metadata(&registration)?;
        if let Some(attrs) = &stale_registration {
            self.validate(&registration, attrs, attrs.is_file(), 0o600)?;
            fs::remove_file(&registration)?;
        }
        if stale_socket.is_some() {
            fs::remove_file(&socket)?;
        }

        let mut host = HostLease {
            listener: UnixListener::bind(&socket)?,
            socket,
            registration: None,
            _lock: file,
        };
        fs::set_permissions(&host.socket, fs::Permissions::from_mode(0o600))?;
        let bytes = serde_json::to_vec(&json!({
            "protocol": VERSION, "appVersion": version, "build": build, "pid": std::process::id()
        }))?;
        let temporary = self
            .directory
            .join(format!("ready-{}.tmp", uuid::Uuid::new_v4()));
        let mut output = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&temporary)?;
        let published = output
            .write_all(&bytes)
            .and_then(|()| fs::rename(&temporary, &registration));
        if published.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        published?;
        host.registration = Some(registration);
        Ok(Some(host))
    }

    pub fn connect(&self) -> Result<Option<UnixStream>> {
        self.connect_with_timeout(CONTROL, false)
    }

    fn connect_with_timeout(
        &self,
        timeout: Duration,
        starting: bool,
    ) -> Result<Option<UnixStream>> {
        if self.registration()?.is_none() {
            return Ok(None);
        }
        if starting && !self.host_holds_lock()? {
            return Ok(None);
        }
        let path = self.directory.join("s");
        let Some(metadata) = metadata(&path)? else {
            ensure!(starting, "Daemon socket is missing");
            return Ok(None);
        };
        self.validate(&path, &metadata, metadata.file_type().is_socket(), 0o600)?;
        let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
        match socket.connect_timeout(&SockAddr::unix(path)?, timeout) {
            Ok(()) => Ok(Some(UnixStream::from(OwnedFd::from(socket)))),
            Err(error)
                if starting
                    && matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                    ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error.into()),
        }
    }

    pub fn pid(&self) -> Result<u64> {
        self.registration()?
            .and_then(|value| value["pid"].as_u64())
            .context("Daemon registration disappeared")
    }

    pub fn start(
        &self,
        interrupted: &AtomicBool,
        launch: impl FnOnce() -> Result<()>,
    ) -> Result<UnixStream> {
        let deadline = Instant::now() + CONTROL;
        if let Some(stream) = self.connect_with_timeout(CONTROL, true)? {
            return Ok(stream);
        }
        self.prepare_directory()?;
        let path = self.directory.join("client-start.lock");
        let file = self.open_private_lock(&path)?;

        let mut launch = Some(launch);
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            ensure!(!interrupted.load(Ordering::Relaxed), "Interrupted");
            if let Some(stream) = self.connect_with_timeout(remaining, true)? {
                return Ok(stream);
            }
            if launch.is_some() && take_start_lock(&file)? && !self.host_holds_lock()? {
                // The host removes stale registration under its instance lock.
                launch.take().unwrap()()?;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        bail!("Daemon did not become ready within 15000ms; child startup output is discarded")
    }

    fn host_holds_lock(&self) -> Result<bool> {
        let path = self.directory.join("lock");
        let Some(attrs) = metadata(&path)? else {
            return Ok(false);
        };
        self.validate(&path, &attrs, attrs.is_file(), 0o600)?;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)?;
        let attrs = file.metadata()?;
        self.validate(&path, &attrs, attrs.is_file(), 0o600)?;
        let mut lock = host_file_lock();
        let result = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut lock) };
        if result == -1 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(lock.l_type != libc::F_UNLCK as libc::c_short)
    }

    fn prepare_directory(&self) -> Result<()> {
        match DirBuilder::new().mode(0o700).create(&self.directory) {
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error.into()),
        }
        self.validate_directory()?
            .context("Daemon runtime directory disappeared")?;
        Ok(())
    }

    fn open_private_lock(&self, path: &Path) -> Result<File> {
        if let Some(attrs) = metadata(path)? {
            self.validate(path, &attrs, attrs.is_file(), 0o600)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let attrs = file.metadata()?;
        self.validate(path, &attrs, attrs.is_file(), 0o600)?;
        Ok(file)
    }

    fn registration(&self) -> Result<Option<Value>> {
        if self.validate_directory()?.is_none() {
            return Ok(None);
        }
        let path = self.directory.join("ready.json");
        let Some(attrs) = metadata(&path)? else {
            return Ok(None);
        };
        self.validate(&path, &attrs, attrs.is_file(), 0o600)?;
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let attrs = file.metadata()?;
        self.validate(&path, &attrs, attrs.is_file(), 0o600)?;
        let mut bytes = Vec::new();
        file.take(4097).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 4096, "Daemon metadata exceeds size limit");
        let value: Value = serde_json::from_slice(&bytes).context("Invalid daemon metadata")?;
        ensure!(
            value["pid"].as_u64().is_some_and(|pid| pid > 0),
            "Invalid daemon metadata PID"
        );
        let version = value["appVersion"].as_str().unwrap_or_default();
        ensure!(
            !version.trim().is_empty()
                && version.encode_utf16().count() <= 128
                && value["build"].as_str().is_some_and(valid_build)
                && value["protocol"]
                    .as_u64()
                    .is_some_and(|number| (1..=i32::MAX as u64).contains(&number)),
            "Invalid daemon metadata identity"
        );
        Ok(Some(value))
    }

    fn validate_directory(&self) -> Result<Option<Metadata>> {
        let attrs = metadata(&self.directory)?;
        if let Some(attrs) = &attrs {
            self.validate(&self.directory, attrs, attrs.is_dir(), 0o700)?;
        }
        Ok(attrs)
    }

    fn validate(
        &self,
        path: &Path,
        attrs: &Metadata,
        expected_type: bool,
        mode: u32,
    ) -> Result<()> {
        ensure!(
            expected_type && attrs.uid() == self.uid && attrs.mode() & 0o777 == mode,
            "Unsafe daemon path {}: requires current owner and {mode:04o}",
            path.display()
        );
        Ok(())
    }
}

fn host_file_lock() -> libc::flock {
    // SAFETY: zero initializes the unused libc fields and gives a length of zero (until EOF).
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_WRLCK as _;
    lock.l_whence = libc::SEEK_SET as _;
    lock
}

fn metadata(path: &Path) -> Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(attrs) => Ok(Some(attrs)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn take_start_lock(file: &File) -> Result<bool> {
    // SAFETY: the descriptor remains owned by file for the duration of the call.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::WouldBlock {
        return Ok(false);
    }
    Err(error.into())
}

#[cfg(test)]
mod host_tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn host_publishes_and_removes_registration() -> Result<()> {
        let directory = PathBuf::from(format!("/tmp/vt-lease-{}", uuid::Uuid::new_v4()));
        let runtime = Runtime {
            directory: directory.clone(),
            uid: unsafe { libc::geteuid() },
        };
        let build = "a".repeat(64);
        let host = runtime.bind_host("test", &build)?.unwrap();
        assert_eq!(runtime.pid()?, u64::from(std::process::id()));
        assert!(
            Command::new(std::env::current_exe()?)
                .args(["--exact", "runtime::host_tests::contending_host"])
                .env("VISIONTEST_TEST_CONTENDING_HOST", &directory)
                .output()?
                .status
                .success()
        );
        assert_eq!(runtime.pid()?, u64::from(std::process::id()));
        let _client = runtime.connect()?.unwrap();
        let _server = host.listener().accept()?;
        drop(host);
        assert!(runtime.connect()?.is_none());
        assert!(!directory.join("s").exists());
        fs::remove_dir_all(directory)?;
        Ok(())
    }

    #[test]
    fn contending_host() -> Result<()> {
        let Some(directory) = std::env::var_os("VISIONTEST_TEST_CONTENDING_HOST") else {
            return Ok(());
        };
        let runtime = Runtime {
            directory: directory.into(),
            uid: unsafe { libc::geteuid() },
        };
        assert!(runtime.host_holds_lock()?);
        assert!(runtime.bind_host("test", &"b".repeat(64))?.is_none());
        Ok(())
    }

    #[test]
    fn host_refuses_unsafe_stale_paths() -> Result<()> {
        let directory = PathBuf::from(format!("/tmp/vt-lease-{}", uuid::Uuid::new_v4()));
        let runtime = Runtime {
            directory: directory.clone(),
            uid: unsafe { libc::geteuid() },
        };
        runtime.prepare_directory()?;
        let socket = directory.join("s");
        fs::write(&socket, b"unrelated file")?;
        assert!(runtime.bind_host("test", &"a".repeat(64)).is_err());
        assert_eq!(fs::read(socket)?, b"unrelated file");
        fs::remove_dir_all(directory)?;
        Ok(())
    }
}
