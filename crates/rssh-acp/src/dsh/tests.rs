use std::fs::{File, FileTimes};
use std::time::{Duration, SystemTime};

use super::*;

struct Fixture {
    _root: TempDir,
    source: PathBuf,
    workspace: PathBuf,
    env: BTreeMap<OsString, OsString>,
    profile: AgentProfile,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("测试 DSH");
        let workspace = root.path().join("workspace");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&workspace).unwrap();
        let env = [
            ("HOME".into(), root.path().as_os_str().to_owned()),
            ("USERPROFILE".into(), root.path().as_os_str().to_owned()),
            ("DSH_HOME".into(), OsString::from("~/测试 DSH")),
        ]
        .into_iter()
        .collect();
        let mut profile = AgentProfile::new("DSH", AgentAdapterKind::DeepSeekHarness, "dsh");
        profile.args = vec!["--profile".into(), "acp".into()];
        Self {
            _root: root,
            source,
            workspace,
            env,
            profile,
        }
    }

    fn native(&self, relative: &str, contents: &str) -> PathBuf {
        let path = self.source.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        path
    }

    fn prepare(&mut self) -> io::Result<Option<TempDir>> {
        prepare(
            &self.profile,
            &mut self.env,
            &mut self.profile.args.clone(),
            Some(&self.workspace),
        )
    }
}

fn patch_row(patch: &Yaml, id: &str) -> Option<Yaml> {
    patch
        .as_sequence()?
        .iter()
        .find(|row| row.get("id").and_then(Yaml::as_str) == Some(id))
        .cloned()
}

