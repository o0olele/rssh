//! Build a session-local DSH profile with native provider and credential sources.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use rssh_config::{AgentAdapterKind, AgentProfile};
use serde::Serialize;
use serde_json::json;
use serde_yaml_ng::Value as Yaml;
use tempfile::TempDir;
use url::Url;

use crate::process::{env_value, set_env};

const PROVIDERS: &[&str] = &[
    "llm-deepseek",
    "llm-deepseek-account",
    "llm-pi-ai",
    "deepseek-account",
];
const OFFICIAL: &str = "deepseek-official";
const ACCOUNT: &str = "deepseek-account";
const DEFAULT_MODEL: &str = "deepseek-flash";
const PLATFORM_ORIGIN: &str = "https://platform.deepseek.com";
const MAX_SOURCE_BYTES: u64 = 512 * 1024;

#[derive(Serialize)]
struct ModelRoute {
    provider: String,
    model: String,
}

impl ModelRoute {
    fn from_parts(provider: &str, model: &str) -> Option<Self> {
        fn valid(part: &str) -> bool {
            !part.trim().is_empty() && !part.chars().any(char::is_control)
        }
        (valid(provider) && valid(model)).then(|| Self {
            provider: provider.trim().into(),
            model: model.trim().into(),
        })
    }

    fn from_config(config: &Yaml) -> Option<Self> {
        Self::from_parts(
            config.get("provider")?.as_str()?,
            config.get("model")?.as_str()?,
        )
    }

    fn default_for(provider: &str) -> Self {
        Self {
            provider: provider.into(),
            model: DEFAULT_MODEL.into(),
        }
    }

    fn override_with(&self, preferred: &str) -> io::Result<Self> {
        let route = if preferred.starts_with('[') {
            serde_json::from_str::<[String; 2]>(preferred)
                .ok()
                .and_then(|[provider, model]| Self::from_parts(&provider, &model))
        } else if let Some((provider, model)) = preferred.split_once('/') {
            Self::from_parts(provider, model)
        } else {
            Self::from_parts(&self.provider, preferred)
        };
        route.ok_or_else(|| invalid_data("DSH 的默认模型格式无效"))
    }
}

