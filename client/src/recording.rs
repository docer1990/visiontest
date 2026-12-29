mod android;
mod container;
mod process;
#[cfg(test)]
mod tests;

use crate::host_operations::OperationStop;
use crate::management::devices::select_simulator;
use crate::read_operations::Platform;
use crate::trace::Span;
use anyhow::{Context, Result, ensure};
use process::{Recorder, Tool};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use uuid::Uuid;

const FINALIZATION: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(5);
static FINALIZING: AtomicBool = AtomicBool::new(false);

#[derive(Debug)]
struct RecordingStop(OperationStop, &'static str);

impl std::fmt::Display for RecordingStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.1)
    }
}

impl std::error::Error for RecordingStop {}

#[derive(Clone, Copy)]
struct Limit<'a> {
    deadline: Instant,
    cancelled: &'a AtomicBool,
}

impl Limit<'_> {
    fn check(self) -> Result<()> {
        ensure!(
            !self.cancelled.load(Ordering::Acquire),
            RecordingStop(OperationStop::Cancelled, "Recording cancelled")
        );
        ensure!(
            Instant::now() < self.deadline,
            RecordingStop(OperationStop::Timeout, "Recording deadline exceeded")
        );
        Ok(())
    }

    fn pause(self, delay: Duration) -> Result<()> {
        self.check()?;
        std::thread::sleep(delay.min(self.deadline.saturating_duration_since(Instant::now())));
        self.check()
    }
}

struct Temporary(PathBuf);

impl Temporary {
    fn create(artifacts: &Path, extension: &str) -> Result<Self> {
        fs::create_dir_all(
            artifacts
                .parent()
                .context("Missing recording parent directory")?,
        )?;
        fs::DirBuilder::new().mode(0o700).create(artifacts)?;
        let path = artifacts.join(format!(".recording-{}.{extension}", Uuid::new_v4()));
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .context("Unable to create recording destination")?;
        let temporary = Self(path);
        if extension == "mov" {
            fs::remove_file(&temporary.0)?;
        }
        Ok(temporary)
    }

    fn publish(&self, deadline: Instant) -> Result<PathBuf> {
        container::validate(&self.0, deadline)?;
        fs::set_permissions(&self.0, fs::Permissions::from_mode(0o600))?;
        let destination = self
            .0
            .with_file_name("recording")
            .with_extension(self.0.extension().unwrap());
        ensure!(
            !destination.exists(),
            "Recording destination already exists"
        );
        fs::rename(&self.0, &destination)?;
        Ok(destination)
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[derive(Debug)]
pub struct RecordingFailure {
    pub code: u8,
    pub message: String,
    pub stop: Option<OperationStop>,
}

fn stop_reason(error: &anyhow::Error) -> Option<OperationStop> {
    OperationStop::from_inventory(error)
        .or_else(|| error.downcast_ref::<RecordingStop>().map(|stop| stop.0))
}

impl RecordingFailure {
    fn new(code: u8, error: anyhow::Error) -> Self {
        Self {
            code,
            message: format!("{error:#}"),
            stop: stop_reason(&error),
        }
    }
}

pub struct Session {
    recorder: Recorder,
    remote: Option<android::Remote>,
    temporary: Temporary,
    premature: bool,
    finished: bool,
}

impl Session {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        platform: Platform,
        cwd: &Path,
        artifacts: &Path,
        env: &BTreeMap<String, String>,
        target: Option<&str>,
        budget: Duration,
        deadline: Instant,
        cancelled: &AtomicBool,
        trace: Option<&Span>,
    ) -> Result<Self, RecordingFailure> {
        let limit = Limit {
            deadline: deadline.min(Instant::now() + Duration::from_secs(10)),
            cancelled,
        };
        let mut code = 1;
        let result = (|| -> Result<Self> {
            limit.check()?;
            let artifacts = cwd.join(artifacts);
            ensure!(
                artifacts.is_absolute(),
                "Recording directory must be absolute"
            );
            if matches!(platform, Platform::Android) {
                return android::start(
                    cwd, &artifacts, env, target, budget, limit, &mut code, trace,
                );
            }
            let tool = Tool::new(Path::new("xcrun"), cwd, env, trace)?;
            let id = match target {
                Some(id) => id.to_string(),
                None => {
                    let output = tool
                        .discover(&["simctl", "list", "devices", "available", "--json"], limit)?;
                    let simulator = select_simulator(std::str::from_utf8(&output.stdout)?, None)
                        .map_err(|error| {
                            code = error.code;
                            anyhow::anyhow!(error.message)
                        })?;
                    ensure!(
                        simulator.state == "Booted",
                        "Selected iOS simulator {} is not booted",
                        simulator.id
                    );
                    simulator.id
                }
            };
            ensure!(
                !id.trim().is_empty(),
                "Selected iOS simulator has a blank UDID"
            );
            limit.check()?;
            let temporary = Temporary::create(&artifacts, "mov")?;
            let recorder = tool.spawn(
                &[
                    "simctl",
                    "io",
                    &id,
                    "recordVideo",
                    "--codec=h264",
                    temporary.0.to_str().context("Invalid recording path")?,
                ],
                limit,
            )?;
            let mut session = Self {
                recorder,
                temporary,
                remote: None,
                premature: false,
                finished: false,
            };
            session.recorder.notification(false, limit)?;
            session.recorder.live()?;
            limit.check()?;
            Ok(session)
        })();
        result.map_err(|err| RecordingFailure::new(code, err))
    }

    pub fn check(&mut self) -> Result<(), String> {
        self.recorder.live().map_err(|e| {
            self.premature = true;
            e.to_string()
        })
    }

    pub fn finish(mut self) -> Result<PathBuf, RecordingFailure> {
        let result = self.finalize();
        self.finished = true;
        result.map_err(|err| RecordingFailure::new(1, err))
    }

    fn finalize(&mut self) -> Result<PathBuf> {
        let deadline = Instant::now() + FINALIZATION;
        let stop = Limit {
            deadline: deadline - Duration::from_secs(1),
            cancelled: &FINALIZING,
        };
        if let Some(remote) = &mut self.remote {
            let cleanup = Limit { deadline, ..stop };
            if let Err(error) = remote.stop(&mut self.recorder, self.premature, stop) {
                let _ = remote.cleanup(cleanup);
                return Err(error);
            }
            remote.transfer(&self.temporary.0, stop)?;
            remote.cleanup(cleanup)?;
            return self.temporary.publish(deadline);
        }
        if !self.premature {
            self.recorder.interrupt()?;
        }
        let status = self.recorder.wait(stop)?;
        ensure!(
            self.premature || status.success(),
            "iOS recorder failed to finalize ({status}): {}",
            self.recorder.diagnostics()
        );
        self.temporary.publish(deadline)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let limit = Limit {
            deadline: Instant::now() + FINALIZATION,
            cancelled: &FINALIZING,
        };
        if let Some(remote) = &mut self.remote {
            if remote.cleanup(limit).is_ok() {
                let _ = self.recorder.wait(limit);
            }
        } else if self.recorder.interrupt().is_ok() {
            let _ = self.recorder.wait(limit);
        }
    }
}
