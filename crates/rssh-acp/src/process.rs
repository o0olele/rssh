use std::collections::{BTreeMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rssh_config::{AgentAdapterKind, AgentProfile};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::watch;
use tokio::task::JoinHandle;

const STDERR_LIMIT: usize = 64 * 1024;
const STDERR_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

const COMMON_ENV: &[&str] = &[
    "PATH",
    "PATHEXT",
    "HOME",
    "TEMP",
    "TMP",
    "TMPDIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "REQUESTS_CA_BUNDLE",
];

#[cfg(windows)]
const PLATFORM_ENV: &[&str] = &[
    "SystemRoot",
    "WINDIR",
    "SystemDrive",
    "ComSpec",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
    "HOMEDRIVE",
    "HOMEPATH",
    "USERNAME",
    "USERDOMAIN",
];

#[cfg(not(windows))]
const PLATFORM_ENV: &[&str] = &["USER", "LOGNAME", "SHELL", "LANG", "LC_ALL"];

const CREDENTIAL_ENV: &[&str] = &[
    "DEEPSEEK_API_KEY",
    "CODEX_API_KEY",
    "OPENAI_API_KEY",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_BEARER_TOKEN_BEDROCK",
    "ANTHROPIC_FOUNDRY_API_KEY",
    "AZURE_CLIENT_SECRET",
];

fn adapter_env(kind: AgentAdapterKind) -> &'static [&'static str] {
    match kind {
        AgentAdapterKind::DeepSeekHarness => &["DSH_HOME", "DEEPSEEK_API_KEY", "DEEPSEEK_BASE_URL"],
        AgentAdapterKind::CodexAcp => &[
            "CODEX_HOME",
            "CODEX_PATH",
            "CODEX_API_KEY",
            "OPENAI_API_KEY",
            "OPENAI_BASE_URL",
            "NO_BROWSER",
        ],
        AgentAdapterKind::ClaudeAgentAcp => &[
            "CLAUDE_AGENT_ACP_PROTOCOL",
            "CLAUDE_CONFIG_DIR",
            "CLAUDE_CODE_EXECUTABLE",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_BASE_URL",
            "CLAUDE_CODE_USE_BEDROCK",
            "CLAUDE_CODE_USE_VERTEX",
            "CLAUDE_CODE_USE_FOUNDRY",
            "AWS_PROFILE",
            "AWS_REGION",
            "AWS_DEFAULT_REGION",
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "AWS_BEARER_TOKEN_BEDROCK",
            "AWS_CONFIG_FILE",
            "AWS_SHARED_CREDENTIALS_FILE",
            "AWS_ROLE_ARN",
            "AWS_WEB_IDENTITY_TOKEN_FILE",
            "AWS_ROLE_SESSION_NAME",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "GOOGLE_CLOUD_PROJECT",
            "ANTHROPIC_VERTEX_PROJECT_ID",
            "CLOUD_ML_REGION",
            "ANTHROPIC_FOUNDRY_API_KEY",
            "ANTHROPIC_FOUNDRY_RESOURCE",
            "ANTHROPIC_FOUNDRY_BASE_URL",
            "AZURE_TENANT_ID",
            "AZURE_CLIENT_ID",
            "AZURE_CLIENT_SECRET",
            "AZURE_FEDERATED_TOKEN_FILE",
        ],
        AgentAdapterKind::Custom => &[],
    }
}

#[derive(Clone)]
pub(crate) struct SecretRedactor(Arc<Vec<Vec<u8>>>);

impl SecretRedactor {
    fn new(env: &BTreeMap<OsString, OsString>, secret_env: &BTreeMap<String, String>) -> Self {
        let mut values: Vec<_> = secret_env
            .values()
            .map(String::as_str)
            .chain(
                CREDENTIAL_ENV
                    .iter()
                    .filter_map(|name| env_value(env, name)?.to_str()),
            )
            .filter(|value| !value.is_empty())
            .map(|value| value.as_bytes().to_vec())
            .collect();
        values.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        values.dedup();
        Self(Arc::new(values))
    }

    pub(crate) fn redact(&self, message: &str) -> String {
        let mut output = Vec::with_capacity(message.len());
        self.redact_bytes(message.as_bytes(), true, &mut output);
        String::from_utf8(output).expect("redaction preserves UTF-8")
    }

    fn redact_io(&self, error: io::Error) -> io::Error {
        let message = error.to_string();
        let redacted = self.redact(&message);
        if message == redacted {
            error
        } else {
            io::Error::new(error.kind(), redacted)
        }
    }

    // Keep an unfinished match for the next stderr read. The ring buffer
    // receives sanitized bytes, so eviction cannot expose part of a match.
    fn redact_bytes(&self, input: &[u8], eof: bool, output: &mut Vec<u8>) -> usize {
        if self.0.is_empty() {
            output.extend_from_slice(input);
            return input.len();
        }

        let mut consumed = 0;
        while consumed < input.len() {
            let remaining = &input[consumed..];
            if !eof
                && self
                    .0
                    .iter()
                    .any(|value| value.len() > remaining.len() && value.starts_with(remaining))
            {
                break;
            }
            if let Some(value) = self.0.iter().find(|value| remaining.starts_with(value)) {
                output.extend_from_slice(b"[REDACTED]");
                consumed += value.len();
            } else {
                output.push(remaining[0]);
                consumed += 1;
            }
        }
        consumed
    }
}

