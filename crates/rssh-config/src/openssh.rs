use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use ssh2_config::{HostClause, HostParams, ParseRule, SshConfig};

use super::quick_connect::local_username;
use super::{AuthConfig, ConfigError, SessionProfile};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportDiagnostic {
    pub alias: Option<String>,
    pub message: String,
}

#[derive(Clone, Debug, Default)]
pub struct ImportReport {
    pub imported: Vec<SessionProfile>,
    pub warnings: Vec<ImportDiagnostic>,
    pub blocked: Vec<ImportDiagnostic>,
}

#[derive(Clone, Debug, Default)]
pub struct OpenSshImporter {
    home_dir: Option<PathBuf>,
}

impl OpenSshImporter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_home_dir(home_dir: PathBuf) -> Self {
        Self {
            home_dir: Some(home_dir),
        }
    }

    pub fn default_path() -> Result<PathBuf, ConfigError> {
        Ok(dirs::home_dir()
            .ok_or(ConfigError::NoHomeDirectory)?
            .join(".ssh")
            .join("config"))
    }

    pub fn import_default(&self) -> Result<ImportReport, ConfigError> {
        let path = match &self.home_dir {
            Some(home) => home.join(".ssh").join("config"),
            None => Self::default_path()?,
        };
        self.import_path(path)
    }

    pub fn import_path(&self, path: impl AsRef<Path>) -> Result<ImportReport, ConfigError> {
        let path = path.as_ref();
        let source = fs::read_to_string(path).map_err(|error| ConfigError::OpenSshImport {
            path: path.to_owned(),
            message: error.to_string(),
        })?;
        let mut report = ImportReport::default();
        let mut unresolved_route = None;
        let mut normalized = prepare_source(&source, &mut report, &mut unresolved_route);
        let home = self.home_dir.clone().or_else(dirs::home_dir);
        if unresolved_route.is_none() {
            if let Err(message) =
                audit_includes(&normalized, home.as_deref(), &mut HashSet::new(), 0)
            {
                report.warnings.push(diagnostic(None, message));
                unresolved_route = Some(message);
            }
        }
        if unresolved_route.is_some() {
            normalized = normalized
                .lines()
                .filter(|line| {
                    !split_directive(line)
                        .is_some_and(|(key, _)| key.eq_ignore_ascii_case("Include"))
                })
                .collect::<Vec<_>>()
                .join("\n");
        }
        let mut config = SshConfig::default();
        if let Some(home) = &self.home_dir {
            config = config.home_dir(home);
        }
        let config = config
            .parse(
                &mut normalized.as_bytes(),
                ParseRule::ALLOW_UNKNOWN_FIELDS | ParseRule::ALLOW_UNSUPPORTED_FIELDS,
            )
            .map_err(|error| ConfigError::OpenSshImport {
                path: path.to_owned(),
                message: error.to_string(),
            })?;

        // The parser exposes Match in included files as an unknown option, without its scope.
        if config.get_hosts().iter().any(|rule| {
            rule.params
                .ignored_fields
                .keys()
                .any(|key| key.eq_ignore_ascii_case("Match"))
        }) {
            let message = "An included file uses Match. RSSH cannot resolve its conditional connection settings.";
            report.warnings.push(diagnostic(None, message));
            unresolved_route.get_or_insert(message);
        }

        let mut seen = HashSet::new();
        for rule in config.get_hosts() {
            for clause in &rule.pattern {
                let alias = clause.pattern.as_str();
                if clause.negated || alias.is_empty() || alias.contains(['*', '?', '!']) {
                    continue;
                }
                // A concrete alias in a conditional Include is only a candidate if it satisfies
                // the enclosing scope and any negated patterns in its own Host clause.
                if !config
                    .intersecting_hosts(alias)
                    .any(|candidate| std::ptr::eq(candidate, rule))
                    || !seen.insert(alias)
                {
                    continue;
                }

                if let Some(directive) = config
                    .intersecting_hosts(alias)
                    .find_map(|candidate| unsupported_route(&candidate.params))
                {
                    report.blocked.push(diagnostic(
                        Some(alias),
                        format!("{directive} is unsupported by RSSH. This session was skipped to preserve its configured route."),
                    ));
                } else if let Some(message) = unresolved_route {
                    report.blocked.push(diagnostic(Some(alias), message));
                } else if let Some(profile) =
                    profile_from_params(alias, config.query(alias), &mut report)
                {
                    report.imported.push(profile);
                }
            }
        }

        Ok(report)
    }
}

