use super::container;
use std::{
    fs,
    path::PathBuf,
    time::{Duration, Instant},
};
use uuid::Uuid;

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("visiontest-recording-{}", Uuid::new_v4()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn words(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|x| x.to_be_bytes()).collect()
}
fn atom(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    [&((data.len() + 8) as u32).to_be_bytes()[..], kind, data].concat()
}
fn header() -> Vec<u8> {
    [atom(b"ftyp", b"isom\0\0\0\0isom"), b"\0\0\0\0mdat".to_vec()].concat()
}
fn movie(handler: &[u8; 4], size: u32, offset: u32) -> Vec<u8> {
    let mut visual = vec![0; 78];
    for i in [7, 25, 27, 41] {
        visual[i] = 1;
    }
    visual.extend(atom(
        b"avcC",
        &[1, 66, 0, 30, 255, 225, 0, 2, 103, 66, 1, 0, 2, 104, 128],
    ));
    let description = atom(b"stsd", &[words(&[0, 1]), atom(b"avc1", &visual)].concat());
    let tables = atom(
        b"stbl",
        &[
            description,
            atom(b"stsz", &words(&[0, 0, 1, size])),
            atom(b"stco", &words(&[0, 1, offset])),
            atom(b"stsc", &words(&[0, 1, 1, 1, 1])),
        ]
        .concat(),
    );
    let reference = atom(
        b"dinf",
        &atom(
            b"dref",
            &[words(&[0, 1]), atom(b"url ", &words(&[1]))].concat(),
        ),
    );
    let handler = atom(
        b"hdlr",
        &[words(&[0, 0]), handler.to_vec(), words(&[0, 0, 0])].concat(),
    );
    let track = atom(
        b"trak",
        &atom(
            b"mdia",
            &[handler, atom(b"minf", &[reference, tables].concat())].concat(),
        ),
    );
    [
        atom(b"ftyp", b"isom\0\0\0\0isom"),
        atom(b"mdat", &[0, 0, 0, 1, 101]),
        atom(b"moov", &track),
    ]
    .concat()
}

#[test]
fn readiness_requires_structurally_initialized_media_without_payload() {
    fn ready(bytes: &[u8]) -> anyhow::Result<bool> {
        container::initialized(|at, n| {
            Ok(bytes
                .get(at as usize..)
                .unwrap_or_default()
                .iter()
                .take(n)
                .copied()
                .collect())
        })
    }
    assert!(ready(&header()).unwrap());
    assert!(!ready(&header()[..27]).unwrap());
    assert!(!ready(&atom(b"free", b"ftyp mdat")).unwrap());
    assert!(ready(b"\0\0\0\x07ftyp\0\0\0\0mdat").is_err());
    assert!(
        ready(
            &[
                atom(b"ftyp", b"isom\0\0\0\0"),
                atom(b"moov", b"x"),
                atom(b"mdat", b"")
            ]
            .concat()
        )
        .is_err()
    );
}

#[test]
fn validates_only_local_nonempty_video_samples_within_media() {
    let dir = Fixture::new();
    let path = dir.0.join("recording.mp4");
    let deadline = Instant::now() + Duration::from_secs(2);
    fs::write(&path, movie(b"vide", 5, 28)).unwrap();
    container::validate(&path, deadline).unwrap();
    assert!(container::validate(&path, Instant::now()).is_err());
    let mut external = movie(b"vide", 5, 28);
    let at = external.windows(4).position(|w| w == b"url ").unwrap();
    external[at + 7] = 0;
    for invalid in [
        movie(b"meta", 5, 28),
        movie(b"vide", 0, 28),
        movie(b"vide", 6, 28),
        movie(b"vide", 5, 24),
        header(),
        external,
    ] {
        fs::write(&path, invalid).unwrap();
        assert!(container::validate(&path, deadline).is_err());
    }
}

use super::Session;
use crate::read_operations::Platform;
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::AtomicBool;

