import Foundation

extension ApiClient {
  struct DeviceSnapshot: Decodable {
    let hostname: String
    let tailscale_ip: String
    let routes: [PeerSnapshot.Route]
    let connection_mode: String
    let public_key: String
    let fingerprint: String
    let iroh_endpoint_id: String?

    init(from decoder: Decoder) throws {
      let values = try decoder.container(keyedBy: CodingKeys.self)
      hostname = try values.decodeIfPresent(String.self, forKey: .hostname) ?? "Unknown"
      tailscale_ip = try values.decodeIfPresent(String.self, forKey: .tailscale_ip) ?? ""
      routes = try values.decodeIfPresent([PeerSnapshot.Route].self, forKey: .routes) ?? []
      connection_mode =
        try values.decodeIfPresent(String.self, forKey: .connection_mode) ?? "tailscale"
      public_key = try values.decodeIfPresent(String.self, forKey: .public_key) ?? ""
      fingerprint = try values.decodeIfPresent(String.self, forKey: .fingerprint) ?? ""
      iroh_endpoint_id = try values.decodeIfPresent(String.self, forKey: .iroh_endpoint_id)
    }

    private enum CodingKeys: String, CodingKey {
      case hostname, tailscale_ip, routes, connection_mode, public_key, fingerprint, iroh_endpoint_id
    }
  }

  struct PeerSnapshot: Decodable, Identifiable {
    struct Route: Decodable {
      let interface: String
      let address: String
      let status: String
      let online: Bool
      let connected: Bool
      let latencyMs: Int?
      let pairingEndpoint: Bool
      let rttCapable: Bool

      init(from decoder: Decoder) throws {
        let values = try decoder.container(keyedBy: CodingKeys.self)
        interface = try values.decodeIfPresent(String.self, forKey: .interface) ?? "lan"
        address = try values.decodeIfPresent(String.self, forKey: .address) ?? ""
        status = try values.decodeIfPresent(String.self, forKey: .status) ?? "discovered"
        online = try values.decodeIfPresent(Bool.self, forKey: .online) ?? false
        connected = try values.decodeIfPresent(Bool.self, forKey: .connected) ?? false
        latencyMs =
          try values.decodeIfPresent(Int.self, forKey: .latencyMs)
          ?? values.decodeIfPresent(Int.self, forKey: .legacyLatency)
        pairingEndpoint = try values.decodeIfPresent(Bool.self, forKey: .pairingEndpoint) ?? false
        rttCapable =
          try values.decodeIfPresent(Bool.self, forKey: .rttCapable)
          ?? (interface != "iroh")
      }

      private enum CodingKeys: String, CodingKey {
        case interface, address, status, online, connected
        case latencyMs = "latency_ms"
        case legacyLatency = "latency"
        case pairingEndpoint = "pairing_endpoint"
        case rttCapable = "rtt_capable"
      }
    }

    struct Candidate: Decodable {
      let interface: String
      let address: String
      let online: Bool
      let latency: Int?
      let status: String
      let rttCapable: Bool

      init(from decoder: Decoder) throws {
        let values = try decoder.container(keyedBy: CodingKeys.self)
        interface = try values.decodeIfPresent(String.self, forKey: .interface) ?? "lan"
        address = try values.decodeIfPresent(String.self, forKey: .address) ?? ""
        online = try values.decodeIfPresent(Bool.self, forKey: .online) ?? false
        latency = try values.decodeIfPresent(Int.self, forKey: .latency)
        status =
          try values.decodeIfPresent(String.self, forKey: .status)
          ?? (online ? "online" : "discovered")
        rttCapable =
          try values.decodeIfPresent(Bool.self, forKey: .rttCapable)
          ?? (interface != "iroh")
      }

      private enum CodingKeys: String, CodingKey {
        case interface, address, online, latency, status
        case rttCapable = "rtt_capable"
      }
    }

    let hostname: String
    let tailscale_ip: String
    let address: String
    let online: Bool
    let enabled: Bool
    let connection_mode: String
    let trusted: Bool
    let fingerprint: String
    let current_interface: String?
    let current_address: String?
    let candidates: [Candidate]
    let routes: [Route]
    let status: String
    let protocolError: String?
    let requiredProtocolVersion: Int?
    var id: String { hostname }

