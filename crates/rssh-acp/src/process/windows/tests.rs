use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::Stdio;
use std::time::Duration;

use rssh_config::{AgentAdapterKind, AgentProfile};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::time::timeout;
use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};

use crate::process::{AgentProcess, STDERR_LIMIT, env_value, process_env, resolve_program};

const TEST_TIMEOUT: Duration = Duration::from_secs(10);
const FIXTURE_MODE: &str = "RSSH_ACP_PROCESS_FIXTURE";
const TREE_FIXTURE: &str = "process::windows::tests::tree_fixture";
const SLEEP_FIXTURE: &str = "process::windows::tests::sleep_fixture";
const STDERR_FIXTURE: &str = "process::windows::tests::stderr_fixture";
const FAKE_CREDENTIAL_VAR: &str = "RSSH_ACP_TEST_CREDENTIAL";
const FAKE_CREDENTIAL: &str = "fixture-split-credential";

#[test]
fn searches_path_and_windows_install_locations_by_executable_type() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first");
    let appdata = dir.path().join("appdata");
    let home = dir.path().join("home");
    let npm = appdata.join("npm");
    let local = home.join(r".local\bin");
    for location in [&first, &npm, &local] {
        std::fs::create_dir_all(location).unwrap();
    }
    let com = first.join("adapter.COM");
    let cmd = npm.join("adapter.CMD");
    let exe = local.join("adapter.EXE");
    for candidate in [&com, &cmd, &exe] {
        std::fs::write(candidate, []).unwrap();
    }
    let ambient = |key: &str| match key {
        "PATH" => Some(first.clone().into_os_string()),
        "APPDATA" => Some(appdata.clone().into_os_string()),
        "USERPROFILE" => Some(home.clone().into_os_string()),
        "PATHEXT" => Some(".COM;.CMD;.EXE".into()),
        _ => None,
    };
    let mut profile = AgentProfile::new("test", AgentAdapterKind::Custom, "adapter");
    let env = process_env(&profile, &BTreeMap::new(), ambient);
    for candidate in [&exe, &cmd, &com] {
        assert_eq!(resolve_program("adapter", &env).unwrap(), *candidate);
        std::fs::remove_file(candidate).unwrap();
    }

    profile.env.insert("pAtH".into(), "profile-path".into());
    let env = process_env(&profile, &BTreeMap::new(), ambient);
    assert_eq!(env_value(&env, "PATH"), Some(OsStr::new("profile-path")));
    let secrets = BTreeMap::from([("Path".into(), "secret-path".into())]);
    let env = process_env(&profile, &secrets, ambient);
    assert_eq!(env_value(&env, "PATH"), Some(OsStr::new("secret-path")));
}