const IOS: &str = r#"
import pathlib, sys, signal, time, os
args=sys.argv[1:]
if args == ['simctl','list','devices','available','--json']:
    print('{"devices":{"runtime.iOS-27":[{"state":"Shutdown","udid":"off"},{"state":"Booted","udid":"picked"}],"runtime.iOS-26":[{"state":"Booted","udid":"other"}]}}')
    pathlib.Path("discovered").touch()
    sys.exit(0)
assert args[:5]==['simctl','io',os.environ['TARGET'],'recordVideo','--codec=h264'], args
output=pathlib.Path(args[5])
assert output.suffix=='.mov' and not output.exists()
def finish(*args):
    pathlib.Path("interrupted").touch()
    output.write_bytes(pathlib.Path("movie").read_bytes())
    sys.exit(0)
signal.signal(signal.SIGINT,finish)
print("Recording started",flush=True)
print("noise Recording started",file=sys.stderr,flush=True)
if os.environ['TARGET']=='silent':
    sys.exit(3)
pathlib.Path("started").touch()
print("Recording started",file=sys.stderr,flush=True)
while True:
    if pathlib.Path('exit').exists():
        output.write_bytes(pathlib.Path("movie").read_bytes())
        sys.exit(0)
    time.sleep(.005)
"#;