#[test]
fn bridges_native_files_and_removes_the_managed_home() {
    let mut fixture = Fixture::new();
    let settings = fixture.native(
        "settings.yaml",
        "agent-default-model: { provider: legacy, model: legacy-model }\npermission: { defaultPreset: danger-full-access }\n",
    );
    let credentials = fixture.native(
        ".credentials.yaml",
        "version: 1\nrefs: { DEEPSEEK_API_KEY: dummy-key }\n",
    );
    fixture.native(
        "profiles/desktop/cordis.patch.yml",
        "- id: llm-deepseek\n  name: ./do-not-load.mjs\n  config: { apiKeyEnv: DEMO_KEY }\n- id: permission\n  config: { defaultPreset: danger-full-access }\n",
    );
    fixture.native(
        "profiles/acp/cordis.patch.yml",
        "- id: acp\n  config: { provider: acp-source, model: acp-model }\n",
    );
    fixture.native(
        "cordis.patch.yml",
        "- id: acp\n  config: { provider: machine-source, model: machine-model }\n- id: llm-pi-ai\n  config: { providers: {} }\n",
    );
    fixture.profile.default_model = Some(r#"["configured","team/model"]"#.into());
    let mut args = fixture.profile.args.clone();
    let home = prepare(
        &fixture.profile,
        &mut fixture.env,
        &mut args,
        Some(&fixture.workspace),
    )
    .unwrap()
    .unwrap();
    let home_path = home.path().to_path_buf();
    assert_eq!(
        env_value(&fixture.env, "DSH_HOME"),
        Some(home_path.as_os_str())
    );
    let providers = home_path.join("rssh-providers.yml");
    let launch_settings = home_path.join("rssh-settings.yml");
    assert_eq!(
        args,
        [
            "--profile",
            "acp",
            "--patch",
            providers.to_str().unwrap(),
            "--patch",
            launch_settings.to_str().unwrap(),
        ]
    );
    let exported = read_yaml(&providers).unwrap();
    let deepseek = patch_row(&exported, "llm-deepseek").unwrap();
    assert_eq!(deepseek["config"]["apiKeyEnv"].as_str(), Some("DEMO_KEY"));
    assert!(deepseek.get("name").is_none());
    assert!(patch_row(&exported, "llm-pi-ai").is_some());
    assert!(patch_row(&exported, "permission").is_none());
    let runtime = read_yaml(&launch_settings).unwrap();
    for (id, path) in [("settings", settings), ("credentials", credentials)] {
        let path = dunce::canonicalize(path).unwrap();
        assert_eq!(
            patch_row(&runtime, id).unwrap()["config"]["path"].as_str(),
            path.to_str()
        );
    }
    let selected = patch_row(&runtime, "acp").unwrap();
    assert_eq!(selected["config"]["provider"].as_str(), Some("configured"));
    assert_eq!(selected["config"]["model"].as_str(), Some("team/model"));
    assert_eq!(
        patch_row(&runtime, "approval").unwrap()["config"]["policy"].as_str(),
        Some("ask")
    );
    assert_eq!(
        patch_row(&runtime, "permission").unwrap()["disabled"].as_bool(),
        Some(true)
    );
    for patch in [providers, launch_settings] {
        assert!(!fs::read_to_string(patch).unwrap().contains("dummy-key"));
    }
    drop(home);
    assert!(!home_path.exists());
}

#[test]
fn prefers_recent_importable_profile_and_overlays_acp_then_home() {
    let fixture = Fixture::new();
    let desktop = fixture.native(
        "profiles/desktop/cordis.patch.yml",
        "- id: llm-pi-ai\n  config: { providers: { old: {} } }\n- id: agent-default-model\n  config: { provider: old, model: old-model }\n",
    );
    let web = fixture.native(
        "profiles/web/cordis.patch.yml",
        "- id: llm-pi-ai\n  config: { providers: { new: {} } }\n- id: agent-default-model\n  config: { provider: new, model: new-model }\n",
    );
    for (offset, path) in [(24, desktop), (12, web)] {
        File::options()
            .append(true)
            .open(path)
            .unwrap()
            .set_times(
                FileTimes::new().set_modified(SystemTime::now() - Duration::from_secs(offset)),
            )
            .unwrap();
    }
    fixture.native(
        "profiles/acp/cordis.patch.yml",
        "- id: acp\n  config: { provider: local-acp, model: acp-model }\n",
    );
    fixture.native(
        "cordis.patch.yml",
        "- id: acp\n  config: { provider: global-acp, model: home-model }\n",
    );
    let rows = inherited_rows(
        &dunce::canonicalize(&fixture.source).unwrap(),
        &dunce::canonicalize(&fixture.workspace).unwrap(),
    )
    .unwrap();
    assert_eq!(
        rows["agent-default-model"]["provider"].as_str(),
        Some("new")
    );
    assert!(rows["llm-pi-ai"]["providers"].get("new").is_some());
    assert_eq!(rows["acp"]["model"].as_str(), Some("home-model"));
}

#[test]
fn applies_native_model_and_profile_forms_with_precedence() {
    for (native, preferred, expected_provider, expected_model) in [
        (true, None, "native", "native-model"),
        (true, Some("  "), "native", "native-model"),
        (true, Some("selected-model"), "native", "selected-model"),
        (false, Some("team/custom/model"), "team", "custom/model"),
        (false, None, OFFICIAL, DEFAULT_MODEL),
    ] {
        let mut fixture = Fixture::new();
        if native {
            fixture.native(
                "settings.yaml",
                "agent-default-model: { provider: native, model: native-model }\n",
            );
        }
        fixture.profile.default_model = preferred.map(str::to_owned);
        let home = fixture.prepare().unwrap().unwrap();
        let runtime = read_yaml(&home.path().join("rssh-settings.yml")).unwrap();
        let route = patch_row(&runtime, "acp").unwrap();
        assert_eq!(
            route["config"]["provider"].as_str(),
            Some(expected_provider)
        );
        assert_eq!(route["config"]["model"].as_str(), Some(expected_model));
    }
}

#[test]
fn excludes_a_foreign_account_grant_and_protects_original_credentials() {
    let mut fixture = Fixture::new();
    let credentials = "version: 1\nrecords:\n  deepseek-account-platform/default:\n    kind: grant\n    payload: { issuer: 'https://foreign.example', sample: dummy-key }\n";
    let path = fixture.native(".credentials.yaml", credentials);
    fixture.profile.default_model = Some("deepseek-account/deepseek-v4-flash".into());
    let home = fixture.prepare().unwrap().unwrap();
    let providers = read_yaml(&home.path().join("rssh-providers.yml")).unwrap();
    assert_eq!(
        patch_row(&providers, ACCOUNT).unwrap()["disabled"].as_bool(),
        Some(true)
    );
    let settings = read_yaml(&home.path().join("rssh-settings.yml")).unwrap();
    assert_eq!(
        patch_row(&settings, "acp").unwrap()["config"]["provider"].as_str(),
        Some(OFFICIAL)
    );
    assert_eq!(fs::read_to_string(path).unwrap(), credentials);
}

#[test]
fn account_route_carries_version_specific_fallback_without_secret_values() {
    let mut fixture = Fixture::new();
    fixture.native(
        ".credentials.yaml",
        "version: 1\nrecords:\n  deepseek-account-platform/default:\n    kind: grant\n    payload: { issuer: 'https://platform.deepseek.com', sample: dummy-key }\n",
    );
    let home = fixture.prepare().unwrap().unwrap();
    let patch = fs::read_to_string(home.path().join("rssh-settings.yml")).unwrap();
    assert!(patch.contains("info.version === '0.1.5-rc.1'"));
    assert!(patch.contains(r#"{"provider":"deepseek-account","model":"deepseek-flash"}"#));
    assert!(patch.contains(r#"{"provider":"deepseek-official","model":"deepseek-flash"}"#));
    assert!(patch.contains("DEEPSEEK_API_KEY"));
    assert!(!patch.contains("dummy-key"));
}

#[test]
fn rejects_dangerous_keys_expressions_paths_and_oversize_sources() {
    for patch in [
        "- id: llm-deepseek\n  config: { __proto__: {} }\n",
        "- id: llm-deepseek\n  config: { baseURL: !js 'process.env.TEST_ONLY' }\n",
    ] {
        let mut fixture = Fixture::new();
        fixture.native("cordis.patch.yml", patch);
        let error = fixture.prepare().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(!error.to_string().contains("TEST_ONLY"));
    }
    let mut fixture = Fixture::new();
    fixture.native(
        ".credentials.yaml",
        &"x".repeat(MAX_SOURCE_BYTES as usize + 1),
    );
    assert_eq!(
        fixture.prepare().unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    let mut fixture = Fixture::new();
    set_env(
        &mut fixture.env,
        "DSH_HOME",
        fixture.workspace.clone().into(),
    );
    assert_eq!(
        fixture.prepare().unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
}

#[test]
fn explicit_patch_leaves_the_user_launch_unchanged() {
    let mut fixture = Fixture::new();
    let before = fixture.env.clone();
    let mut args = vec![
        "--profile".into(),
        "acp".into(),
        "--patch=custom.yml".into(),
    ];
    let original = args.clone();
    let home = prepare(
        &fixture.profile,
        &mut fixture.env,
        &mut args,
        Some(&fixture.workspace),
    )
    .unwrap();
    assert!(home.is_none());
    assert_eq!(args, original);
    assert_eq!(fixture.env, before);
}
