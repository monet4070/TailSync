use snow::{Builder, HandshakeState};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;
use tokio::time::timeout;

use crate::identity::{DeviceIdentity, NOISE_PROTOCOL};
use crate::protocol::{self, Command, Frame, ProtocolError};

use super::{
    capabilities_for_wire, decode_handshake_advertisement,
    decode_handshake_advertisement_with_lan_ips, decode_lan_hint_payload,
    encode_handshake_advertisement, encode_handshake_advertisement_with_lan_ips,
    encode_lan_hint_payload, AcceptedConnection, CapabilitySet, CapabilitySwitches,
    ConnectionFailure, ConnectionFailureKind, HandshakePurpose, PeerIdentity, SecureConnection,
    SessionIo, TRANSPORT_WRITE_IDLE_TIMEOUT,
};

pub async fn connect<S>(
    stream: S,
    identity: &DeviceIdentity,
    local_info: PeerIdentity,
    expected_hostname: &str,
    expected_public_key: &[u8],
) -> Result<SecureConnection, Box<dyn std::error::Error + Send + Sync>>
where
    S: SessionIo + 'static,
{
    connect_with_capabilities(
        stream,
        identity,
        local_info,
        expected_hostname,
        expected_public_key,
        CapabilitySwitches::default(),
    )
    .await
}

pub async fn connect_with_capabilities<S>(
    stream: S,
    identity: &DeviceIdentity,
    local_info: PeerIdentity,
    expected_hostname: &str,
    expected_public_key: &[u8],
    switches: CapabilitySwitches,
) -> Result<SecureConnection, Box<dyn std::error::Error + Send + Sync>>
where
    S: SessionIo + 'static,
{
    connect_with_advertised_capabilities(
        stream,
        identity,
        local_info,
        expected_hostname,
        expected_public_key,
        switches.serviceable_advertisement(),
    )
    .await
}

pub async fn connect_with_advertised_capabilities<S>(
    stream: S,
    identity: &DeviceIdentity,
    local_info: PeerIdentity,
    expected_hostname: &str,
    expected_public_key: &[u8],
    local_capabilities: CapabilitySet,
) -> Result<SecureConnection, Box<dyn std::error::Error + Send + Sync>>
where
    S: SessionIo + 'static,
{
    connect_with_advertised_capabilities_and_lan_ips(
        stream,
        identity,
        local_info,
        expected_hostname,
        expected_public_key,
        local_capabilities,
        None,
    )
    .await
}

