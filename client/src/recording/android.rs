use super::{
    Limit, Session, Temporary, container,
    process::{Recorder, Tool},
};
use crate::target_admission::{android_inventory, caller_adb};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};
use uuid::Uuid;

use anyhow::{Context, Result, ensure};

const REMOTE_POLL: Duration = Duration::from_millis(50);

fn duration(help: &str, budget: Duration) -> Result<u64> {
    let unknown = "Android recording duration capability is unknown";
    ensure!(help.contains("--time-limit"), "{unknown}");
    let normalized = help
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
        .replace(" /", "/")
        .replace("/ ", "/");
    let maximum = if normalized.contains("set to 0 to remove the time limit.") {
        i32::MAX
    } else {
        let (_, rest) = normalized
            .split_once("maximum is ")
            .or_else(|| normalized.split_once("maximum/default is "))
            .context(unknown)?;
        rest.split_whitespace()
            .next()
            .and_then(|s| s.strip_suffix('.'))
            .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|s| s.parse::<i32>().ok())
            .filter(|&v| v > 0)
            .context(unknown)?
    };
    let seconds = budget
        .saturating_add(super::FINALIZATION)
        .as_nanos()
        .div_ceil(1_000_000_000);
    ensure!(
        seconds <= maximum as u128,
        "Android recording requires {seconds} seconds; supported maximum is {maximum} seconds"
    );
    Ok(seconds as u64)
}

pub(super) struct Remote {
    adb: Tool,
    token: String,
    dir: String,
    command: String,
    pid: Option<i32>,
    stopped: bool,
    interrupted: bool,
}

#[derive(PartialEq)]
enum State {
    Live,
    Finalizing,
    Stopped(u8),
}

#[allow(clippy::too_many_arguments)]
pub(super) fn start(
    cwd: &Path,
    artifacts: &Path,
    env: &BTreeMap<String, String>,
    target: Option<&str>,
    budget: Duration,
    limit: Limit<'_>,
    code: &mut u8,
    trace: Option<&crate::trace::Span>,
) -> Result<Session> {
    let mut adb = Tool::new(&caller_adb(cwd, env), cwd, env, trace)?;
    let host = if target.is_some() {
        "localhost"
    } else {
        "127.0.0.1"
    };
    let port = env
        .get("ANDROID_ADB_SERVER_PORT")
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|p| *p > 0 && *p < u16::MAX)
        .unwrap_or(5037);
    let valid_host = env
        .get("ANDROID_ADB_SERVER_ADDRESS")
        .is_none_or(|h| matches!(h.as_str(), "localhost" | "127.0.0.1" | "::1"));
    let valid_socket = env.get("ADB_SERVER_SOCKET").is_none_or(|s| {
        ["", "localhost:", "127.0.0.1:", "[::1]:"]
            .iter()
            .any(|h| s == &format!("tcp:{h}{port}"))
    });
    ensure!(
        valid_host && valid_socket,
        "ADB endpoint override contradicts the automation backend at {host}:{port}"
    );
    adb.args = vec!["-H".into(), host.into(), "-P".into(), port.to_string()];
    let serial = match target {
        Some(s) => s.to_string(),
        None => {
            let out =
                crate::trace::trace_result(trace, crate::trace::Stage::DeviceDiscovery, |_| {
                    adb.run(&["devices"], limit)
                })?;
            android_inventory(std::str::from_utf8(&out.stdout)?.trim())?
                .into_iter()
                .next()
                .context("No Android device available")
                .inspect_err(|_| *code = 4)?
        }
    };
    if let Some(requested) = env.get("ANDROID_SERIAL").filter(|s| !s.trim().is_empty()) {
        ensure!(
            requested == &serial,
            "ANDROID_SERIAL {requested} contradicts selected Android recording target {serial}"
        );
    }
    adb.args.extend(["-s".into(), serial]);
    let help = adb
        .run(&["shell", "screenrecord", "--help"], limit)
        .context("Unable to inspect Android recorder capabilities")?;
    let time = duration(
        &format!(
            "{}\n{}",
            String::from_utf8_lossy(&help.stdout),
            String::from_utf8_lossy(&help.stderr)
        ),
        budget,
    )?;
    limit.check()?;
    let temporary = Temporary::create(artifacts, "mp4")?;
    let token = Uuid::new_v4().to_string();
    let dir = format!("/data/local/tmp/visiontest-{token}");
    let command = format!("/system/bin/screenrecord --time-limit {time} {dir}/recording.mp4");
    let remote = Remote {
        adb,
        token,
        dir,
        command,
        pid: None,
        stopped: false,
        interrupted: false,
    };
    let script = include_str!("wrapper.sh")
        .replace("@live", &remote.live_guard())
        .replace("@dir", &remote.dir)
        .replace("@token", &remote.token)
        .replace("@command", &remote.command);
    // A PTY delivers HUP to the remote wrapper when its transport closes.
    let recorder = remote
        .adb
        .spawn(&["shell", "-tt", "sh", "-c", &quote(&script)], limit)?;
    let mut session = Session {
        recorder,
        temporary,
        remote: Some(remote),
        premature: false,
        finished: false,
    };
    session
        .remote
        .as_mut()
        .unwrap()
        .ready(&mut session.recorder, limit)?;
    Ok(session)
}

