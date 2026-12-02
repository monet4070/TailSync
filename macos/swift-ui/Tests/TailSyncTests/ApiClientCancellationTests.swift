import Darwin
import Foundation
import XCTest
@testable import TailSync

final class ApiClientCancellationTests: XCTestCase {
  func testAudioControlsCarryTheSessionGenerationAndRejectMalformedSnapshots() async throws {
    for malformed in [false, true] {
      let server = try LocalTestSocket()
      let client = ApiClient(socketPath: server.path, capabilityToken: String(repeating: "a", count: 64))
      let sent = expectation(description: "audio response")
      let closed = expectation(description: "audio socket closed")
      let session = [UInt8](repeating: 2, count: 16)
      let response = try JSONSerialization.data(withJSONObject: ["ok": true, "data": [
        "available": true, "phase": "active", "peer": "paired device", "role": "receive",
        "session": malformed ? [2] : session.map(Int.init), "volume": 0.25
      ]]) + Data([10])
      DispatchQueue.global().async {
        server.respond(with: response, closeDelay: 0, responseSent: sent, connectionClosed: closed) { request in
          XCTAssertEqual(request["cmd"] as? String, "audio_volume")
          XCTAssertEqual((request["audio"] as? [String: Any])?["session"] as? [Int], session.map(Int.init))
        }
      }
      do {
        let status = try await client.audio("audio_volume", arguments: ["session": session, "volume": 0.25])
        XCTAssertFalse(malformed); XCTAssertEqual(status.session, session); XCTAssertEqual(status.volume, 0.25)
      } catch { XCTAssertTrue(malformed) }
      await fulfillment(of: [sent, closed], timeout: 2)
    }
  }