pub(crate) fn prepare(
    profile: &AgentProfile,
    env: &mut BTreeMap<OsString, OsString>,
    args: &mut Vec<String>,
    cwd: Option<&Path>,
) -> io::Result<Option<TempDir>> {
    if profile.adapter_kind != AgentAdapterKind::DeepSeekHarness
        || args
            .iter()
            .any(|arg| arg == "--patch" || arg.starts_with("--patch="))
    {
        return Ok(None);
    }

    let workspace = dunce::canonicalize(match cwd {
        Some(cwd) => cwd.to_path_buf(),
        None => std::env::current_dir()?,
    })?;
    let source = original_home(env, &workspace)?;
    let settings_path = source_path(&source, &workspace, "settings.yaml")?;
    let credentials_path = source_path(&source, &workspace, ".credentials.yaml")?;
    let settings = read_native_document(&settings_path)?;
    let credentials = read_native_document(&credentials_path)?;
    let rows = inherited_rows(&source, &workspace)?;

    let provider_config = |id: &str, key: &str| {
        settings
            .get(id)
            .and_then(|config| config.get(key))
            .or_else(|| rows.get(id)?.get(key))
            .and_then(Yaml::as_str)
    };
    let official_key = provider_config("llm-deepseek", "apiKeyEnv").unwrap_or("DEEPSEEK_API_KEY");
    let has_api_key = env_value(env, official_key).is_some_and(|key| !key.is_empty())
        || credentials
            .get("refs")
            .and_then(|refs| refs.get(official_key))
            .or_else(|| credentials.get(official_key))
            .and_then(Yaml::as_str)
            .is_some_and(|key| !key.trim().is_empty());
    let grant_issuer = account_issuer(&credentials);
    let platform = provider_config(ACCOUNT, "platformOrigin").unwrap_or(PLATFORM_ORIGIN);
    let foreign_grant = grant_issuer.is_some_and(|issuer| {
        let platform = Url::parse(platform).ok().map(|url| url.origin());
        platform.is_none_or(|platform| {
            !matches!(platform, url::Origin::Tuple(..)) || platform.ascii_serialization() != issuer
        })
    });
    let route = rows
        .get("acp")
        .and_then(ModelRoute::from_config)
        .or_else(|| {
            rows.get("agent-default-model")
                .and_then(ModelRoute::from_config)
        })
        .or_else(|| {
            settings
                .get("agent-default-model")
                .and_then(ModelRoute::from_config)
        })
        .unwrap_or_else(|| {
            let provider = if grant_issuer.is_some() && !foreign_grant && !has_api_key {
                ACCOUNT
            } else {
                OFFICIAL
            };
            ModelRoute::default_for(provider)
        });
    let preferred = profile
        .default_model
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let route = match preferred {
        Some(preferred) => route.override_with(preferred)?,
        None => route,
    };

    let mut home_builder = tempfile::Builder::new();
    home_builder.prefix("rssh-dsh-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        home_builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let home = home_builder.tempdir()?;
    let providers = home.path().join("rssh-providers.yml");
    let launch_settings = home.path().join("rssh-settings.yml");
    let mut provider_patch = rows
        .into_iter()
        .filter(|(id, _)| PROVIDERS.contains(id))
        .map(|(id, config)| json!({ "id": id, "config": config }))
        .collect::<Vec<_>>();
    if foreign_grant {
        provider_patch.push(json!({ "id": ACCOUNT, "disabled": true }));
        tracing::warn!("DSH account grant issuer differs from the configured platform origin");
    }
    fs::write(&providers, serde_json::to_vec(&provider_patch)?)?;
    fs::write(
        &launch_settings,
        settings_patch(
            &settings_path,
            &credentials_path,
            &workspace,
            &route,
            preferred.is_some(),
            foreign_grant,
            has_api_key,
        )?,
    )?;

    let patch_args = [
        "--patch".to_owned(),
        utf8_path(&providers)?.to_owned(),
        "--patch".to_owned(),
        utf8_path(&launch_settings)?.to_owned(),
    ];
    set_env(env, "DSH_HOME", home.path().as_os_str().to_owned());
    args.extend(patch_args);
    Ok(Some(home))
}

fn settings_patch(
    settings: &Path,
    credentials: &Path,
    workspace: &Path,
    route: &ModelRoute,
    explicit_model: bool,
    foreign_grant: bool,
    has_api_key: bool,
) -> io::Result<String> {
    // The native settings document can select an unrestricted permission
    // preset. Keep its provider settings while pinning the ACP deployment's
    // sandbox and approval policy independently of that document.
    let mut rows = vec![
        json!({ "id": "settings", "config": { "path": utf8_path(settings)? } }),
        json!({ "id": "credentials", "config": { "path": utf8_path(credentials)? } }),
        json!({ "id": "sandbox-policy", "config": {
            "mode": "workspace-write",
            "workspaceRoot": utf8_path(workspace)?,
        } }),
        json!({ "id": "approval", "config": { "policy": "ask" } }),
        json!({ "id": "permission", "disabled": true }),
    ];
    if route.provider != ACCOUNT {
        rows.push(json!({ "id": "acp", "config": route }));
    } else if foreign_grant {
        rows.push(json!({ "id": "acp", "config": ModelRoute::default_for(OFFICIAL) }));
    }
    let mut patch =
        serde_yaml_ng::to_string(&rows).map_err(|_| invalid_data("无法生成 DSH 会话配置"))?;
    if route.provider == ACCOUNT && !foreign_grant {
        patch.push_str(&legacy_account_patch(route, explicit_model, has_api_key)?);
    }
    Ok(patch)
}

fn legacy_account_patch(
    route: &ModelRoute,
    explicit_model: bool,
    has_api_key: bool,
) -> io::Result<String> {
    let mut fallback = ModelRoute::default_for(OFFICIAL);
    if explicit_model && has_api_key {
        fallback.model.clone_from(&route.model);
    }
    let selected = json_literal(route)?;
    let fallback = json_literal(&fallback)?;
    let diagnostic = if has_api_key {
        ""
    } else {
        r#"process.stderr.write('DSH 0.1.5-rc.1 的 ACP 不支持 DeepSeek 账号登录。请升级 DSH，或配置 DEEPSEEK_API_KEY 后使用 deepseek-official。\n');"#
    };
    // The legacy CLI's ACP handshake reports the protocol adapter version,
    // so check the running CLI's package when the account route is needed.
    // Source values are included solely as JSON literals.
    Ok(format!(
        "- id: acp\n  config: !!js >-\n    (() => {{\n      let info;\n      try {{\n        const entry = process.getBuiltinModule('node:fs').realpathSync(process.argv[1]);\n        const require = process.getBuiltinModule('node:module').createRequire(entry);\n        info = require('../package.json');\n      }} catch {{}}\n      if (info?.name === '@deepseek-ai/dsh' && info.version === '0.1.5-rc.1') {{\n        {diagnostic}\n        return {fallback};\n      }}\n      return {selected};\n    }})()\n"
    ))
}

fn json_literal(route: &ModelRoute) -> io::Result<String> {
    Ok(serde_json::to_string(route)?
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029"))
}

fn account_issuer(credentials: &Yaml) -> Option<&str> {
    let record = credentials
        .get("records")?
        .get("deepseek-account-platform/default")?;
    (record.get("kind")?.as_str()? == "grant")
        .then(|| record.get("payload")?.get("issuer")?.as_str())
        .flatten()
}

fn inherited_rows(source: &Path, workspace: &Path) -> io::Result<BTreeMap<&'static str, Yaml>> {
    let mut interactive = [
        source_path(source, workspace, "profiles/desktop/cordis.patch.yml")?,
        source_path(source, workspace, "profiles/web/cordis.patch.yml")?,
    ];
    interactive.sort_by_key(|path| fs::metadata(path).and_then(|info| info.modified()).ok());
    let mut rows = BTreeMap::new();
    for path in interactive.into_iter().rev() {
        let candidate = patch_rows(&path)?;
        if candidate.keys().any(|id| PROVIDERS.contains(id)) {
            rows = candidate;
            break;
        }
    }
    for suffix in ["profiles/acp/cordis.patch.yml", "cordis.patch.yml"] {
        rows.extend(patch_rows(&source_path(source, workspace, suffix)?)?);
    }
    Ok(rows)
}

fn patch_rows(path: &Path) -> io::Result<BTreeMap<&'static str, Yaml>> {
    let document = read_yaml(path)?;
    let mut rows = BTreeMap::new();
    for row in document.as_sequence().into_iter().flatten() {
        let Some(id) = row.get("id").and_then(Yaml::as_str) else {
            continue;
        };
        let Some(id) = PROVIDERS
            .iter()
            .copied()
            .chain(["agent-default-model", "acp"])
            .find(|allowed| *allowed == id)
        else {
            continue;
        };
        let Some(config) = row.get("config") else {
            continue;
        };
        if !config.is_mapping() {
            continue;
        }
        validate_plain_yaml(config)?;
        // Import only data for preinstalled plugin IDs. Serializing the result
        // as JSON strips any YAML-specific semantics before Cordis sees it.
        rows.insert(id, config.clone());
    }
    Ok(rows)
}