impl Fixture {
    fn tool(&self, name: &str, body: &str) {
        let path = self.0.join(name);
        fs::write(&path, format!("#!/usr/bin/python3\n{body}")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(self.0.join("movie"), movie(b"vide", 5, 28)).unwrap();
    }
    fn start(&self, platform: Platform, target: Option<&str>) -> Result<Session, (u8, String)> {
        let env = BTreeMap::from([
            ("PATH".into(), self.0.display().to_string()),
            ("TARGET".into(), target.unwrap_or("picked").into()),
        ]);
        Session::start(
            platform,
            &self.0,
            &self.0.join("artifacts"),
            &env,
            target,
            Duration::from_secs(50),
            Instant::now() + Duration::from_secs(5),
            &AtomicBool::new(false),
            None,
        )
    }
}

#[test]
fn ios_waits_for_exact_stderr_readiness_and_stops_the_selected_simulator() {
    let fixture = Fixture::new();
    fixture.tool("xcrun", IOS);
    let mut session = fixture.start(Platform::Ios, None).unwrap();
    assert!(fixture.0.join("started").exists());
    assert!(fixture.0.join("discovered").exists());
    session.check().unwrap();
    let path = session.finish().unwrap();
    assert_eq!(path, fixture.0.join("artifacts/recording.mov"));
    assert_eq!(fs::read(path).unwrap(), movie(b"vide", 5, 28));
    assert!(fixture.0.join("interrupted").exists());
    assert_eq!(
        fs::read_dir(fixture.0.join("artifacts")).unwrap().count(),
        1
    );
}

#[test]
fn admitted_ios_target_skips_discovery_and_preserves_a_valid_partial_after_zero_exit() {
    let fixture = Fixture::new();
    fixture.tool("xcrun", IOS);
    let mut session = fixture.start(Platform::Ios, Some("admitted")).unwrap();
    assert!(!fixture.0.join("discovered").exists());
    fs::write(fixture.0.join("exit"), []).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while session.check().is_ok() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(session.finish().unwrap().is_file());
    assert!(!fixture.0.join("interrupted").exists());
}

#[test]
fn ios_rejects_nonmatching_readiness_and_missing_devices() {
    let fixture = Fixture::new();
    fixture.tool("xcrun", IOS);
    assert_eq!(
        fixture
            .start(Platform::Ios, Some("silent"))
            .err()
            .unwrap()
            .0,
        1
    );
    fixture.tool("xcrun", r#"print('{"devices":{}}')"#);
    assert_eq!(fixture.start(Platform::Ios, None).err().unwrap().0, 4);
    fixture.tool(
        "xcrun",
        r#"print('{"devices":{"runtime.iOS-27":[{"state":"Shutdown","udid":"off"}]}}')"#,
    );
    assert!(
        fixture
            .start(Platform::Ios, None)
            .err()
            .unwrap()
            .1
            .contains("not booted")
    );
}

const ANDROID: &str = r#"
import os, sys, pathlib, signal, shlex, re, time
args=sys.argv[1:]
target=os.environ["TARGET"]
assert args[:4]==['-H','127.0.0.1' if target=='picked' else 'localhost','-P','5037'],args
args=args[4:]
if args==['devices']:
    pathlib.Path("discovered").touch()
    print('List of devices attached\nignored\toffline\npicked\tdevice\nlast\tdevice\n')
    sys.exit(0)
assert args[:2]==['-s',target],args
args=args[2:]
remote=pathlib.Path("remote")
if args==['shell','screenrecord','--help']:
    print("--time-limit TIME Set the maximum recording time. Maximum is 180.")
elif args[0]=='pull':
    if target=='failed':
        sys.exit(7)
    assert pathlib.Path("done").exists()
    pathlib.Path(args[2]).write_bytes(remote.read_bytes())
else:
    script=shlex.split(args[4])[0]
    token=re.search('/data/local/tmp/visiontest-([0-9a-f-]+)',script).group(1)
    if args[:4]==['shell','-tt','sh','-c']:
        assert '--time-limit 80 ' in script
        def finish(*args):
            remote.write_bytes(pathlib.Path("movie").read_bytes())
            pathlib.Path("done").touch()
            sys.exit(0)
        signal.signal(signal.SIGINT,finish)
        pathlib.Path("owner").write_text(token+' '+str(os.getpid()))
        print(pathlib.Path("owner").read_text(),flush=True)
        print("ERROR fallback",file=sys.stderr,flush=True)
        remote.write_bytes(pathlib.Path("head").read_bytes())
        while True:
            if target=='finalizing' and pathlib.Path("publish").exists():
                finish()
            time.sleep(.005)
    assert args[:4]==['shell','-T','sh','-c']
    owner=pathlib.Path("owner").read_text()
    assert owner.split()[0]==token
    pid=owner.split()[1]
    if "dd if=" in script:
        start=int(re.search(r'skip=(\d+)',script).group(1))
        count=int(re.search(r'count=(\d+)',script).group(1))
        sys.stdout.buffer.write(remote.read_bytes()[start:start+count])
    elif "STOPPED" in script:
        if target=='finalizing' and not pathlib.Path("done").exists():
            print(owner,"FINALIZING")
            if pathlib.Path("checked").exists():
                pathlib.Path("publish").touch()
            pathlib.Path("checked").touch()
            sys.exit(0)
        print(owner,"STOPPED 0" if pathlib.Path("done").exists() else "LIVE")
    elif 'kill -INT' in script:
        assert ('[ "$pid" = '+pid+' ] || exit 1') in script and '/proc/$pid/cmdline' in script
        assert script.endswith('kill -INT "$pid"')
        os.kill(int(pid),signal.SIGINT)
    elif 'rm -f' in script:
        assert pathlib.Path("done").exists()
        remote.unlink()
    else:
        sys.exit(99)
"#;

#[test]
fn android_verifies_remote_owner_before_stop_and_transfers_only_after_completion() {
    let fixture = Fixture::new();
    fixture.tool("adb", ANDROID);
    fs::write(fixture.0.join("head"), header()).unwrap();
    let mut session = fixture.start(Platform::Android, None).unwrap();
    assert!(fixture.0.join("discovered").is_file());
    session.check().unwrap();
    let path = session.finish().unwrap();
    assert_eq!(path, fixture.0.join("artifacts/recording.mp4"));
    assert_eq!(fs::read(path).unwrap(), movie(b"vide", 5, 28));
    assert!(!fixture.0.join("remote").exists());
}

#[test]
fn android_failed_start_waits_for_completion_before_removing_remote_video() {
    let fixture = Fixture::new();
    fixture.tool("adb", ANDROID);
    fs::write(fixture.0.join("head"), header()).unwrap();
    let error = fixture
        .start(Platform::Android, Some("finalizing"))
        .err()
        .unwrap();
    assert!(
        error.1.contains("Android recorder is not running"),
        "{error:?}"
    );
    assert!(fixture.0.join("done").is_file());
    assert!(!fixture.0.join("remote").exists());
}

#[test]
fn android_transfer_failure_retains_the_remote_video_for_recovery() {
    let fixture = Fixture::new();
    fixture.tool("adb", ANDROID);
    fs::write(fixture.0.join("head"), header()).unwrap();
    let session = fixture.start(Platform::Android, Some("failed")).unwrap();
    assert!(!fixture.0.join("discovered").exists());
    let error = session.finish().unwrap_err();
    assert!(
        error.contains("retained /data/local/tmp/visiontest-") && error.contains("failed"),
        "{error}"
    );
    assert!(fixture.0.join("remote").is_file());
    assert_eq!(
        fs::read_dir(fixture.0.join("artifacts")).unwrap().count(),
        0
    );
}

#[test]
fn cancellation_during_readiness_reaps_the_recorder_and_removes_temporary_files() {
    let fixture = Fixture::new();
    let gated = IOS.replace(
        "print(\"Recording started\",file=sys.stderr,flush=True)",
        "",
    );
    fixture.tool("xcrun", &gated);
    let env = BTreeMap::from([
        ("PATH".into(), fixture.0.display().to_string()),
        ("TARGET".into(), "gated".into()),
    ]);
    let cancelled = AtomicBool::new(false);
    let deadline = Instant::now() + Duration::from_secs(5);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !fixture.0.join("started").exists() {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
            cancelled.store(true, std::sync::atomic::Ordering::Release);
        });
        let result = Session::start(
            Platform::Ios,
            &fixture.0,
            &fixture.0.join("artifacts"),
            &env,
            Some("gated"),
            Duration::from_secs(50),
            deadline,
            &cancelled,
            None,
        );
        assert!(result.err().unwrap().1.contains("cancelled"));
    });
    assert!(fixture.0.join("interrupted").exists());
    assert_eq!(
        fs::read_dir(fixture.0.join("artifacts")).unwrap().count(),
        0
    );
}

