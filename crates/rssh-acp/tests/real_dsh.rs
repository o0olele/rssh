#[allow(dead_code)]
#[path = "support/loopback.rs"]
mod loopback;

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rssh_acp::{
    AcpSessionConfig, AcpSessionHandle, AcpSessionState, AcpUiEvent, SessionBinding, TargetBinding,
    TerminalBridge, TerminalSnapshotResult, TerminalSnapshotScope, probe_agent_handshake,
};
use rssh_config::{AgentAdapterKind, AgentIsolationMode, default_agent_profiles};

struct UnusedTerminal;

impl TerminalBridge for UnusedTerminal {
    fn snapshot(
        &self,
        _scope: TerminalSnapshotScope,
        _max_lines: usize,
    ) -> Result<TerminalSnapshotResult, String> {
        Err("The model catalog test does not read the terminal".into())
    }

    fn stage_command(
        &self,
        _command: String,
        _reason: Option<String>,
        _binding: &SessionBinding,
    ) -> Result<(), String> {
        Err("The model catalog test does not stage commands".into())
    }
}

#[tokio::test]
#[ignore = "requires installed DeepSeek Harness and the current user's native .dsh configuration"]
async fn discovers_real_dsh_acp_models_without_a_prompt() {
    let mut profile = default_agent_profiles()
        .into_iter()
        .find(|profile| profile.adapter_kind == AgentAdapterKind::DeepSeekHarness)
        .expect("DeepSeek Harness preset");
    let home = std::env::home_dir()
        .expect("current user's home")
        .join(".dsh");
    assert!(home.is_dir(), "the current user's native .dsh is missing");
    let input_paths = [
        "settings.yaml",
        ".credentials.yaml",
        "cordis.patch.yml",
        "profiles/desktop/cordis.patch.yml",
        "profiles/web/cordis.patch.yml",
        "profiles/acp/cordis.patch.yml",
    ]
    .map(|relative| home.join(relative));
    let inputs = input_paths.each_ref().map(|path| open_native_input(path));
    let before = inputs.each_ref().map(|file| file.as_ref().map(file_stamp));
    profile.env.insert(
        "DSH_HOME".into(),
        home.to_str().expect("UTF-8 DSH_HOME path").into(),
    );

    #[cfg(windows)]
    let process_tree = windows::track_process_tree();
    let report = probe_agent_handshake(&profile, BTreeMap::new(), Duration::from_secs(30))
        .await
        .unwrap_or_else(|_| panic!("initialize failed for the installed DeepSeek Harness adapter"));
    assert_eq!(report.protocol_version, 1);
    assert!(report.agent_name.as_deref() == Some("deepseek-harness-acp"));
    assert!(report.supports_http_mcp);

    let ssh = loopback::Loopback::start().await;
    let (session, events) = AcpSessionHandle::start(AcpSessionConfig {
        profile,
        secret_env: BTreeMap::new(),
        isolation_mode: AgentIsolationMode::StrictRemote,
        hybrid_local_cwd: None,
        auto_approve_remote_reads: false,
        target: TargetBinding {
            pane_id: 1,
            generation: 1,
            ssh_session_id: "real-dsh-test".into(),
            host_label: "tester@loopback".into(),
            host: "127.0.0.1".into(),
            port: ssh.port,
            username: "tester".into(),
        },
        transport: ssh.transport.clone(),
        terminal_bridge: Arc::new(UnusedTerminal),
    });
    let catalog = tokio::time::timeout(Duration::from_secs(65), async {
        let mut catalog = None;
        while let Ok(event) = events.recv().await {
            match event {
                AcpUiEvent::ModelsUpdated(models) => catalog = Some(models),
                AcpUiEvent::StateChanged(AcpSessionState::Ready) => return Ok(catalog),
                AcpUiEvent::Error(_) => return Err("DSH rejected session setup"),
                _ => {}
            }
        }
        Err("DSH closed before session setup completed")
    })
    .await;
    session.invalidate_and_close();
    tokio::time::timeout(Duration::from_secs(5), session.wait_closed())
        .await
        .expect("DSH session cleanup");
    #[cfg(windows)]
    windows::assert_reaped(&process_tree).await;

    let after = input_paths
        .each_ref()
        .map(|path| open_native_input(path).as_ref().map(file_stamp));
    assert_eq!(before, after, "native DSH settings or credentials changed");

    let catalog = catalog
        .expect("DSH session setup timed out")
        .expect("DSH session setup")
        .expect("session/new did not return a model config option");
    assert!(
        !catalog.options.is_empty(),
        "DSH returned an empty model catalog"
    );
    assert!(
        catalog
            .options
            .iter()
            .any(|model| model.value == catalog.current_value)
    );
    let [provider, model] = serde_json::from_str::<[String; 2]>(&catalog.current_value)
        .unwrap_or_else(|_| panic!("DSH returned an invalid model route"));
    println!(
        "DSH adapter_version={} ACP v{} models={} default_route={}/{}",
        report.agent_version.as_deref().unwrap_or("(missing)"),
        report.protocol_version,
        catalog.options.len(),
        provider,
        model,
    );
}

fn open_native_input(path: &Path) -> Option<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        // Hold a read share throughout the test to block writes and replacements.
        options.share_mode(1);
    }
    match options.open(path) {
        Ok(file) => Some(file),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => panic!("cannot protect the native DSH configuration: {error}"),
    }
}

fn file_stamp(file: &File) -> (u64, std::time::SystemTime) {
    let metadata = file.metadata().expect("native DSH input metadata");
    (
        metadata.len(),
        metadata.modified().expect("native DSH input mtime"),
    )
}

#[cfg(windows)]
mod windows {
    use std::io;
    use std::mem::size_of_val;
    use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
    use std::ptr::{from_mut, null, null_mut};
    use std::time::Duration;

    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
        JobObjectBasicAccountingInformation, QueryInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    pub(super) fn track_process_tree() -> OwnedHandle {
        // A passive outer job accounts for this test executable and all of its
        // descendants, including those in the adapter's own nested job.
        // SAFETY: Null attributes and name create a private job handle.
        let handle = unsafe { CreateJobObjectW(null(), null()) };
        assert!(
            !handle.is_null(),
            "create job: {}",
            io::Error::last_os_error()
        );
        // SAFETY: CreateJobObjectW returned a new, owned handle.
        let job = unsafe { OwnedHandle::from_raw_handle(handle) };
        // SAFETY: The owned job and the current process pseudohandle are valid.
        let assigned =
            unsafe { AssignProcessToJobObject(job.as_raw_handle(), GetCurrentProcess()) };
        assert_ne!(
            assigned,
            0,
            "track process tree: {}",
            io::Error::last_os_error()
        );
        job
    }

    pub(super) async fn assert_reaped(job: &OwnedHandle) {
        let total = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let mut accounting = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
                // SAFETY: The job handle is live and the output buffer matches the class.
                let queried = unsafe {
                    QueryInformationJobObject(
                        job.as_raw_handle(),
                        JobObjectBasicAccountingInformation,
                        from_mut(&mut accounting).cast(),
                        size_of_val(&accounting) as u32,
                        null_mut(),
                    )
                };
                assert_ne!(
                    queried,
                    0,
                    "query process tree: {}",
                    io::Error::last_os_error()
                );
                if accounting.ActiveProcesses == 1 {
                    return accounting.TotalProcesses;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the adapter left a process running");
        assert!(total > 1, "the job did not observe an adapter process");
        println!(
            "all {} adapter processes observed by the Windows job exited",
            total - 1
        );
    }
}