fn original_home(env: &BTreeMap<OsString, OsString>, workspace: &Path) -> io::Result<PathBuf> {
    #[cfg(windows)]
    let home_keys = ["USERPROFILE", "HOME"];
    #[cfg(not(windows))]
    let home_keys = ["HOME", "USERPROFILE"];
    let account_home = || {
        home_keys
            .iter()
            .find_map(|key| env_value(env, key).filter(|value| !value.is_empty()))
            .map(PathBuf::from)
            .or_else(std::env::home_dir)
            .ok_or_else(|| invalid_data("找不到 DSH 用户主目录"))
    };
    let configured = env_value(env, "DSH_HOME")
        .filter(|value| !value.to_string_lossy().trim().is_empty())
        .map(Path::new);
    let original = match configured {
        Some(path) => match path.strip_prefix("~") {
            Ok(suffix) => account_home()?.join(suffix),
            Err(_) => workspace.join(path),
        },
        None => account_home()?.join(".dsh"),
    };
    let original = outside_workspace(resolve_location(&original)?, workspace)?;
    if let Ok(metadata) = fs::metadata(&original)
        && !metadata.is_dir()
    {
        return Err(invalid_data("DSH_HOME 必须是目录"));
    }
    Ok(original)
}

fn source_path(home: &Path, workspace: &Path, suffix: &str) -> io::Result<PathBuf> {
    let path = resolve_location(&home.join(suffix))?;
    if !path.starts_with(home) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "DSH 原生配置文件必须位于 DSH_HOME 内",
        ));
    }
    outside_workspace(path, workspace)
}