pub async fn connect_with_advertised_capabilities_and_lan_ips<S>(
    mut stream: S,
    identity: &DeviceIdentity,
    local_info: PeerIdentity,
    expected_hostname: &str,
    expected_public_key: &[u8],
    local_capabilities: CapabilitySet,
    local_lan_ips: Option<&[String]>,
) -> Result<SecureConnection, Box<dyn std::error::Error + Send + Sync>>
where
    S: SessionIo + 'static,
{
    let mut handshake = build_handshake(identity, true)?;
    let mut output = vec![0u8; protocol::MAX_HANDSHAKE_PAYLOAD_SIZE];
    let length = handshake.write_message(&[], &mut output)?;
    write_plain_frame(&mut stream, Command::HandshakeReq, &output[..length]).await?;

    let ack = read_handshake_response(&mut stream).await?;
    if ack.command == Command::PeerError {
        tracing::warn!(
            expected_hostname = %expected_hostname,
            "secure handshake rejected: {}",
            String::from_utf8_lossy(&ack.payload)
        );
        return Err(
            ConnectionFailure::from_peer_error(&String::from_utf8_lossy(&ack.payload)).into(),
        );
    }
    if ack.command != Command::HandshakeAck {
        return Err(ConnectionFailure::new(
            ConnectionFailureKind::InvalidAdvertisement,
            "Handshake rejected",
        )
        .into());
    }
    let length = handshake.read_message(&ack.payload, &mut output)?;
    let (peer_info, peer_capabilities, wire_version) =
        decode_handshake_advertisement(&output[..length])?;
    validate_peer_identity(&peer_info)?;
    let remote_key = handshake
        .get_remote_static()
        .ok_or_else(|| {
            ConnectionFailure::new(
                ConnectionFailureKind::InvalidAdvertisement,
                "Responder did not provide a static identity",
            )
        })?
        .to_vec();
    if peer_info.hostname != expected_hostname || remote_key != expected_public_key {
        tracing::warn!(
            expected_hostname = %expected_hostname,
            actual_hostname = %peer_info.hostname,
            peer_id = %crate::observability::peer_id(&remote_key),
            "secure handshake identity mismatch"
        );
        return Err(ConnectionFailure::new(
            ConnectionFailureKind::IdentityMismatch,
            format!("Peer identity mismatch for {expected_hostname}"),
        )
        .into());
    }

    output.fill(0);
    // Responder static key and hostname are verified above, so Message 3 may
    // safely include local LAN hints for in-band LAN discovery.
    let local_payload =
        encode_handshake_advertisement_with_lan_ips(local_info, local_capabilities, local_lan_ips)?;
    let length = handshake.write_message(&local_payload, &mut output)?;
    write_plain_frame(&mut stream, Command::HandshakeFinish, &output[..length]).await?;

    let session_id = crate::observability::session_id(handshake.get_handshake_hash());
    let transport = handshake.into_transport_mode()?;
    let mut secure = SecureConnection {
        stream: Box::new(stream),
        transport,
        read_buffer: Vec::new(),
        partial_header: [0; 2],
        partial_header_len: 0,
        partial_record: Vec::new(),
        partial_expected: None,
        peer_identity: peer_info,
        remote_public_key: remote_key.clone(),
        session_id,
        advertised_lazy_receive_disabled: local_capabilities.lazy_clipboard_receive_disabled,
        negotiated_capabilities: capabilities_for_wire(
            CapabilitySet::negotiate(local_capabilities, peer_capabilities),
            wire_version,
        ),
        wire_version,
        remote_lan_ips: None,
    };
    let ready = secure.read_frame().await?;
    match ready.command {
        Command::HandshakeReady => {
            secure.remote_lan_ips = decode_lan_hint_payload(&ready.payload);
            tracing::info!(
                session_id = %secure.session_id(),
                peer = %secure.peer_identity.hostname,
                peer_id = %crate::observability::peer_id(&remote_key),
                purpose = "connection",
                wire_version = secure.wire_version(),
                local_file_window = local_capabilities.file_sliding_window,
                local_image_chunks = local_capabilities.image_compressed_chunks,
                peer_file_window = peer_capabilities.file_sliding_window,
                peer_image_chunks = peer_capabilities.image_compressed_chunks,
                negotiated_file_window = secure.negotiated_capabilities().file_sliding_window,
                negotiated_image_chunks = secure.negotiated_capabilities().image_compressed_chunks,
                "secure handshake ready"
            );
            Ok(secure)
        }
        Command::PeerError => {
            tracing::warn!(
                peer = %secure.peer_identity.hostname,
                "secure handshake confirmation rejected: {}",
                String::from_utf8_lossy(&ready.payload)
            );
            Err(ConnectionFailure::from_peer_error(&String::from_utf8_lossy(&ready.payload)).into())
        }
        _ => Err(ConnectionFailure::new(
            ConnectionFailureKind::InvalidAdvertisement,
            "Secure handshake confirmation missing",
        )
        .into()),
    }
}

#[cfg(test)]
pub(super) async fn connect_with_test_capabilities<S>(
    stream: S,
    identity: &DeviceIdentity,
    local_info: PeerIdentity,
    expected_hostname: &str,
    expected_public_key: &[u8],
    local_capabilities: CapabilitySet,
) -> Result<SecureConnection, Box<dyn std::error::Error + Send + Sync>>
where
    S: SessionIo + 'static,
{
    connect_with_advertised_capabilities(
        stream,
        identity,
        local_info,
        expected_hostname,
        expected_public_key,
        local_capabilities,
    )
    .await
}

