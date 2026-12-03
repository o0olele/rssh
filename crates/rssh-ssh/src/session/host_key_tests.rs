use std::fs;

use russh::keys::ssh_key::{EcdsaCurve, PrivateKey};
use russh::keys::{Algorithm, HashAlg};
use russh::{Preferred, server};

use super::tests::{
    LOOPBACK, TestAuth, TestServer, expect_host_key, expect_phase, next_event, test_key,
};
use super::*;

#[test]
fn host_key_preference_preserves_allowed_algorithms_and_stable_order() {
    let p256 = Algorithm::Ecdsa {
        curve: EcdsaCurve::NistP256,
    };
    let p384 = Algorithm::Ecdsa {
        curve: EcdsaCurve::NistP384,
    };
    let rsa256 = Algorithm::Rsa {
        hash: Some(HashAlg::Sha256),
    };
    let rsa512 = Algorithm::Rsa {
        hash: Some(HashAlg::Sha512),
    };
    let mut preferred = Preferred {
        key: vec![
            Algorithm::Ed25519,
            rsa256.clone(),
            p256.clone(),
            p384.clone(),
            rsa512.clone(),
        ]
        .into(),
        ..Preferred::default()
    };
    prioritize_known_host_keys(
        &mut preferred,
        &[p384.clone(), Algorithm::Rsa { hash: None }],
    );
    assert_eq!(
        preferred.key.as_ref(),
        [rsa256, p384, rsa512, Algorithm::Ed25519, p256]
    );
}

#[tokio::test]
async fn host_key_negotiation_prefers_known_rsa_when_ed25519_is_also_offered() {
    // The fixture keys are used only by the local test server.
    let known =
        PrivateKey::from_openssh(include_str!("../fixtures/rsa-2048-test-host-key")).unwrap();
    assert_eq!(known.algorithm().as_str(), "ssh-rsa");
    connect_using_known_host_key(
        known,
        vec![test_key(7)],
        Preferred {
            key: vec![
                Algorithm::Ed25519,
                Algorithm::Rsa {
                    hash: Some(HashAlg::Sha512),
                },
            ]
            .into(),
            ..Preferred::default()
        },
    )
    .await;
}

#[tokio::test]
async fn host_key_negotiation_prefers_exact_known_ecdsa_curve() {
    let known =
        PrivateKey::from_openssh(include_str!("../fixtures/ecdsa-384-test-host-key")).unwrap();
    let other_curve =
        PrivateKey::from_openssh(include_str!("../fixtures/ecdsa-256-test-host-key")).unwrap();
    connect_using_known_host_key(known, vec![test_key(7), other_curve], Preferred::default()).await;
}

#[tokio::test]
async fn changed_host_key_rejects_abort_dropped_response_and_first_use_trust() {
    let server = start_changed_host_key_server().await;
    let before = fs::read(&server.known_hosts_path).unwrap();
    for decision in [
        Some(HostKeyDecision::Reject),
        None,
        Some(HostKeyDecision::AcceptAndTrust),
    ] {
        let session = server.connect(ResolvedAuth::Password("test password".into()));
        let challenge = expect_changed_host_key(&session).await;
        assert_eq!(challenge.host, LOOPBACK);
        assert_eq!(challenge.port, server.port);
        assert!(!server.password_requested());
        match decision {
            Some(decision) => challenge.responder.send(decision).unwrap(),
            None => drop(challenge),
        }
        expect_host_key_failure(&session, "host key changed").await;
        assert!(!server.password_requested());
        assert_eq!(fs::read(&server.known_hosts_path).unwrap(), before);
    }
}

#[tokio::test]
async fn changed_host_key_accept_once_authenticates_without_persisting() {
    let server = start_changed_host_key_server().await;
    let before = fs::read(&server.known_hosts_path).unwrap();
    let session = server.connect(ResolvedAuth::Password("test password".into()));
    expect_changed_host_key(&session)
        .await
        .responder
        .send(HostKeyDecision::AcceptOnce)
        .unwrap();
    expect_connected(&session).await;
    assert!(server.password_requested());
    assert_eq!(fs::read(&server.known_hosts_path).unwrap(), before);
    disconnect(&session).await;

    let reconnect = server.connect(ResolvedAuth::Password("test password".into()));
    drop(expect_changed_host_key(&reconnect).await);
    expect_host_key_failure(&reconnect, "host key changed").await;
}

