use std::{env, net::Ipv6Addr};

use crate::ConfigError;
use crate::ConfigError::InvalidQuickConnect;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuickConnectTarget {
    pub host: String,
    pub port: u16,
    pub username: String,
}

/// Parse a Quick Connect destination, optionally prefixed by `ssh`.
pub fn parse_quick_connect(input: &str) -> Result<QuickConnectTarget, ConfigError> {
    let mut tokens = input.split_whitespace().peekable();
    let Some(first) = tokens.next() else {
        return Err(InvalidQuickConnect("enter a hostname"));
    };
    let mut destination = (first != "ssh" || tokens.peek().is_none()).then_some(first);
    let mut option_port = None;

    while let Some(token) = tokens.next() {
        if token == "-p" {
            if option_port.is_some() {
                return Err(InvalidQuickConnect("specify the port only once"));
            }
            let port = tokens
                .next()
                .ok_or(InvalidQuickConnect("-p needs a port"))?;
            option_port = Some(parse_port(port)?);
        } else if token.starts_with('-') {
            return Err(InvalidQuickConnect("only the -p option is supported"));
        } else if destination.replace(token).is_some() {
            return Err(InvalidQuickConnect("enter a single destination"));
        }
    }

    let destination = destination.ok_or(InvalidQuickConnect("enter a hostname"))?;
    let (username, address) = match destination.split_once('@') {
        Some((username, address)) if valid_username(username) => (username.into(), address),
        Some(_) => return Err(InvalidQuickConnect("enter a valid username before @")),
        None => (local_username(), destination),
    };
    let (host, inline_port) = parse_address(address)?;
    if inline_port.is_some() && option_port.is_some() {
        return Err(InvalidQuickConnect("specify the port only once"));
    }

    Ok(QuickConnectTarget {
        username,
        host: host.into(),
        port: inline_port.or(option_port).unwrap_or(22),
    })
}

fn parse_address(address: &str) -> Result<(&str, Option<u16>), ConfigError> {
    let (host, port) = if let Some(bracketed) = address.strip_prefix('[') {
        let (host, suffix) = bracketed
            .split_once(']')
            .ok_or(InvalidQuickConnect("close the IPv6 address with ]"))?;
        if !is_ipv6(host) {
            return Err(InvalidQuickConnect("enter a valid IPv6 address"));
        }
        let port = if suffix.is_empty() {
            None
        } else {
            let port = suffix
                .strip_prefix(':')
                .ok_or(InvalidQuickConnect("use :port after the IPv6 address"))?;
            Some(parse_port(port)?)
        };
        (host, port)
    } else if is_ipv6(address) {
        (address, None)
    } else if let Some((host, port)) = address.split_once(':') {
        (host, Some(parse_port(port)?))
    } else {
        (address, None)
    };

    if host.is_empty()
        || host.starts_with(['-', '.', '@'])
        || host
            .chars()
            .any(|ch| !ch.is_alphanumeric() && !matches!(ch, '.' | '-' | '_' | ':' | '%'))
    {
        return Err(InvalidQuickConnect("enter a valid hostname or IP address"));
    }
    Ok((host, port))
}

fn is_ipv6(host: &str) -> bool {
    let address = match host.split_once('%') {
        Some((address, zone)) if !zone.is_empty() && !zone.contains('%') => address,
        Some(_) => return false,
        None => host,
    };
    address.parse::<Ipv6Addr>().is_ok()
}

fn parse_port(port: &str) -> Result<u16, ConfigError> {
    if port.bytes().all(|byte| byte.is_ascii_digit())
        && let Ok(port) = port.parse::<u16>()
        && port != 0
    {
        return Ok(port);
    }
    Err(InvalidQuickConnect("the port must be between 1 and 65535"))
}

fn valid_username(username: &str) -> bool {
    // A gateway can route a login using slash-separated user, server and account names.
    username.split('/').all(|part| !part.is_empty())
        && !username
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || matches!(ch, '@' | ':'))
}

pub(crate) fn local_username() -> String {
    let variables = if cfg!(windows) {
        &["USERNAME"][..]
    } else {
        &["USER", "LOGNAME"][..]
    };
    variables
        .iter()
        .filter_map(|name| env::var(name).ok())
        .find(|name| valid_username(name))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_supported_quick_connect_forms() {
        for (input, port) in [
            ("user@host", 22),
            ("user@host:2222", 2222),
            (" ssh user@host -p 2222 ", 2222),
            ("ssh -p 2222 user@host", 2222),
            ("user@host -p 2222", 2222),
        ] {
            let target = parse_quick_connect(input).unwrap();
            assert_eq!(target.username, "user");
            assert_eq!(target.host, "host");
            assert_eq!(target.port, port);
        }
        assert_eq!(
            parse_quick_connect("host").unwrap(),
            QuickConnectTarget {
                host: "host".into(),
                port: 22,
                username: local_username(),
            }
        );
    }

    #[test]
    fn preserves_gateway_login_names() {
        for (input, username, host, port) in [
            (
                "user/server/account@bastion",
                "user/server/account",
                "bastion",
                22,
            ),
            (
                "user/server/account@bastion:2222",
                "user/server/account",
                "bastion",
                2222,
            ),
            (
                "ssh user/10.0.0.1/root@bastion -p 2222",
                "user/10.0.0.1/root",
                "bastion",
                2222,
            ),
            (
                "user/server/account@[2001:db8::1]:2200",
                "user/server/account",
                "2001:db8::1",
                2200,
            ),
        ] {
            let target = parse_quick_connect(input).unwrap();
            assert_eq!(target.username, username);
            assert_eq!(target.host, host);
            assert_eq!(target.port, port);
        }
    }

    #[test]
    fn accepts_ipv6_destinations() {
        let target = parse_quick_connect("root@[2001:db8::1]:2200").unwrap();
        assert_eq!(target.host, "2001:db8::1");
        assert_eq!(target.port, 2200);
        assert_eq!(parse_quick_connect("::1").unwrap().port, 22);
    }

    #[test]
    fn rejects_invalid_or_ambiguous_targets() {
        for input in [
            "",
            "@host",
            "/user@host",
            "user/@host",
            "user//server@host",
            "user/name:pass@host",
            "user/a b@host",
            "user/a\u{7f}b@host",
            "user/a@b@host",
            "ssh://user@host",
            "user@",
            "user@host@other",
            "user@host:",
            "host:0",
            "host:65536",
            "host:+22",
            "ssh host -p",
            "host:22 -p 22",
            "host -p 22 -p 23",
            "ssh host pwd",
            "ssh host -J jump",
            "[::1",
            "ssh -p 22 -other",
            "host\0name",
            "ssh://host",
        ] {
            assert!(parse_quick_connect(input).is_err(), "{input:?}");
        }
    }
}
