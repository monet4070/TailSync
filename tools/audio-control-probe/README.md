# Audio control acceptance probe

This is a developer diagnostic, excluded from the product workspace and bundles. It is a Cargo example with test identities enabled only through dev-dependencies; build explicitly with `--example tailsync-audio-control-probe --features acceptance`. It never loads the user's identity, database, clipboard or saved pairing. LAN/Tailscale control uses TCP **29894**; Iroh control uses an ephemeral endpoint.

```sh
cargo build --locked --release --example tailsync-audio-control-probe --features acceptance --manifest-path tools/audio-control-probe/Cargo.toml
```

The executable is under `target/release/examples/`. Place it beside the production audio worker (plus the signed native Swift adapter on Mac), then run:

```text
tailsync-audio-control-probe local-ip remote-ip send|receive|check seconds [lan|tailscale|iroh]
```

`check` evaluates without requesting or opening audio. `send` directly requests audio without a cached check; after operator acceptance, the same media connection automatically measures both directions before capture/playback can start. Allow 30 seconds for cold startup and 25 seconds per evaluation.

It emits an `identity` JSON event containing the temporary public key and `control_endpoint_id`. Exchange them through a trusted operator connection, and write a `pin` JSON line to each process:

```json
{"command":"pin","hostname":"audio-probe-windows","public_key":"peer-public-key","control_endpoint_id":"peer-temporary-control-endpoint"}
```

The receiving side emits `listening`. Start/pin the sending side after that event. Network-only checks emit `network_ready`. Only audio sessions emit `awaiting_acceptance`, when an operator explicitly sends `{"command":"accept"}` (or `stop` to decline). `volume` takes a scalar from 0 to 1; `stop` ends the session; `exit` stops the diagnostic. Status events use the **actual shared `platform-audio.rs` host implementation**, not a reimplementation. PCM stays inside the production worker.

`mac-launcher.swift` wraps this command in a real `.app`, forwarding JSON only over a mode-0600 Unix socket. The app must carry both local-network and audio-capture usage descriptions and receive normal macOS authorization. Rebuilding an ad-hoc app can require fresh authorization. Use the production artifact to check hardened runtime/library loading too; an un-hardened diagnostic is not sufficient packaging evidence.

The diagnostics do not replace normal GUI confirmation, physical channel/latency measurements or the deferred eight-hour per-direction soak. Never copy this test-identity probe into a release bundle.

`scripts/check-audio-session-flow.py` runs two local Iroh host processes and checks direct request/decline, optional network measurement, and accepted automatic measurement. For its accepted-flow case, compile `fake-native.c` as the **diagnostic directory's** `libtailsync_audio.dylib`: this fixture records initialization attempts and always returns null, so capture/playback cannot open. Keep the fixture separate from product bundles. The expected native-open failure after both measurements pass is a successful control-flow test, not an audio playback test.

On Mac, `macos/audio-native/tests/RecoveryTests.swift` exercises endpoint teardown, rebuilding, rate changes and bounded failure with a fake clock. `RecoveryPlaybackProbe.swift` opens real outputs with zero samples, injects an endpoint failure and verifies reopening; it never changes the system default output or captures audio. These do not replace a physical lid-close test.