fn outside_workspace(path: PathBuf, workspace: &Path) -> io::Result<PathBuf> {
    if path.starts_with(workspace) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "原生 DSH 配置必须位于 Agent 会话工作目录之外",
        ));
    }
    Ok(path)
}

fn resolve_location(path: &Path) -> io::Result<PathBuf> {
    if !path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(invalid_data("DSH 配置路径无效"));
    }
    // Canonicalize the existing portion so missing settings and credential
    // files are allowed, while dangling symlinks and escapes are rejected.
    for ancestor in path.ancestors() {
        match dunce::canonicalize(ancestor) {
            Ok(resolved) => {
                let suffix = path.strip_prefix(ancestor).expect("path ancestor");
                return Ok(if suffix.as_os_str().is_empty() {
                    resolved
                } else {
                    resolved.join(suffix)
                });
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match fs::symlink_metadata(ancestor) {
                    Err(missing) if missing.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                    Ok(_) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        }
    }
    Err(invalid_data("无法解析 DSH 配置路径"))
}

fn utf8_path(path: &Path) -> io::Result<&str> {
    path.to_str()
        .ok_or_else(|| invalid_data("DSH 配置路径必须为 UTF-8"))
}

fn read_native_document(path: &Path) -> io::Result<Yaml> {
    let data = read_yaml(path)?;
    if !data.is_null() && !data.is_mapping() {
        return Err(invalid_data("DSH settings 或凭证文件必须使用 YAML 映射"));
    }
    validate_plain_yaml(&data)?;
    Ok(data)
}

fn read_yaml(path: &Path) -> io::Result<Yaml> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Err(invalid_data("DSH 配置源必须是普通文件")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Yaml::Null),
        Err(error) => return Err(error),
    }
    let mut contents = Vec::new();
    fs::File::open(path)?
        .take(MAX_SOURCE_BYTES + 1)
        .read_to_end(&mut contents)?;
    if contents.len() as u64 > MAX_SOURCE_BYTES {
        return Err(invalid_data("DSH 配置文件超过 512 KiB"));
    }
    // Parser errors can contain native credential or provider config values.
    serde_yaml_ng::from_slice(&contents).map_err(|_| invalid_data("DSH 配置 YAML 无效"))
}

fn validate_plain_yaml(value: &Yaml) -> io::Result<()> {
    match value {
        Yaml::Mapping(entries) => {
            for (key, value) in entries {
                if key.as_str().is_none_or(|key| {
                    matches!(key, "__proto__" | "prototype" | "constructor" | "<<")
                }) {
                    return Err(invalid_data("DSH 配置包含不安全的 YAML 键"));
                }
                validate_plain_yaml(value)?;
            }
        }
        Yaml::Sequence(values) => {
            for value in values {
                validate_plain_yaml(value)?;
            }
        }
        Yaml::Tagged(_) => return Err(invalid_data("DSH 配置包含不支持的 YAML 标签")),
        _ => {}
    }
    Ok(())
}

fn invalid_data(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests;