#[tokio::test]
async fn resolves_batch_shims_on_path_and_passes_arguments_with_spaces() {
    let dir = tempfile::Builder::new()
        .prefix("ACP path with spaces ")
        .tempdir()
        .unwrap();
    for ext in ["cmd", "bat"] {
        std::fs::write(
            dir.path().join(format!("agent shim.{ext}")),
            "@echo off\r\necho(%~1\r\necho(%~2\r\necho(diagnostic 1>&2\r\n",
        )
        .unwrap();
        let mut profile =
            AgentProfile::new("batch fixture", AgentAdapterKind::Custom, "agent shim");
        profile
            .env
            .insert("pAtH".into(), dir.path().display().to_string());
        profile.env.insert("PATHEXT".into(), format!(".{ext};.EXE"));
        profile.args = vec!["first argument".into(), "second one".into()];
        let mut process = AgentProcess::spawn(&profile, &BTreeMap::new(), None).unwrap();
        let (_stdin, mut stdout) = process.take_stdio();
        let mut output = String::new();
        timeout(TEST_TIMEOUT, stdout.read_to_string(&mut output))
            .await
            .unwrap()
            .unwrap();
        assert!(
            timeout(TEST_TIMEOUT, process.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
        process.shutdown().await;
        assert_eq!(
            output.lines().collect::<Vec<_>>(),
            ["first argument", "second one"]
        );
        assert_eq!(process.stderr_tail().trim(), "diagnostic");
        std::fs::remove_file(dir.path().join(format!("agent shim.{ext}"))).unwrap();
    }
}

#[tokio::test]
async fn captures_only_the_bounded_stderr_tail_from_an_exe() {
    let mut profile = fixture_profile();
    profile.args = vec![
        "--exact".into(),
        STDERR_FIXTURE.into(),
        "--nocapture".into(),
    ];
    let mut process = AgentProcess::spawn(&profile, &BTreeMap::new(), None).unwrap();
    let mut updates = process.stderr_updates();
    timeout(TEST_TIMEOUT, updates.changed())
        .await
        .unwrap()
        .unwrap();
    assert!(
        timeout(TEST_TIMEOUT, process.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    process.shutdown().await;
    let tail = process.stderr_tail();
    assert_eq!(tail.len(), STDERR_LIMIT);
    assert!(tail.starts_with('x'));
    assert!(tail.ends_with("final diagnostic"));
}

#[tokio::test]
async fn redacts_secret_env_values_before_emitting_stderr() {
    let mut profile = fixture_profile();
    profile
        .env
        .insert(FIXTURE_MODE.into(), "split-secret".into());
    profile.args = vec![
        "--exact".into(),
        STDERR_FIXTURE.into(),
        "--nocapture".into(),
    ];
    let secrets = BTreeMap::from([(FAKE_CREDENTIAL_VAR.into(), FAKE_CREDENTIAL.into())]);
    let mut process = AgentProcess::spawn(&profile, &secrets, None).unwrap();
    let (mut stdin, _stdout) = process.take_stdio();
    let mut updates = process.stderr_updates();
    timeout(TEST_TIMEOUT, updates.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(process.stderr_tail(), "before ");
    stdin.write_all(b"x").await.unwrap();
    stdin.flush().await.unwrap();
    assert!(
        timeout(TEST_TIMEOUT, process.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    process.shutdown().await;
    assert_eq!(process.stderr_tail(), "before [REDACTED] after");
}

#[tokio::test]
async fn job_cleans_up_batch_descendants_on_shutdown_drop_and_abnormal_exit() {
    let dir = tempfile::Builder::new()
        .prefix("ACP tree fixture ")
        .tempdir()
        .unwrap();
    let shim = dir.path().join("agent tree.cmd");
    std::fs::write(
        &shim,
        format!(
            "@echo off\r\n\"%~1\" --exact {TREE_FIXTURE} --nocapture\r\nexit /b %errorlevel%\r\n"
        ),
    )
    .unwrap();
    for mode in ["shutdown", "drop", "exit"] {
        let mut profile = AgentProfile::new(
            "batch tree fixture",
            AgentAdapterKind::Custom,
            shim.to_str().unwrap(),
        );
        profile
            .args
            .push(std::env::current_exe().unwrap().display().to_string());
        profile.env.insert(FIXTURE_MODE.into(), mode.into());
        let mut process = AgentProcess::spawn(&profile, &BTreeMap::new(), None).unwrap();
        let (mut stdin, stdout) = process.take_stdio();
        let handles = timeout(TEST_TIMEOUT, async {
            let mut lines = BufReader::new(stdout).lines();
            while let Some(line) = lines.next_line().await.unwrap() {
                if let Some(ids) = line.strip_prefix("rssh-fixture-pids=") {
                    return ids
                        .split(',')
                        .map(|id| open_process(id.parse().unwrap()))
                        .collect::<Vec<_>>();
                }
            }
            panic!("fixture terminated before spawning its child");
        })
        .await
        .unwrap();
        for handle in &handles {
            assert_eq!(wait_for(handle, 0), WAIT_TIMEOUT);
        }
        match mode {
            "shutdown" => timeout(TEST_TIMEOUT, process.shutdown()).await.unwrap(),
            "drop" => drop(process),
            "exit" => {
                stdin.write_all(b"x").await.unwrap();
                stdin.flush().await.unwrap();
                let status = timeout(TEST_TIMEOUT, process.wait())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(status.code(), Some(23));
            }
            _ => unreachable!(),
        }
        for handle in &handles {
            assert_eq!(
                wait_for(handle, 5000),
                WAIT_OBJECT_0,
                "descendant survived {mode}"
            );
        }
    }
}

#[tokio::test]
async fn retries_managed_home_cleanup_after_open_windows_handles_are_released() {
    for shutdown in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().to_path_buf();
        let opened = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .share_mode(0)
            .open(path.join("open-state"))
            .unwrap();
        let mut profile = fixture_profile();
        profile.args = vec!["--exact".into(), SLEEP_FIXTURE.into(), "--nocapture".into()];
        let mut process = AgentProcess::spawn(&profile, &BTreeMap::new(), Some(&path)).unwrap();
        process.dsh_home = Some(home);

        if shutdown {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(75)).await;
                drop(opened);
            });
            process.shutdown().await;
            assert!(!path.exists());
        } else {
            drop(process);
            assert!(path.is_dir());
            drop(opened);
            timeout(TEST_TIMEOUT, async {
                while path.exists() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }
    }
}

fn fixture_profile() -> AgentProfile {
    let mut profile = AgentProfile::new(
        "exe fixture",
        AgentAdapterKind::Custom,
        std::env::current_exe().unwrap().to_str().unwrap(),
    );
    profile.env.insert(FIXTURE_MODE.into(), "stdio".into());
    profile
}

fn open_process(pid: u32) -> OwnedHandle {
    // SAFETY: Only synchronization access is requested for a live fixture PID.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    assert!(!handle.is_null(), "failed to open fixture process {pid}");
    // SAFETY: OpenProcess returned a new, owned handle.
    unsafe { OwnedHandle::from_raw_handle(handle) }
}

fn wait_for(handle: &OwnedHandle, millis: u32) -> u32 {
    // SAFETY: The owned process handle remains live for the call and permits waiting.
    unsafe { WaitForSingleObject(handle.as_raw_handle(), millis) }
}

#[test]
fn tree_fixture() {
    let Ok(mode) = std::env::var(FIXTURE_MODE) else {
        return;
    };
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", SLEEP_FIXTURE, "--nocapture"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    println!("rssh-fixture-pids={},{}", std::process::id(), child.id());
    std::io::stdout().flush().unwrap();
    if mode == "exit" {
        std::io::stdin().read_exact(&mut [0]).unwrap();
        std::process::exit(23);
    }
    std::thread::sleep(TEST_TIMEOUT * 2);
}

#[test]
fn sleep_fixture() {
    if std::env::var_os(FIXTURE_MODE).is_some() {
        std::thread::sleep(TEST_TIMEOUT * 2);
    }
}

#[test]
fn stderr_fixture() {
    let Ok(mode) = std::env::var(FIXTURE_MODE) else {
        return;
    };
    let mut stderr = std::io::stderr().lock();
    if mode == "split-secret" {
        let secret = std::env::var(FAKE_CREDENTIAL_VAR).unwrap();
        let (prefix, suffix) = secret.as_bytes().split_at(8);
        stderr.write_all(b"before ").unwrap();
        stderr.write_all(prefix).unwrap();
        stderr.flush().unwrap();
        std::io::stdin().read_exact(&mut [0]).unwrap();
        stderr.write_all(suffix).unwrap();
        stderr.write_all(b" after").unwrap();
    } else {
        stderr.write_all(&vec![b'x'; STDERR_LIMIT + 8192]).unwrap();
        stderr.write_all(b"final diagnostic").unwrap();
    }
    stderr.flush().unwrap();
}
