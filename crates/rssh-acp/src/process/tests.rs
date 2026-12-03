use super::*;
use rssh_config::default_agent_profiles;

const SENSITIVE_VALUE: &str = "test-secret-token";

#[test]
fn adapter_children_inherit_only_their_allowlisted_environment() {
    let common = [
        "HOME",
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
    let by_adapter = [
        (
            AgentAdapterKind::DeepSeekHarness,
            &["DSH_HOME", "DEEPSEEK_API_KEY", "DEEPSEEK_BASE_URL"][..],
        ),
        (
            AgentAdapterKind::CodexAcp,
            &[
                "CODEX_HOME",
                "CODEX_PATH",
                "CODEX_API_KEY",
                "OPENAI_API_KEY",
                "OPENAI_BASE_URL",
                "NO_BROWSER",
            ],
        ),
        (
            AgentAdapterKind::ClaudeAgentAcp,
            &[
                "CLAUDE_CONFIG_DIR",
                "CLAUDE_CODE_EXECUTABLE",
                "CLAUDE_CODE_OAUTH_TOKEN",
                "ANTHROPIC_API_KEY",
                "ANTHROPIC_AUTH_TOKEN",
                "ANTHROPIC_BASE_URL",
                "CLAUDE_CODE_USE_BEDROCK",
                "CLAUDE_CODE_USE_VERTEX",
                "CLAUDE_CODE_USE_FOUNDRY",
                "AWS_ACCESS_KEY_ID",
                "AWS_SECRET_ACCESS_KEY",
                "AWS_SESSION_TOKEN",
                "GOOGLE_APPLICATION_CREDENTIALS",
                "ANTHROPIC_VERTEX_PROJECT_ID",
                "ANTHROPIC_FOUNDRY_API_KEY",
                "AZURE_CLIENT_SECRET",
            ],
        ),
        (AgentAdapterKind::Custom, &[]),
    ];
    let ambient = |name: &str| {
        common
            .iter()
            .chain(by_adapter.iter().flat_map(|(_, keys)| keys.iter()))
            .chain(&["RSSH_UNRELATED_SECRET", "NODE_OPTIONS"])
            .find(|&&candidate| candidate == name)
            .map(|_| "test-value".into())
    };
    for (adapter, _) in by_adapter {
        let profile = AgentProfile::new("test", adapter, "test");
        let env = process_env(&profile, &BTreeMap::new(), ambient);
        for name in common {
            assert_eq!(
                env_value(&env, name),
                Some(OsStr::new("test-value")),
                "{name}"
            );
        }
        for (owner, keys) in by_adapter {
            for key in keys {
                assert_eq!(env_value(&env, key).is_some(), adapter == owner, "{key}");
            }
        }
        assert_eq!(env_value(&env, "RSSH_UNRELATED_SECRET"), None);
        assert_eq!(env_value(&env, "NODE_OPTIONS"), None);
        assert_eq!(
            env_value(&env, "CLAUDE_AGENT_ACP_PROTOCOL"),
            (adapter == AgentAdapterKind::ClaudeAgentAcp).then(|| OsStr::new("v1"))
        );
    }
}

#[test]
fn profile_env_then_secret_env_override_the_inherited_values() {
    let mut profile = AgentProfile::new("test", AgentAdapterKind::ClaudeAgentAcp, "test");
    profile.env.insert("HOME".into(), "profile-home".into());
    profile
        .env
        .insert("HTTPS_PROXY".into(), "profile-proxy".into());
    profile.env.insert(
        "CLAUDE_AGENT_ACP_PROTOCOL".into(),
        "profile-protocol".into(),
    );
    profile
        .env
        .insert("EXPLICIT_CUSTOM".into(), "custom".into());
    let secrets = BTreeMap::from([
        ("HTTPS_PROXY".into(), "secret-proxy".into()),
        ("CLAUDE_AGENT_ACP_PROTOCOL".into(), "secret-protocol".into()),
    ]);
    let ambient = |name: &str| {
        matches!(name, "HOME" | "HTTPS_PROXY" | "CLAUDE_AGENT_ACP_PROTOCOL")
            .then(|| "inherited".into())
    };
    let env = process_env(&profile, &BTreeMap::new(), ambient);
    assert_eq!(
        env_value(&env, "HTTPS_PROXY"),
        Some(OsStr::new("profile-proxy"))
    );
    assert_eq!(
        env_value(&env, "CLAUDE_AGENT_ACP_PROTOCOL"),
        Some(OsStr::new("profile-protocol"))
    );

    let env = process_env(&profile, &secrets, ambient);
    for (key, value) in [
        ("HOME", "profile-home"),
        ("HTTPS_PROXY", "secret-proxy"),
        ("CLAUDE_AGENT_ACP_PROTOCOL", "secret-protocol"),
        ("EXPLICIT_CUSTOM", "custom"),
    ] {
        assert_eq!(env_value(&env, key), Some(OsStr::new(value)));
    }
}

#[test]
fn native_adapter_launch_is_only_preferred_for_the_unchanged_npx_preset() {
    let dir = tempfile::tempdir().unwrap();
    let env = BTreeMap::from([("PATH".into(), dir.path().as_os_str().into())]);
    let npx = executable_fixture(dir.path(), "npx");
    for (kind, name) in [
        (AgentAdapterKind::CodexAcp, "codex-acp"),
        (AgentAdapterKind::ClaudeAgentAcp, "claude-agent-acp"),
    ] {
        let mut profile = default_agent_profiles()
            .into_iter()
            .find(|profile| profile.adapter_kind == kind)
            .unwrap();
        let (program, args) = resolve_launch(&profile, &env).unwrap();
        assert_eq!(program.file_stem(), npx.file_stem());
        assert_eq!(args, profile.args);

        let adapter = executable_fixture(dir.path(), name);
        let (program, args) = resolve_launch(&profile, &env).unwrap();
        assert_eq!(program.file_stem(), adapter.file_stem());
        assert!(args.is_empty());

        profile.args.push("--custom".into());
        let (program, args) = resolve_launch(&profile, &env).unwrap();
        assert_eq!(program.file_stem(), npx.file_stem());
        assert_eq!(args, profile.args);
    }
}

fn executable_fixture(root: &Path, name: &str) -> PathBuf {
    let path = root.join(name);
    #[cfg(windows)]
    let path = path.with_extension("EXE");
    std::fs::write(&path, []).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    path
}

#[test]
fn redactor_sanitizes_errors_and_secrets_split_across_stderr_reads() {
    let env = BTreeMap::from([("CODEX_API_KEY".into(), "test-api-key".into())]);
    let secrets = BTreeMap::from([
        ("SECRET".into(), SENSITIVE_VALUE.into()),
        ("EMPTY".into(), String::new()),
        ("SHORT".into(), "test-secret".into()),
    ]);
    let redactor = SecretRedactor::new(&env, &secrets);
    assert_eq!(
        redactor.redact(&format!("error: {SENSITIVE_VALUE} test-api-key")),
        "error: [REDACTED] [REDACTED]"
    );
    let mut output = Vec::new();
    let mut pending = b"first diagnostic: test-secret".to_vec();
    let consumed = redactor.redact_bytes(&pending, false, &mut output);
    assert_eq!(output, b"first diagnostic: ");
    pending.drain(..consumed);
    pending.extend_from_slice(b"-token done");
    let consumed = redactor.redact_bytes(&pending, false, &mut output);
    assert_eq!(consumed, pending.len());
    assert_eq!(output, b"first diagnostic: [REDACTED] done");
}