fn diagnostic(alias: Option<&str>, message: impl Into<String>) -> ImportDiagnostic {
    ImportDiagnostic {
        alias: alias.map(str::to_owned),
        message: message.into(),
    }
}

fn prepare_source(
    source: &str,
    report: &mut ImportReport,
    unresolved_route: &mut Option<&'static str>,
) -> String {
    let mut normalized = String::with_capacity(source.len());
    let mut in_match = false;
    for (index, line) in source.trim_start_matches('\u{feff}').lines().enumerate() {
        let Some((key, value)) = split_directive(line) else {
            continue;
        };
        match key.to_ascii_lowercase().as_str() {
            "match" => {
                report.warnings.push(diagnostic(
                    None,
                    format!(
                        "Line {} uses Match, which RSSH does not evaluate.",
                        index + 1
                    ),
                ));
                in_match = true;
                // OpenSSH can do another pass with HostName substituted when Match requests it.
                if ssh_arguments(value).is_none_or(|arguments| {
                    arguments
                        .iter()
                        .any(|word| word.eq_ignore_ascii_case("final"))
                }) {
                    unresolved_route.get_or_insert(
                        "Match can trigger a second configuration pass. RSSH cannot resolve the resulting connection route.",
                    );
                }
                continue;
            }
            "host" => {
                in_match = false;
                if value.contains(['\'', '"', '\\', '#']) {
                    if let Some(patterns) = ssh_arguments(value) {
                        if !patterns.is_empty()
                            && patterns.iter().all(|pattern| {
                                !pattern.is_empty()
                                    && !pattern.contains(char::is_whitespace)
                                    && !pattern.contains(['\'', '"', '#', '\\'])
                            })
                        {
                            normalized.push_str("Host ");
                            normalized.push_str(&patterns.join(" "));
                            normalized.push('\n');
                            continue;
                        }
                    }
                    let message = "A Host pattern cannot be resolved safely by RSSH.";
                    report.warnings.push(diagnostic(None, message));
                    unresolved_route.get_or_insert(message);
                }
            }
            key if in_match => {
                if key == "proxycommand" {
                    unresolved_route.get_or_insert("Match contains ProxyCommand. RSSH cannot resolve the resulting connection route.");
                } else if key == "proxyjump" {
                    unresolved_route.get_or_insert("Match contains ProxyJump. RSSH cannot resolve the resulting connection route.");
                } else if matches!(key, "hostname" | "port" | "user" | "include")
                    || ROUTE_OPTIONS
                        .iter()
                        .any(|(name, _)| name.eq_ignore_ascii_case(key))
                {
                    unresolved_route.get_or_insert(
                        "Match contains connection settings that RSSH cannot safely resolve.",
                    );
                }
                continue;
            }
            "proxycommand" | "proxyjump" => {
                // The route itself is unsupported. Keep the directive without handing
                // shell quoting or command text to a parser that only checks its presence.
                normalized.push_str(key);
                normalized.push_str(" unsupported-route\n");
                continue;
            }
            "include" if include_arguments(value).is_none() => {
                let message = "Include uses an expansion that RSSH cannot resolve. An included file may change the connection route.";
                report.warnings.push(diagnostic(None, message));
                unresolved_route.get_or_insert(message);
                continue;
            }
            _ => {}
        }
        normalized.push_str(line);
        normalized.push('\n');
    }
    normalized
}

fn split_directive(line: &str) -> Option<(&str, &str)> {
    let line = line.trim_start();
    let separator = line
        .find(|c: char| c.is_whitespace() || c == '=' || c == '#')
        .unwrap_or(line.len());
    let (key, value) = line.split_at(separator);
    if key.is_empty() {
        return None;
    }
    let value = value.trim_start();
    Some((key, value.strip_prefix('=').unwrap_or(value).trim_start()))
}