    init(from decoder: Decoder) throws {
      let values = try decoder.container(keyedBy: CodingKeys.self)
      hostname = try values.decodeIfPresent(String.self, forKey: .hostname) ?? "Unknown"
      tailscale_ip = try values.decodeIfPresent(String.self, forKey: .tailscale_ip) ?? ""
      address = try values.decodeIfPresent(String.self, forKey: .address) ?? tailscale_ip
      online = try values.decodeIfPresent(Bool.self, forKey: .online) ?? false
      enabled = try values.decodeIfPresent(Bool.self, forKey: .enabled) ?? true
      connection_mode = try values.decodeIfPresent(String.self, forKey: .connection_mode) ?? ""
      trusted = try values.decodeIfPresent(Bool.self, forKey: .trusted) ?? false
      fingerprint = try values.decodeIfPresent(String.self, forKey: .fingerprint) ?? ""
      current_interface = try values.decodeIfPresent(String.self, forKey: .current_interface)
      current_address = try values.decodeIfPresent(String.self, forKey: .current_address)
      candidates = try values.decodeIfPresent([Candidate].self, forKey: .candidates) ?? []
      routes = try values.decodeIfPresent([Route].self, forKey: .routes) ?? []
      status =
        try values.decodeIfPresent(String.self, forKey: .status)
        ?? (current_address != nil ? "connected" : online ? "online" : "offline")
      protocolError = try values.decodeIfPresent(String.self, forKey: .protocolError)
      requiredProtocolVersion = try values.decodeIfPresent(
        Int.self, forKey: .requiredProtocolVersion)
    }

    private enum CodingKeys: String, CodingKey {
      case hostname, tailscale_ip, address, online, enabled, connection_mode, trusted,
        fingerprint, current_interface, current_address, candidates, routes, status
      case protocolError = "protocol_error"
      case requiredProtocolVersion = "required_protocol_version"
    }
  }

  typealias PeersResult = (
    local: DeviceSnapshot?,
    peers: [PeerSnapshot],
    pairedEndpoints: [String: String],
    error: String?,
    requestSucceeded: Bool
  )

  private func decodePeersResponse(_ response: [String: Any], strict: Bool) -> PeersResult? {
    guard response["ok"] as? Bool == true,
      let data = response["data"] as? [String: Any]
    else { return nil }
    if strict {
      guard let encoded = try? JSONSerialization.data(withJSONObject: data),
        (try? JSONDecoder().decode(ContractPeersResponse.self, from: encoded)) != nil
      else { return nil }
    }
    let local: DeviceSnapshot?
    if let value = data["self"], let json = try? JSONSerialization.data(withJSONObject: value) {
      local = try? JSONDecoder().decode(DeviceSnapshot.self, from: json)
    } else {
      local = nil
    }
    let peers: [PeerSnapshot]
    if let value = data["peers"], let json = try? JSONSerialization.data(withJSONObject: value) {
      guard let decoded = try? JSONDecoder().decode([PeerSnapshot].self, from: json) else { return nil }
      peers = decoded
    } else {
      return nil
    }
    return (
      local,
      peers,
      data["paired_peer_endpoints"] as? [String: String] ?? [:],
      data["discovery_error"] as? String,
      true
    )
  }

  func getPeers() async -> PeersResult {
    let strict: Bool
    do { strict = try await getLocalCapabilities() != nil }
    catch { return (nil, [], [:], responseError(), false) }
    guard let response = try? await request(["cmd": "get_peers"]),
      let result = decodePeersResponse(response, strict: strict)
    else {
      return (nil, [], [:], responseError(), false)
    }
    return result
  }

  func refreshPeers() async -> PeersResult {
    let strict: Bool
    do { strict = try await getLocalCapabilities() != nil }
    catch { return (nil, [], [:], responseError(), false) }
    guard let response = try? await request(["cmd": "refresh_peers"]),
      let result = decodePeersResponse(response, strict: strict)
    else {
      return (nil, [], [:], responseError(), false)
    }
    return result
  }

  struct ProbePeerResult: Decodable {
    let hostname: String
    let address: String
    let latency_ms: Int?
  }

  func probePeerAddress(address: String) async throws -> ProbePeerResult {
    let response = try await request(
      ["cmd": "probe_peer_address", "address": address],
      timeoutSeconds: 8
    )
    guard response["ok"] as? Bool == true,
      let value = response["data"] as? [String: Any]
    else {
      throw ApiError.responseError(response, fallback: "No TailSync device responded")
    }
    return try JSONDecoder().decode(
      ProbePeerResult.self,
      from: JSONSerialization.data(withJSONObject: value)
    )
  }