pub(crate) struct AgentProcess {
    child: Child,
    #[cfg(windows)]
    job: Option<windows::Job>,
    #[cfg(unix)]
    process_group: Option<libc::pid_t>,
    stderr: Arc<Mutex<VecDeque<u8>>>,
    stderr_updates: watch::Receiver<()>,
    stderr_reader: Option<JoinHandle<()>>,
    redactor: SecretRedactor,
    dsh_home: Option<tempfile::TempDir>,
}

impl AgentProcess {
    pub(crate) fn spawn(
        profile: &AgentProfile,
        secret_env: &BTreeMap<String, String>,
        cwd: Option<&Path>,
    ) -> io::Result<Self> {
        let mut env = process_env(profile, secret_env, |name| std::env::var_os(name));
        let redactor = SecretRedactor::new(&env, secret_env);
        let (program, mut args) =
            resolve_launch(profile, &env).map_err(|error| redactor.redact_io(error))?;
        let dsh_home = crate::dsh::prepare(profile, &mut env, &mut args, cwd)
            .map_err(|error| redactor.redact_io(error))?;
        let mut command = Command::new(program);
        command
            .args(&args)
            .env_clear()
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        #[cfg(windows)]
        let job = windows::Job::prepare(&mut command)?;
        #[cfg(unix)]
        command.process_group(0);

        let mut child = command.spawn().map_err(|error| redactor.redact_io(error))?;
        #[cfg(windows)]
        job.attach_and_resume(&child)?;
        #[cfg(unix)]
        let process_group = child.id().map(|pid| pid as libc::pid_t);

        let stderr = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_LIMIT)));
        let mut stderr_pipe = child.stderr.take().expect("agent stderr is piped");
        let (updates, stderr_updates) = watch::channel(());
        let stderr_reader = tokio::spawn({
            let stderr = Arc::clone(&stderr);
            let redactor = redactor.clone();
            async move {
                let mut buffer = [0; 4096];
                let mut pending = Vec::new();
                let mut sanitized = Vec::new();
                while let Ok(received @ 1..) = stderr_pipe.read(&mut buffer).await {
                    pending.extend_from_slice(&buffer[..received]);
                    let consumed = redactor.redact_bytes(&pending, false, &mut sanitized);
                    pending.drain(..consumed);
                    append_stderr(&stderr, &updates, &sanitized);
                    sanitized.clear();
                }
                redactor.redact_bytes(&pending, true, &mut sanitized);
                append_stderr(&stderr, &updates, &sanitized);
            }
        });

        Ok(Self {
            child,
            #[cfg(windows)]
            job: Some(job),
            #[cfg(unix)]
            process_group,
            stderr,
            stderr_updates,
            stderr_reader: Some(stderr_reader),
            redactor,
            dsh_home,
        })
    }

    pub(crate) fn take_stdio(&mut self) -> (ChildStdin, ChildStdout) {
        (
            self.child.stdin.take().expect("agent stdin is piped"),
            self.child.stdout.take().expect("agent stdout is piped"),
        )
    }

    pub(crate) fn stderr_tail(&self) -> String {
        let mut tail = self.stderr.lock().expect("agent stderr lock poisoned");
        String::from_utf8_lossy(tail.make_contiguous()).into_owned()
    }

    pub(crate) fn stderr_updates(&self) -> watch::Receiver<()> {
        self.stderr_updates.clone()
    }

    pub(crate) fn redactor(&self) -> SecretRedactor {
        self.redactor.clone()
    }

    pub(crate) async fn wait(&mut self) -> io::Result<ExitStatus> {
        let result = self.child.wait().await;
        self.stop_tree();
        result
    }

    pub(crate) async fn shutdown(&mut self) {
        self.stop_tree();
        let _ = self.child.wait().await;
        if let Some(reader) = self.stderr_reader.as_mut() {
            if tokio::time::timeout(STDERR_DRAIN_TIMEOUT, &mut *reader)
                .await
                .is_err()
            {
                reader.abort();
            }
            self.stderr_reader = None;
        }
        #[cfg(windows)]
        if let Some(path) = self.dsh_home.take().and_then(windows::try_remove_home) {
            let _ = tokio::task::spawn_blocking(move || windows::retry_remove_home(path)).await;
        }
        #[cfg(not(windows))]
        drop(self.dsh_home.take());
    }

    fn stop_tree(&mut self) {
        #[cfg(windows)]
        drop(self.job.take());
        #[cfg(unix)]
        if let Some(group) = self.process_group.take() {
            // SAFETY: A negative ID addresses the private group created by process_group(0).
            unsafe { libc::kill(-group, libc::SIGKILL) };
        }
        let _ = self.child.start_kill();
    }
}