fn ssh_arguments(value: &str) -> Option<Vec<String>> {
    let mut arguments = Vec::new();
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.peek() {
        if *ch == '#' {
            break;
        }
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        let mut argument = String::new();
        let mut quote = None;
        while let Some(ch) = chars.next() {
            if quote.is_none() && ch.is_whitespace() {
                break;
            }
            if ch == '\\'
                && chars.peek().is_some_and(|next| {
                    matches!(*next, '\\' | '\'' | '"') || (*next == ' ' && quote.is_none())
                })
            {
                argument.push(chars.next()?);
            } else if quote == Some(ch) {
                quote = None;
            } else if quote.is_none() && matches!(ch, '\'' | '"') {
                quote = Some(ch);
            } else {
                argument.push(ch);
            }
        }
        if quote.is_some() {
            return None;
        }
        arguments.push(argument);
    }
    Some(arguments)
}

fn include_arguments(value: &str) -> Option<Vec<String>> {
    let arguments = ssh_arguments(value)?;
    let is_opaque = arguments.is_empty()
        || arguments.iter().any(|path| {
            path.is_empty()
                || path.contains(['%', '#', '\'', '"'])
                || path.contains("${")
                || path.strip_prefix('~').is_some_and(|rest| {
                    !rest.is_empty() && !rest.starts_with(std::path::is_separator)
                })
        });
    if is_opaque {
        return None;
    }
    // ssh2-config only unquotes an argument when it is the only argument on the line.
    // Plain paths also avoid differences in its treatment of backslash escapes.
    let plain = value.split('#').next()?.trim();
    if plain
        .split_whitespace()
        .eq(arguments.iter().map(String::as_str))
        || (arguments.len() == 1 && plain.strip_prefix('"')?.strip_suffix('"')? == arguments[0])
    {
        Some(arguments)
    } else {
        None
    }
}

fn audit_includes(
    source: &str,
    home: Option<&Path>,
    visited: &mut HashSet<PathBuf>,
    depth: usize,
) -> Result<(), &'static str> {
    const OPAQUE_INCLUDE: &str =
        "RSSH could not inspect an Include; it may change the connection route.";
    if depth > 16 {
        return Err(
            "Include nesting exceeded the supported depth. Its connection route cannot be resolved.",
        );
    }
    for (key, arguments) in source.lines().filter_map(split_directive) {
        if !key.eq_ignore_ascii_case("Include") {
            continue;
        }
        for path in include_arguments(arguments).ok_or(OPAQUE_INCLUDE)? {
            let path = if let Some(rest) = path.strip_prefix('~') {
                home.ok_or(OPAQUE_INCLUDE)?
                    .join(rest.trim_start_matches(std::path::is_separator))
            } else if Path::new(&path).is_absolute() {
                PathBuf::from(path)
            } else {
                home.ok_or(OPAQUE_INCLUDE)?.join(".ssh").join(path)
            };
            for candidate in include_candidates(&path).map_err(|_| OPAQUE_INCLUDE)? {
                let canonical = match fs::canonicalize(&candidate) {
                    Ok(path) => path,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(_) => return Err(OPAQUE_INCLUDE),
                };
                if !visited.insert(canonical) {
                    continue;
                }
                let contents = fs::read_to_string(&candidate).map_err(|_| OPAQUE_INCLUDE)?;
                if contents
                    .lines()
                    .filter_map(split_directive)
                    .any(|(key, value)| {
                        key.eq_ignore_ascii_case("Host")
                            && ssh_arguments(value).is_none_or(|patterns| {
                                !value
                                    .split('#')
                                    .next()
                                    .unwrap_or_default()
                                    .split_whitespace()
                                    .eq(patterns.iter().map(String::as_str))
                            })
                    })
                {
                    return Err(
                        "An included file uses a Host pattern that RSSH cannot safely resolve.",
                    );
                }
                audit_includes(&contents, home, visited, depth + 1)?;
            }
        }
    }
    Ok(())
}

fn include_candidates(path: &Path) -> io::Result<Vec<PathBuf>> {
    let glob_characters = ['*', '?', '[', ']'];
    if !path.to_string_lossy().contains(glob_characters) {
        return Ok(vec![path.to_owned()]);
    }
    let directory = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let pattern = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(io::ErrorKind::InvalidInput)?;
    if directory.to_string_lossy().contains(glob_characters)
        || pattern.contains(['[', ']'])
        || pattern == "**"
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let clause = HostClause::new(pattern.to_owned(), false);
    let mut candidates = Vec::new();
    for entry in entries {
        let entry = entry?;
        if clause.intersects(&entry.file_name().to_string_lossy()) {
            candidates.push(entry.path());
        }
    }
    Ok(candidates)
}