#[test]
fn expired_startup_budget_runs_no_device_commands() {
    let fixture = Fixture::new();
    fixture.tool("xcrun", IOS);
    let env = BTreeMap::from([("PATH".into(), fixture.0.display().to_string())]);
    let result = Session::start(
        Platform::Ios,
        &fixture.0,
        &fixture.0.join("artifacts"),
        &env,
        None,
        Duration::from_secs(50),
        Instant::now(),
        &AtomicBool::new(false),
        None,
    );
    assert!(result.err().unwrap().1.contains("deadline"));
    assert!(!fixture.0.join("discovered").exists());
    assert!(!fixture.0.join("artifacts").exists());
}

#[test]
fn android_changed_pid_cannot_authorize_a_signal_or_transfer() {
    let fixture = Fixture::new();
    let body = ANDROID.replace(
        "print(owner,\"STOPPED 0\"",
        "print(token+' 2147483647' if pathlib.Path('tamper').exists() else owner,\"STOPPED 0\"",
    );
    fixture.tool("adb", &body);
    fs::write(fixture.0.join("head"), header()).unwrap();
    let session = fixture.start(Platform::Android, Some("pinned")).unwrap();
    fs::write(fixture.0.join("tamper"), []).unwrap();
    assert!(session.finish().unwrap_err().contains("PID changed"));
    assert!(!fixture.0.join("done").exists());
    assert_eq!(
        fs::read_dir(fixture.0.join("artifacts")).unwrap().count(),
        0
    );
}