pub async fn connect_pairing<S>(
    stream: S,
    identity: &DeviceIdentity,
    local_info: PeerIdentity,
) -> Result<AcceptedConnection, Box<dyn std::error::Error + Send + Sync>>
where
    S: SessionIo + 'static,
{
    connect_pairing_with_capabilities(
        stream,
        identity,
        local_info,
        CapabilitySwitches::runtime_defaults(),
    )
    .await
}

pub async fn connect_pairing_with_capabilities<S>(
    mut stream: S,
    identity: &DeviceIdentity,
    local_info: PeerIdentity,
    switches: CapabilitySwitches,
) -> Result<AcceptedConnection, Box<dyn std::error::Error + Send + Sync>>
where
    S: SessionIo + 'static,
{
    let local_capabilities = CapabilitySet {
        pairing_commit_proof: switches.pairing_commit_proof,
        composite_clipboard: false,
        ..CapabilitySet::disabled()
    };
    let mut handshake = build_handshake(identity, true)?;
    let mut output = vec![0u8; protocol::MAX_HANDSHAKE_PAYLOAD_SIZE];
    let length = handshake.write_message(&[], &mut output)?;
    write_plain_frame(&mut stream, Command::PairingHandshakeReq, &output[..length]).await?;

    let ack = read_handshake_response(&mut stream).await?;
    if ack.command == Command::PeerError {
        tracing::warn!(
            purpose = "pairing",
            "secure pairing rejected: {}",
            String::from_utf8_lossy(&ack.payload)
        );
        return Err(
            ConnectionFailure::from_peer_error(&String::from_utf8_lossy(&ack.payload)).into(),
        );
    }
    if ack.command != Command::PairingHandshakeAck {
        return Err(ConnectionFailure::new(
            ConnectionFailureKind::InvalidAdvertisement,
            "Pairing handshake rejected",
        )
        .into());
    }
    let length = handshake.read_message(&ack.payload, &mut output)?;
    let (peer_identity, peer_capabilities, _) = decode_handshake_advertisement(&output[..length])?;
    validate_peer_identity(&peer_identity)?;
    let remote_public_key = handshake
        .get_remote_static()
        .ok_or_else(|| {
            ConnectionFailure::new(
                ConnectionFailureKind::InvalidAdvertisement,
                "Responder did not provide a static identity",
            )
        })?
        .to_vec();

    output.fill(0);
    let local_payload = encode_handshake_advertisement(local_info, local_capabilities)?;
    let length = handshake.write_message(&local_payload, &mut output)?;
    write_plain_frame(
        &mut stream,
        Command::PairingHandshakeFinish,
        &output[..length],
    )
    .await?;
    let handshake_hash = handshake.get_handshake_hash().to_vec();
    let session_id = crate::observability::session_id(&handshake_hash);
    let transport = handshake.into_transport_mode()?;
    let mut connection = SecureConnection {
        stream: Box::new(stream),
        transport,
        read_buffer: Vec::new(),
        partial_header: [0; 2],
        partial_header_len: 0,
        partial_record: Vec::new(),
        partial_expected: None,
        peer_identity: peer_identity.clone(),
        remote_public_key: remote_public_key.clone(),
        session_id,
        advertised_lazy_receive_disabled: false,
        negotiated_capabilities: CapabilitySet::negotiate(local_capabilities, peer_capabilities),
        wire_version: protocol::LEGACY_VERSION,
        remote_lan_ips: None,
    };
    let ready = connection.read_frame().await?;
    match ready.command {
        Command::HandshakeReady => {
            tracing::info!(
                session_id = %connection.session_id(),
                peer = %peer_identity.hostname,
                peer_id = %crate::observability::peer_id(&remote_public_key),
                purpose = "pairing",
                "secure handshake ready"
            );
            Ok(AcceptedConnection {
                connection,
                peer_identity,
                remote_public_key,
                handshake_hash,
                purpose: HandshakePurpose::Pairing,
            })
        }
        Command::PeerError => {
            tracing::warn!(
                peer = %connection.peer_identity.hostname,
                purpose = "pairing",
                "secure pairing confirmation rejected: {}",
                String::from_utf8_lossy(&ready.payload)
            );
            Err(ConnectionFailure::from_peer_error(&String::from_utf8_lossy(&ready.payload)).into())
        }
        _ => Err(ConnectionFailure::new(
            ConnectionFailureKind::InvalidAdvertisement,
            "Secure pairing confirmation missing",
        )
        .into()),
    }
}

