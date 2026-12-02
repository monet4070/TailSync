use super::*;
use crate::secure::{self, HandshakePurpose, PeerIdentity};
use tokio::net::{TcpListener, TcpStream};

/// True when `needle` appears inside `haystack` as an ordered
/// subsequence: every needle event must be present in the given relative
/// order, while unrelated events may appear anywhere between them.
///
/// Test-private helper for diagnostics assertions: the collector is
/// process-global, so parallel PairingManager tests can interleave
/// foreign events into the collected stream.
fn contains_ordered_subsequence(
    haystack: &[crate::diagnostics::Event],
    needle: &[crate::diagnostics::Event],
) -> bool {
    let mut rest = needle;
    for event in haystack {
        if rest.first() == Some(event) {
            rest = &rest[1..];
            if rest.is_empty() {
                return true;
            }
        }
    }
    rest.is_empty()
}

#[test]
fn code_is_six_digits_and_independent_of_key_order() {
    let hash = [0x42; 32];
    let first = [0x11; 32];
    let second = [0x22; 32];
    let forward = derive_verification_code(&hash, &first, &second).unwrap();
    let reverse = derive_verification_code(&hash, &second, &first).unwrap();

    assert_eq!(forward, reverse);
    assert_eq!(forward.len(), 6);
    assert!(forward.bytes().all(|byte| byte.is_ascii_digit()));
}

#[test]
fn invalid_inputs_are_rejected() {
    assert!(derive_verification_code(&[], &[0; 32], &[1; 32]).is_err());
    assert!(derive_verification_code(&[0; 32], &[0; 31], &[1; 32]).is_err());
}

#[tokio::test]
async fn pairing_window_defaults_closed_and_expires() {
    let manager = PairingManager::with_policy(
        Arc::new(Mutex::new(Settings::default())),
        Arc::new(DeviceIdentity::generate_for_test()),
        Duration::from_millis(25),
        5,
        false,
    );
    let mut window = manager.subscribe_window();
    assert!(!manager.status().await.pairing_enabled);

    let enabled = manager.enable().await;
    assert!(enabled.pairing_enabled);
    assert_eq!(enabled.phase, PairingPhase::Waiting);
    assert!(*window.borrow_and_update());
    tokio::time::timeout(Duration::from_secs(1), window.changed())
        .await
        .expect("pairing window did not expire")
        .expect("pairing window signal closed");
    assert!(!*window.borrow_and_update());

    let expired = manager.status().await;
    assert!(!expired.pairing_enabled);
    assert_eq!(expired.failed_attempts, 0);
    assert_eq!(expired.phase, PairingPhase::TimedOut);
}

#[tokio::test]
async fn fifth_failure_closes_pairing_window() {
    let manager = PairingManager::with_policy(
        Arc::new(Mutex::new(Settings::default())),
        Arc::new(DeviceIdentity::generate_for_test()),
        Duration::from_secs(1),
        5,
        false,
    );
    manager.enable().await;
    for attempt in 1..=5 {
        manager.record_failure(format!("failure {attempt}")).await;
    }

    let status = manager.status().await;
    assert!(!status.pairing_enabled);
    assert_eq!(status.failed_attempts, 5);
    assert_eq!(status.phase, PairingPhase::Locked);
}

#[tokio::test]
async fn session_timeouts_do_not_consume_pairing_lockout_budget() {
    let manager = PairingManager::with_policy(
        Arc::new(Mutex::new(Settings::default())),
        Arc::new(DeviceIdentity::generate_for_test()),
        Duration::from_secs(1),
        3,
        false,
    );
    manager.enable().await;

    for _ in 0..3 {
        let session_id = {
            let mut state = manager.state.lock().await;
            let (control, _receiver) = mpsc::channel(1);
            state.control = Some(control);
            state.phase = PairingPhase::Verification;
            state.session_id
        };
        manager.expire_session(session_id).await;
        let status = manager.status().await;
        assert!(status.pairing_enabled);
        assert_eq!(status.failed_attempts, 0);
        assert_eq!(status.phase, PairingPhase::Waiting);
    }

    let status = manager.status().await;
    assert!(status.pairing_enabled);
    assert_eq!(status.phase, PairingPhase::Waiting);
}

#[tokio::test]
async fn non_ban_pairing_failure_keeps_window_and_counter() {
    let manager = PairingManager::with_policy(
        Arc::new(Mutex::new(Settings::default())),
        Arc::new(DeviceIdentity::generate_for_test()),
        Duration::from_secs(1),
        2,
        false,
    );
    manager.enable().await;
    manager.record_non_ban_failure("network unavailable").await;
    let status = manager.status().await;
    assert!(status.pairing_enabled);
    assert_eq!(status.phase, PairingPhase::Waiting);
    assert_eq!(status.failed_attempts, 0);
    assert_eq!(status.error.as_deref(), Some("network unavailable"));
}

#[tokio::test]
async fn manual_failure_or_cancel_preserves_an_independently_installed_session() {
    for cancel in [false, true] {
        let server_identity = Arc::new(DeviceIdentity::generate_for_test());
        let client_identity = DeviceIdentity::generate_for_test();
        let manager = PairingManager::with_policy(
            Arc::new(Mutex::new(Settings::default())),
            server_identity.clone(),
            Duration::from_secs(120),
            5,
            false,
        );
        let id = "06c71391-d47d-4ccb-813a-f0452608e92c";
        let attempt = manager.begin_manual_handshake(Some(id)).await.unwrap();
        let (mut peer, server) = establish_in_memory_pair(&server_identity, &client_identity).await;
        manager
            .install_session(PendingPairing {
                connection: server,
                hostname: "independent-peer".into(),
                remote_public_key: client_identity.public_key().to_vec(),
                handshake_hash: vec![9; 32],
                address: "192.168.1.5".into(),
                interface: "lan".into(),
                remote_invite: None,
                direction: PairingDirection::Inbound,
            })
            .await
            .unwrap();
        if cancel {
            manager.cancel_manual_handshake(id).await.unwrap();
        } else {
            manager
                .fail_manual_handshake(
                    &attempt,
                    &PairingFailure::new(PairingFailureKind::Transport, "manual dial failed"),
                )
                .await;
        }
        let status = manager.status().await;
        assert!(status.pairing_enabled);
        assert_eq!(status.phase, PairingPhase::Verification);
        assert_eq!(status.peer.unwrap().hostname, "independent-peer");
        manager.confirm().await.unwrap();
        let frame = tokio::time::timeout(Duration::from_secs(1), peer.read_frame())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(frame.command, Command::PairingConfirm);
        manager.cancel().await;
    }
}