  func togglePeer(hostname: String, enabled: Bool) async -> Bool {
    guard
      let response = try? await request([
        "cmd": "toggle_peer", "hostname": hostname, "enabled": enabled,
      ])
    else { return false }
    return response["ok"] as? Bool == true
  }

  func trustPeer(hostname: String, publicKey: String, address: String? = nil) async throws -> String
  {
    var payload: [String: Any] = [
      "cmd": "trust_peer", "hostname": hostname, "public_key": publicKey,
    ]
    if let address, !address.isEmpty { payload["address"] = address }
    let response = try await request(payload)
    guard response["ok"] as? Bool == true,
      let data = response["data"] as? [String: Any],
      let fingerprint = data["fingerprint"] as? String
    else {
      throw ApiError.serverError(response["error"] as? String ?? "Pairing failed")
    }
    return fingerprint
  }

  func forgetPeer(hostname: String) async throws {
    let response = try await request(["cmd": "forget_peer", "hostname": hostname])
    guard response["ok"] as? Bool == true else {
      throw ApiError.serverError(response["error"] as? String ?? "Unpair failed")
    }
  }

  typealias PairingPeerStatus = ContractPairingPeerStatus

  struct PairingStatus: Decodable {
    let pairing_enabled: Bool
    let phase: String
    let expires_at: UInt64?
    let remaining_seconds: UInt64
    let failed_attempts: Int
    let max_failures: Int
    let peer: PairingPeerStatus?
    let error: String?
    let failure_kind: ContractPairingFailureKind?
    let pending: [ContractPendingPairingSummary]?
    let pending_store_unavailable: Bool?
  }

  func getPairingStatus() async throws -> PairingStatus {
    try await pairingRequest(["cmd": "get_pairing_status"])
  }

  func enablePairing() async throws -> PairingStatus {
    try await pairingRequest(["cmd": "enable_pairing"])
  }

  func startPairing(address: String, lanOnly: Bool = false, attemptID: String? = nil) async throws -> PairingStatus {
    var request: [String: Any] = ["cmd": "start_pairing", "address": address, "lan_only": lanOnly]
    if let attemptID { request["pairing_attempt_id"] = attemptID }
    return try await pairingRequest(request, timeoutSeconds: 15)
  }

  func confirmPairing() async throws -> PairingStatus {
    try await pairingRequest(["cmd": "confirm_pairing"])
  }

  func cancelPairing(attemptID: String? = nil, sessionID: UInt64? = nil) async throws -> PairingStatus {
    var request: [String: Any] = ["cmd": "cancel_pairing"]
    if let sessionID { request["pairing_session_id"] = sessionID }
    else if let attemptID { request["pairing_attempt_id"] = attemptID }
    return try await pairingRequest(request)
  }

  private func pairingRequest(
    _ payload: [String: Any],
    timeoutSeconds: Int = 3
  ) async throws -> PairingStatus {
    let response = try await request(payload, timeoutSeconds: timeoutSeconds)
    guard response["ok"] as? Bool == true,
      let value = response["data"] as? [String: Any]
    else {
      throw ApiError.responseError(response, fallback: "Pairing failed")
    }
    return try JSONDecoder().decode(
      PairingStatus.self,
      from: JSONSerialization.data(withJSONObject: value)
    )
  }

  func testConnection(address: String) async -> (latencyMs: Int, path: String, error: String)? {
    // Iroh route tests may spend up to ten seconds establishing a cold path,
    // followed by a short direct-path observation window. Keep the local API
    // timeout above that backend budget so the UI does not report a false
    // failure while the daemon is still measuring.
    guard let response = try? await request(
      ["cmd": "test_connection", "hostname": address],
      timeoutSeconds: 12
    ) else {
      return nil
    }
    if response["ok"] as? Bool == true,
      let data = response["data"] as? [String: Any],
      let latency = (data["latency_ms"] as? NSNumber)?.intValue
    {
      return (latency, data["path"] as? String ?? "", "")
    }
    return (0, "", response["error"] as? String ?? "Connection failed")
  }

  private func responseError() -> String {
    "Connection failed"
  }
}