#[allow(dead_code)]
#[doc(hidden)]
pub async fn accept<S>(
    stream: S,
    identity: &DeviceIdentity,
    local_info: PeerIdentity,
) -> Result<AcceptedConnection, Box<dyn std::error::Error + Send + Sync>>
where
    S: SessionIo + 'static,
{
    accept_inner(
        stream,
        identity,
        local_info,
        None,
        CapabilitySet::disabled(),
    )
    .await
}

pub async fn accept_with_pairing_window<S>(
    stream: S,
    identity: &DeviceIdentity,
    local_info: PeerIdentity,
    pairing_enabled: watch::Receiver<bool>,
) -> Result<AcceptedConnection, Box<dyn std::error::Error + Send + Sync>>
where
    S: SessionIo + 'static,
{
    accept_inner(
        stream,
        identity,
        local_info,
        Some(pairing_enabled),
        CapabilitySet {
            pairing_commit_proof: CapabilitySwitches::runtime_defaults().pairing_commit_proof,
            composite_clipboard: false,
            ..CapabilitySet::disabled()
        },
    )
    .await
}

pub async fn accept_with_pairing_window_and_capabilities<S>(
    stream: S,
    identity: &DeviceIdentity,
    local_info: PeerIdentity,
    pairing_enabled: watch::Receiver<bool>,
    switches: CapabilitySwitches,
) -> Result<AcceptedConnection, Box<dyn std::error::Error + Send + Sync>>
where
    S: SessionIo + 'static,
{
    accept_with_advertised_capabilities(
        stream,
        identity,
        local_info,
        pairing_enabled,
        switches.serviceable_advertisement(),
    )
    .await
}

pub async fn accept_with_advertised_capabilities<S>(
    stream: S,
    identity: &DeviceIdentity,
    local_info: PeerIdentity,
    pairing_enabled: watch::Receiver<bool>,
    local_capabilities: CapabilitySet,
) -> Result<AcceptedConnection, Box<dyn std::error::Error + Send + Sync>>
where
    S: SessionIo + 'static,
{
    accept_inner(
        stream,
        identity,
        local_info,
        Some(pairing_enabled),
        local_capabilities,
    )
    .await
}

#[cfg(test)]
pub(super) async fn accept_with_test_capabilities<S>(
    stream: S,
    identity: &DeviceIdentity,
    local_info: PeerIdentity,
    local_capabilities: CapabilitySet,
) -> Result<AcceptedConnection, Box<dyn std::error::Error + Send + Sync>>
where
    S: SessionIo + 'static,
{
    accept_inner(stream, identity, local_info, None, local_capabilities).await
}