  func testPairingStartWaitsPastTheDefaultLocalTimeout() async throws {
    for remoteInvite in [false, true] {
      let server = try LocalTestSocket()
      let client = ApiClient(socketPath: server.path, capabilityToken: String(repeating: "a", count: 64))
      let sent = expectation(description: "delayed pairing status sent")
      let closed = expectation(description: "delayed pairing socket closed")
      let response = Data(#"{"ok":true,"data":{"pairing_enabled":true,"phase":"verification","remaining_seconds":100,"failed_attempts":0,"max_failures":5}}"#.utf8) + Data([10])
      DispatchQueue.global().async {
        Thread.sleep(forTimeInterval: 3.3)
        server.respond(with: response, closeDelay: 0, responseSent: sent, connectionClosed: closed) { request in
          XCTAssertEqual(request["cmd"] as? String, remoteInvite ? "start_remote_pairing" : "start_pairing")
          XCTAssertNil(request["request_id"])
        }
      }
      let status = if remoteInvite {
        try await client.startRemotePairing(inviteLink: "tailsync://pair/v1/test-invite")
      } else {
        try await client.startPairing(address: "iroh:test-endpoint")
      }
      XCTAssertEqual(status.phase, "verification")
      await fulfillment(of: [sent, closed], timeout: 2)
    }
  }

  func testThumbnailRetriesStableBusyEnvelopeWithoutDependingOnDisplayLanguage() async throws {
    let server = try LocalTestSocket()
    let client = ApiClient(socketPath: server.path, capabilityToken: String(repeating: "a", count: 64))
    let sent = expectation(description: "two thumbnail responses")
    let closed = expectation(description: "two thumbnail connections")
    sent.expectedFulfillmentCount = 2
    closed.expectedFulfillmentCount = 2
    let busy = Data(#"{"ok":false,"error":{"schema_version":1,"code":"temporarily_busy","retryable":true,"message_key":"untrusted","detail_class":"private"}}"#.utf8) + Data([10])
    let success = try JSONSerialization.data(withJSONObject: ["ok": true, "data": [
      "width": 1, "height": 1, "rgba_b64": Data([255, 0, 0, 255]).base64EncodedString(), "cache_key": "th1:test"
    ]]) + Data([10])
    DispatchQueue.global().async {
      server.respond(with: busy, closeDelay: 0, responseSent: sent, connectionClosed: closed)
      var descriptor = pollfd(fd: server.descriptor, events: Int16(POLLIN), revents: 0)
      if poll(&descriptor, 1, 1000) > 0 {
        server.respond(with: success, closeDelay: 0, responseSent: sent, connectionClosed: closed) { request in
          XCTAssertEqual(request["cmd"] as? String, "get_image_data")
          XCTAssertEqual(request["cache_key"] as? String, "th1:test")
        }
      }
    }
    let thumbnail = await client.getImageData(id: 7, cacheKey: "th1:test")
    XCTAssertEqual(thumbnail?.rgba, Data([255, 0, 0, 255]))
    await fulfillment(of: [sent, closed], timeout: 2)
  }

  func testRestoreDecodesSavedContentReportWithoutClaimingMissingImagesWereCopied() async throws {
    let server = try LocalTestSocket()
    let client = ApiClient(socketPath: server.path, capabilityToken: String(repeating: "a", count: 64))
    let sent = expectation(description: "restore report sent")
    let closed = expectation(description: "restore report closed")
    let response = Data(#"{"ok":true,"data":{"complete":false,"missing_images":2}}"#.utf8) + Data([0x0A])
    DispatchQueue.global().async {
      server.respond(with: response, closeDelay: 0, responseSent: sent, connectionClosed: closed)
    }
    let report = try await client.restoreEntryWithReport(id: 7)
    XCTAssertFalse(report.complete)
    XCTAssertEqual(report.missing_images, 2)
    await fulfillment(of: [sent, closed], timeout: 5)
  }

  func testSourcePacketImportKeepsTargetAndCancellationIdentityOnTheSocket() async throws {
    let server = try LocalTestSocket()
    let client = ApiClient(socketPath: server.path, capabilityToken: String(repeating: "a", count: 64))
    let received = expectation(description: "source request received")
    let disconnected = expectation(description: "source request cancelled")
    DispatchQueue.global().async {
      server.waitForRequestThenDisconnect(received: received, disconnected: disconnected) { request in
        XCTAssertEqual(request["cmd"] as? String, "source_context_import")
        XCTAssertEqual(request["id"] as? Int, 7)
        XCTAssertEqual(request["path"] as? String, "/tmp/selected-packet.json")
        XCTAssertNotNil(request["request_id"] as? String)
        XCTAssertNil(request["entries"])
      }
    }
    let task = Task { try await client.sourceContextImport(id: 7, path: "/tmp/selected-packet.json") }
    await fulfillment(of: [received], timeout: 2)
    task.cancel()
    do {
      _ = try await task.value
      XCTFail("Cancelled import must throw")
    } catch is CancellationError {
    } catch {
      XCTFail("Unexpected cancellation error: \(error)")
    }
    await fulfillment(of: [disconnected], timeout: 1)
  }

  func testSourcePacketImportDecodesAnHonestPartialReport() async throws {
    let server = try LocalTestSocket()
    let client = ApiClient(socketPath: server.path, capabilityToken: String(repeating: "a", count: 64))
    let sent = expectation(description: "source partial response sent")
    let closed = expectation(description: "source response closed")
    let response = Data(#"{"ok":true,"data":{"imported":1,"deduplicated":0,"complete":false,"failures":[{"image_index":1,"code":"source_node_missing"}]}}"#.utf8) + Data([0x0A])
    DispatchQueue.global().async {
      server.respond(with: response, closeDelay: 0, responseSent: sent, connectionClosed: closed)
    }
    let report = try await client.sourceContextImport(id: 7, path: "/tmp/selected-packet.json")
    XCTAssertFalse(report.complete)
    XCTAssertEqual(report.imported, 1)
    XCTAssertEqual(report.failures[0].image_index, 1)
    await fulfillment(of: [sent, closed], timeout: 2)
  }

  func testResourceArchiveUsesTheLongTimeoutAndKeepsPartialResultsHonest() async throws {
    let server = try LocalTestSocket()
    let client = ApiClient(socketPath: server.path, capabilityToken: String(repeating: "a", count: 64))
    let sent = expectation(description: "archive response sent after the default timeout")
    let closed = expectation(description: "archive socket closed")
    let response = Data(#"{"ok":true,"data":{"archived":1,"deduplicated":0,"complete":false,"failures":[{"image_index":1,"code":"archive_decode"}]}}"#.utf8) + Data([0x0A])
    DispatchQueue.global().async {
      Thread.sleep(forTimeInterval: 3.2)
      server.respond(with: response, closeDelay: 0, responseSent: sent, connectionClosed: closed) { request in
        XCTAssertEqual(request["cmd"] as? String, "archive_entry_images")
        XCTAssertEqual(request["id"] as? Int, 7)
        XCTAssertNotNil(request["request_id"] as? String)
      }
    }
    let report = try await client.archiveEntryImages(id: 7)
    XCTAssertFalse(report.complete)
    XCTAssertEqual(report.failures[0].image_index, 1)
    let feedback = HistoryResourceArchiveFeedback.message(report)
    XCTAssertTrue(feedback.contains("#2"))
    XCTAssertNotEqual(feedback, Loc.t("history.composite.archiveDone"))
    await fulfillment(of: [sent, closed], timeout: 5)
  }

  func testConnectionModeSaveDoesNotSendStaleSettingsAndUsesServerSnapshot() async throws {
    let server = try LocalTestSocket()
    let client = ApiClient(socketPath: server.path, capabilityToken: String(repeating: "a", count: 64))
    let coordinator = SettingsSaveCoordinator(client: client)
    var stale = AppSettings()
    stale.sync_enabled = true
    var actual = stale
    actual.sync_enabled = false
    actual.connection_mode = "lan_only"
    actual.history_limit = 250
    let response = try JSONSerialization.data(withJSONObject: [
      "ok": true, "data": client.jsonDictionary(actual),
    ]) + Data([0x0A])
    let responseSent = expectation(description: "connection mode saved")
    let connectionClosed = expectation(description: "connection mode socket closed")
    DispatchQueue.global().async {
      server.respond(with: response, closeDelay: 0, responseSent: responseSent, connectionClosed: connectionClosed) { request in
        XCTAssertEqual(request["cmd"] as? String, "set_connection_mode")
        XCTAssertEqual(request["connection_mode"] as? String, "lan_only")
        XCTAssertNil(request["settings"])
        XCTAssertNil(request["sync_enabled"])
      }
    }
    let outcome = await coordinator.saveConnectionMode("lan_only", fallback: stale)
    XCTAssertNil(outcome.error)
    XCTAssertFalse(outcome.persisted.sync_enabled)
    XCTAssertEqual(outcome.persisted.history_limit, 250)
    XCTAssertEqual(outcome.persisted.connection_mode, "lan_only")
    await fulfillment(of: [responseSent, connectionClosed], timeout: 4)
  }

  func testConnectionModeFailedSavePreservesLastServerSnapshot() async throws {
    let server = try LocalTestSocket()
    let client = ApiClient(socketPath: server.path, capabilityToken: String(repeating: "a", count: 64))
    let coordinator = SettingsSaveCoordinator(client: client)
    var actual = AppSettings()
    actual.sync_enabled = false
    actual.connection_mode = "lan_only"
    let success = try JSONSerialization.data(withJSONObject: ["ok": true, "data": client.jsonDictionary(actual)]) + Data([0x0A])
    let done = expectation(description: "two save responses")
    done.expectedFulfillmentCount = 6
    DispatchQueue.global().async {
      server.respond(with: success, closeDelay: 0, responseSent: done, connectionClosed: done)
      server.respond(with: Data("{\"ok\":false,\"error\":\"save failed\"}\n".utf8), closeDelay: 0, responseSent: done, connectionClosed: done)
      server.respond(with: success, closeDelay: 0, responseSent: done, connectionClosed: done) {
        XCTAssertEqual($0["cmd"] as? String, "get_settings")
      }
    }
    _ = await coordinator.saveConnectionMode("lan_only", fallback: AppSettings())
    let failed = await coordinator.saveConnectionMode("iroh_only", fallback: AppSettings())
    XCTAssertNotNil(failed.error)
    XCTAssertFalse(failed.persisted.sync_enabled)
    XCTAssertEqual(failed.persisted.connection_mode, "lan_only")
    await fulfillment(of: [done], timeout: 4)
  }

  func testAuthenticatedSocketStableErrorsReachTheLocalizedClientBoundary() async throws {
    let loc = Loc.shared
    let previousLanguage = loc.lang
    defer { loc.lang = previousLanguage }
    for language in ["en", "zh-CN"] {
      loc.lang = language
      for code in ["protocol_incompatible", "storage_unavailable", "internal_error"] {
        let server = try LocalTestSocket()
        let client = ApiClient(socketPath: server.path, capabilityToken: String(repeating: "a", count: 64))
        let responseSent = expectation(description: "\(language) \(code) response sent")
        let connectionClosed = expectation(description: "\(language) \(code) connection closed")
        let response = Data(
          "{\"ok\":false,\"error\":{\"schema_version\":1,\"code\":\"\(code)\",\"retryable\":false,\"message_key\":\"private/path\",\"detail_class\":\"private\"}}\n".utf8
        )
        DispatchQueue.global().async {
          server.respond(
            with: response,
            closeDelay: 0,
            responseSent: responseSent,
            connectionClosed: connectionClosed
          )
        }
        let result = try await client.request(["cmd": "get_peers"])
        let key = code == "internal_error" ? "error.internal" : "error.\(code)"
        XCTAssertEqual(result["error"] as? String, Loc.t(key), "\(language) \(code)")
        XCTAssertFalse((result["error"] as? String ?? "").contains("private/path"))
        await fulfillment(of: [responseSent, connectionClosed], timeout: 4)
      }
    }
  }

  func testLegacyDaemonTextPreviewErrorUsesJsonCompatibilityPath() async throws {
    let server = try LocalTestSocket()
    let client = ApiClient(socketPath: server.path, capabilityToken: String(repeating: "a", count: 64))
    let capabilitySent = expectation(description: "legacy capability response sent")
    let capabilityClosed = expectation(description: "legacy capability connection closed")
    let previewSent = expectation(description: "legacy preview response sent")
    let previewClosed = expectation(description: "legacy preview connection closed")
    DispatchQueue.global().async {
      server.respond(
        with: Data(#"{"ok":false,"error":"unknown command: get_local_capabilities"}"#.utf8) + Data([0x0A]),
        closeDelay: 0,
        responseSent: capabilitySent,
        connectionClosed: capabilityClosed
      )
      server.respond(
        with: Data(#"{"ok":false,"error":"preview is too large"}"#.utf8) + Data([0x0A]),
        closeDelay: 0,
        responseSent: previewSent,
        connectionClosed: previewClosed
      )
    }

    do {
      _ = try await client.getPreviewData(id: 7)
      XCTFail("legacy preview error must be surfaced")
    } catch let error as HistoryPreviewRemoteError {
      XCTAssertNil(error.code)
      XCTAssertEqual(
        HistoryPreviewFailure.classify(error),
        HistoryPreviewFailure(kind: .tooLarge, canRetry: false)
      )
    }
    await fulfillment(of: [capabilitySent, capabilityClosed, previewSent, previewClosed], timeout: 4)
  }

  func testSixtyFourMiBBinaryPreviewCompletesAtDeclaredLengthWithoutWaitingForEOF() async throws {
    let server = try LocalTestSocket()
    let client = ApiClient(socketPath: server.path, capabilityToken: String(repeating: "a", count: 64))
    let width = 4_096
    let height = 4_096
    let payload = Data(repeating: 0x7F, count: width * height * 4)
    XCTAssertEqual(payload.count, 64 * 1024 * 1024)
    let metadata = try JSONSerialization.data(withJSONObject: [
      "entry_id": 7,
      "kind": "image",
      "name": "image",
      "size_bytes": payload.count,
      "width": width,
      "height": height,
      "batch": NSNull(),
    ])
    var frame = Data([0x54, 0x53, 0x50, 0x56, 1])
    frame.append(contentsOf: UInt32(metadata.count).littleEndianBytes)
    frame.append(metadata)
    frame.append(payload)

    let responseSent = expectation(description: "large preview frame sent")
    let connectionClosed = expectation(description: "test server closed delayed connection")
    DispatchQueue.global().async {
      server.respond(
        with: frame,
        closeDelay: 2,
        responseSent: responseSent,
        connectionClosed: connectionClosed
      )
    }

    let started = Date()
    let received = try await client.requestBytes(
      ["cmd": "get_preview_binary", "id": 7],
      timeoutSeconds: 10,
      maxResponseBytes: frame.count
    )
    let elapsed = Date().timeIntervalSince(started)

    XCTAssertEqual(received, frame)
    XCTAssertLessThan(elapsed, 1.75, "A complete frame must not wait for EOF")
    await fulfillment(of: [responseSent, connectionClosed], timeout: 4)
  }

  func testFiftyPreviewSwitchesReleaseTheirRealSocket() async throws {
    let server = try LocalTestSocket()
    let client = ApiClient(socketPath: server.path, capabilityToken: String(repeating: "a", count: 64))
    for _ in 0..<50 {
      let received = expectation(description: "authenticated request received")
      let disconnected = expectation(description: "cancelled socket disconnected")
      DispatchQueue.global().async {
        server.waitForRequestThenDisconnect(received: received, disconnected: disconnected)
      }
      let task = Task { try await client.requestBytes(["cmd": "get_preview_binary", "id": 7], timeoutSeconds: 30) }
      await fulfillment(of: [received], timeout: 2)
      let started = Date()
      task.cancel()
      do {
        _ = try await task.value
        XCTFail("A cancelled preview must throw")
      } catch is CancellationError {
        XCTAssertLessThan(Date().timeIntervalSince(started), 1)
      } catch { XCTFail("Unexpected cancellation error: \(error)") }
      await fulfillment(of: [disconnected], timeout: 1)
    }
  }

  func testCancelledBeforeConnectionDoesNotCreateASocket() async throws {
    let client = ApiClient(socketPath: "/tmp/tailsync-no-such-test-socket", capabilityToken: "unused")
    let task = Task {
      withUnsafeCurrentTask { $0?.cancel() }
      return try await client.request(["cmd": "get_history"])
    }
    do { _ = try await task.value; XCTFail("expected cancellation") }
    catch is CancellationError {} catch { XCTFail("Unexpected error: \(error)") }
  }

  func testLateCancellationCannotShutDownAReusedDescriptor() throws {
    var pair: [Int32] = [-1, -1]
    XCTAssertEqual(socketpair(AF_UNIX, SOCK_STREAM, 0, &pair), 0)
    let owner = RequestSocketOwnership()
    try owner.install(pair[0])
    owner.finish()
    var replacement: [Int32] = [-1, -1]
    XCTAssertEqual(socketpair(AF_UNIX, SOCK_STREAM, 0, &replacement), 0)
    XCTAssertEqual(dup2(replacement[0], pair[0]), pair[0])
    defer {
      for descriptor in Set([pair[0], pair[1], replacement[0], replacement[1]]) { close(descriptor) }
    }
    owner.cancel()
    var noSignal: Int32 = 1
    setsockopt(replacement[1], SOL_SOCKET, SO_NOSIGPIPE, &noSignal, socklen_t(MemoryLayout<Int32>.size))
    var byte: UInt8 = 42
    XCTAssertEqual(send(replacement[1], &byte, 1, 0), 1)
    XCTAssertEqual(recv(pair[0], &byte, 1, 0), 1)
    XCTAssertEqual(byte, 42)
  }

  // S6-P2-3: a permissive platform whitelist used to accept a Windows
  // capabilities response and then decode-mismatch, sending the watchdog into a
  // restart loop. The client must reject any non-macOS daemon.
  func testLocalCapabilitiesAcceptsMacOSPlatform() async throws {
    let server = try LocalTestSocket()
    let client = ApiClient(socketPath: server.path, capabilityToken: String(repeating: "a", count: 64))
    let response = try Self.capabilitiesResponse(platform: "macos")
    let responseSent = expectation(description: "capabilities sent")
    let connectionClosed = expectation(description: "capabilities socket closed")
    DispatchQueue.global().async {
      server.respond(with: response, closeDelay: 0, responseSent: responseSent, connectionClosed: connectionClosed) { request in
        XCTAssertEqual(request["cmd"] as? String, "get_local_capabilities")
      }
    }
    let capabilities = try await client.getLocalCapabilities()
    XCTAssertEqual(capabilities?.platform, "macos")
    await fulfillment(of: [responseSent, connectionClosed], timeout: 4)
  }

  func testLocalCapabilitiesRejectsNonMacOSPlatform() async throws {
    let server = try LocalTestSocket()
    let client = ApiClient(socketPath: server.path, capabilityToken: String(repeating: "a", count: 64))
    let response = try Self.capabilitiesResponse(platform: "windows")
    let responseSent = expectation(description: "capabilities sent")
    let connectionClosed = expectation(description: "capabilities socket closed")
    DispatchQueue.global().async {
      server.respond(with: response, closeDelay: 0, responseSent: responseSent, connectionClosed: connectionClosed)
    }
    do {
      let capabilities = try await client.getLocalCapabilities()
      XCTFail("a non-macOS capabilities response must be rejected, got \(String(describing: capabilities))")
    } catch let error as ApiError {
      guard case .serverError(let message) = error else {
        return XCTFail("unexpected error \(error)")
      }
      XCTAssertEqual(message, "Invalid local capabilities response")
    }
    await fulfillment(of: [responseSent, connectionClosed], timeout: 4)
  }

  func testLocalCapabilitiesRejectsOldSchema() async throws {
    let server = try LocalTestSocket()
    let client = ApiClient(socketPath: server.path, capabilityToken: String(repeating: "a", count: 64))
    let response = try Self.capabilitiesResponse(platform: "macos", schemaVersion: 1)
    let responseSent = expectation(description: "old capabilities sent")
    let connectionClosed = expectation(description: "old capabilities socket closed")
    DispatchQueue.global().async {
      server.respond(with: response, closeDelay: 0, responseSent: responseSent, connectionClosed: connectionClosed)
    }
    do {
      _ = try await client.getLocalCapabilities()
      XCTFail("schema v1 cannot service versioned restore identities")
    } catch let error as ApiError {
      guard case .serverError(let message) = error else { return XCTFail("unexpected error: \(error)") }
      XCTAssertEqual(message, "Invalid local capabilities response")
    }
    await fulfillment(of: [responseSent, connectionClosed], timeout: 4)
  }

  // F5: a daemon that negotiates `history_display_version = 1` is read through
  // the paged command, which is the long-running history read the window starts
  // on every page and query change. It must carry `request_id` so the daemon
  // cancels the read (and returns its connection permit) when the window
  // cancels and the socket closes.
  func testPagedHistoryReadCarriesRequestIdAndCancelsToRealEOF() async throws {
    let server = try LocalTestSocket()
    let client = ApiClient(socketPath: server.path, capabilityToken: String(repeating: "a", count: 64))
    let capabilitiesSent = expectation(description: "capabilities sent")
    let capabilitiesClosed = expectation(description: "capabilities socket closed")
    let pagedReceived = expectation(description: "paged history request received")
    let pagedDisconnected = expectation(description: "cancelled paged socket disconnected")
    let captured = CapturedRequest()
    let capabilities = try Self.capabilitiesResponse(
      platform: "macos", schemaVersion: 2, historyDisplayVersion: 1
    )
    DispatchQueue.global().async {
      server.respond(
        with: capabilities, closeDelay: 0,
        responseSent: capabilitiesSent, connectionClosed: capabilitiesClosed
      ) { request in
        XCTAssertEqual(request["cmd"] as? String, "get_local_capabilities")
      }
      server.waitForRequestThenDisconnect(received: pagedReceived, disconnected: pagedDisconnected) { request in
        captured.store(request)
      }
    }
    let task = Task { try await client.getHistory(limit: 30, offset: 0) }
    await fulfillment(of: [pagedReceived], timeout: 5)
    let request = try XCTUnwrap(captured.request)
    XCTAssertEqual(request["cmd"] as? String, "get_history_page")
    XCTAssertEqual(request["limit"] as? Int, 30)
    XCTAssertEqual(request["offset"] as? Int, 0)
    XCTAssertNotNil(
      request["request_id"] as? String,
      "a paged history read must opt into disconnect cancellation"
    )
    task.cancel()
    do {
      _ = try await task.value
      XCTFail("A cancelled paged history read must throw")
    } catch is CancellationError {
    } catch {
      XCTFail("Unexpected cancellation error: \(error)")
    }
    await fulfillment(of: [pagedDisconnected], timeout: 2)
    await fulfillment(of: [capabilitiesSent, capabilitiesClosed], timeout: 5)
  }

  // F1: the settings window sends field intents, never a whole snapshot, so a
  // second window cannot roll back an unrelated edit.
  func testSettingsPatchCarriesOnlyTheChangedEditableFields() throws {
    let current = AppSettings()
    var updated = current
    updated.history_limit = 250
    updated.auto_save_network_images = true
    // Values owned by other commands must never travel through a patch.
    updated.sync_enabled = false
    updated.sync_shortcut = "Alt+Z"
    updated.history_shortcut = "Alt+H"
    updated.storage_root = "/tmp/elsewhere"
    updated.trusted_peer_keys = ["peer": "key"]
    updated.enabled_peers = ["peer": false]

    let patch = AppSettingsPatch(changing: current, to: updated)
    let encoded = try XCTUnwrap(
      try JSONSerialization.jsonObject(with: JSONEncoder().encode(patch)) as? [String: Any]
    )
    XCTAssertEqual(Set(encoded.keys), ["history_limit", "auto_save_network_images"])
    XCTAssertEqual(encoded["history_limit"] as? Int, 250)
    XCTAssertEqual(encoded["auto_save_network_images"] as? Bool, true)
    XCTAssertTrue(AppSettingsPatch(changing: current, to: current).isEmpty)
  }

  func testSettingsPatchSendsOnlyIntentsAndReturnsTheCanonicalSnapshot() async throws {
    let server = try LocalTestSocket()
    let client = ApiClient(socketPath: server.path, capabilityToken: String(repeating: "a", count: 64))
    let sent = expectation(description: "settings patch sent")
    let closed = expectation(description: "settings patch socket closed")
    let captured = CapturedRequest()
    // The daemon answers with what it committed: it clamped the limit the
    // window asked for, and it still reports the fields the window never sent.
    let canonical: [String: Any] = [
      "history_limit": 200,
      "connection_mode": "lan_only",
      "sync_enabled": false,
      "sync_shortcut": "Alt+S",
      "history_shortcut": "Alt+H",
      "language": "en",
      "notifications_enabled": true,
      "progress_bar_enabled": true,
      "auto_save_network_images": true,
      "storage_quota_bytes": 10737418240,
      "enabled_peers": [:] as [String: Bool],
      "trusted_peer_keys": [:] as [String: String],
      "trusted_peer_addresses": [:] as [String: [String: String]],
      "paired_peer_endpoints": [:] as [String: String],
    ]
    let response = try JSONSerialization.data(withJSONObject: ["ok": true, "data": canonical]) + Data([0x0A])
    DispatchQueue.global().async {
      server.respond(
        with: response, closeDelay: 0,
        responseSent: sent, connectionClosed: closed
      ) { request in
        captured.store(request)
      }
    }

    var draft = AppSettings()
    draft.history_limit = 250
    draft.auto_save_network_images = true
    let committed = try await client.updateSettings(
      AppSettingsPatch(changing: AppSettings(), to: draft)
    )

    await fulfillment(of: [sent, closed], timeout: 3)
    let request = try XCTUnwrap(captured.request)
    XCTAssertEqual(request["cmd"] as? String, "update_settings")
    let settings = try XCTUnwrap(request["settings"] as? [String: Any])
    XCTAssertEqual(Set(settings.keys), ["history_limit", "auto_save_network_images"])
    XCTAssertEqual(settings["history_limit"] as? Int, 250)
    XCTAssertNil(settings["sync_enabled"])
    XCTAssertNil(settings["sync_shortcut"])
    XCTAssertNil(settings["trusted_peer_keys"])
    XCTAssertNil(settings["storage_root"])
    XCTAssertEqual(committed.history_limit, 200, "the server canonical value must win")
    XCTAssertEqual(committed.connection_mode, "lan_only")
    XCTAssertFalse(committed.sync_enabled)
  }

  func testRepeatedSettingsSavesPreserveAnUneditedExternalField() async throws {
    let server = try LocalTestSocket()
    let client = ApiClient(socketPath: server.path, capabilityToken: String(repeating: "a", count: 64))
    let coordinator = SettingsSaveCoordinator(client: client)
    var draft = AppSettings()
    draft.progress_bar_enabled = false
    var canonical = draft
    canonical.history_limit = 250 // Another window's edit before the first commit.
    let first = try JSONSerialization.data(withJSONObject: ["ok": true, "data": client.jsonDictionary(canonical)]) + Data([0x0A])
    canonical.notifications_enabled = false
    let second = try JSONSerialization.data(withJSONObject: ["ok": true, "data": client.jsonDictionary(canonical)]) + Data([0x0A])
    let done = expectation(description: "two field intent saves")
    done.expectedFulfillmentCount = 4
    let captured = CapturedRequest()
    DispatchQueue.global().async {
      server.respond(with: first, closeDelay: 0, responseSent: done, connectionClosed: done)
      server.respond(with: second, closeDelay: 0, responseSent: done, connectionClosed: done) { captured.store($0) }
    }
    let initial = await coordinator.save(.progressBarEnabled(false), fallback: AppSettings())
    XCTAssertNil(initial.error)
    draft.notifications_enabled = false // The form still has the stale history value.
    let next = await coordinator.save(.notificationsEnabled(false), fallback: initial.persisted)
    XCTAssertNil(next.error)
    await fulfillment(of: [done], timeout: 4)
    let request = try XCTUnwrap(captured.request)
    let patch = try XCTUnwrap(request["settings"] as? [String: Any])
    XCTAssertEqual(Set(patch.keys), ["notifications_enabled"])
    XCTAssertNil(patch["history_limit"], "a stale unedited form field is not user intent")
    XCTAssertEqual(next.persisted.history_limit, 250)
  }

  func testSyncToggleKeepsUsingTheDedicatedCommand() async throws {
    let server = try LocalTestSocket()
    let client = ApiClient(socketPath: server.path, capabilityToken: String(repeating: "a", count: 64))
    let sent = expectation(description: "sync state sent")
    let closed = expectation(description: "sync state socket closed")
    let captured = CapturedRequest()
    sent.expectedFulfillmentCount = 2
    closed.expectedFulfillmentCount = 2
    var canonical = AppSettings()
    canonical.sync_enabled = false
    canonical.sync_shortcut = "Alt+X"
    let snapshot = try JSONSerialization.data(withJSONObject: ["ok": true, "data": client.jsonDictionary(canonical)]) + Data([10])
    DispatchQueue.global().async {
      server.respond(
        with: Data(#"{"ok":true}"#.utf8) + Data([0x0A]), closeDelay: 0,
        responseSent: sent, connectionClosed: closed
      ) { request in
        captured.store(request)
      }
      // Compatibility: an older daemon acknowledges without a snapshot.
      server.respond(with: snapshot, closeDelay: 0, responseSent: sent, connectionClosed: closed) {
        XCTAssertEqual($0["cmd"] as? String, "get_settings")
      }
    }

    let coordinator = SettingsSaveCoordinator(client: client)
    let changed = await coordinator.save(.syncEnabled(false), fallback: AppSettings())

    XCTAssertNil(changed.error)
    XCTAssertFalse(changed.persisted.sync_enabled)
    XCTAssertEqual(changed.persisted.sync_shortcut, "Alt+X")
    await fulfillment(of: [sent, closed], timeout: 3)
    let request = try XCTUnwrap(captured.request)
    XCTAssertEqual(request["cmd"] as? String, "set_sync_enabled")
    XCTAssertEqual(request["enabled"] as? Bool, false)
    XCTAssertNil(request["settings"], "sync state must not travel through the generic patch")
  }

  func testFailedSyncIntentKeepsPersistedStateAndReportsBothLocales() async throws {
    let loc = Loc.shared
    let previous = loc.lang
    defer { loc.lang = previous }
    for language in ["en", "zh-CN"] {
      loc.lang = language
      let server = try LocalTestSocket()
      let client = ApiClient(socketPath: server.path, capabilityToken: String(repeating: "a", count: 64))
      let coordinator = SettingsSaveCoordinator(client: client)
      let done = expectation(description: "failed sync intent \(language)")
      done.expectedFulfillmentCount = 4
      let snapshot = try JSONSerialization.data(withJSONObject: ["ok": true, "data": client.jsonDictionary(AppSettings())]) + Data([10])
      DispatchQueue.global().async {
        server.respond(with: Data(#"{"ok":false,"error":"save failed"}"#.utf8) + Data([0x0A]), closeDelay: 0, responseSent: done, connectionClosed: done) { request in
          XCTAssertEqual(request["cmd"] as? String, "set_sync_enabled")
          XCTAssertNil(request["settings"])
        }
        server.respond(with: snapshot, closeDelay: 0, responseSent: done, connectionClosed: done)
      }
      let outcome = await coordinator.save(.syncEnabled(false), fallback: AppSettings())
      XCTAssertEqual(outcome.persisted, AppSettings())
      XCTAssertEqual(outcome.error, language == "en" ? "Could not save settings" : "未能保存设置")
      await fulfillment(of: [done], timeout: 3)
    }
  }

  func testCanonicalSavePreservesAnUnsubmittedSliderAndDedicatedShortcutEdit() {
    let initial = AppSettings()
    var submitted = initial
    submitted.progress_bar_enabled = false
    var current = submitted
    current.history_limit = 300 // The user is still dragging; no new save exists yet.
    current.sync_shortcut = "Alt+Z" // A dedicated command completed in the meantime.
    var canonical = submitted
    canonical.notifications_enabled = false // Another window's completed edit.
    canonical.history_limit = 250
    canonical.sync_shortcut = "Alt+S"
    let merged = SettingsDraftReconciliation.merge(current: current, submitted: submitted, canonical: canonical)
    XCTAssertEqual(merged.history_limit, 300)
    XCTAssertEqual(merged.sync_shortcut, "Alt+Z")
    XCTAssertFalse(merged.notifications_enabled)
    XCTAssertFalse(merged.progress_bar_enabled)
  }

  func testSettingsFieldIntentCanRestoreAValueEqualToTheOldFallback() async throws {
    let server = try LocalTestSocket()
    let client = ApiClient(socketPath: server.path, capabilityToken: String(repeating: "a", count: 64))
    let coordinator = SettingsSaveCoordinator(client: client)
    var canonical = AppSettings()
    canonical.history_limit = 250
    let first = try JSONSerialization.data(withJSONObject: ["ok": true, "data": client.jsonDictionary(canonical)]) + Data([0x0A])
    canonical.history_limit = 100
    let second = try JSONSerialization.data(withJSONObject: ["ok": true, "data": client.jsonDictionary(canonical)]) + Data([0x0A])
    let done = expectation(description: "intent restored")
    done.expectedFulfillmentCount = 4
    let captured = CapturedRequest()
    DispatchQueue.global().async {
      server.respond(with: first, closeDelay: 0, responseSent: done, connectionClosed: done)
      server.respond(with: second, closeDelay: 0, responseSent: done, connectionClosed: done) { captured.store($0) }
    }
    let saved = await coordinator.save(.historyLimit(250), fallback: AppSettings())
    let restored = await coordinator.save(.historyLimit(100), fallback: AppSettings())
    XCTAssertNil(saved.error)
    XCTAssertNil(restored.error)
    await fulfillment(of: [done], timeout: 4)
    let patch = try XCTUnwrap(captured.request?["settings"] as? [String: Any])
    XCTAssertEqual(Set(patch.keys), ["history_limit"])
    XCTAssertEqual(patch["history_limit"] as? Int, 100)
    XCTAssertEqual(restored.persisted.history_limit, 100)
  }

  func testSyncSaveReturnsFreshSettingsAfterDedicatedShortcutChange() async throws {
    try await verifySyncSnapshotAfterShortcutChange(failing: false)
  }

  func testFailedSyncSaveRefreshesSettingsAfterDedicatedShortcutChange() async throws {
    try await verifySyncSnapshotAfterShortcutChange(failing: true)
  }

  func testFailedSyncSaveRebasesKnownSettingsWhenReadbackFails() async throws {
    try await verifyUnavailableSyncReadback(acknowledged: false)
  }

  func testLegacyAcknowledgedSyncIsNotRolledBackWhenReadbackFails() async throws {
    try await verifyUnavailableSyncReadback(acknowledged: true)
  }

  private func verifyUnavailableSyncReadback(acknowledged: Bool) async throws {
    let server = try LocalTestSocket()
    let client = ApiClient(socketPath: server.path, capabilityToken: String(repeating: "a", count: 64))
    let coordinator = SettingsSaveCoordinator(client: client)
    var committed = AppSettings()
    committed.history_limit = 250
    let firstResponse = try JSONSerialization.data(withJSONObject: ["ok": true, "data": client.jsonDictionary(committed)]) + Data([10])
    let syncResponse = try JSONSerialization.data(withJSONObject: ["ok": acknowledged]) + Data([10])
    let done = expectation(description: "queued commit, shortcut, sync and unavailable readback")
    done.expectedFulfillmentCount = 8
    DispatchQueue.global().async {
      server.respond(with: firstResponse, closeDelay: 0, responseSent: done, connectionClosed: done)
      server.respond(with: Data(#"{"ok":true}"#.utf8) + Data([10]), closeDelay: 0, responseSent: done, connectionClosed: done) {
        XCTAssertEqual($0["cmd"] as? String, "set_sync_shortcut")
      }
      server.respond(with: syncResponse, closeDelay: 0, responseSent: done, connectionClosed: done) {
        XCTAssertEqual($0["cmd"] as? String, "set_sync_enabled")
      }
      server.respond(with: Data(#"{"ok":false,"error":"unavailable"}"#.utf8) + Data([10]), closeDelay: 0, responseSent: done, connectionClosed: done) {
        XCTAssertEqual($0["cmd"] as? String, "get_settings")
      }
    }
    let initial = await coordinator.save(.historyLimit(250), fallback: AppSettings())
    XCTAssertNil(initial.error)
    let shortcutSaved = await client.setSyncShortcut("Alt+X")
    XCTAssertTrue(shortcutSaved)
    var latestKnown = AppSettings() // The preceding queue response has not reached this draft yet.
    latestKnown.sync_shortcut = "Alt+X"
    let result = await coordinator.save(.syncEnabled(false), fallback: latestKnown)
    XCTAssertEqual(result.error == nil, acknowledged)
    XCTAssertEqual(result.persisted.history_limit, 250)
    XCTAssertEqual(result.persisted.sync_shortcut, "Alt+X")
    XCTAssertEqual(result.persisted.sync_enabled, !acknowledged)
    await fulfillment(of: [done], timeout: 2)
  }

  private func verifySyncSnapshotAfterShortcutChange(failing: Bool) async throws {
    let server = try LocalTestSocket()
    let client = ApiClient(socketPath: server.path, capabilityToken: String(repeating: "a", count: 64))
    let coordinator = SettingsSaveCoordinator(client: client)
    var first = AppSettings()
    first.notifications_enabled = false
    var actual = first
    actual.sync_shortcut = "Alt+X"
    actual.sync_enabled = failing
    func snapshot(_ settings: AppSettings) throws -> Data {
      try JSONSerialization.data(withJSONObject: ["ok": true, "data": client.jsonDictionary(settings)]) + Data([10])
    }
    let firstResponse = try snapshot(first)
    let canonical = try snapshot(actual)
    let syncResponse = failing ? Data(#"{"ok":false,"error":"save failed"}"#.utf8) + Data([10]) : canonical
    let done = expectation(description: "save, dedicated shortcut, sync, optional refresh")
    done.expectedFulfillmentCount = failing ? 8 : 6
    DispatchQueue.global().async {
      server.respond(with: firstResponse, closeDelay: 0, responseSent: done, connectionClosed: done)
      server.respond(with: Data(#"{"ok":true}"#.utf8) + Data([10]), closeDelay: 0, responseSent: done, connectionClosed: done) {
        XCTAssertEqual($0["cmd"] as? String, "set_sync_shortcut")
      }
      server.respond(with: syncResponse, closeDelay: 0, responseSent: done, connectionClosed: done) {
        XCTAssertEqual($0["cmd"] as? String, "set_sync_enabled")
        XCTAssertNil($0["settings"])
      }
      if failing {
        var pending = pollfd(fd: server.descriptor, events: Int16(POLLIN), revents: 0)
        if poll(&pending, 1, 1000) > 0 {
          server.respond(with: canonical, closeDelay: 0, responseSent: done, connectionClosed: done) {
            XCTAssertEqual($0["cmd"] as? String, "get_settings")
          }
        }
      }
    }
    let initial = await coordinator.save(.notificationsEnabled(false), fallback: AppSettings())
    XCTAssertNil(initial.error)
    let shortcutSaved = await client.setSyncShortcut("Alt+X")
    XCTAssertTrue(shortcutSaved)
    var latestKnown = initial.persisted
    latestKnown.sync_shortcut = "Alt+X"
    let result = await coordinator.save(.syncEnabled(false), fallback: latestKnown)
    XCTAssertEqual(result.error == nil, !failing)
    XCTAssertEqual(result.persisted, actual, "must return canonical settings, not the previous queue snapshot")
    await fulfillment(of: [done], timeout: 2)
  }

  private static func capabilitiesResponse(
    platform: String,
    schemaVersion: Int = 2,
    historyDisplayVersion: UInt64? = nil
  ) throws -> Data {
    var payload: [String: Any] = [
      "max_preview_bytes": 67108864,
      "platform": platform,
      "schema_version": schemaVersion,
      "supports_binary_preview": true,
      "supports_runtime_snapshot": true,
      "supports_stable_errors": true,
      "wire_version": 5,
    ]
    if let historyDisplayVersion {
      payload["history_display_version"] = historyDisplayVersion
    }
    return try JSONSerialization.data(withJSONObject: ["ok": true, "data": payload]) + Data([0x0A])
  }

  func testRequestWaitsForDaemonStartupAndSucceedsOnceSocketBinds() async throws {
    let socketPath = "/tmp/ts-test-\(UUID().uuidString).sock"
    defer { unlink(socketPath) }
    let client = ApiClient(socketPath: socketPath, capabilityToken: String(repeating: "a", count: 64))
    client.beginDaemonStartup(expectedPID: nil, gracePeriod: 3.0, isRunning: { true })

    let sent = expectation(description: "delayed startup response sent")
    let closed = expectation(description: "delayed startup socket closed")
    let response = Data(#"{"ok":true,"data":{"ready":true}}"#.utf8) + Data([0x0A])

    DispatchQueue.global().asyncAfter(deadline: .now() + 0.35) {
      guard let server = try? LocalTestSocket(path: socketPath) else { return }
      server.respond(with: response, closeDelay: 0, responseSent: sent, connectionClosed: closed)
    }

    let result = try await client.request(["cmd": "get_settings"])
    XCTAssertEqual(result["ok"] as? Bool, true)
    await fulfillment(of: [sent, closed], timeout: 2)
  }

  func testRequestCancelsImmediatelyWhileWaitingForDaemonStartup() async throws {
    let socketPath = "/tmp/ts-test-\(UUID().uuidString).sock"
    let client = ApiClient(socketPath: socketPath, capabilityToken: String(repeating: "a", count: 64))
    client.beginDaemonStartup(expectedPID: nil, gracePeriod: 5.0, isRunning: { true })

    let task = Task { try await client.request(["cmd": "get_settings"]) }
    try await Task.sleep(nanoseconds: 100_000_000)
    task.cancel()

    do {
      _ = try await task.value
      XCTFail("Cancelled request during daemon startup must throw")
    } catch is CancellationError {
    } catch {
      XCTFail("Expected CancellationError, got: \(error)")
    }
  }

  func testRequestFailsFastWhenDaemonExitsDuringStartupOrNoGraceWindowActive() async throws {
    let socketPath = "/tmp/ts-test-\(UUID().uuidString).sock"
    let client = ApiClient(socketPath: socketPath, capabilityToken: String(repeating: "a", count: 64))

    // Without startup grace window, a missing socket fails immediately.
    let noGraceStart = Date()
    do {
      _ = try await client.request(["cmd": "get_settings"])
      XCTFail("Expected connectionFailed")
    } catch ApiError.connectionFailed {
      XCTAssertLessThan(Date().timeIntervalSince(noGraceStart), 0.5)
    }

    // If the launched daemon already exited, startup wait aborts immediately.
    client.beginDaemonStartup(expectedPID: nil, gracePeriod: 5.0, isRunning: { false })
    let exitedStart = Date()
    do {
      _ = try await client.request(["cmd": "get_settings"])
      XCTFail("Expected connectionFailed when daemon exited")
    } catch ApiError.connectionFailed {
      XCTAssertLessThan(Date().timeIntervalSince(exitedStart), 0.5)
    }
  }
}

/// Captures the request a test socket observed so assertions can run on the
/// test's own thread with its own failure message.
private final class CapturedRequest: @unchecked Sendable {
  private let lock = NSLock()
  private var stored: [String: Any]?

  func store(_ request: [String: Any]) {
    lock.lock()
    stored = request
    lock.unlock()
  }

  var request: [String: Any]? {
    lock.lock()
    defer { lock.unlock() }
    return stored
  }
}

private final class LocalTestSocket: @unchecked Sendable {
  let path: String
  let descriptor: Int32

  init(path: String = "/tmp/ts-test-\(UUID().uuidString).sock") throws {
    self.path = path
    descriptor = socket(AF_UNIX, SOCK_STREAM, 0)
    guard descriptor >= 0 else { throw ApiError.connectionFailed }
    var address = sockaddr_un()
    address.sun_family = sa_family_t(AF_UNIX)
    let bytes = Array(path.utf8) + [0]
    withUnsafeMutableBytes(of: &address.sun_path) { $0.copyBytes(from: bytes) }
    let bound = withUnsafePointer(to: &address) {
      $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
        bind(descriptor, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
      }
    }
    guard bound == 0, listen(descriptor, 8) == 0 else {
      close(descriptor)
      throw ApiError.connectionFailed
    }
  }

  deinit { close(descriptor); unlink(path) }

  func waitForRequestThenDisconnect(received: XCTestExpectation, disconnected: XCTestExpectation, inspectRequest: (([String: Any]) -> Void)? = nil) {
    let connection = accept(descriptor, nil, nil)
    guard connection >= 0 else { return }
    defer { close(connection) }
    var timeout = timeval(tv_sec: 2, tv_usec: 0)
    setsockopt(connection, SOL_SOCKET, SO_RCVTIMEO, &timeout, socklen_t(MemoryLayout<timeval>.size))
    var bytes = [UInt8](repeating: 0, count: 4096)
    var request = Data()
    while !request.contains(0x0A) {
      let count = recv(connection, &bytes, bytes.count, 0)
      guard count > 0 else { return }
      request.append(contentsOf: bytes.prefix(count))
    }
    if let decoded = try? JSONSerialization.jsonObject(with: request) as? [String: Any] { inspectRequest?(decoded) }
    received.fulfill()
    if recv(connection, &bytes, bytes.count, 0) == 0 { disconnected.fulfill() }
  }

  func respond(
    with response: Data,
    closeDelay: TimeInterval,
    responseSent: XCTestExpectation,
    connectionClosed: XCTestExpectation,
    inspectRequest: (([String: Any]) -> Void)? = nil
  ) {
    let connection = accept(descriptor, nil, nil)
    guard connection >= 0 else { return }
    defer {
      close(connection)
      connectionClosed.fulfill()
    }
    var noSignal: Int32 = 1
    setsockopt(connection, SOL_SOCKET, SO_NOSIGPIPE, &noSignal, socklen_t(MemoryLayout<Int32>.size))
    var bytes = [UInt8](repeating: 0, count: 4096)
    var request = Data()
    while !request.contains(0x0A) {
      let count = recv(connection, &bytes, bytes.count, 0)
      guard count > 0 else { return }
      request.append(contentsOf: bytes.prefix(count))
    }
    if let object = try? JSONSerialization.jsonObject(with: request) as? [String: Any] {
      inspectRequest?(object)
    }
    var sent = 0
    while sent < response.count {
      let count = response.withUnsafeBytes { rawBytes -> Int in
        guard let base = rawBytes.baseAddress else { return -1 }
        return send(connection, base.advanced(by: sent), response.count - sent, 0)
      }
      guard count > 0 else { return }
      sent += count
    }
    responseSent.fulfill()
    Thread.sleep(forTimeInterval: closeDelay)
  }
}

private extension UInt32 {
  var littleEndianBytes: [UInt8] {
    withUnsafeBytes(of: littleEndian) { Array($0) }
  }
}