const ROUTE_OPTIONS: &[(&str, Option<&str>)] = &[
    ("ProxyCommand", None),
    ("ProxyJump", None),
    ("ProxyUseFdpass", Some("no")),
    ("BindAddress", None),
    ("BindInterface", None),
    ("AddressFamily", Some("any")),
    ("CanonicalizeHostname", Some("no")),
    ("CanonicalizePermittedCNAMEs", Some("none")),
    ("ControlPath", Some("none")),
];

fn unsupported_route(params: &HostParams) -> Option<&'static str> {
    // Checking the presence of proxy directives in every intersecting rule avoids treating
    // a later `none` as authoritative when the parser folds duplicate directives together.
    if params.proxy_jump.is_some() {
        return Some("ProxyJump");
    }
    if params.bind_address.is_some() {
        return Some("BindAddress");
    }
    if params.bind_interface.is_some() {
        return Some("BindInterface");
    }
    ROUTE_OPTIONS.iter().find_map(|&(name, disabled)| {
        params
            .unsupported_fields
            .iter()
            .chain(&params.ignored_fields)
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .and_then(|(_, arguments)| match (disabled, arguments.as_slice()) {
                (Some(disabled), [argument]) if argument.eq_ignore_ascii_case(disabled) => None,
                _ => Some(name),
            })
    })
}