#[tokio::test]
async fn changed_host_key_replace_and_trust_persists_before_authentication() {
    let server = start_changed_host_key_server().await;
    let session = server.connect(ResolvedAuth::Password("test password".into()));
    expect_changed_host_key(&session)
        .await
        .responder
        .send(HostKeyDecision::ReplaceAndTrust)
        .unwrap();
    expect_phase(&session, ConnectionPhase::Authenticating).await;
    let offered = test_key(7).public_key_base64();
    let persisted = fs::read_to_string(&server.known_hosts_path).unwrap();
    assert!(persisted.contains(&format!(
        "[{LOOPBACK}]:{} ssh-ed25519 {offered}",
        server.port
    )));
    assert!(!persisted.contains(&test_key(8).public_key_base64()));
    assert_eq!(
        KnownHostsStore::with_path(server.known_hosts_path.clone())
            .verify_host_key(LOOPBACK, server.port, "ssh-ed25519", &offered)
            .unwrap(),
        HostKeyVerification::Trusted
    );
    expect_phase(&session, ConnectionPhase::OpeningPty).await;
    expect_phase(&session, ConnectionPhase::Connected).await;
    assert!(server.password_requested());
    disconnect(&session).await;

    let reconnect = server.connect(ResolvedAuth::Password("test password".into()));
    for phase in [
        ConnectionPhase::ConnectingTcp,
        ConnectionPhase::Handshaking,
        ConnectionPhase::VerifyingHostKey,
    ] {
        expect_phase(&reconnect, phase).await;
    }
    expect_connected(&reconnect).await;
    disconnect(&reconnect).await;
}

#[tokio::test]
async fn changed_host_key_cannot_overwrite_a_newer_record() {
    let server = start_changed_host_key_server().await;
    let session = server.connect(ResolvedAuth::Password("test password".into()));
    let challenge = expect_changed_host_key(&session).await;
    let newer = format!(
        "[{LOOPBACK}]:{} ssh-ed25519 {}\n",
        server.port,
        test_key(9).public_key_base64()
    );
    fs::write(&server.known_hosts_path, &newer).unwrap();
    challenge
        .responder
        .send(HostKeyDecision::ReplaceAndTrust)
        .unwrap();
    expect_host_key_failure(
        &session,
        "known_hosts changed while the SSH host key replacement was pending",
    )
    .await;
    assert!(!server.password_requested());
    assert_eq!(fs::read_to_string(&server.known_hosts_path).unwrap(), newer);
}

#[tokio::test]
async fn revoked_host_key_rejects_without_challenging_or_authenticating() {
    let server = start_changed_host_key_server().await;
    let offered = test_key(7).public_key_base64();
    let contents = format!(
        "[{LOOPBACK}]:{0} ssh-ed25519 {offered}\n@revoked [{LOOPBACK}]:{0} ssh-ed25519 {offered}\n",
        server.port,
    );
    fs::write(&server.known_hosts_path, &contents).unwrap();
    let session = server.connect(ResolvedAuth::Password("test password".into()));
    for phase in [
        ConnectionPhase::ConnectingTcp,
        ConnectionPhase::Handshaking,
        ConnectionPhase::VerifyingHostKey,
    ] {
        expect_phase(&session, phase).await;
    }
    expect_host_key_failure(&session, "host key is revoked").await;
    assert!(!server.password_requested());
    assert_eq!(
        fs::read_to_string(&server.known_hosts_path).unwrap(),
        contents
    );
}

