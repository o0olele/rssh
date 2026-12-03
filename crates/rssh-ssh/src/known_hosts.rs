use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    str,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use hmac::{Hmac, KeyInit, Mac};
use russh::keys::{Algorithm, HashAlg, PublicKey};
use sha1::Sha1;
use tempfile::NamedTempFile;
use thiserror::Error;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostKeyInfo {
    pub algorithm: String,
    pub fingerprint: String,
    pub key_line_type: String,
    pub key_base64: String,
}

impl HostKeyInfo {
    fn new(key: &PublicKey, key_line_type: &str, key_base64: &str) -> Self {
        let algorithm = match key.algorithm() {
            Algorithm::Ed25519 => "ED25519".into(),
            Algorithm::Rsa { .. } => "RSA".into(),
            Algorithm::Ecdsa { curve } => format!("ECDSA {}", curve.as_str()),
            Algorithm::Dsa => "DSA".into(),
            Algorithm::SkEd25519 => "ED25519-SK".into(),
            Algorithm::SkEcdsaSha2NistP256 => "ECDSA-SK".into(),
            _ => key_line_type.into(),
        };
        Self {
            algorithm,
            fingerprint: fingerprint(key),
            key_line_type: key_line_type.into(),
            key_base64: key_base64.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostKeyVerification {
    Trusted,
    Unknown(HostKeyInfo),
    Changed {
        expected: HostKeyInfo,
        actual: HostKeyInfo,
        expected_state: KnownHostKeyState,
    },
}

/// The endpoint and ordinary records observed when the replacement was offered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KnownHostKeyState {
    hostname: KnownHostname,
    offered_fingerprint: String,
    records: Vec<Vec<u8>>,
}

#[derive(Debug, Error)]
pub enum KnownHostsError {
    #[error("the home directory is unavailable for known_hosts")]
    NoHomeDirectory,
    #[error("invalid hostname or port for known_hosts")]
    InvalidHost,
    #[error("invalid SSH public key")]
    InvalidKey,
    #[error("invalid known_hosts entry on line {0}")]
    InvalidEntry(usize),
    #[error("the server's SSH host key is revoked ({0})")]
    Revoked(String),
    #[error("SSH host key changed from {expected_fingerprint} to {actual_fingerprint}")]
    Changed {
        expected_fingerprint: String,
        actual_fingerprint: String,
    },
    #[error("known_hosts changed while the SSH host key replacement was pending")]
    StaleReplacement,
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// An OpenSSH known_hosts file with plaintext host patterns and hashed endpoints.
#[derive(Clone, Debug)]
pub struct KnownHostsStore {
    path: PathBuf,
}

impl KnownHostsStore {
    pub fn new() -> Result<Self, KnownHostsError> {
        let home = std::env::home_dir().ok_or(KnownHostsError::NoHomeDirectory)?;
        Ok(Self::with_path(home.join(".ssh").join("known_hosts")))
    }

    pub fn with_path(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Look up the algorithms of ordinary host keys for the specified endpoint.
    pub fn known_key_algorithms(
        &self,
        host: &str,
        port: u16,
    ) -> Result<Vec<Algorithm>, KnownHostsError> {
        let hostname = KnownHostname::new(host, port)?;
        let contents = read_contents(&self.path)?;
        let mut algorithms = Vec::new();
        for (index, line) in lines(&contents).enumerate() {
            let Some(entry) = MatchingEntry::new(line, index, &hostname) else {
                continue;
            };
            if entry.marker.is_some() {
                continue;
            }
            let (_, _, key) = entry.key()?;
            let algorithm = key.algorithm();
            if !algorithms.contains(&algorithm) {
                algorithms.push(algorithm);
            }
        }
        Ok(algorithms)
    }

    pub fn verify_host_key(
        &self,
        host: &str,
        port: u16,
        key_line_type: &str,
        key_base64: &str,
    ) -> Result<HostKeyVerification, KnownHostsError> {
        let hostname = KnownHostname::new(host, port)?;
        let public_key = parse_key(key_line_type, key_base64)?;
        let info = HostKeyInfo::new(&public_key, key_line_type, key_base64);
        verify_contents(&read_contents(&self.path)?, &hostname, &public_key, info)
    }

    /// Append a key after checking for an existing entry under the same lock.
    pub fn trust_host_key(
        &self,
        host: &str,
        port: u16,
        key_line_type: &str,
        key_base64: &str,
    ) -> Result<(), KnownHostsError> {
        let hostname = KnownHostname::new(host, port)?;
        let public_key = parse_key(key_line_type, key_base64)?;
        let info = HostKeyInfo::new(&public_key, key_line_type, key_base64);
        let (path, _lock) = self.lock_for_write()?;
        let mut contents = read_contents(&path)?;
        match verify_contents(&contents, &hostname, &public_key, info)? {
            HostKeyVerification::Trusted => return Ok(()),
            HostKeyVerification::Changed {
                expected, actual, ..
            } => {
                return Err(KnownHostsError::Changed {
                    expected_fingerprint: expected.fingerprint,
                    actual_fingerprint: actual.fingerprint,
                });
            }
            HostKeyVerification::Unknown(_) => {}
        }

        append_key(&mut contents, &hostname, key_line_type, key_base64)?;
        persist_contents(&path, &contents)?;
        Ok(())
    }

    /// Replace conflicting keys only if the approved endpoint state still matches.
    pub fn replace_host_key(
        &self,
        host: &str,
        port: u16,
        key_line_type: &str,
        key_base64: &str,
        expected_state: &KnownHostKeyState,
    ) -> Result<(), KnownHostsError> {
        let hostname = KnownHostname::new(host, port)?;
        let public_key = parse_key(key_line_type, key_base64)?;
        let info = HostKeyInfo::new(&public_key, key_line_type, key_base64);
        let (path, _lock) = self.lock_for_write()?;
        let contents = read_contents(&path)?;
        let verification = verify_contents(&contents, &hostname, &public_key, info)?;
        if !matches!(verification, HostKeyVerification::Changed { expected_state: current, .. } if &current == expected_state)
        {
            return Err(KnownHostsError::StaleReplacement);
        }

        let algorithm = public_key.algorithm();
        let mut updated = Vec::with_capacity(contents.len());
        for (index, line) in lines(&contents).enumerate() {
            if let Some(entry) = MatchingEntry::new(line, index, &hostname)
                && entry.marker.is_none()
                && entry.key()?.2.algorithm() == algorithm
            {
                if let Some(patterns) = hostname.without_target(entry.host_patterns) {
                    let start = line.len() - line.trim_ascii_start().len();
                    updated.extend_from_slice(&line[..start]);
                    updated.extend_from_slice(&patterns);
                    updated.extend_from_slice(&line[start + entry.host_patterns.len()..]);
                }
            } else {
                updated.extend_from_slice(line);
            }
        }
        append_key(&mut updated, &hostname, key_line_type, key_base64)?;
        persist_contents(&path, &updated)?;
        Ok(())
    }

    fn lock_for_write(&self) -> io::Result<(PathBuf, File)> {
        fs::create_dir_all(parent_directory(&self.path))?;
        let path = match fs::symlink_metadata(&self.path) {
            Ok(metadata) if metadata.is_symlink() => self.path.canonicalize()?,
            Ok(_) => self.path.clone(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => self.path.clone(),
            Err(error) => return Err(error),
        };

        // Keep the lock inode stable across atomic replacement of known_hosts.
        let mut lock_path = path.as_os_str().to_owned();
        lock_path.push(".rssh.lock");
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let lock = options.open(lock_path)?;
        lock.lock()?;
        Ok((path, lock))
    }
}

fn parent_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn read_contents(path: &Path) -> io::Result<Vec<u8>> {
    match fs::read(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        result => result,
    }
}

fn append_key(
    contents: &mut Vec<u8>,
    hostname: &KnownHostname,
    key_line_type: &str,
    key_base64: &str,
) -> io::Result<()> {
    if !contents.is_empty() && !contents.ends_with(b"\n") {
        contents.push(b'\n');
    }
    writeln!(
        contents,
        "{} {key_line_type} {key_base64}",
        hostname.preferred()
    )
}

fn persist_contents(path: &Path, contents: &[u8]) -> io::Result<()> {
    let mut temporary = NamedTempFile::new_in(parent_directory(path))?;
    temporary.write_all(contents)?;
    #[cfg(unix)]
    match fs::metadata(path) {
        Ok(metadata) => temporary
            .as_file()
            .set_permissions(metadata.permissions())?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct KnownHostname {
    bare: String,
    with_port: String,
    port: u16,
}

impl KnownHostname {
    fn new(host: &str, port: u16) -> Result<Self, KnownHostsError> {
        if host.is_empty()
            || port == 0
            || host.chars().any(|ch| {
                ch.is_control()
                    || ch.is_whitespace()
                    || matches!(
                        ch,
                        '#' | '@' | ',' | '[' | ']' | '*' | '?' | '!' | '|' | '\\' | '/'
                    )
            })
        {
            return Err(KnownHostsError::InvalidHost);
        }
        let bare = host.to_ascii_lowercase();
        Ok(Self {
            with_port: format!("[{bare}]:{port}"),
            bare,
            port,
        })
    }

    fn preferred(&self) -> &str {
        if self.port == 22 {
            &self.bare
        } else {
            &self.with_port
        }
    }

    fn matches(&self, patterns: &[u8]) -> bool {
        if patterns.starts_with(b"|") {
            return self.matches_hash(patterns);
        }
        let mut matched = false;
        for pattern in patterns.split(|byte| *byte == b',') {
            let (negated, pattern) = match pattern.strip_prefix(b"!") {
                Some(pattern) => (true, pattern),
                None => (false, pattern),
            };
            if self.matches_plain_pattern(pattern) {
                if negated {
                    return false;
                }
                matched = true;
            }
        }
        matched
    }

    fn matches_plain_pattern(&self, pattern: &[u8]) -> bool {
        let target = if pattern.starts_with(b"[") {
            &self.with_port
        } else {
            self.preferred()
        };
        matches_pattern(target.as_bytes(), pattern)
    }

    fn matches_hash(&self, pattern: &[u8]) -> bool {
        let Some(hash) = pattern.strip_prefix(b"|1|") else {
            return false;
        };
        let mut fields = hash.split(|byte| *byte == b'|');
        let (Some(salt), Some(digest), None) = (fields.next(), fields.next(), fields.next()) else {
            return false;
        };
        if salt.len() != 28 || digest.len() != 28 {
            return false;
        }
        let (Ok(salt), Ok(digest)) = (STANDARD.decode(salt), STANDARD.decode(digest)) else {
            return false;
        };
        if salt.len() != 20 || digest.len() != 20 {
            return false;
        }
        let Ok(mac) = Hmac::<Sha1>::new_from_slice(&salt) else {
            return false;
        };
        let matches = |target: &str| {
            let mut mac = mac.clone();
            mac.update(target.as_bytes());
            mac.verify_slice(&digest).is_ok()
        };
        matches(self.preferred()) || (self.port == 22 && matches(&self.with_port))
    }

    fn without_target(&self, patterns: &[u8]) -> Option<Vec<u8>> {
        if patterns.starts_with(b"|") {
            return None;
        }
        let mut retained = Vec::new();
        let mut exclude_preferred = false;
        let mut exclude_explicit_port = false;
        let mut has_positive_pattern = false;
        for pattern in patterns.split(|byte| *byte == b',') {
            if !pattern.starts_with(b"!") {
                if self.matches_plain_pattern(pattern) {
                    if !pattern.contains(&b'*') && !pattern.contains(&b'?') {
                        continue;
                    }
                    exclude_preferred |= matches_pattern(self.preferred().as_bytes(), pattern);
                    exclude_explicit_port |=
                        self.port == 22 && matches_pattern(self.with_port.as_bytes(), pattern);
                }
                has_positive_pattern |= !pattern.is_empty();
            }
            retained.push(pattern);
        }
        if !has_positive_pattern {
            return None;
        }
        let mut patterns = retained.join(&b',');
        for (target, exclude) in [
            (self.preferred(), exclude_preferred),
            (&self.with_port, exclude_explicit_port),
        ] {
            if exclude {
                patterns.extend_from_slice(b",!");
                patterns.extend_from_slice(target.as_bytes());
            }
        }
        Some(patterns)
    }
}

fn matches_pattern(target: &[u8], pattern: &[u8]) -> bool {
    let (mut host_pos, mut pattern_pos) = (0, 0);
    let mut star = None;
    while host_pos < target.len() {
        match pattern.get(pattern_pos).copied() {
            Some(b'*') => {
                star = Some((host_pos, pattern_pos));
                pattern_pos += 1;
            }
            Some(byte) if byte == b'?' || byte.eq_ignore_ascii_case(&target[host_pos]) => {
                host_pos += 1;
                pattern_pos += 1;
            }
            _ => match star {
                Some((start, index)) => {
                    host_pos = start + 1;
                    pattern_pos = index + 1;
                    star = Some((host_pos, index));
                }
                None => return false,
            },
        }
    }
    pattern[pattern_pos..].iter().all(|byte| *byte == b'*')
}

struct MatchingEntry<'a> {
    marker: Option<&'a [u8]>,
    host_patterns: &'a [u8],
    key_line_type: Option<&'a [u8]>,
    key_base64: Option<&'a [u8]>,
    line_number: usize,
}

impl<'a> MatchingEntry<'a> {
    fn new(line: &'a [u8], index: usize, hostname: &KnownHostname) -> Option<Self> {
        let mut fields = line
            .split(u8::is_ascii_whitespace)
            .filter(|field| !field.is_empty());
        let first = fields.next()?;
        if first.starts_with(b"#") {
            return None;
        }
        let (marker, host_patterns) = if first.starts_with(b"@") {
            (Some(first), fields.next()?)
        } else {
            (None, first)
        };
        hostname.matches(host_patterns).then(|| Self {
            marker,
            host_patterns,
            key_line_type: fields.next(),
            key_base64: fields.next(),
            line_number: index + 1,
        })
    }

    fn key(&self) -> Result<(&'a str, &'a str, PublicKey), KnownHostsError> {
        let invalid = || KnownHostsError::InvalidEntry(self.line_number);
        let key_line_type = self
            .key_line_type
            .and_then(|field| str::from_utf8(field).ok())
            .ok_or_else(invalid)?;
        let key_base64 = self
            .key_base64
            .and_then(|field| str::from_utf8(field).ok())
            .ok_or_else(invalid)?;
        let key = parse_key(key_line_type, key_base64).map_err(|_| invalid())?;
        Ok((key_line_type, key_base64, key))
    }
}

fn lines(contents: &[u8]) -> impl Iterator<Item = &[u8]> {
    contents.split_inclusive(|byte| *byte == b'\n')
}

fn verify_contents(
    contents: &[u8],
    hostname: &KnownHostname,
    offered: &PublicKey,
    info: HostKeyInfo,
) -> Result<HostKeyVerification, KnownHostsError> {
    let mut trusted = false;
    let mut expected = None;
    let mut expected_matches_algorithm = false;
    let mut records = Vec::new();
    for (index, line) in lines(contents).enumerate() {
        let Some(entry) = MatchingEntry::new(line, index, hostname) else {
            continue;
        };
        if entry.marker == Some(b"@cert-authority") {
            continue;
        }
        let (key_line_type, key_base64, key) = entry.key()?;
        let same_key = key.key_data() == offered.key_data();
        match entry.marker {
            Some(b"@revoked") if same_key => {
                return Err(KnownHostsError::Revoked(info.fingerprint));
            }
            Some(b"@revoked") => {}
            None if same_key => trusted = true,
            None => {
                records.push(line.trim_ascii_end());
                let matches_algorithm = key.algorithm() == offered.algorithm();
                if expected.is_none() || (matches_algorithm && !expected_matches_algorithm) {
                    expected = Some(HostKeyInfo::new(&key, key_line_type, key_base64));
                    expected_matches_algorithm = matches_algorithm;
                }
            }
            Some(_) => return Err(KnownHostsError::InvalidEntry(entry.line_number)),
        }
    }

    if trusted {
        Ok(HostKeyVerification::Trusted)
    } else if let Some(expected) = expected {
        Ok(HostKeyVerification::Changed {
            expected,
            expected_state: KnownHostKeyState {
                hostname: hostname.clone(),
                offered_fingerprint: info.fingerprint.clone(),
                records: records.into_iter().map(<[u8]>::to_vec).collect(),
            },
            actual: info,
        })
    } else {
        Ok(HostKeyVerification::Unknown(info))
    }
}

fn parse_key(key_line_type: &str, key_base64: &str) -> Result<PublicKey, KnownHostsError> {
    if key_line_type.is_empty()
        || key_base64.is_empty()
        || key_line_type
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
        || key_base64
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(KnownHostsError::InvalidKey);
    }
    PublicKey::from_openssh(&format!("{key_line_type} {key_base64}"))
        .map_err(|_| KnownHostsError::InvalidKey)
}

fn fingerprint(key: &PublicKey) -> String {
    key.fingerprint(HashAlg::Sha256).to_string()
}

#[cfg(test)]
mod tests {
    use std::{sync::Barrier, thread};

    use russh::keys::ssh_key::PrivateKey;
    use tempfile::TempDir;

    use super::*;

    const KEY_TYPE: &str = "ssh-ed25519";
    const KEY: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ";
    const OTHER_KEY: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIA6rWI3G1sz07DnfFlrouTcysQlj2P+jpNSOEWD9OJ3X";
    const HOST: &str = "edge.example";
    const HASHED_HOST: &str = "|1|AAECAwQFBgcICQoLDA0ODxAREhM=|TeLERw9+JoaAXQ6/H+x8+bir/yU=";
    const HASHED_HOST_22: &str = "|1|AAECAwQFBgcICQoLDA0ODxAREhM=|U5klkwYM4A49DQZDtXaVlzB0fvw=";
    const HASHED_HOST_2222: &str = "|1|AAECAwQFBgcICQoLDA0ODxAREhM=|rRZwA0VUMTh3aSrUWiPdEFrs2NY=";

    struct TestDirectory(TempDir);

    impl TestDirectory {
        fn new() -> Self {
            Self(tempfile::tempdir().unwrap())
        }

        fn store(&self) -> KnownHostsStore {
            KnownHostsStore::with_path(self.0.path().join("known_hosts"))
        }
    }

    #[test]
    fn unknown_key_can_be_trusted_and_is_persisted_once() {
        let directory = TestDirectory::new();
        let store = directory.store();
        let verify = || store.verify_host_key("example.org", 2222, KEY_TYPE, KEY);
        let HostKeyVerification::Unknown(info) = verify().unwrap() else {
            panic!("expected unknown key")
        };
        assert_eq!(info.algorithm, "ED25519");
        let raw_key =
            base64::Engine::decode(&base64::engine::general_purpose::STANDARD, KEY).unwrap();
        let digest = <sha2::Sha256 as sha2::Digest>::digest(raw_key);
        let expected =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD_NO_PAD, digest);
        assert_eq!(info.fingerprint, format!("SHA256:{expected}"));

        for host in ["Example.org", "example.org"] {
            store.trust_host_key(host, 2222, KEY_TYPE, KEY).unwrap();
        }
        assert_eq!(
            fs::read_to_string(store.path()).unwrap(),
            format!("[example.org]:2222 {KEY_TYPE} {KEY}\n")
        );
        assert_eq!(
            directory
                .store()
                .verify_host_key("example.org", 2222, KEY_TYPE, KEY)
                .unwrap(),
            HostKeyVerification::Trusted
        );
        assert!(matches!(
            store
                .verify_host_key("example.org", 22, KEY_TYPE, KEY)
                .unwrap(),
            HostKeyVerification::Unknown(_)
        ));
    }

    #[test]
    fn detects_changed_key_and_requires_an_explicit_replacement() {
        let directory = TestDirectory::new();
        let store = directory.store();
        store
            .trust_host_key("example.org", 22, KEY_TYPE, KEY)
            .unwrap();
        let before = fs::read(store.path()).unwrap();
        let verification = store
            .verify_host_key("example.org", 22, KEY_TYPE, OTHER_KEY)
            .unwrap();
        let HostKeyVerification::Changed {
            expected, actual, ..
        } = verification
        else {
            panic!("expected changed key");
        };
        assert_eq!(
            expected.fingerprint,
            fingerprint(&parse_key(KEY_TYPE, KEY).unwrap())
        );
        assert_ne!(expected.fingerprint, actual.fingerprint);
        assert!(matches!(
            store.trust_host_key("example.org", 22, KEY_TYPE, OTHER_KEY),
            Err(KnownHostsError::Changed { .. })
        ));
        assert_eq!(fs::read(store.path()).unwrap(), before);
    }

    #[test]
    fn parses_aliases_ports_patterns_and_comments() {
        let directory = TestDirectory::new();
        let store = directory.store();
        fs::write(store.path(), format!(
            "# host lookup\n \t\n example.org,192.0.2.2,[::1]:2222\t{KEY_TYPE}\t{KEY} test key\n*.lab.example,!private.lab.example {KEY_TYPE} {OTHER_KEY}"
        )).unwrap();
        for (host, port) in [("example.org", 22), ("192.0.2.2", 22), ("::1", 2222)] {
            assert_eq!(
                store.verify_host_key(host, port, KEY_TYPE, KEY).unwrap(),
                HostKeyVerification::Trusted
            );
        }
        assert_eq!(
            store
                .verify_host_key("db.lab.example", 22, KEY_TYPE, OTHER_KEY)
                .unwrap(),
            HostKeyVerification::Trusted
        );
        assert!(matches!(
            store
                .verify_host_key("private.lab.example", 22, KEY_TYPE, OTHER_KEY)
                .unwrap(),
            HostKeyVerification::Unknown(_)
        ));
        store
            .trust_host_key("new.example", 22, KEY_TYPE, KEY)
            .unwrap();
        assert!(
            fs::read_to_string(store.path())
                .unwrap()
                .ends_with(&format!("{OTHER_KEY}\nnew.example {KEY_TYPE} {KEY}\n"))
        );
    }

    #[test]
    fn key_algorithms_use_the_same_endpoint_rules_and_skip_markers() {
        let directory = TestDirectory::new();
        let store = directory.store();
        assert!(
            store
                .known_key_algorithms("example.org", 22)
                .unwrap()
                .is_empty()
        );
        fs::write(
            store.path(),
            format!(
                "example.org,[example.org]:2222 {KEY_TYPE} {KEY}\n\
                 *.org,!excluded.org {KEY_TYPE} {OTHER_KEY}\n\
                 @cert-authority markers.test {KEY_TYPE} {KEY}\n\
                 @revoked markers.test {KEY_TYPE} {OTHER_KEY}\n"
            ),
        )
        .unwrap();

        for port in [22, 2222] {
            assert_eq!(
                store.known_key_algorithms("Example.org", port).unwrap(),
                vec![Algorithm::Ed25519]
            );
        }
        for (host, port) in [
            ("example.org", 2223),
            ("excluded.org", 22),
            ("markers.test", 22),
        ] {
            assert!(store.known_key_algorithms(host, port).unwrap().is_empty());
        }
    }

    #[test]
    fn certificate_authority_neither_trusts_nor_conflicts_with_plain_keys() {
        let directory = TestDirectory::new();
        let store = directory.store();
        fs::write(
            store.path(),
            format!("@cert-authority example.org {KEY_TYPE} {KEY}\n"),
        )
        .unwrap();

        for offered in [KEY, OTHER_KEY] {
            assert!(matches!(
                store
                    .verify_host_key("example.org", 22, KEY_TYPE, offered)
                    .unwrap(),
                HostKeyVerification::Unknown(_)
            ));
        }
    }

    #[test]
    fn revocation_overrides_plain_trust_and_input_cannot_add_extra_lines() {
        let directory = TestDirectory::new();
        let store = directory.store();
        fs::write(
            store.path(),
            format!("example.org {KEY_TYPE} {KEY}\n@revoked example.org {KEY_TYPE} {KEY}\n"),
        )
        .unwrap();
        assert!(matches!(
            store.verify_host_key("example.org", 22, KEY_TYPE, KEY),
            Err(KnownHostsError::Revoked(_))
        ));
        let before = fs::read(store.path()).unwrap();
        assert!(
            store
                .trust_host_key("new.example,other.example", 22, KEY_TYPE, KEY)
                .is_err()
        );
        assert!(
            store
                .trust_host_key(
                    "new.example",
                    22,
                    KEY_TYPE,
                    &format!("{KEY}\nother.example")
                )
                .is_err()
        );
        assert_eq!(fs::read(store.path()).unwrap(), before);
    }

    #[test]
    fn hashed_lookup_matches_both_default_port_spellings_and_explicit_nondefault_port() {
        let directory = TestDirectory::new();
        let store = directory.store();
        for (entry, port, different_port) in [
            (HASHED_HOST, 22, 2222),
            (HASHED_HOST_22, 22, 2222),
            (HASHED_HOST_2222, 2222, 22),
        ] {
            fs::write(store.path(), format!("{entry} {KEY_TYPE} {KEY}\n")).unwrap();
            assert_eq!(
                store
                    .verify_host_key("Edge.Example", port, KEY_TYPE, KEY)
                    .unwrap(),
                HostKeyVerification::Trusted
            );
            assert_eq!(
                store.known_key_algorithms(HOST, port).unwrap(),
                [Algorithm::Ed25519]
            );
            for (host, port) in [(HOST, different_port), ("backup.example", port)] {
                assert!(matches!(
                    store.verify_host_key(host, port, KEY_TYPE, KEY).unwrap(),
                    HostKeyVerification::Unknown(_)
                ));
                assert!(store.known_key_algorithms(host, port).unwrap().is_empty());
            }
        }
    }

    #[test]
    fn malformed_hashed_endpoints_are_ignored_even_when_their_key_fields_are_missing() {
        let directory = TestDirectory::new();
        let store = directory.store();
        let file = format!(
            "|1|\n|1|%%|%%\n|1|AAE=|TeLERw9+JoaAXQ6/H+x8+bir/yU=\n\
             {HASHED_HOST}extra\n{HASHED_HOST}|\n{HASHED_HOST},backup.example\n\
             {}\n{}\n{}\n",
            &HASHED_HOST[..HASHED_HOST.len() - 1],
            HASHED_HOST.replacen("|1|", "|2|", 1),
            HASHED_HOST.replace('+', "%"),
        );
        fs::write(store.path(), file).unwrap();
        for host in [HOST, "backup.example"] {
            assert!(matches!(
                store.verify_host_key(host, 22, KEY_TYPE, KEY).unwrap(),
                HostKeyVerification::Unknown(_)
            ));
            assert!(store.known_key_algorithms(host, 22).unwrap().is_empty());
        }
    }

    #[test]
    fn hashed_revocation_overrides_plaintext_trust() {
        let directory = TestDirectory::new();
        let store = directory.store();
        fs::write(
            store.path(),
            format!("{HOST} {KEY_TYPE} {KEY}\n@revoked {HASHED_HOST_22} {KEY_TYPE} {KEY}\n"),
        )
        .unwrap();
        assert!(matches!(
            store.verify_host_key(HOST, 22, KEY_TYPE, KEY),
            Err(KnownHostsError::Revoked(_))
        ));
        assert!(matches!(
            store.verify_host_key(HOST, 2222, KEY_TYPE, KEY).unwrap(),
            HostKeyVerification::Unknown(_)
        ));
    }

    #[test]
    fn replacement_removes_exact_and_hashed_conflicts_preserving_other_algorithms_and_markers() {
        let directory = TestDirectory::new();
        let store = directory.store();
        let ecdsa = ecdsa_fixture();
        let mut retained = b"# untouched comment with non-UTF-8 byte \xff\r\n".to_vec();
        retained.extend_from_slice(
            format!(
                "{HOST} {ecdsa}\r\n\
                 @revoked {HOST} {KEY_TYPE} {KEY}\n\
                 @cert-authority {HOST} {KEY_TYPE} {KEY}\n\
                 backup.example {KEY_TYPE} {KEY}\n\
                 {HASHED_HOST_2222} {KEY_TYPE} {KEY}\n"
            )
            .as_bytes(),
        );
        let mut original = retained.clone();
        original.extend_from_slice(
            format!("{HOST} {KEY_TYPE} {KEY}\r\n{HASHED_HOST} {KEY_TYPE} {KEY}\n").as_bytes(),
        );
        fs::write(store.path(), original).unwrap();
        let HostKeyVerification::Changed {
            expected,
            expected_state,
            ..
        } = store
            .verify_host_key(HOST, 22, KEY_TYPE, OTHER_KEY)
            .unwrap()
        else {
            panic!("expected changed key");
        };
        assert_eq!(expected.algorithm, "ED25519");
        store
            .replace_host_key(HOST, 22, KEY_TYPE, OTHER_KEY, &expected_state)
            .unwrap();

        retained.extend_from_slice(format!("{HOST} {KEY_TYPE} {OTHER_KEY}\n").as_bytes());
        assert_eq!(fs::read(store.path()).unwrap(), retained);
        assert_eq!(
            directory
                .store()
                .verify_host_key(HOST, 22, KEY_TYPE, OTHER_KEY)
                .unwrap(),
            HostKeyVerification::Trusted
        );
        assert!(matches!(
            store.verify_host_key(HOST, 22, KEY_TYPE, KEY),
            Err(KnownHostsError::Revoked(_))
        ));
    }

    #[test]
    fn replacement_adds_unseen_algorithm_alongside_previous_key() {
        let directory = TestDirectory::new();
        let store = directory.store();
        let original = format!("{HOST} {KEY_TYPE} {KEY}\n");
        fs::write(store.path(), &original).unwrap();
        let ecdsa = ecdsa_fixture();
        let (key_type, key) = ecdsa.split_once(' ').unwrap();

        let HostKeyVerification::Changed {
            expected,
            actual,
            expected_state,
        } = store.verify_host_key(HOST, 22, key_type, key).unwrap()
        else {
            panic!("expected changed key");
        };
        assert_eq!(expected.algorithm, "ED25519");
        assert_eq!(actual.algorithm, "ECDSA nistp256");
        store
            .replace_host_key(HOST, 22, key_type, key, &expected_state)
            .unwrap();

        assert_eq!(
            fs::read_to_string(store.path()).unwrap(),
            format!("{original}{HOST} {ecdsa}\n")
        );
        for (key_type, key) in [(KEY_TYPE, KEY), (key_type, key)] {
            assert_eq!(
                store.verify_host_key(HOST, 22, key_type, key).unwrap(),
                HostKeyVerification::Trusted
            );
        }
    }

    #[test]
    fn replacement_keeps_other_aliases_and_excludes_both_default_port_spellings_from_wildcards() {
        let directory = TestDirectory::new();
        let store = directory.store();
        fs::write(
            store.path(),
            format!(
                " \t{HOST},[{HOST}]:22,backup.test,[{HOST}]:2222\t{KEY_TYPE}\t{KEY} alias\r\n\
                 [*.example]:22,*.example,!private.example {KEY_TYPE} {KEY} pattern\n"
            ),
        )
        .unwrap();
        let state = replacement_state(&store, 22, KEY_TYPE, OTHER_KEY);
        store
            .replace_host_key(HOST, 22, KEY_TYPE, OTHER_KEY, &state)
            .unwrap();
        assert_eq!(
            fs::read_to_string(store.path()).unwrap(),
            format!(
                " \tbackup.test,[{HOST}]:2222\t{KEY_TYPE}\t{KEY} alias\r\n\
                 [*.example]:22,*.example,!private.example,!{HOST},![{HOST}]:22 {KEY_TYPE} {KEY} pattern\n\
                 {HOST} {KEY_TYPE} {OTHER_KEY}\n"
            )
        );
        for (host, port) in [("backup.test", 22), (HOST, 2222), ("other.example", 22)] {
            assert_eq!(
                store.verify_host_key(host, port, KEY_TYPE, KEY).unwrap(),
                HostKeyVerification::Trusted
            );
        }
        assert!(matches!(
            store.verify_host_key(HOST, 22, KEY_TYPE, KEY).unwrap(),
            HostKeyVerification::Changed { .. }
        ));
        assert!(matches!(
            store
                .verify_host_key("private.example", 22, KEY_TYPE, KEY)
                .unwrap(),
            HostKeyVerification::Unknown(_)
        ));
    }

    #[test]
    fn replacement_excludes_only_the_target_port_from_a_wildcard() {
        let directory = TestDirectory::new();
        let store = directory.store();
        fs::write(store.path(), format!("[*.example]:* {KEY_TYPE} {KEY}\n")).unwrap();
        let state = replacement_state(&store, 2222, KEY_TYPE, OTHER_KEY);
        store
            .replace_host_key(HOST, 2222, KEY_TYPE, OTHER_KEY, &state)
            .unwrap();
        assert_eq!(
            fs::read_to_string(store.path()).unwrap(),
            format!(
                "[*.example]:*,![{HOST}]:2222 {KEY_TYPE} {KEY}\n[{HOST}]:2222 {KEY_TYPE} {OTHER_KEY}\n"
            )
        );
        for (host, port) in [(HOST, 22), (HOST, 2223), ("backup.example", 2222)] {
            assert_eq!(
                store.verify_host_key(host, port, KEY_TYPE, KEY).unwrap(),
                HostKeyVerification::Trusted
            );
        }
    }

    #[test]
    fn only_one_of_two_concurrent_replacements_can_commit() {
        let directory = TestDirectory::new();
        let store = directory.store();
        store.trust_host_key(HOST, 22, KEY_TYPE, KEY).unwrap();
        let state = replacement_state(&store, 22, KEY_TYPE, OTHER_KEY);
        let start = Barrier::new(2);
        let replace = || {
            start.wait();
            store.replace_host_key(HOST, 22, KEY_TYPE, OTHER_KEY, &state)
        };
        let results = thread::scope(|scope| {
            let other = scope.spawn(replace);
            [replace(), other.join().unwrap()]
        });
        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|result| matches!(result, Err(KnownHostsError::StaleReplacement)))
                .count(),
            1
        );
        assert_eq!(
            fs::read_to_string(store.path()).unwrap(),
            format!("{HOST} {KEY_TYPE} {OTHER_KEY}\n")
        );
    }

    #[test]
    fn stale_replacement_checks_all_endpoint_records_even_if_first_fingerprint_is_unchanged() {
        let directory = TestDirectory::new();
        let store = directory.store();
        let first = format!("{HOST} {KEY_TYPE} {KEY}\n");
        fs::write(store.path(), &first).unwrap();
        let state = replacement_state(&store, 22, KEY_TYPE, OTHER_KEY);
        let changed = format!("{first}{HOST},backup.example {KEY_TYPE} {KEY}\n");
        fs::write(store.path(), &changed).unwrap();
        assert!(matches!(
            store.replace_host_key(HOST, 22, KEY_TYPE, OTHER_KEY, &state),
            Err(KnownHostsError::StaleReplacement)
        ));
        assert_eq!(fs::read_to_string(store.path()).unwrap(), changed);
    }

    #[test]
    fn replacement_preserves_unrelated_records_written_while_confirmation_is_pending() {
        let directory = TestDirectory::new();
        let store = directory.store();
        fs::write(store.path(), format!("{HOST} {KEY_TYPE} {KEY}")).unwrap();
        let state = replacement_state(&store, 22, KEY_TYPE, OTHER_KEY);
        store
            .trust_host_key("backup.example", 22, KEY_TYPE, KEY)
            .unwrap();
        store
            .replace_host_key(HOST, 22, KEY_TYPE, OTHER_KEY, &state)
            .unwrap();
        assert_eq!(
            fs::read_to_string(store.path()).unwrap(),
            format!("backup.example {KEY_TYPE} {KEY}\n{HOST} {KEY_TYPE} {OTHER_KEY}\n")
        );
    }

    #[cfg(windows)]
    #[test]
    fn atomic_replacement_failure_leaves_original_bytes_and_cleans_up_temporary_file() {
        use std::os::windows::fs::OpenOptionsExt;

        let directory = TestDirectory::new();
        let store = directory.store();
        let original = format!("{HOST} {KEY_TYPE} {KEY}\n");
        fs::write(store.path(), &original).unwrap();
        let state = replacement_state(&store, 22, KEY_TYPE, OTHER_KEY);
        let before = fs::read(store.path()).unwrap();
        // Allow the locked re-read but prevent replacing the existing file.
        let share_read_write = 0x1 | 0x2;
        let held = OpenOptions::new()
            .read(true)
            .share_mode(share_read_write)
            .open(store.path())
            .unwrap();
        assert!(matches!(
            store.replace_host_key(HOST, 22, KEY_TYPE, OTHER_KEY, &state),
            Err(KnownHostsError::Io(_))
        ));
        assert_eq!(fs::read(store.path()).unwrap(), before);
        assert_eq!(fs::read_dir(directory.0.path()).unwrap().count(), 2);
        drop(held);

        store
            .replace_host_key(HOST, 22, KEY_TYPE, OTHER_KEY, &state)
            .unwrap();
        assert_eq!(
            fs::read_to_string(store.path()).unwrap(),
            format!("{HOST} {KEY_TYPE} {OTHER_KEY}\n")
        );
        assert_eq!(fs::read_dir(directory.0.path()).unwrap().count(), 2);
    }

    fn replacement_state(
        store: &KnownHostsStore,
        port: u16,
        key_type: &str,
        key: &str,
    ) -> KnownHostKeyState {
        let HostKeyVerification::Changed { expected_state, .. } =
            store.verify_host_key(HOST, port, key_type, key).unwrap()
        else {
            panic!("expected changed key");
        };
        expected_state
    }

    fn ecdsa_fixture() -> String {
        let key =
            PrivateKey::from_openssh(include_str!("fixtures/ecdsa-256-test-host-key")).unwrap();
        let openssh = key.public_key().to_openssh().unwrap();
        openssh
            .split_ascii_whitespace()
            .take(2)
            .collect::<Vec<_>>()
            .join(" ")
    }
}