async fn accept_inner<S>(
    mut stream: S,
    identity: &DeviceIdentity,
    local_info: PeerIdentity,
    mut pairing_enabled: Option<watch::Receiver<bool>>,
    local_capabilities: CapabilitySet,
) -> Result<AcceptedConnection, Box<dyn std::error::Error + Send + Sync>>
where
    S: SessionIo + 'static,
{
    const ACCEPT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
    let mut handshake = build_handshake(identity, false)?;
    let mut output = vec![0u8; protocol::MAX_HANDSHAKE_PAYLOAD_SIZE];
    let request_result = timeout(
        ACCEPT_HANDSHAKE_TIMEOUT,
        read_plain_frame(&mut stream, protocol::MAX_HANDSHAKE_PAYLOAD_SIZE),
    )
    .await
    .map_err(|_| {
        ConnectionFailure::new(
            ConnectionFailureKind::TimedOut,
            "secure handshake request timed out",
        )
    })?;
    let request = match request_result {
        Ok(request) => request,
        Err(ProtocolError::UnsupportedVersion(peer_version)) => {
            let failure = ConnectionFailure::from_protocol_error(
                ProtocolError::UnsupportedVersion(peer_version),
            );
            let _ = write_plain_frame_with_version(
                &mut stream,
                Command::PeerError,
                failure.message().as_bytes(),
                peer_version,
            )
            .await;
            return Err(failure.into());
        }
        Err(error) => return Err(ConnectionFailure::from_protocol_error(error).into()),
    };
    let purpose = match request.command {
        Command::HandshakeReq => HandshakePurpose::Connection,
        Command::PairingHandshakeReq => HandshakePurpose::Pairing,
        _ => {
            return Err(ConnectionFailure::new(
                ConnectionFailureKind::InvalidAdvertisement,
                "Expected handshake request",
            )
            .into())
        }
    };
    if purpose == HandshakePurpose::Pairing
        && pairing_enabled
            .as_ref()
            .is_some_and(|enabled| !*enabled.borrow())
    {
        let failure = ConnectionFailure::new(
            ConnectionFailureKind::WindowClosed,
            "Pairing window is closed",
        );
        write_plain_frame(
            &mut stream,
            Command::PeerError,
            failure.message().as_bytes(),
        )
        .await?;
        return Err(failure.into());
    }
    handshake.read_message(&request.payload, &mut output)?;

    let local_payload = encode_handshake_advertisement(local_info, local_capabilities)?;
    let length = handshake.write_message(&local_payload, &mut output)?;
    let ack_command = match purpose {
        HandshakePurpose::Connection => Command::HandshakeAck,
        HandshakePurpose::Pairing => Command::PairingHandshakeAck,
    };
    write_plain_frame(&mut stream, ack_command, &output[..length]).await?;

    let finish = if purpose == HandshakePurpose::Pairing {
        timeout(
            ACCEPT_HANDSHAKE_TIMEOUT,
            read_pairing_frame(
                &mut stream,
                protocol::MAX_HANDSHAKE_PAYLOAD_SIZE,
                pairing_enabled.as_mut(),
            ),
        )
        .await
        .map_err(|_| {
            ConnectionFailure::new(
                ConnectionFailureKind::TimedOut,
                "secure pairing handshake timed out",
            )
        })??
    } else {
        timeout(
            ACCEPT_HANDSHAKE_TIMEOUT,
            read_plain_frame(&mut stream, protocol::MAX_HANDSHAKE_PAYLOAD_SIZE),
        )
        .await
        .map_err(|_| {
            ConnectionFailure::new(
                ConnectionFailureKind::TimedOut,
                "secure handshake finish timed out",
            )
        })??
    };
    let expected_finish = match purpose {
        HandshakePurpose::Connection => Command::HandshakeFinish,
        HandshakePurpose::Pairing => Command::PairingHandshakeFinish,
    };
    if finish.command != expected_finish {
        return Err(ConnectionFailure::new(
            ConnectionFailureKind::InvalidAdvertisement,
            "Expected handshake finish",
        )
        .into());
    }
    let length = handshake.read_message(&finish.payload, &mut output)?;
    let (peer_info, peer_capabilities, remote_wire_version, peer_lan_ips) =
        decode_handshake_advertisement_with_lan_ips(&output[..length])?;
    validate_peer_identity(&peer_info)?;
    let remote_key = handshake
        .get_remote_static()
        .ok_or_else(|| {
            ConnectionFailure::new(
                ConnectionFailureKind::InvalidAdvertisement,
                "Initiator did not provide a static identity",
            )
        })?
        .to_vec();
    let handshake_hash = handshake.get_handshake_hash().to_vec();
    let session_id = crate::observability::session_id(&handshake_hash);
    let transport = handshake.into_transport_mode()?;
    let wire_version = if purpose == HandshakePurpose::Pairing {
        protocol::LEGACY_VERSION
    } else {
        remote_wire_version
    };
    let negotiated_capabilities = capabilities_for_wire(
        CapabilitySet::negotiate(local_capabilities, peer_capabilities),
        wire_version,
    );
    tracing::info!(
        session_id = %session_id,
        peer = %peer_info.hostname,
        peer_id = %crate::observability::peer_id(&remote_key),
        purpose = ?purpose,
        wire_version,
        local_file_window = local_capabilities.file_sliding_window,
        local_image_chunks = local_capabilities.image_compressed_chunks,
        peer_file_window = peer_capabilities.file_sliding_window,
        peer_image_chunks = peer_capabilities.image_compressed_chunks,
        negotiated_file_window = negotiated_capabilities.file_sliding_window,
        negotiated_image_chunks = negotiated_capabilities.image_compressed_chunks,
        "secure handshake accepted"
    );
    Ok(AcceptedConnection {
        connection: SecureConnection {
            stream: Box::new(stream),
            transport,
            read_buffer: Vec::new(),
            partial_header: [0; 2],
            partial_header_len: 0,
            partial_record: Vec::new(),
            partial_expected: None,
            peer_identity: peer_info.clone(),
            remote_public_key: remote_key.clone(),
            session_id,
            advertised_lazy_receive_disabled: local_capabilities.lazy_clipboard_receive_disabled,
            negotiated_capabilities,
            wire_version,
            remote_lan_ips: if purpose == HandshakePurpose::Connection {
                peer_lan_ips
            } else {
                None
            },
        },
        peer_identity: peer_info,
        remote_public_key: remote_key,
        handshake_hash,
        purpose,
    })
}