fn profile_from_params(
    alias: &str,
    params: HostParams,
    report: &mut ImportReport,
) -> Option<SessionProfile> {
    let host = params.host_name.as_deref().unwrap_or(alias);
    if host.is_empty() || host.contains(['%', '$']) || params.port == Some(0) {
        report.blocked.push(diagnostic(
            Some(alias),
            "The HostName or Port cannot be resolved to a valid connection target.",
        ));
        return None;
    }

    let mut profile = SessionProfile::new(alias, host, params.user.unwrap_or_else(local_username));
    let mut warnings = Vec::new();
    if let Some(port) = params.port {
        profile.port = port;
    }
    if let Some(interval) = params.server_alive_interval {
        profile.keepalive_secs = interval.as_secs();
    }
    if params.pubkey_authentication != Some(false) {
        let mut identities = params
            .identity_file
            .into_iter()
            .flatten()
            .filter(|path| !path.as_os_str().eq_ignore_ascii_case("none"));
        if let Some(key_path) = identities.next() {
            let display = key_path.to_string_lossy();
            let warning = if display.starts_with('~') || display.contains(['%', '$']) {
                Some(
                    "IdentityFile uses an unsupported path expansion. Choose the identity file before connecting.",
                )
            } else {
                profile.auth = AuthConfig::PrivateKey {
                    key_path,
                    passphrase_credential_id: None,
                };
                identities.next().map(|_| "RSSH imported the first IdentityFile. Additional identity files were skipped.")
            };
            if let Some(message) = warning {
                warnings.push(message.to_owned());
            }
        }
    }
    let mut ignored: Vec<_> = params
        .ignored_fields
        .keys()
        .chain(params.unsupported_fields.keys())
        .map(String::as_str)
        .collect();
    ignored.sort_unstable();
    ignored.dedup();
    if !ignored.is_empty() {
        warnings.push(format!(
            "OpenSSH options skipped by RSSH: {}.",
            ignored.join(", ")
        ));
    }
    if !warnings.is_empty() {
        profile.import_warning = Some(warnings.join(" "));
        report.warnings.extend(
            warnings
                .into_iter()
                .map(|warning| diagnostic(Some(alias), warning)),
        );
    }
    Some(profile)
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    struct Home(PathBuf);

    impl Home {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("rssh-import-{}", Uuid::new_v4()));
            fs::create_dir_all(dir.join(".ssh")).unwrap();
            Self(dir)
        }

        fn write(&self, file: &str, contents: &str) {
            fs::write(self.0.join(".ssh").join(file), contents).unwrap();
        }

        fn import(&self, config: &str) -> ImportReport {
            self.write("config", config);
            OpenSshImporter::with_home_dir(self.0.clone())
                .import_default()
                .unwrap()
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn imports_concrete_aliases_and_inherits_settings() {
        let home = Home::new();
        let report = home.import(
            "Host build ci *.ignored !disabled\n  HostName build.example\n  Port 2200\n  User ci-user\n  IdentityFile ~/.ssh/id_build\nHost *\n  ServerAliveInterval 42\nHost scaffold?\n  User ignored\n",
        );

        assert!(report.blocked.is_empty());
        assert!(report.warnings.is_empty());
        assert_eq!(report.imported.len(), 2);
        for (profile, alias) in report.imported.iter().zip(["build", "ci"]) {
            assert_eq!(profile.name, alias);
            assert_eq!(profile.host, "build.example");
            assert_eq!(profile.port, 2200);
            assert_eq!(profile.username, "ci-user");
            assert_eq!(profile.keepalive_secs, 42);
            match &profile.auth {
                AuthConfig::PrivateKey {
                    key_path,
                    passphrase_credential_id,
                } => {
                    assert_eq!(key_path, &home.0.join(".ssh").join("id_build"));
                    assert!(passphrase_credential_id.is_none());
                }
                _ => panic!("expected an imported IdentityFile"),
            }
        }
    }

    #[test]
    fn blocks_explicit_and_inherited_routes() {
        let home = Home::new();
        let report = home.import(
            "Host office 'direct' \"lab\"\n  User dev\nHost office\n  pRoXyCoMmAnD=\"ssh -W %h:%p bastion\"\n  ProxyCommand none\nHost l?b !direct\n  ProxyJump build-gateway\n",
        );

        assert_eq!(report.imported.len(), 1);
        assert_eq!(report.imported[0].name, "direct");
        assert_eq!(report.blocked.len(), 2);
        assert_eq!(report.blocked[0].alias.as_deref(), Some("office"));
        assert!(report.blocked[0].message.contains("ProxyCommand"));
        assert_eq!(report.blocked[1].alias.as_deref(), Some("lab"));
        assert!(report.blocked[1].message.contains("ProxyJump"));
    }

    #[test]
    fn imports_safe_aliases_with_an_unsupported_match_warning() {
        let home = Home::new();
        let report = home.import(
            "Host first\n  HostName first.example\nMatch host first\n  ForwardAgent yes\nHost second\n  HostName second.example\n",
        );

        assert!(report.blocked.is_empty());
        assert_eq!(report.imported.len(), 2);
        assert_eq!(report.warnings.len(), 1);
        assert!(report.warnings[0].message.contains("Match"));
    }

    #[test]
    fn a_match_route_cannot_be_misattributed_to_the_previous_host() {
        let home = Home::new();
        let report = home.import(
            "Host earlier\n  HostName earlier.example\nMatch host later\n  ProxyCommand ssh -W %h:%p bastion\nHost later\n  HostName later.example\n",
        );

        assert!(report.imported.is_empty());
        assert_eq!(report.blocked.len(), 2);
        assert!(
            report
                .blocked
                .iter()
                .all(|item| item.message.contains("Match") && item.message.contains("ProxyCommand"))
        );
    }

    #[test]
    fn detects_proxies_in_a_scoped_include() {
        let home = Home::new();
        home.write(
            "proxy.conf",
            "Host *\n  ProxyCommand ssh -W %h:%p bastion\n",
        );
        let report = home
            .import("Host safe restricted\n  User dev\nHost restricted\n  Include proxy.conf\n");

        assert_eq!(report.imported.len(), 1);
        assert_eq!(report.imported[0].name, "safe");
        assert_eq!(report.blocked.len(), 1);
        assert_eq!(report.blocked[0].alias.as_deref(), Some("restricted"));
        assert!(report.blocked[0].message.contains("ProxyCommand"));
    }

    #[test]
    fn blocks_a_route_that_could_come_from_an_unresolved_include() {
        let home = Home::new();
        let report = home.import("Host example\nInclude ${CONFIG_DIR}/routing.conf\n");

        assert!(report.imported.is_empty());
        assert_eq!(report.blocked.len(), 1);
        assert!(report.blocked[0].message.contains("Include"));
    }

    #[test]
    fn blocks_an_unresolved_nested_include() {
        let home = Home::new();
        home.write("layer.conf", "Include ${CONFIG_DIR}/routing.conf\n");
        let report = home.import("Include *.conf\nHost example\n");

        assert!(report.imported.is_empty());
        assert_eq!(report.blocked.len(), 1);
        assert!(report.blocked[0].message.contains("Include"));
    }
}