impl Drop for AgentProcess {
    fn drop(&mut self) {
        self.stop_tree();
        if let Some(reader) = self.stderr_reader.take() {
            reader.abort();
        }
        #[cfg(windows)]
        if let Some(path) = self.dsh_home.take().and_then(windows::try_remove_home) {
            let _ = std::thread::Builder::new().spawn(move || windows::retry_remove_home(path));
        }
    }
}

fn append_stderr(stderr: &Mutex<VecDeque<u8>>, updates: &watch::Sender<()>, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    let bytes = &bytes[bytes.len().saturating_sub(STDERR_LIMIT)..];
    let mut tail = stderr.lock().expect("agent stderr lock poisoned");
    let excess = (tail.len() + bytes.len()).saturating_sub(STDERR_LIMIT);
    tail.drain(..excess);
    tail.extend(bytes);
    drop(tail);
    updates.send_replace(());
}

fn process_env(
    profile: &AgentProfile,
    secret_env: &BTreeMap<String, String>,
    inherited: impl Fn(&str) -> Option<OsString>,
) -> BTreeMap<OsString, OsString> {
    let mut env = BTreeMap::new();
    for &name in COMMON_ENV
        .iter()
        .chain(PLATFORM_ENV)
        .chain(adapter_env(profile.adapter_kind))
    {
        // The Windows process environment cannot represent two casing variants.
        if cfg!(windows)
            && matches!(
                name,
                "http_proxy" | "https_proxy" | "all_proxy" | "no_proxy"
            )
        {
            continue;
        }
        if let Some(value) = inherited(name) {
            set_env(&mut env, name, value);
        }
    }
    for (name, value) in profile.env.iter().chain(secret_env) {
        set_env(&mut env, name, value.into());
    }
    #[cfg(windows)]
    if !profile
        .env
        .keys()
        .chain(secret_env.keys())
        .any(|name| name.eq_ignore_ascii_case("PATH"))
        && let Some(path) = windows::augment_path(env_value(&env, "PATH"), |name| {
            env_value(&env, name)
                .map(OsStr::to_os_string)
                .or_else(|| inherited(name))
        })
    {
        set_env(&mut env, "PATH", path);
    }
    if profile.adapter_kind == AgentAdapterKind::ClaudeAgentAcp
        && env_value(&env, "CLAUDE_AGENT_ACP_PROTOCOL").is_none()
    {
        set_env(&mut env, "CLAUDE_AGENT_ACP_PROTOCOL", "v1".into());
    }
    env
}

pub(crate) fn set_env(env: &mut BTreeMap<OsString, OsString>, name: &str, value: OsString) {
    #[cfg(windows)]
    env.retain(|key, _| !key.eq_ignore_ascii_case(OsStr::new(name)));
    env.insert(name.into(), value);
}

pub(crate) fn env_value<'a>(
    env: &'a BTreeMap<OsString, OsString>,
    name: &str,
) -> Option<&'a OsStr> {
    #[cfg(windows)]
    let value = env
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(OsStr::new(name)))
        .map(|(_, value)| value);
    #[cfg(not(windows))]
    let value = env.get(OsStr::new(name));
    value.map(OsString::as_os_str)
}

fn resolve_launch(
    profile: &AgentProfile,
    env: &BTreeMap<OsString, OsString>,
) -> io::Result<(PathBuf, Vec<String>)> {
    let installed = match profile.adapter_kind {
        AgentAdapterKind::CodexAcp => Some(("codex-acp", "@agentclientprotocol/codex-acp")),
        AgentAdapterKind::ClaudeAgentAcp => {
            Some(("claude-agent-acp", "@agentclientprotocol/claude-agent-acp"))
        }
        _ => None,
    };
    if let Some((executable, package)) = installed
        && profile.command == "npx"
        && profile.args == ["-y", package]
    {
        match resolve_program(executable, env) {
            Ok(program) => return Ok((program, Vec::new())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok((
        resolve_program(&profile.command, env)?,
        profile.args.clone(),
    ))
}

fn resolve_program(command: &str, env: &BTreeMap<OsString, OsString>) -> io::Result<PathBuf> {
    if command.trim().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty Agent command",
        ));
    }
    let path = Path::new(command);
    let has_directory = path.file_name() != Some(path.as_os_str());
    let locations = if has_directory {
        vec![path.to_path_buf()]
    } else {
        env_value(env, "PATH")
            .into_iter()
            .flat_map(std::env::split_paths)
            .filter(|dir| !dir.as_os_str().is_empty())
            .map(|dir| dir.join(path))
            .collect()
    };

    #[cfg(windows)]
    let candidates = windows::executable_candidates(locations, env_value(env, "PATHEXT"));
    #[cfg(not(windows))]
    let candidates = locations;
    candidates
        .into_iter()
        .find(|candidate| is_executable(candidate))
        .map(std::path::absolute)
        .unwrap_or_else(|| {
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("Agent executable {command:?} was not found"),
            ))
        })
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        return metadata.is_file() && metadata.permissions().mode() & 0o111 != 0;
    }
    #[cfg(not(unix))]
    metadata.is_file()
}

#[cfg(windows)]
mod windows;

#[cfg(test)]
mod tests;