#[tokio::test]
async fn accept_once_rejects_a_host_key_revoked_while_the_prompt_is_open() {
    for is_changed in [false, true] {
        let server = if is_changed {
            start_changed_host_key_server().await
        } else {
            TestServer::start().await
        };
        let session = server.connect(ResolvedAuth::Password("test password".into()));
        let challenge = expect_host_key(&session).await;
        assert_eq!(challenge.is_changed, is_changed);

        let mut contents = if is_changed {
            fs::read_to_string(&server.known_hosts_path).unwrap()
        } else {
            String::new()
        };
        contents.push_str(&format!(
            "@revoked [{LOOPBACK}]:{} ssh-ed25519 {}\n",
            server.port,
            test_key(7).public_key_base64()
        ));
        fs::write(&server.known_hosts_path, &contents).unwrap();
        challenge
            .responder
            .send(HostKeyDecision::AcceptOnce)
            .unwrap();

        expect_host_key_failure(&session, "host key is revoked").await;
        assert!(!server.password_requested());
        assert_eq!(
            fs::read_to_string(&server.known_hosts_path).unwrap(),
            contents
        );
    }
}

async fn start_changed_host_key_server() -> TestServer {
    let server = TestServer::start().await;
    KnownHostsStore::with_path(server.known_hosts_path.clone())
        .trust_host_key(
            LOOPBACK,
            server.port,
            "ssh-ed25519",
            &test_key(8).public_key_base64(),
        )
        .unwrap();
    server
}

async fn expect_changed_host_key(session: &SshSessionHandle) -> HostKeyChallenge {
    let challenge = expect_host_key(session).await;
    assert!(challenge.is_changed);
    assert_eq!(challenge.expected_algorithm.as_deref(), Some("ED25519"));
    let expected = test_key(8)
        .public_key()
        .fingerprint(HashAlg::Sha256)
        .to_string();
    assert_eq!(
        challenge.expected_fingerprint.as_deref(),
        Some(expected.as_str())
    );
    assert_eq!(challenge.info.algorithm, "ED25519");
    assert_eq!(
        challenge.info.fingerprint,
        test_key(7)
            .public_key()
            .fingerprint(HashAlg::Sha256)
            .to_string()
    );
    challenge
}

async fn expect_host_key_failure(session: &SshSessionHandle, expected_message: &str) {
    let event = next_event(session).await;
    assert!(
        matches!(&event, SshEvent::Error(error) if error.contains(expected_message)),
        "{event:?}"
    );
    expect_phase(session, ConnectionPhase::Disconnected).await;
    assert!(matches!(
        next_event(session).await,
        SshEvent::Disconnected(_)
    ));
}

async fn expect_connected(session: &SshSessionHandle) {
    for phase in [
        ConnectionPhase::Authenticating,
        ConnectionPhase::OpeningPty,
        ConnectionPhase::Connected,
    ] {
        expect_phase(session, phase).await;
    }
}

async fn disconnect(session: &SshSessionHandle) {
    session.commands.send(SshCommand::Disconnect).await.unwrap();
    expect_phase(session, ConnectionPhase::Disconnected).await;
}

async fn connect_using_known_host_key(
    known: PrivateKey,
    mut other_keys: Vec<PrivateKey>,
    preferred: Preferred,
) {
    let key_algorithm = known.algorithm();
    let key_base64 = known.public_key_base64();
    other_keys.push(known);
    let server = TestServer::start_with_auth_and_config(
        TestAuth::Direct,
        server::Config {
            keys: other_keys,
            preferred,
            auth_rejection_time: Duration::ZERO,
            ..Default::default()
        },
    )
    .await;
    KnownHostsStore::with_path(server.known_hosts_path.clone())
        .trust_host_key(LOOPBACK, server.port, key_algorithm.as_str(), &key_base64)
        .unwrap();

    let session = server.connect(ResolvedAuth::Password("test password".into()));
    for phase in [
        ConnectionPhase::ConnectingTcp,
        ConnectionPhase::Handshaking,
        ConnectionPhase::VerifyingHostKey,
        ConnectionPhase::Authenticating,
        ConnectionPhase::OpeningPty,
        ConnectionPhase::Connected,
    ] {
        expect_phase(&session, phase).await;
    }
    session.commands.send(SshCommand::Disconnect).await.unwrap();
    expect_phase(&session, ConnectionPhase::Disconnected).await;
}
