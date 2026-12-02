use super::*;

use super::registry::PeersCommand;

pub(super) async fn handle(command: PeersCommand, req: Request, state: &ApiState) -> Response {
    match command {
        PeersCommand::GetPeers => {
            let settings = state.settings.lock().await.clone();
            let mode = settings.connection_mode.clone();
            let discovery = network::cached_discover_peers(&mode).await;
            Response {
                ok: true,
                data: Some(peer_snapshot_data(&state.identity, &settings, discovery)),
                error: None,
            }
        }

        PeersCommand::RefreshPeers => {
            match network::request_peer_refresh_and_wait(&state.settings).await {
                Ok(()) => {
                    let settings = state.settings.lock().await.clone();
                    let mode = settings.connection_mode.clone();
                    let discovery = network::cached_discover_peers(&mode).await;
                    Response {
                        ok: true,
                        data: Some(peer_snapshot_data(&state.identity, &settings, discovery)),
                        error: None,
                    }
                }
                Err(error) => Response {
                    ok: false,
                    data: None,
                    error: Some(error.into()),
                },
            }
        }

        PeersCommand::ProbePeerAddress => {
            let address = req
                .address
                .as_deref()
                .or(req.hostname.as_deref())
                .unwrap_or_default()
                .trim();
            match network::lan::probe_lan_address(address, &state.settings).await {
                Ok(peer) => {
                    let latency_ms = peer
                        .candidates
                        .iter()
                        .find(|candidate| candidate.interface == network::ConnectionInterface::Lan)
                        .and_then(|candidate| candidate.latency);
                    let _ = network::request_peer_refresh_and_wait(&state.settings).await;
                    Response {
                        ok: true,
                        data: Some(serde_json::json!({
                            "hostname": peer.hostname,
                            "address": peer.address,
                            "latency_ms": latency_ms,
                        })),
                        error: None,
                    }
                }
                Err(error) => Response {
                    ok: false,
                    data: None,
                    error: Some(ResponseError::with_code(
                        error.to_string(),
                        tailsync_runtime::contracts::StableErrorCode::from_manual_lan_probe(&error),
                    )),
                },
            }
        }

        PeersCommand::TogglePeer => {
            let hostname = req.hostname.as_deref().unwrap_or_default().trim();
            if hostname.is_empty() {
                return Response {
                    ok: false,
                    data: None,
                    error: Some("missing hostname".into()),
                };
            }
            let enabled = req.enabled.unwrap_or(true);
            let result = state
                .settings
                .lock()
                .await
                .toggle_peer(hostname, enabled)
                .map_err(|error| error.to_string());
            if result.is_ok() && !enabled {
                network::lan::clear_peer_lan_hints(hostname);
                state.pool.lock().await.disconnect_hostname(hostname);
                crate::audio::revoke_peer(hostname);
            }
            match result {
                Ok(()) => Response {
                    ok: true,
                    data: None,
                    error: None,
                },
                Err(error) => Response {
                    ok: false,
                    data: None,
                    error: Some(error.into()),
                },
            }
        }

        PeersCommand::TrustPeer => {
            let hostname = req.hostname.as_deref().unwrap_or_default().trim();
            let public_key = req.public_key.as_deref().unwrap_or_default();
            let address = req
                .address
                .as_deref()
                .filter(|value| !value.trim().is_empty());
            let result = identity::trust_peer(
                &state.identity,
                &state.settings,
                &|settings: &crate::crypto::Settings| {
                    settings.save().map_err(|error| error.to_string())
                },
                hostname,
                public_key,
                address,
            )
            .await
            .map_err(|failure| match failure {
                identity::TrustPeerFailure::InvalidHostname => "invalid hostname".to_string(),
                identity::TrustPeerFailure::SelfPairing => {
                    "cannot pair this device with itself".to_string()
                }
                identity::TrustPeerFailure::Key(error)
                | identity::TrustPeerFailure::Interface(error)
                | identity::TrustPeerFailure::Trust(error) => error,
            });
            if result.is_ok() {
                network::lan::clear_peer_lan_hints(hostname);
                state.pool.lock().await.disconnect_hostname(hostname);
                crate::audio::revoke_peer(hostname);
                network::clear_protocol_compatibility_error(hostname);
            }
            match result {
                Ok(fingerprint) => Response {
                    ok: true,
                    data: Some(serde_json::json!({ "fingerprint": fingerprint })),
                    error: None,
                },
                Err(error) => Response {
                    ok: false,
                    data: None,
                    error: Some(error.into()),
                },
            }
        }

        PeersCommand::ForgetPeer => {
            let hostname = req.hostname.as_deref().unwrap_or_default().trim();
            if hostname.is_empty() {
                return Response {
                    ok: false,
                    data: None,
                    error: Some("missing hostname".into()),
                };
            }
            let result = state
                .pairing
                .revoke_peer(hostname)
                .await
                .map_err(|error| error.to_string());
            state.pool.lock().await.disconnect_hostname(hostname);
            crate::audio::revoke_peer(hostname);
            network::lan::clear_peer_lan_hints(hostname);
            network::clear_protocol_compatibility_error(hostname);
            match result {
                Ok(()) => Response {
                    ok: true,
                    data: None,
                    error: None,
                },
                Err(error) => Response {
                    ok: false,
                    data: None,
                    error: Some(error.into()),
                },
            }
        }

        PeersCommand::TestConnection => {
            let hostname = req.hostname.as_deref().unwrap_or_default().trim();
            if hostname.is_empty() {
                return Response {
                    ok: false,
                    data: None,
                    error: Some("missing address".into()),
                };
            }
            match network::test_connection(hostname).await {
                Ok(route) => {
                    network::record_address_test_success(hostname, route.latency_ms);
                    Response {
                        ok: true,
                        data: Some(serde_json::json!({
                            "latency_ms": route.latency_ms,
                            "path": route.path,
                        })),
                        error: None,
                    }
                }
                Err(error) => {
                    network::record_address_test_failure(hostname);
                    Response {
                        ok: false,
                        data: None,
                        error: Some(error.into()),
                    }
                }
            }
        }

        PeersCommand::ReconnectPeers => {
            network::request_iroh_network_recovery();
            state.pool.lock().await.disconnect_all();
            crate::clipboard::request_wake_recovery();
            network::clear_peer_cache().await;
            Response {
                ok: true,
                data: None,
                error: None,
            }
        }
    }
}