fn quote(script: &str) -> String {
    format!("'{}'", script.replace('\'', "'\\''"))
}

impl Remote {
    fn owner_guard(&self) -> String {
        let dir = &self.dir;
        let token = &self.token;
        let expected = self
            .pid
            .map(|pid| format!(r#"; [ "$pid" = {pid} ] || exit 1"#))
            .unwrap_or_default();
        format!(
            r#"read owner pid < {dir}/owner || exit 1; [ "$owner" = {token} ] || exit 1; case "$pid" in ''|*[!0-9]*) exit 1;; esac; [ "$pid" -gt 0 ] || exit 1{expected}"#
        )
    }

    fn live_guard(&self) -> String {
        format!(
            r#"[ "$(tr '\000' ' ' < /proc/$pid/cmdline)" = '{} ' ] || exit 1"#,
            self.command
        )
    }

    fn shell(&self, script: &str, limit: Limit<'_>) -> Result<Vec<u8>> {
        Ok(self
            .adb
            .run(&["shell", "-T", "sh", "-c", &quote(script)], limit)?
            .stdout)
    }

    fn owner(&mut self, token: &str, pid: &str) -> Result<()> {
        ensure!(
            token == self.token && !pid.starts_with('0') && pid.bytes().all(|c| c.is_ascii_digit()),
            "Invalid Android recorder ownership notification"
        );
        let pid = pid.parse::<i32>().context("Invalid Android recorder PID")?;
        ensure!(
            pid > 0 && self.pid.is_none_or(|p| p == pid),
            "Android recorder PID changed"
        );
        self.pid = Some(pid);
        Ok(())
    }

    fn status(&mut self, limit: Limit<'_>) -> Result<State> {
        let dir = &self.dir;
        let token = &self.token;
        let cmd = &self.command;
        let script = format!(
            r#"{}; if [ -s {dir}/done ]; then printf '{token} %s STOPPED %s\n' "$pid" "$(cat {dir}/done)"; else cmdline=$(tr '\000' ' ' < /proc/$pid/cmdline 2>/dev/null); if [ "$cmdline" = '{cmd} ' ]; then printf '{token} %s LIVE\n' "$pid"; elif [ -z "$cmdline" ]; then printf '{token} %s FINALIZING\n' "$pid"; else exit 1; fi; fi"#,
            self.owner_guard()
        );
        let reply = self.shell(&script, limit)?;
        let fields: Vec<_> = std::str::from_utf8(&reply)?.split_whitespace().collect();
        let state = match fields.as_slice() {
            [_, _, "LIVE"] => State::Live,
            [_, _, "FINALIZING"] => State::Finalizing,
            [_, _, "STOPPED", code] => State::Stopped(code.parse()?),
            _ => anyhow::bail!("Invalid Android recorder ownership status"),
        };
        self.owner(fields[0], fields[1])?;
        self.stopped = matches!(state, State::Stopped(_));
        Ok(state)
    }

    fn ready(&mut self, recorder: &mut Recorder, limit: Limit<'_>) -> Result<()> {
        let line = recorder.notification(true, limit)?;
        let (token, pid) = line
            .split_once(' ')
            .context("Invalid Android recorder ownership notification")?;
        self.owner(token, pid)?;
        ensure!(
            self.status(limit)? == State::Live,
            "Android recorder is not running"
        );
        let media = format!("{}/recording.mp4", self.dir);
        loop {
            recorder.live()?;
            if container::initialized(|at, n| {
                self.shell(&format!("if [ -f {media} ]; then dd if={media} bs=1 skip={at} count={n} 2>/dev/null; fi"),limit)
            })? {
                break;
            }
            limit.pause(REMOTE_POLL)?;
        }
        ensure!(
            self.status(limit)? == State::Live,
            "Android recorder is not running"
        );
        recorder.live()?;
        limit.check()
    }

    fn signal(&mut self, name: &str, limit: Limit<'_>) -> Result<()> {
        ensure!(self.pid.is_some(), "Missing Android recorder ownership");
        self.interrupted = true;
        self.shell(
            &format!(
                r#"{}; {}; kill -{name} "$pid""#,
                self.owner_guard(),
                self.live_guard()
            ),
            limit,
        )?;
        Ok(())
    }

    fn await_stop(&mut self, limit: Limit<'_>) -> Result<u8> {
        loop {
            if let State::Stopped(code) = self.status(limit)? {
                return Ok(code);
            }
            limit.pause(REMOTE_POLL)?;
        }
    }

    fn remove(&self, limit: Limit<'_>) -> Result<()> {
        let dir = &self.dir;
        self.shell(&format!("{}; rm -f {dir}/recording.mp4 {dir}/owner {dir}/done {dir}/done.tmp {dir}/log; rmdir {dir}",self.owner_guard()),limit)?;
        Ok(())
    }

    pub fn finish(
        &mut self,
        recorder: &mut Recorder,
        path: &Path,
        premature: bool,
        limit: Limit<'_>,
    ) -> Result<()> {
        let state = self.status(limit)?;
        if !premature {
            recorder.live()?;
            ensure!(state == State::Live, "Android recorder exited prematurely");
        }
        if state == State::Live {
            self.signal("INT", limit)?;
        }
        let code = self.await_stop(limit)?;
        let status = recorder.wait(limit)?;
        ensure!(
            premature || (code == 0 && status.success()),
            "Android recorder failed to finalize ({code}, {status}): {}",
            recorder.diagnostics()
        );
        let media = format!("{}/recording.mp4", self.dir);
        self.adb
            .run(
                &[
                    "pull",
                    &media,
                    path.to_str().context("Invalid recording path")?,
                ],
                limit,
            )
            .with_context(|| {
                format!(
                    "Unable to pull Android recording; retained {media} on {}",
                    self.adb.args.last().unwrap()
                )
            })?;
        self.remove(limit)
    }

    pub fn cleanup(&mut self, remove: bool, limit: Limit<'_>) -> Result<()> {
        let until = Instant::now() + Duration::from_secs(1);
        while self.pid.is_none() && Instant::now() < until {
            if self.status(limit).is_ok() {
                break;
            }
            limit.pause(REMOTE_POLL)?;
        }
        if !self.stopped && self.status(limit)? == State::Live {
            if !self.interrupted {
                let graceful = Limit {
                    deadline: limit.deadline - Duration::from_secs(1),
                    ..limit
                };
                if self.signal("INT", graceful).is_ok() {
                    let _ = self.await_stop(graceful);
                }
            }
            if !self.stopped && self.status(limit)? == State::Live {
                self.signal("KILL", limit)?;
            }
        }
        if !self.stopped {
            self.await_stop(limit)?;
        }
        if remove {
            self.remove(limit)?;
        }
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_covers_flow_evidence_and_finalization() {
        let help = "--time-limit TIME\nMaximum / default is 180.";
        assert_eq!(duration(help, Duration::from_secs(150)).unwrap(), 180);
        assert_eq!(
            duration(
                "--time-limit TIME Maximum/ default is 180.",
                Duration::from_secs(150)
            )
            .unwrap(),
            180
        );
        let budget = Duration::from_millis(150_001);
        let error = duration(help, budget).unwrap_err().to_string();
        assert!(error.contains("181") && error.contains("180"));
        let unlimited = "--time-limit TIME Default is 180. Set to 0\n to remove the time limit.";
        assert_eq!(duration(unlimited, budget).unwrap(), 181);
        for bound in [
            "Default is 180.",
            "Maximum is 1.5.",
            "Maximum is 180x.",
            "Maximum is -1.",
            "Maximum is +180.",
        ] {
            assert!(
                duration(
                    &format!("--time-limit TIME {bound}"),
                    Duration::from_secs(1)
                )
                .is_err()
            );
        }
    }
}