async fn read_pairing_frame<S>(
    stream: &mut S,
    max_payload: usize,
    pairing_enabled: Option<&mut watch::Receiver<bool>>,
) -> Result<Frame, ConnectionFailure>
where
    S: SessionIo,
{
    let Some(pairing_enabled) = pairing_enabled else {
        return read_plain_frame(stream, max_payload)
            .await
            .map_err(ConnectionFailure::from_protocol_error);
    };
    if !*pairing_enabled.borrow() {
        return Err(ConnectionFailure::new(
            ConnectionFailureKind::WindowClosed,
            "Pairing window is closed",
        ));
    }
    // `read_plain_frame` drives `read_exact`, which is not cancel-safe: a
    // future dropped mid-frame loses the bytes already consumed and desyncs
    // the stream. Pin one read future and keep polling it while the window
    // stays open, so a window signal never abandons a partially read frame.
    let read = read_plain_frame(stream, max_payload);
    tokio::pin!(read);
    loop {
        tokio::select! {
            result = &mut read => {
                return result.map_err(ConnectionFailure::from_protocol_error);
            }
            changed = pairing_enabled.changed() => {
                match changed {
                    Ok(()) if !*pairing_enabled.borrow() => {
                        return Err(ConnectionFailure::new(
                            ConnectionFailureKind::WindowClosed,
                            "Pairing window was closed",
                        ));
                    }
                    Ok(()) => continue,
                    Err(_) => {
                        return Err(ConnectionFailure::new(
                            ConnectionFailureKind::WindowClosed,
                            "Pairing window was closed",
                        ))
                    }
                }
            }
        }
    }
}

pub async fn write_ready(
    secure: &mut SecureConnection,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let frame = Frame::try_new(Command::HandshakeReady, 0, 0, Vec::new())?;
    secure.write_frame(&frame).await
}

/// Send `Command::HandshakeReady` after authentication, optionally attaching
/// local LAN IPv4 hints for in-band LAN discovery over Iroh or Tailscale.
/// Older peers ignore `HandshakeReady` payload bytes.
pub async fn write_ready_with_lan_ips(
    secure: &mut SecureConnection,
    lan_ips: &[String],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let payload = encode_lan_hint_payload(lan_ips)?;
    let frame = Frame::try_new(Command::HandshakeReady, 0, 0, payload)?;
    secure.write_frame(&frame).await
}

pub async fn write_error(
    secure: &mut SecureConnection,
    message: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let payload = message.as_bytes();
    let length = payload.len().min(protocol::MAX_CONTROL_PAYLOAD_SIZE);
    let frame = Frame::try_new(Command::PeerError, 0, 0, payload[..length].to_vec())?;
    secure.write_frame(&frame).await
}