#[tokio::test]
async fn anonymous_protocol_anomalies_do_not_consume_the_lockout_budget() {
    let server_identity = Arc::new(DeviceIdentity::generate_for_test());
    let client_identity = DeviceIdentity::generate_for_test();
    // max_failures = 1: a single charged failure would lock the window, so a
    // surviving window proves every anomaly below was charged as non-ban.
    let manager = PairingManager::with_policy(
        Arc::new(Mutex::new(Settings::default())),
        server_identity.clone(),
        Duration::from_secs(120),
        1,
        false,
    );
    manager.enable().await;

    for command in [Command::HandshakeReady, Command::PairingPersisted] {
        for _ in 0..5 {
            let (mut client, server) =
                establish_in_memory_pair(&server_identity, &client_identity).await;
            manager
                .install_session(PendingPairing {
                    connection: server,
                    hostname: "client".into(),
                    remote_public_key: client_identity.public_key().to_vec(),
                    handshake_hash: vec![9; 32],
                    address: "192.168.1.5".into(),
                    interface: "lan".into(),
                    remote_invite: None,
                    direction: PairingDirection::Inbound,
                })
                .await
                .unwrap();
            client
                .write_frame(&Frame::try_new(command, 0, 0, Vec::new()).unwrap())
                .await
                .unwrap();

            for _ in 0..100 {
                if manager.status().await.phase == PairingPhase::Waiting {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let status = manager.status().await;
            assert!(
                status.pairing_enabled,
                "anonymous {command:?} locked the pairing window"
            );
            assert_eq!(
                status.failed_attempts, 0,
                "anonymous {command:?} charged budget"
            );
            assert_eq!(status.phase, PairingPhase::Waiting);
        }
    }

    // A legitimate client can still pair after the anonymous attempts.
    let (mut client, server) = establish_in_memory_pair(&server_identity, &client_identity).await;
    manager
        .install_session(PendingPairing {
            connection: server,
            hostname: "client".into(),
            remote_public_key: client_identity.public_key().to_vec(),
            handshake_hash: vec![3; 32],
            address: "192.168.1.5".into(),
            interface: "lan".into(),
            remote_invite: None,
            direction: PairingDirection::Inbound,
        })
        .await
        .unwrap();
    manager.confirm().await.unwrap();
    assert_eq!(
        client.read_frame().await.unwrap().command,
        Command::PairingConfirm
    );
    client
        .write_frame(&Frame::try_new(Command::PairingConfirm, 0, 0, Vec::new()).unwrap())
        .await
        .unwrap();
    assert_eq!(
        client.read_frame().await.unwrap().command,
        Command::PairingPersisted
    );
    client
        .write_frame(&Frame::try_new(Command::PairingPersisted, 0, 0, Vec::new()).unwrap())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while manager.status().await.phase != PairingPhase::Paired {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("genuine pairing must still complete after anonymous anomalies");

    // Once the local user has confirmed, an unexpected command does count.
    let manager_locked = PairingManager::with_policy(
        Arc::new(Mutex::new(Settings::default())),
        Arc::new(DeviceIdentity::generate_for_test()),
        Duration::from_secs(120),
        1,
        false,
    );
    manager_locked.enable().await;
    let server_identity = manager_locked.identity.clone();
    let client_identity = DeviceIdentity::generate_for_test();
    let (mut client, server) = establish_in_memory_pair(&server_identity, &client_identity).await;
    manager_locked
        .install_session(PendingPairing {
            connection: server,
            hostname: "client".into(),
            remote_public_key: client_identity.public_key().to_vec(),
            handshake_hash: vec![4; 32],
            address: "192.168.1.5".into(),
            interface: "lan".into(),
            remote_invite: None,
            direction: PairingDirection::Inbound,
        })
        .await
        .unwrap();
    manager_locked.confirm().await.unwrap();
    assert_eq!(
        client.read_frame().await.unwrap().command,
        Command::PairingConfirm
    );
    client
        .write_frame(&Frame::try_new(Command::HandshakeReady, 0, 0, Vec::new()).unwrap())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while manager_locked.status().await.pairing_enabled {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("a confirmed session's protocol error must charge the budget");
    assert_eq!(manager_locked.status().await.phase, PairingPhase::Locked);
}

#[tokio::test]
async fn newer_session_preempts_an_unconfirmed_slot_but_not_a_confirmed_one() {
    let server_identity = Arc::new(DeviceIdentity::generate_for_test());
    let client_identity = DeviceIdentity::generate_for_test();
    let manager = PairingManager::with_policy(
        Arc::new(Mutex::new(Settings::default())),
        server_identity.clone(),
        Duration::from_secs(120),
        5,
        false,
    );
    manager.enable().await;

    let pending = |connection| PendingPairing {
        connection,
        hostname: "client".into(),
        remote_public_key: client_identity.public_key().to_vec(),
        handshake_hash: vec![5; 32],
        address: "192.168.1.5".into(),
        interface: "lan".into(),
        remote_invite: None,
        direction: PairingDirection::Inbound,
    };

    let (mut first_client, first_server) =
        establish_in_memory_pair(&server_identity, &client_identity).await;
    manager
        .install_session(pending(first_server))
        .await
        .unwrap();

    // A second, still-unconfirmed session replaces the first slot.
    let (mut second_client, second_server) =
        establish_in_memory_pair(&server_identity, &client_identity).await;
    manager
        .install_session(pending(second_server))
        .await
        .unwrap();

    let cancel = tokio::time::timeout(Duration::from_secs(1), first_client.read_frame())
        .await
        .expect("preempted session should be cancelled")
        .expect("preempted session should receive a cancellation frame");
    assert_eq!(cancel.command, Command::PairingCancel);

    // After the user confirms the live slot, a new anonymous session is refused.
    manager.confirm().await.unwrap();
    assert_eq!(
        second_client.read_frame().await.unwrap().command,
        Command::PairingConfirm
    );
    let (_third_client, third_server) =
        establish_in_memory_pair(&server_identity, &client_identity).await;
    let error = manager
        .install_session(pending(third_server))
        .await
        .unwrap_err();
    assert!(matches!(error, PairingError::AlreadyInProgress));

    let status = manager.status().await;
    assert!(status.pairing_enabled);
    assert_eq!(status.phase, PairingPhase::WaitingForPeer);
    assert_eq!(status.failed_attempts, 0);
    manager.cancel().await;
}

#[tokio::test]
async fn glare_arbitration_keeps_one_deterministic_session_without_banning() {
    let local_identity = Arc::new(DeviceIdentity::generate_for_test());
    let remote_identity = DeviceIdentity::generate_for_test();
    let manager = PairingManager::with_policy(
        Arc::new(Mutex::new(Settings::default())),
        local_identity.clone(),
        Duration::from_secs(120),
        3,
        false,
    );
    manager.enable().await;

    let preferred = if local_identity.public_key() < remote_identity.public_key() {
        PairingDirection::Outbound
    } else {
        PairingDirection::Inbound
    };
    let losing = match preferred {
        PairingDirection::Inbound => PairingDirection::Outbound,
        PairingDirection::Outbound => PairingDirection::Inbound,
    };

    let (mut old_client, old_server) =
        establish_in_memory_pair(&local_identity, &remote_identity).await;
    manager
        .install_session(PendingPairing {
            connection: old_server,
            hostname: "remote".into(),
            remote_public_key: remote_identity.public_key().to_vec(),
            handshake_hash: vec![1; 32],
            address: "127.0.0.1".into(),
            interface: "lan".into(),
            remote_invite: None,
            direction: losing,
        })
        .await
        .unwrap();

    let (_new_client, new_server) =
        establish_in_memory_pair(&local_identity, &remote_identity).await;
    manager
        .install_session(PendingPairing {
            connection: new_server,
            hostname: "remote".into(),
            remote_public_key: remote_identity.public_key().to_vec(),
            handshake_hash: vec![2; 32],
            address: "127.0.0.1".into(),
            interface: "lan".into(),
            remote_invite: None,
            direction: preferred,
        })
        .await
        .unwrap();

    let cancel = tokio::time::timeout(Duration::from_secs(1), old_client.read_frame())
        .await
        .expect("losing glare session should be cancelled")
        .expect("losing glare session should receive a cancellation frame");
    assert_eq!(cancel.command, Command::PairingCancel);

    for attempt in 0..100 {
        let (_client, server) = establish_in_memory_pair(&local_identity, &remote_identity).await;
        let error = manager
            .install_session(PendingPairing {
                connection: server,
                hostname: "remote".into(),
                remote_public_key: remote_identity.public_key().to_vec(),
                handshake_hash: vec![attempt as u8; 32],
                address: "127.0.0.1".into(),
                interface: "lan".into(),
                remote_invite: None,
                direction: losing,
            })
            .await
            .expect_err("losing glare session must be rejected");
        assert!(matches!(error, PairingError::GlareSuperseded));
    }

    let status = manager.status().await;
    assert!(status.pairing_enabled);
    assert_eq!(status.phase, PairingPhase::Verification);
    assert_eq!(status.failed_attempts, 0);
    manager.cancel().await;
}

#[tokio::test]
async fn preferred_glare_direction_cannot_evict_a_locally_confirmed_session() {
    let local = Arc::new(DeviceIdentity::generate_for_test());
    let remote = DeviceIdentity::generate_for_test();
    let manager = PairingManager::with_policy(
        Arc::new(Mutex::new(Settings::default())),
        local.clone(),
        Duration::from_secs(120),
        5,
        false,
    );
    manager.enable().await;
    let preferred = if local.public_key() < remote.public_key() {
        PairingDirection::Outbound
    } else {
        PairingDirection::Inbound
    };
    let first_direction = if preferred == PairingDirection::Inbound {
        PairingDirection::Outbound
    } else {
        PairingDirection::Inbound
    };
    let (mut first_client, first_server) = establish_in_memory_pair(&local, &remote).await;
    manager
        .install_session(PendingPairing {
            connection: first_server,
            hostname: "remote".into(),
            remote_public_key: remote.public_key().to_vec(),
            handshake_hash: vec![1; 32],
            address: "127.0.0.1".into(),
            interface: "lan".into(),
            remote_invite: None,
            direction: first_direction,
        })
        .await
        .unwrap();
    manager.confirm().await.unwrap();
    assert_eq!(
        first_client.read_frame().await.unwrap().command,
        Command::PairingConfirm
    );

    let (_second_client, second_server) = establish_in_memory_pair(&local, &remote).await;
    let error = manager
        .install_session(PendingPairing {
            connection: second_server,
            hostname: "remote".into(),
            remote_public_key: remote.public_key().to_vec(),
            handshake_hash: vec![2; 32],
            address: "127.0.0.1".into(),
            interface: "lan".into(),
            remote_invite: None,
            direction: preferred,
        })
        .await
        .unwrap_err();
    assert!(matches!(error, PairingError::AlreadyInProgress));
    assert!(manager.status().await.peer.unwrap().local_confirmed);
    manager.cancel().await;
}

#[tokio::test(start_paused = true)]
async fn a_stalled_pairing_session_releases_the_window_before_window_expiry() {
    let server_identity = Arc::new(DeviceIdentity::generate_for_test());
    let client_identity = DeviceIdentity::generate_for_test();
    let manager = PairingManager::with_policy(
        Arc::new(Mutex::new(Settings::default())),
        server_identity.clone(),
        Duration::from_secs(120),
        5,
        false,
    );
    manager.enable().await;
    let (_client, server) = establish_in_memory_pair(&server_identity, &client_identity).await;
    manager
        .install_session(PendingPairing {
            connection: server,
            hostname: "client".into(),
            remote_public_key: client_identity.public_key().to_vec(),
            handshake_hash: vec![7; 32],
            address: "192.168.1.5".into(),
            interface: "lan".into(),
            remote_invite: None,
            direction: PairingDirection::Inbound,
        })
        .await
        .unwrap();

    tokio::task::yield_now().await;
    tokio::time::advance(PAIRING_SESSION_TIMEOUT + Duration::from_secs(1)).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }

    let status = manager.status().await;
    assert!(status.pairing_enabled);
    assert_eq!(status.phase, PairingPhase::Waiting);
    assert_eq!(status.failed_attempts, 0);
    assert!(status
        .error
        .as_deref()
        .is_some_and(|error| error.contains("timed out")));
}

#[tokio::test]
async fn both_confirmations_save_both_peer_keys_and_close_windows() {
    const IROH_ENDPOINT_ID: &str =
        "5866666666666666666666666666666666666666666666666666666666666666";
    let server_settings = Arc::new(Mutex::new(Settings::default()));
    let client_settings = Arc::new(Mutex::new(Settings::default()));
    let server_identity = Arc::new(DeviceIdentity::generate_for_test());
    let client_identity = Arc::new(DeviceIdentity::generate_for_test());
    let server_manager = PairingManager::with_policy(
        server_settings.clone(),
        server_identity.clone(),
        Duration::from_secs(2),
        5,
        false,
    );
    let client_manager = PairingManager::with_policy(
        client_settings.clone(),
        client_identity.clone(),
        Duration::from_secs(2),
        5,
        false,
    );
    server_manager.enable().await;
    client_manager.enable().await;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server_identity_for_task = server_identity.clone();
    let server_manager_for_task = server_manager.clone();
    let server = tokio::spawn(async move {
        let (stream, _peer_address) = listener.accept().await.unwrap();
        let accepted = secure::accept_with_pairing_window(
            stream,
            &server_identity_for_task,
            PeerIdentity {
                hostname: "server".into(),
                tailscale_ip: String::new(),
                iroh_endpoint_id: None,
            },
            server_manager_for_task.subscribe_window(),
        )
        .await
        .unwrap();
        assert_eq!(accepted.purpose, HandshakePurpose::Pairing);
        let mut connection = accepted.connection;
        secure::write_ready(&mut connection).await.unwrap();
        server_manager_for_task
            .install_session(PendingPairing {
                connection,
                hostname: accepted.peer_identity.hostname,
                remote_public_key: accepted.remote_public_key,
                handshake_hash: accepted.handshake_hash,
                address: IROH_ENDPOINT_ID.into(),
                interface: "iroh".into(),
                remote_invite: None,
                direction: PairingDirection::Inbound,
            })
            .await
            .unwrap();
    });

    let accepted = secure::connect_pairing(
        TcpStream::connect(address).await.unwrap(),
        &client_identity,
        PeerIdentity {
            hostname: "client".into(),
            tailscale_ip: String::new(),
            iroh_endpoint_id: None,
        },
    )
    .await
    .unwrap();
    client_manager
        .install_session(PendingPairing {
            connection: accepted.connection,
            hostname: accepted.peer_identity.hostname,
            remote_public_key: accepted.remote_public_key,
            handshake_hash: accepted.handshake_hash,
            address: IROH_ENDPOINT_ID.into(),
            interface: "iroh".into(),
            remote_invite: None,
            direction: PairingDirection::Outbound,
        })
        .await
        .unwrap();
    server.await.unwrap();

    let server_code = server_manager
        .status()
        .await
        .peer
        .unwrap()
        .verification_code;
    let client_code = client_manager
        .status()
        .await
        .peer
        .unwrap()
        .verification_code;
    assert_eq!(server_code, client_code);

    server_manager.confirm().await.unwrap();
    client_manager.confirm().await.unwrap();
    for _ in 0..50 {
        if server_manager.status().await.phase == PairingPhase::Paired
            && client_manager.status().await.phase == PairingPhase::Paired
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert_eq!(server_manager.status().await.phase, PairingPhase::Paired);
    assert_eq!(client_manager.status().await.phase, PairingPhase::Paired);
    assert!(!server_manager.status().await.pairing_enabled);
    assert!(!client_manager.status().await.pairing_enabled);
    assert_eq!(
        server_settings.lock().await.trusted_peer_keys.get("client"),
        Some(&client_identity.public_key_base64())
    );
    assert_eq!(
        client_settings.lock().await.trusted_peer_keys.get("server"),
        Some(&server_identity.public_key_base64())
    );
    assert_eq!(
        server_settings
            .lock()
            .await
            .trusted_peer_addresses
            .get("client")
            .and_then(|routes| routes.get("iroh"))
            .map(String::as_str),
        Some(IROH_ENDPOINT_ID)
    );
    assert_eq!(
        client_settings
            .lock()
            .await
            .trusted_peer_addresses
            .get("server")
            .and_then(|routes| routes.get("iroh"))
            .map(String::as_str),
        Some(IROH_ENDPOINT_ID)
    );
}

#[tokio::test]
async fn pairing_waits_for_remote_persisted_ack_before_marking_paired() {
    let server_identity = Arc::new(DeviceIdentity::generate_for_test());
    let client_identity = DeviceIdentity::generate_for_test();
    let server_settings = Arc::new(Mutex::new(Settings::default()));
    let server_manager = PairingManager::with_policy(
        server_settings.clone(),
        server_identity.clone(),
        Duration::from_secs(2),
        5,
        false,
    );
    server_manager.enable().await;

    let (mut client, server) = establish_in_memory_pair(&server_identity, &client_identity).await;
    server_manager
        .install_session(PendingPairing {
            connection: server,
            hostname: "client".into(),
            remote_public_key: client_identity.public_key().to_vec(),
            handshake_hash: vec![7; 32],
            address: "5866666666666666666666666666666666666666666666666666666666666666".into(),
            interface: "iroh".into(),
            remote_invite: None,
            direction: PairingDirection::Inbound,
        })
        .await
        .unwrap();

    server_manager.confirm().await.unwrap();
    let frame = client.read_frame().await.unwrap();
    assert_eq!(frame.command, Command::PairingConfirm);
    client
        .write_frame(&Frame::try_new(Command::PairingConfirm, 0, 0, Vec::new()).unwrap())
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_ne!(server_manager.status().await.phase, PairingPhase::Paired);

    let frame = client.read_frame().await.unwrap();
    assert_eq!(frame.command, Command::PairingPersisted);
    client
        .write_frame(&Frame::try_new(Command::PairingPersisted, 0, 0, Vec::new()).unwrap())
        .await
        .unwrap();

    for _ in 0..50 {
        if server_manager.status().await.phase == PairingPhase::Paired {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(server_manager.status().await.phase, PairingPhase::Paired);
    assert_eq!(
        server_settings.lock().await.trusted_peer_keys.get("client"),
        Some(&client_identity.public_key_base64())
    );
}

#[tokio::test]
async fn remote_invite_is_consumed_only_after_both_peers_persist_trust() {
    const IROH_ENDPOINT_ID: &str =
        "5866666666666666666666666666666666666666666666666666666666666666";
    let server_identity = Arc::new(DeviceIdentity::generate_for_test());
    let client_identity = DeviceIdentity::generate_for_test();
    let server_manager = PairingManager::with_policy(
        Arc::new(Mutex::new(Settings::default())),
        server_identity.clone(),
        Duration::from_secs(2),
        5,
        false,
    );
    let invite_manager = Arc::new(RemotePairingInviteManager::new());
    let invite = invite_manager
        .create_from_endpoint_id(IROH_ENDPOINT_ID, Duration::from_secs(60))
        .unwrap();
    let claim = invite_manager.claim(&invite.hello()).unwrap();
    server_manager.enable().await;

    let (mut client, server) = establish_in_memory_pair(&server_identity, &client_identity).await;
    server_manager
        .install_session(PendingPairing {
            connection: server,
            hostname: "client".into(),
            remote_public_key: client_identity.public_key().to_vec(),
            handshake_hash: vec![7; 32],
            address: IROH_ENDPOINT_ID.into(),
            interface: "iroh".into(),
            remote_invite: Some(claim),
            direction: PairingDirection::Inbound,
        })
        .await
        .unwrap();

    server_manager.confirm().await.unwrap();
    let frame = client.read_frame().await.unwrap();
    assert_eq!(frame.command, Command::PairingConfirm);
    client
        .write_frame(&Frame::try_new(Command::PairingConfirm, 0, 0, Vec::new()).unwrap())
        .await
        .unwrap();
    let frame = client.read_frame().await.unwrap();
    assert_eq!(frame.command, Command::PairingPersisted);

    assert!(invite_manager.status().active);
    assert_eq!(
        invite_manager.status().state,
        Some(RemoteInviteState::Claimed)
    );

    client
        .write_frame(&Frame::try_new(Command::PairingPersisted, 0, 0, Vec::new()).unwrap())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while server_manager.status().await.phase != PairingPhase::Paired {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("pairing should complete after both persisted acknowledgements");

    assert!(!invite_manager.status().active);
}

// ------------------------------------------------------------------
// install_pairing_session (T110): inbound pairing session install.
// ------------------------------------------------------------------

pub(super) fn test_peer_identity() -> PeerIdentity {
    PeerIdentity {
        hostname: "server".into(),
        tailscale_ip: String::new(),
        iroh_endpoint_id: None,
    }
}

pub(super) async fn establish_in_memory_pair(
    server_identity: &Arc<DeviceIdentity>,
    client_identity: &DeviceIdentity,
) -> (
    crate::secure::SecureConnection,
    crate::secure::SecureConnection,
) {
    let expected_key = server_identity.public_key().to_vec();
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let server_identity = server_identity.clone();
    let server = tokio::spawn(async move {
        let accepted = crate::secure::accept(server_io, &server_identity, test_peer_identity())
            .await
            .unwrap();
        let mut connection = accepted.connection;
        crate::secure::write_ready(&mut connection).await.unwrap();
        connection
    });
    let client = crate::secure::connect(
        client_io,
        client_identity,
        test_peer_identity(),
        "server",
        &expected_key,
    )
    .await
    .unwrap();
    let server = server.await.unwrap();
    (client, server)
}

fn default_manager() -> Arc<PairingManager> {
    PairingManager::with_policy(
        Arc::new(Mutex::new(Settings::default())),
        Arc::new(DeviceIdentity::generate_for_test()),
        Duration::from_secs(60),
        5,
        false,
    )
}

#[tokio::test]
async fn install_pairing_session_without_manager_writes_error_frame() {
    let server_identity = Arc::new(DeviceIdentity::generate_for_test());
    let client_identity = DeviceIdentity::generate_for_test();
    let (mut client, server) = establish_in_memory_pair(&server_identity, &client_identity).await;

    let result = install_pairing_session(
        None,
        server,
        "peer".into(),
        vec![1; 32],
        vec![2; 32],
        "192.168.1.5".into(),
        "lan".into(),
    )
    .await;
    assert!(result.is_ok());

    let frame = client.read_frame().await.unwrap();
    assert_eq!(frame.command, crate::protocol::Command::PeerError);
    assert!(String::from_utf8_lossy(&frame.payload).contains("Pairing over Iroh is not supported"));
}

#[tokio::test]
async fn install_pairing_session_rejects_closed_window() {
    let server_identity = Arc::new(DeviceIdentity::generate_for_test());
    let client_identity = DeviceIdentity::generate_for_test();
    let (_client, server) = establish_in_memory_pair(&server_identity, &client_identity).await;

    let error = install_pairing_session(
        Some(&default_manager()),
        server,
        "peer".into(),
        vec![1; 32],
        vec![2; 32],
        "192.168.1.5".into(),
        "lan".into(),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, PairingError::WindowClosed));
    assert_eq!(error.to_string(), "Pairing window is closed");
}

#[tokio::test]
async fn install_pairing_session_rejects_self_pairing() {
    let server_identity = Arc::new(DeviceIdentity::generate_for_test());
    let client_identity = DeviceIdentity::generate_for_test();
    let (_client, server) = establish_in_memory_pair(&server_identity, &client_identity).await;
    let manager_identity = Arc::new(DeviceIdentity::generate_for_test());
    let manager = PairingManager::with_policy(
        Arc::new(Mutex::new(Settings::default())),
        manager_identity.clone(),
        Duration::from_secs(60),
        5,
        false,
    );
    let own_key = manager_identity.public_key().to_vec();

    let error = install_pairing_session(
        Some(&manager),
        server,
        "peer".into(),
        own_key,
        vec![2; 32],
        "192.168.1.5".into(),
        "lan".into(),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, PairingError::SelfPairing));
    assert_eq!(error.to_string(), "Cannot pair this device with itself");
}

#[tokio::test]
async fn install_pairing_session_rejects_invalid_interface() {
    let server_identity = Arc::new(DeviceIdentity::generate_for_test());
    let client_identity = DeviceIdentity::generate_for_test();
    let (_client, server) = establish_in_memory_pair(&server_identity, &client_identity).await;

    let error = install_pairing_session(
        Some(&default_manager()),
        server,
        "peer".into(),
        vec![1; 32],
        vec![2; 32],
        "192.168.1.5".into(),
        "bogus".into(),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, PairingError::InvalidInterface));
    assert_eq!(error.to_string(), "Invalid pairing interface");
}

#[tokio::test]
async fn diagnostics_events_follow_the_pairing_lifecycle() {
    let _guard = crate::diagnostics::diagnostics_test_lock().lock().await;
    use crate::diagnostics::{Event, Record};
    let emitted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = emitted.clone();
    crate::diagnostics::set_collector(Some(Box::new(move |record: &Record| {
        sink.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(record.event);
    })));

    let manager = default_manager();
    let status = manager.enable().await;
    assert!(status.pairing_enabled);
    manager.begin_handshake().await.unwrap();
    let _ = manager.cancel().await;
    manager.enable().await;
    let _ = manager.cancel().await;

    crate::diagnostics::set_collector(None);
    let events = emitted
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // The collector is process-global, so unrelated PairingManager tests
    // running in parallel may emit their own events into this sink.
    // Assert the lifecycle as an ordered subsequence: the five events
    // this test triggers must all be present in their relative order,
    // while foreign events may appear anywhere between them.
    let expected = [
        Event::PairingWindowOpened,
        Event::PairingHandshakeStarted,
        Event::PairingWindowClosed,
        Event::PairingWindowOpened,
        Event::PairingWindowClosed,
    ];
    assert!(
        contains_ordered_subsequence(&events, &expected),
        "open/handshake/close/open/close must appear in order, got {events:?}"
    );
}

#[tokio::test]
async fn diagnostics_pairing_failed_records_the_error() {
    let _guard = crate::diagnostics::diagnostics_test_lock().lock().await;
    use crate::diagnostics::{Event, Record};
    let errors = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = errors.clone();
    crate::diagnostics::set_collector(Some(Box::new(move |record: &Record| {
        // The collector is process-global: other PairingManager tests may
        // emit their own PairingFailed events concurrently (e.g. the
        // lockout tests). The error message uniquely identifies the
        // failure this test triggers, so only that event is collected.
        if let Some(error) = &record.error {
            if record.event == Event::PairingFailed && error.message == "simulated failure" {
                sink.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(error.message.clone());
            }
        }
    })));

    let manager = default_manager();
    manager.enable().await;
    manager.record_failure("simulated failure").await;

    crate::diagnostics::set_collector(None);
    let messages = errors
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(
        messages.as_slice(),
        &["simulated failure".to_string()],
        "the targeted failure must be recorded exactly once"
    );
}

#[tokio::test]
async fn revoke_peer_closes_window_before_a_late_session_is_installed() {
    let local = Arc::new(DeviceIdentity::generate_for_test());
    let peer = DeviceIdentity::generate_for_test();
    let settings = Arc::new(Mutex::new(Settings::default()));
    let manager = PairingManager::with_policy(
        settings.clone(),
        local.clone(),
        Duration::from_secs(5),
        5,
        false,
    );
    manager.enable().await;
    manager.begin_handshake().await.unwrap();
    let (_client, server) = establish_in_memory_pair(&local, &peer).await;
    manager.revoke_peer("client").await.unwrap();
    let late = manager
        .install_session(PendingPairing {
            connection: server,
            hostname: "client".into(),
            remote_public_key: peer.public_key().to_vec(),
            handshake_hash: vec![7; 32],
            address: "192.168.1.3:53317".into(),
            interface: "lan".into(),
            remote_invite: None,
            direction: PairingDirection::Inbound,
        })
        .await;
    assert!(
        matches!(late, Err(PairingError::WindowClosed)),
        "late session was accepted: {late:?}"
    );
    assert!(!manager.is_enabled().await);
    assert!(!*manager.subscribe_window().borrow());
    assert!(settings.lock().await.trusted_peer_keys.is_empty());
    // An explicit new window permits a new user-confirmed pairing.
    manager.enable().await;
    let (_client, server) = establish_in_memory_pair(&local, &peer).await;
    manager
        .install_session(PendingPairing {
            connection: server,
            hostname: "client".into(),
            remote_public_key: peer.public_key().to_vec(),
            handshake_hash: vec![8; 32],
            address: "192.168.1.3:53317".into(),
            interface: "lan".into(),
            remote_invite: None,
            direction: PairingDirection::Inbound,
        })
        .await
        .unwrap();
    manager.cancel().await;
}

/// Wait until the manager has recorded a classified failure, then return that
/// status. Real duplex sessions fail asynchronously, so the assertion must
/// observe the status the session task produced rather than a constructed one.
async fn wait_for_classified_failure(manager: &Arc<PairingManager>) -> PairingStatus {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let status = manager.status().await;
            if status.failure_kind.is_some() {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the pairing session never recorded a classified failure")
}

async fn install_real_session(
    manager: &Arc<PairingManager>,
    server_identity: &Arc<DeviceIdentity>,
    client_identity: &DeviceIdentity,
) -> crate::secure::SecureConnection {
    let (client, server) = establish_in_memory_pair(server_identity, client_identity).await;
    manager
        .install_session(PendingPairing {
            connection: server,
            hostname: "client".into(),
            remote_public_key: client_identity.public_key().to_vec(),
            handshake_hash: vec![11; 32],
            address: "192.168.1.5".into(),
            interface: "lan".into(),
            remote_invite: None,
            direction: PairingDirection::Inbound,
        })
        .await
        .unwrap();
    client
}

#[tokio::test]
async fn typed_failure_kind_survives_a_message_rewrite_and_legacy_strings_stay_unclassified() {
    let manager = default_manager();
    manager.enable().await;

    // The legacy `String` entry keeps the old text and claims no classification.
    manager.record_non_ban_failure("network unavailable").await;
    let legacy = manager.status().await;
    assert_eq!(legacy.error.as_deref(), Some("network unavailable"));
    assert_eq!(legacy.failure_kind, None);

    manager
        .record_non_ban_failure_classified(PairingFailure::new(
            PairingFailureKind::ConnectionClosed,
            "first wording",
        ))
        .await;
    let first = manager.status().await;
    assert_eq!(first.error.as_deref(), Some("first wording"));
    assert_eq!(
        first.failure_kind,
        Some(PairingFailureKind::ConnectionClosed)
    );

    // Rewriting the text cannot move the kind.
    manager
        .record_non_ban_failure_classified(PairingFailure::new(
            PairingFailureKind::ConnectionClosed,
            "completely different wording",
        ))
        .await;
    let rewritten = manager.status().await;
    assert_eq!(
        rewritten.error.as_deref(),
        Some("completely different wording")
    );
    assert_eq!(
        rewritten.failure_kind,
        Some(PairingFailureKind::ConnectionClosed)
    );
    assert_eq!(
        rewritten.failed_attempts, 0,
        "a non-ban failure must not charge the lockout budget"
    );
    assert!(rewritten.pairing_enabled);
}

#[tokio::test]
async fn typed_charged_failures_keep_the_lockout_budget_and_their_kind() {
    let manager = PairingManager::with_policy(
        Arc::new(Mutex::new(Settings::default())),
        Arc::new(DeviceIdentity::generate_for_test()),
        Duration::from_secs(1),
        3,
        false,
    );
    manager.enable().await;
    for attempt in 1..=3 {
        manager
            .record_failure_classified(PairingFailure::new(
                PairingFailureKind::ProtocolIncompatible,
                format!("peer uses v{attempt}"),
            ))
            .await;
    }

    let status = manager.status().await;
    assert!(!status.pairing_enabled);
    assert_eq!(status.failed_attempts, 3);
    assert_eq!(status.phase, PairingPhase::Locked);
    assert_eq!(status.error.as_deref(), Some("peer uses v3"));
    assert_eq!(
        status.failure_kind,
        Some(PairingFailureKind::ProtocolIncompatible)
    );
}

#[tokio::test]
async fn pairing_lifecycle_clears_and_sets_the_failure_kind() {
    let settings = Arc::new(Mutex::new(Settings::default()));
    let local = Arc::new(DeviceIdentity::generate_for_test());
    let peer = DeviceIdentity::generate_for_test();
    let manager = PairingManager::with_policy(
        settings.clone(),
        local.clone(),
        Duration::from_secs(120),
        5,
        false,
    );

    let opened = manager.enable().await;
    assert_eq!(opened.error, None);
    assert_eq!(opened.failure_kind, None);

    manager
        .record_non_ban_failure_classified(PairingFailure::new(PairingFailureKind::Busy, "busy"))
        .await;
    assert_eq!(
        manager.status().await.failure_kind,
        Some(PairingFailureKind::Busy)
    );

    // A new window is a new generation.
    let reopened = manager.enable().await;
    assert_eq!(reopened.error, None);
    assert_eq!(reopened.failure_kind, None);

    // begin_handshake starts a fresh handshake attempt.
    manager
        .record_non_ban_failure_classified(PairingFailure::new(
            PairingFailureKind::Transport,
            "transport",
        ))
        .await;
    manager.begin_handshake().await.unwrap();
    let handshaking = manager.status().await;
    assert_eq!(handshaking.error, None);
    assert_eq!(handshaking.failure_kind, None);

    // Installing a session clears whatever the previous attempt left behind.
    manager
        .record_non_ban_failure_classified(PairingFailure::new(
            PairingFailureKind::Transport,
            "transport",
        ))
        .await;
    manager.enable().await;
    manager
        .record_non_ban_failure_classified(PairingFailure::new(
            PairingFailureKind::Transport,
            "transport",
        ))
        .await;
    let _client = install_real_session(&manager, &local, &peer).await;
    let installed = manager.status().await;
    assert_eq!(installed.error, None);
    assert_eq!(installed.failure_kind, None);

    // A cancel is a classified failure of its own.
    let cancelled = manager.cancel().await;
    assert_eq!(cancelled.phase, PairingPhase::Cancelled);
    assert_eq!(cancelled.error.as_deref(), Some("Pairing was cancelled"));
    assert_eq!(cancelled.failure_kind, Some(PairingFailureKind::Cancelled));

    // Revocation is not a failure: it clears the classification.
    manager.enable().await;
    manager
        .record_non_ban_failure_classified(PairingFailure::new(PairingFailureKind::Busy, "busy"))
        .await;
    manager.revoke_peer("client").await.unwrap();
    let revoked = manager.status().await;
    assert_eq!(revoked.error, None);
    assert_eq!(revoked.failure_kind, None);
}

#[tokio::test]
async fn an_expired_window_records_the_timed_out_kind() {
    let manager = PairingManager::with_policy(
        Arc::new(Mutex::new(Settings::default())),
        Arc::new(DeviceIdentity::generate_for_test()),
        Duration::from_millis(25),
        5,
        false,
    );
    manager.enable().await;
    let mut window = manager.subscribe_window();
    tokio::time::timeout(Duration::from_secs(2), window.changed())
        .await
        .expect("pairing window did not expire")
        .expect("pairing window signal closed");

    let expired = manager.status().await;
    assert_eq!(expired.phase, PairingPhase::TimedOut);
    assert_eq!(expired.error.as_deref(), Some("Pairing window timed out"));
    assert_eq!(expired.failure_kind, Some(PairingFailureKind::TimedOut));
}

#[test]
fn committing_a_pairing_clears_the_classification() {
    let mut state = PairingState {
        enabled: true,
        phase: PairingPhase::Finalizing,
        deadline: None,
        expires_at: None,
        failed_attempts: 2,
        peer: None,
        error: Some("Pairing transport failed".to_string()),
        failure_kind: Some(PairingFailureKind::Transport),
        generation: 7,
        session_id: 3,
        verification_deadline: Some(Instant::now() + Duration::from_secs(1)),
        control: None,
        session_direction: None,
        manual: None,
        cancelled_manual_ids: Default::default(),
    };
    PairingManager::commit_pairing_state(&mut state);
    assert!(!state.enabled);
    assert_eq!(state.phase, PairingPhase::Paired);
    assert_eq!(state.error, None);
    assert_eq!(state.failure_kind, None);
    assert_eq!(state.verification_deadline, None);
}

#[tokio::test]
async fn a_stale_session_cannot_overwrite_the_current_classification() {
    let manager = default_manager();
    manager.enable().await;
    let stale_session = manager.state.lock().await.session_id;

    manager
        .record_non_ban_failure_classified(PairingFailure::new(
            PairingFailureKind::TimedOut,
            "current",
        ))
        .await;
    manager
        .fail_session_non_ban_classified(
            stale_session,
            PairingFailure::new(PairingFailureKind::Busy, "stale"),
        )
        .await;

    let status = manager.status().await;
    assert_eq!(status.error.as_deref(), Some("current"));
    assert_eq!(status.failure_kind, Some(PairingFailureKind::TimedOut));
}

#[tokio::test]
async fn a_real_session_eof_records_the_connection_closed_kind() {
    let server_identity = Arc::new(DeviceIdentity::generate_for_test());
    let client_identity = DeviceIdentity::generate_for_test();
    let manager = PairingManager::with_policy(
        Arc::new(Mutex::new(Settings::default())),
        server_identity.clone(),
        Duration::from_secs(120),
        5,
        false,
    );
    manager.enable().await;
    let client = install_real_session(&manager, &server_identity, &client_identity).await;

    // The peer disappears without confirming anything.
    drop(client);
    let status = wait_for_classified_failure(&manager).await;
    assert_eq!(
        status.failure_kind,
        Some(PairingFailureKind::ConnectionClosed)
    );
    assert!(
        status
            .error
            .as_deref()
            .is_some_and(|error| error.starts_with("Pairing connection failed: ")),
        "unexpected text {:?}",
        status.error
    );
    assert!(status.pairing_enabled);
    assert_eq!(status.failed_attempts, 0);
    assert_eq!(status.phase, PairingPhase::Waiting);
}

#[tokio::test]
async fn a_real_session_window_expiry_records_the_timed_out_kind() {
    let server_identity = Arc::new(DeviceIdentity::generate_for_test());
    let client_identity = DeviceIdentity::generate_for_test();
    let manager = PairingManager::with_policy(
        Arc::new(Mutex::new(Settings::default())),
        server_identity.clone(),
        Duration::from_millis(300),
        5,
        false,
    );
    manager.enable().await;
    let _client = install_real_session(&manager, &server_identity, &client_identity).await;

    let status = wait_for_classified_failure(&manager).await;
    assert_eq!(status.phase, PairingPhase::TimedOut);
    assert_eq!(status.failure_kind, Some(PairingFailureKind::TimedOut));
    // The window expired while a session was installed, which is the
    // "session timed out" wording; the kind is the same either way.
    assert_eq!(status.error.as_deref(), Some("Pairing session timed out"));
    assert_eq!(status.failed_attempts, 0);
}

#[tokio::test]
async fn a_real_peer_cancel_records_the_cancelled_kind() {
    let server_identity = Arc::new(DeviceIdentity::generate_for_test());
    let client_identity = DeviceIdentity::generate_for_test();
    let manager = PairingManager::with_policy(
        Arc::new(Mutex::new(Settings::default())),
        server_identity.clone(),
        Duration::from_secs(120),
        5,
        false,
    );
    manager.enable().await;
    let mut client = install_real_session(&manager, &server_identity, &client_identity).await;

    client
        .write_frame(&Frame::try_new(Command::PairingCancel, 0, 0, Vec::new()).unwrap())
        .await
        .unwrap();

    let status = wait_for_classified_failure(&manager).await;
    assert_eq!(status.failure_kind, Some(PairingFailureKind::Cancelled));
    assert_eq!(
        status.error.as_deref(),
        Some("The other device cancelled pairing")
    );
    assert!(status.pairing_enabled);
    assert_eq!(status.failed_attempts, 0);
}

#[tokio::test]
async fn a_real_peer_error_frame_is_classified_only_by_the_wire_boundary_helper() {
    let server_identity = Arc::new(DeviceIdentity::generate_for_test());
    let client_identity = DeviceIdentity::generate_for_test();
    let manager = PairingManager::with_policy(
        Arc::new(Mutex::new(Settings::default())),
        server_identity.clone(),
        Duration::from_secs(120),
        5,
        false,
    );
    manager.enable().await;

    let rejection = "Incompatible TailSync protocol: peer uses v5, this version requires v4. Update TailSync on both devices.";
    let mut client = install_real_session(&manager, &server_identity, &client_identity).await;
    client
        .write_frame(
            &Frame::try_new(Command::PeerError, 0, 0, rejection.as_bytes().to_vec()).unwrap(),
        )
        .await
        .unwrap();
    let status = wait_for_classified_failure(&manager).await;
    assert_eq!(
        status.failure_kind,
        Some(PairingFailureKind::ProtocolIncompatible)
    );
    assert_eq!(status.error.as_deref(), Some(rejection));

    // Peer text outside the fixed categories stays conservative.
    let mut client = install_real_session(&manager, &server_identity, &client_identity).await;
    client
        .write_frame(
            &Frame::try_new(Command::PeerError, 0, 0, b"Peer refused pairing".to_vec()).unwrap(),
        )
        .await
        .unwrap();
    let status = wait_for_classified_failure(&manager).await;
    assert_eq!(status.failure_kind, Some(PairingFailureKind::Unknown));
    assert_eq!(status.error.as_deref(), Some("Peer refused pairing"));
}

#[tokio::test]
async fn an_anonymous_protocol_anomaly_is_recorded_as_a_coarse_unknown_kind() {
    let server_identity = Arc::new(DeviceIdentity::generate_for_test());
    let client_identity = DeviceIdentity::generate_for_test();
    // max_failures = 1: a charged anomaly would lock the window immediately.
    let manager = PairingManager::with_policy(
        Arc::new(Mutex::new(Settings::default())),
        server_identity.clone(),
        Duration::from_secs(120),
        1,
        false,
    );
    manager.enable().await;
    let mut client = install_real_session(&manager, &server_identity, &client_identity).await;

    client
        .write_frame(&Frame::try_new(Command::HandshakeReady, 0, 0, Vec::new()).unwrap())
        .await
        .unwrap();

    let status = wait_for_classified_failure(&manager).await;
    assert_eq!(status.failure_kind, Some(PairingFailureKind::Unknown));
    assert_eq!(
        status.error.as_deref(),
        Some("Unexpected message during pairing")
    );
    assert!(status.pairing_enabled, "an anonymous anomaly must not lock");
    assert_eq!(status.failed_attempts, 0);
    assert_eq!(status.phase, PairingPhase::Waiting);
}

#[tokio::test]
async fn mode_switch_cancels_only_affected_manual_lan_and_preserves_unrelated_sessions() {
    // 1. An unrelated Iroh session stays intact when switching from auto -> iroh_only.
    let local = Arc::new(DeviceIdentity::generate_for_test());
    let peer = DeviceIdentity::generate_for_test();
    let settings = Arc::new(Mutex::new(Settings {
        connection_mode: "auto".into(),
        ..Settings::default()
    }));
    let manager = PairingManager::with_policy(
        settings.clone(),
        local.clone(),
        Duration::from_secs(60),
        5,
        false,
    );
    manager.enable().await;
    let (_client, server) = establish_in_memory_pair(&local, &peer).await;
    manager
        .install_session(PendingPairing {
            connection: server,
            hostname: "iroh-peer".into(),
            remote_public_key: peer.public_key().to_vec(),
            handshake_hash: vec![21; 32],
            address: "iroh-endpoint".into(),
            interface: "iroh".into(),
            remote_invite: None,
            direction: PairingDirection::Inbound,
        })
        .await
        .unwrap();
    let before = manager.status().await;
    assert_eq!(before.phase, PairingPhase::Verification);
    let iroh_session_id = before.peer.as_ref().and_then(|p| p.session_id).unwrap();

    settings.lock().await.connection_mode = "iroh_only".into();
    manager.cancel_manual_lan_if_disallowed().await;

    let after = manager.status().await;
    assert!(after.pairing_enabled);
    assert_eq!(after.phase, PairingPhase::Verification);
    assert_eq!(
        after.peer.as_ref().and_then(|p| p.session_id),
        Some(iroh_session_id)
    );
    assert_eq!(
        after.peer.as_ref().map(|p| p.hostname.as_str()),
        Some("iroh-peer")
    );
    manager.cancel().await;

    // 2. An in-flight or installed manual LAN pairing is terminated on non-LAN
    // mode switch, while preserving a user-opened pairing window if not owned.
    for already_open in [false, true] {
        settings.lock().await.connection_mode = "auto".into();
        if already_open {
            manager.enable().await;
        }
        let mut attempt = manager
            .begin_manual_handshake(Some("b7aa2fdf-0681-46b1-988f-d0e3b7c93ca1"))
            .await
            .unwrap();
        // Switching to lan_only must keep the manual LAN attempt alive.
        settings.lock().await.connection_mode = "lan_only".into();
        manager.cancel_manual_lan_if_disallowed().await;
        assert_eq!(manager.status().await.phase, PairingPhase::Handshaking);

        // Switching to iroh_only terminates only the manual LAN attempt.
        settings.lock().await.connection_mode = "iroh_only".into();
        manager.cancel_manual_lan_if_disallowed().await;
        let ended = tokio::time::timeout(Duration::from_secs(1), attempt.ended())
            .await
            .unwrap()
            .expect("mode switch must supply failure reason");
        assert_eq!(ended.kind(), PairingFailureKind::InvalidArgument);
        let status = manager.status().await;
        assert_eq!(status.pairing_enabled, already_open);
        assert_eq!(
            status.phase,
            if already_open {
                PairingPhase::Waiting
            } else {
                PairingPhase::Disabled
            }
        );
        assert!(status.peer.is_none());
        if already_open {
            manager.cancel().await;
        }
    }
}

#[tokio::test]
async fn delayed_mode_cleanup_preserves_pairing_started_after_lan_is_reenabled() {
    let settings = Arc::new(Mutex::new(Settings {
        connection_mode: "iroh_only".into(),
        ..Settings::default()
    }));
    let manager = PairingManager::with_policy(
        settings.clone(),
        Arc::new(DeviceIdentity::generate_for_test()),
        Duration::from_secs(60),
        5,
        false,
    );

    settings.lock().await.connection_mode = "auto".into();
    manager.begin_manual_handshake(None).await.unwrap();
    manager.cancel_manual_lan_if_disallowed().await;

    let status = manager.status().await;
    assert!(status.pairing_enabled);
    assert_eq!(status.phase, PairingPhase::Handshaking);
    assert!(status.failure_kind.is_none());
    manager.cancel().await;
}

#[tokio::test]
async fn mode_policy_blocks_disallowed_session_install_and_trust_persistence() {
    let local = Arc::new(DeviceIdentity::generate_for_test());
    let peer_iroh = DeviceIdentity::generate_for_test();
    let peer_lan = DeviceIdentity::generate_for_test();
    let settings = Arc::new(Mutex::new(Settings {
        connection_mode: "iroh_only".into(),
        ..Settings::default()
    }));
    let manager = PairingManager::with_policy(
        settings.clone(),
        local.clone(),
        Duration::from_secs(60),
        5,
        false,
    );
    manager.enable().await;

    // Install an allowed Iroh session first.
    let (_iroh_client, iroh_server) = establish_in_memory_pair(&local, &peer_iroh).await;
    manager
        .install_session(PendingPairing {
            connection: iroh_server,
            hostname: "iroh-peer".into(),
            remote_public_key: peer_iroh.public_key().to_vec(),
            handshake_hash: vec![31; 32],
            address: "iroh-endpoint".into(),
            interface: "iroh".into(),
            remote_invite: None,
            direction: PairingDirection::Inbound,
        })
        .await
        .unwrap();
    let iroh_sid = manager.status().await.peer.unwrap().session_id.unwrap();

    // A disallowed LAN session install must fail with ModeDisallowed AND leave
    // the active Iroh session completely untouched.
    let (_lan_client, lan_server) = establish_in_memory_pair(&local, &peer_lan).await;
    let rejected = manager
        .install_session(PendingPairing {
            connection: lan_server,
            hostname: "lan-peer".into(),
            remote_public_key: peer_lan.public_key().to_vec(),
            handshake_hash: vec![32; 32],
            address: "192.168.1.9".into(),
            interface: "lan".into(),
            remote_invite: None,
            direction: PairingDirection::Inbound,
        })
        .await;
    assert!(matches!(rejected, Err(PairingError::ModeDisallowed)));
    let status = manager.status().await;
    assert_eq!(status.phase, PairingPhase::Verification);
    assert_eq!(
        status.peer.as_ref().and_then(|p| p.session_id),
        Some(iroh_sid)
    );
    manager.cancel().await;

    // Now test trust persistence policy gate: install a LAN session under auto,
    // then flip mode to iroh_only before both peers confirm. Neither pending
    // trust nor active trust may be persisted.
    settings.lock().await.connection_mode = "auto".into();
    manager.enable().await;
    let (mut lan_client, lan_server) = establish_in_memory_pair(&local, &peer_lan).await;
    manager
        .install_session(PendingPairing {
            connection: lan_server,
            hostname: "lan-peer".into(),
            remote_public_key: peer_lan.public_key().to_vec(),
            handshake_hash: vec![33; 32],
            address: "192.168.1.9".into(),
            interface: "lan".into(),
            remote_invite: None,
            direction: PairingDirection::Inbound,
        })
        .await
        .unwrap();

    settings.lock().await.connection_mode = "iroh_only".into();
    manager.confirm().await.unwrap();
    lan_client
        .write_frame(&Frame::try_new(Command::PairingConfirm, 0, 0, Vec::new()).unwrap())
        .await
        .unwrap();

    let failed = wait_for_classified_failure(&manager).await;
    assert_eq!(
        failed.failure_kind,
        Some(PairingFailureKind::InvalidArgument)
    );
    assert!(settings.lock().await.trusted_peer_keys.is_empty());
    assert!(manager.pending_trust().await.is_empty());
}

#[tokio::test]
async fn cancel_session_targets_only_displayed_session_and_never_falls_back_to_global_cancel() {
    let local = Arc::new(DeviceIdentity::generate_for_test());
    let peer = DeviceIdentity::generate_for_test();
    let settings = Arc::new(Mutex::new(Settings {
        connection_mode: "auto".into(),
        ..Settings::default()
    }));
    let manager =
        PairingManager::with_policy(settings, local.clone(), Duration::from_secs(60), 5, false);
    manager.enable().await;

    // Install session #1 (e.g. from a manual LAN attempt).
    let attempt = manager
        .begin_manual_handshake(Some("b7aa2fdf-0681-46b1-988f-d0e3b7c93ca1"))
        .await
        .unwrap();
    let (_c1, s1) = establish_in_memory_pair(&local, &peer).await;
    manager
        .install_manual_session(
            &attempt,
            PendingPairing {
                connection: s1,
                hostname: "peer-a".into(),
                remote_public_key: peer.public_key().to_vec(),
                handshake_hash: vec![41; 32],
                address: "192.168.1.10".into(),
                interface: "lan".into(),
                remote_invite: None,
                direction: PairingDirection::Outbound,
            },
        )
        .await
        .unwrap();
    let sid1 = manager.status().await.peer.unwrap().session_id.unwrap();

    // Replace session #1 with session #2 (same direction replacement).
    let (mut c2, s2) = establish_in_memory_pair(&local, &peer).await;
    manager
        .install_session(PendingPairing {
            connection: s2,
            hostname: "peer-a".into(),
            remote_public_key: peer.public_key().to_vec(),
            handshake_hash: vec![42; 32],
            address: "192.168.1.10".into(),
            interface: "lan".into(),
            remote_invite: None,
            direction: PairingDirection::Outbound,
        })
        .await
        .unwrap();
    let status2 = manager.status().await;
    let sid2 = status2.peer.as_ref().and_then(|p| p.session_id).unwrap();
    assert_ne!(sid1, sid2);

    // Cancelling with the OLD attempt ID or OLD session ID must NOT cancel session #2.
    let after_old_attempt = manager
        .cancel_manual_handshake("b7aa2fdf-0681-46b1-988f-d0e3b7c93ca1")
        .await
        .unwrap();
    assert_eq!(after_old_attempt.phase, PairingPhase::Verification);
    assert_eq!(
        after_old_attempt.peer.as_ref().and_then(|p| p.session_id),
        Some(sid2)
    );

    let after_old_session = manager.cancel_session(sid1).await;
    assert_eq!(after_old_session.phase, PairingPhase::Verification);
    assert_eq!(
        after_old_session.peer.as_ref().and_then(|p| p.session_id),
        Some(sid2)
    );

    // Cancelling with the CURRENT displayed session ID #2 cancels session #2 cleanly.
    let after_current_session = manager.cancel_session(sid2).await;
    assert_eq!(after_current_session.phase, PairingPhase::Cancelled);
    assert!(after_current_session.peer.is_none());
    let cancel_frame = tokio::time::timeout(Duration::from_secs(1), c2.read_frame())
        .await
        .unwrap();
    match cancel_frame {
        Ok(frame) => assert_eq!(frame.command, Command::PairingCancel),
        Err(crate::protocol::ProtocolError::Io(error)) => {
            assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof)
        }
        Err(error) => panic!("unexpected peer read error: {error}"),
    }
}