/// v5 peer-error payload with a fixed protocol code. No untrusted image
/// bytes or local paths are reflected to the sender.
pub async fn write_image_chunk_error(
    secure: &mut SecureConnection,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    const PAYLOAD: &[u8] =
        br#"{"schema_version":1,"code":"invalid_image_chunk","retryable":false}"#;
    let frame = Frame::try_new(Command::PeerError, 0, 0, PAYLOAD.to_vec())?;
    secure.write_frame(&frame).await
}

pub(super) fn build_handshake(
    identity: &DeviceIdentity,
    initiator: bool,
) -> Result<HandshakeState, Box<dyn std::error::Error + Send + Sync>> {
    let params = NOISE_PROTOCOL.parse()?;
    let builder = Builder::new(params).local_private_key(identity.private_key())?;
    if initiator {
        Ok(builder.build_initiator()?)
    } else {
        Ok(builder.build_responder()?)
    }
}

fn validate_peer_identity(identity: &PeerIdentity) -> Result<(), ConnectionFailure> {
    if identity.hostname.is_empty() || identity.hostname.len() > 255 {
        return Err(ConnectionFailure::new(
            ConnectionFailureKind::InvalidAdvertisement,
            "Invalid peer hostname",
        ));
    }
    if identity.tailscale_ip.len() > 64 {
        return Err(ConnectionFailure::new(
            ConnectionFailureKind::InvalidAdvertisement,
            "Invalid peer address metadata",
        ));
    }
    if let Some(endpoint_id) = &identity.iroh_endpoint_id {
        crate::iroh_transport::canonical_endpoint_id(endpoint_id).map_err(|error| {
            ConnectionFailure::new(ConnectionFailureKind::InvalidAdvertisement, error)
        })?;
    }
    Ok(())
}

async fn write_plain_frame<S>(
    stream: &mut S,
    command: Command,
    payload: &[u8],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    S: AsyncWrite + Unpin + Send,
{
    if payload.len() > command.payload_limit() {
        return Err(ProtocolError::CommandPayloadTooLarge {
            command,
            actual: payload.len(),
            limit: command.payload_limit(),
        }
        .into());
    }
    let frame = Frame::try_new(command, 0, 0, payload.to_vec())?;
    write_all_with_timeout(stream, &frame.encode_with_version(protocol::LEGACY_VERSION)).await?;
    flush_with_timeout(stream).await?;
    Ok(())
}

async fn read_handshake_response<S>(stream: &mut S) -> Result<Frame, ConnectionFailure>
where
    S: AsyncRead + Unpin + Send,
{
    read_plain_frame(stream, protocol::MAX_HANDSHAKE_PAYLOAD_SIZE)
        .await
        .map_err(ConnectionFailure::from_protocol_error)
}

async fn write_plain_frame_with_version<S>(
    stream: &mut S,
    command: Command,
    payload: &[u8],
    version: u8,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>>
where
    S: AsyncWrite + Unpin + Send,
{
    if payload.len() > command.payload_limit() {
        return Err(ProtocolError::CommandPayloadTooLarge {
            command,
            actual: payload.len(),
            limit: command.payload_limit(),
        }
        .into());
    }
    let frame = Frame::try_new(command, 0, 0, payload.to_vec())?;
    write_all_with_timeout(stream, &frame.encode_with_version(version)).await?;
    flush_with_timeout(stream).await?;
    Ok(())
}

pub(super) async fn write_all_with_timeout<S>(stream: &mut S, bytes: &[u8]) -> std::io::Result<()>
where
    S: AsyncWrite + Unpin + ?Sized,
{
    timeout(TRANSPORT_WRITE_IDLE_TIMEOUT, stream.write_all(bytes))
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out writing transport data",
            )
        })?
}

pub(super) async fn flush_with_timeout<S>(stream: &mut S) -> std::io::Result<()>
where
    S: AsyncWrite + Unpin + ?Sized,
{
    timeout(TRANSPORT_WRITE_IDLE_TIMEOUT, stream.flush())
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out flushing transport data",
            )
        })?
}

pub(super) async fn read_plain_frame<S>(
    stream: &mut S,
    max_payload: usize,
) -> Result<Frame, ProtocolError>
where
    S: AsyncRead + Unpin + Send,
{
    let mut header = [0u8; protocol::HEADER_SIZE];
    stream.read_exact(&mut header).await?;
    if header[..4] != protocol::MAGIC {
        return Err(ProtocolError::InvalidMagic);
    }
    if header[4] != protocol::LEGACY_VERSION {
        let payload_length =
            u32::from_be_bytes([header[12], header[13], header[14], header[15]]) as usize;
        if payload_length > max_payload {
            return Err(ProtocolError::PayloadTooLarge(payload_length));
        }
        let remaining_length = payload_length
            .checked_add(protocol::CHECKSUM_SIZE)
            .ok_or(ProtocolError::PayloadTooLarge(payload_length))?;
        let mut remaining = vec![0u8; remaining_length];
        stream.read_exact(&mut remaining).await?;
        return Err(ProtocolError::UnsupportedVersion(header[4]));
    }
    let command_code = u16::from_be_bytes([header[6], header[7]]);
    let command =
        Command::from_u16(command_code).ok_or(ProtocolError::UnknownCommand(command_code))?;
    let payload_length =
        u32::from_be_bytes([header[12], header[13], header[14], header[15]]) as usize;
    let limit = max_payload.min(command.payload_limit());
    if payload_length > limit {
        return Err(ProtocolError::CommandPayloadTooLarge {
            command,
            actual: payload_length,
            limit,
        });
    }
    let mut encoded =
        Vec::with_capacity(protocol::HEADER_SIZE + payload_length + protocol::CHECKSUM_SIZE);
    encoded.extend_from_slice(&header);
    let mut payload = vec![0u8; payload_length];
    stream.read_exact(&mut payload).await?;
    encoded.extend_from_slice(&payload);
    let mut checksum = [0u8; protocol::CHECKSUM_SIZE];
    stream.read_exact(&mut checksum).await?;
    encoded.extend_from_slice(&checksum);
    Frame::decode_with_version(&encoded, protocol::LEGACY_VERSION).map(|(frame, _)| frame)
}

#[cfg(test)]
mod pairing_read_tests {
    use super::*;
    use tokio::io::{duplex, AsyncWriteExt};

    fn frame_bytes(command: Command, payload: &[u8]) -> Vec<u8> {
        Frame::try_new(command, 0, 0, payload.to_vec())
            .unwrap()
            .encode_with_version(protocol::LEGACY_VERSION)
    }

    /// A pairing-window change while a frame is only partially received must
    /// not abandon the in-flight read: `read_exact` is not cancel-safe, so a
    /// dropped future would lose the bytes already consumed and desync the
    /// stream. Splits at `3` (inside the header) and `HEADER_SIZE + 2` (inside
    /// the payload) cover both halves called out in the review.
    #[tokio::test]
    async fn window_signal_preserves_a_partially_read_frame() {
        const PAYLOAD: &[u8] = b"pairing-window-payload";
        let bytes = frame_bytes(Command::HandshakeReady, PAYLOAD);
        for split in [3usize, protocol::HEADER_SIZE + 2] {
            let (mut peer, mut local) = duplex(4096);
            let (window_tx, mut window) = watch::channel(true);
            let first = bytes[..split].to_vec();
            let second = bytes[split..].to_vec();
            let writer = tokio::spawn(async move {
                peer.write_all(&first).await.unwrap();
                tokio::time::sleep(Duration::from_millis(30)).await;
                peer.write_all(&second).await.unwrap();
                peer.flush().await.unwrap();
            });
            let flipper = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                window_tx.send_replace(true);
                tokio::time::sleep(Duration::from_millis(60)).await;
            });
            let frame = read_pairing_frame(
                &mut local,
                protocol::MAX_HANDSHAKE_PAYLOAD_SIZE,
                Some(&mut window),
            )
            .await
            .expect("a partially read frame must survive a window signal");
            assert_eq!(frame.command, Command::HandshakeReady);
            assert_eq!(frame.payload, PAYLOAD);
            writer.await.unwrap();
            flipper.await.unwrap();
        }
    }
}
