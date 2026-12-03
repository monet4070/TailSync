//! Explicit acceptance harness. Ephemeral in-memory Noise identities, no database or clipboard,
//! no normal app port, no persisted pairing. Runs the actual canonical audio host implementation.
#[path = "../../../shared/platform-audio.rs"]
mod audio;
mod api {
    pub fn bump_runtime_revision() {}
}
mod network {
    use std::sync::OnceLock;
    use tailsync_core::iroh_transport::IrohEndpoint;
    pub const TCP_PORT: u16 = 29894;
    static ENDPOINT: OnceLock<tokio::sync::Mutex<Option<IrohEndpoint>>> = OnceLock::new();
    static ID: OnceLock<String> = OnceLock::new();
    pub async fn audio_control_iroh_endpoint() -> Result<IrohEndpoint, String> {
        let mut slot = ENDPOINT
            .get_or_init(|| tokio::sync::Mutex::new(None))
            .lock()
            .await;
        if let Some(endpoint) = slot.as_ref() {
            return Ok(endpoint.clone());
        }
        let endpoint = IrohEndpoint::ephemeral_for_test().await?;
        tokio::time::timeout(std::time::Duration::from_secs(12), endpoint.wait_online())
            .await
            .map_err(|_| "test Iroh control unavailable")?;
        let _ = ID.set(endpoint.endpoint_id());
        *slot = Some(endpoint.clone());
        Ok(endpoint)
    }
    pub fn local_iroh_endpoint_id(_mode: &str) -> Option<String> {
        ID.get().cloned()
    }
    pub mod lan {
        pub fn local_hostname() -> String {
            if cfg!(windows) {
                "audio-probe-windows"
            } else {
                "audio-probe-macos"
            }
            .into()
        }
    }
}
use anyhow::{anyhow, bail, ensure, Context, Result};
use std::{
    io::Write,
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tailsync_core::{
    crypto::Settings,
    identity::DeviceIdentity,
    peer::{admission::peer_is_allowed, inbound_source::InboundSource},
    secure,
};
use tokio::sync::Mutex;
fn emit(value: serde_json::Value) {
    let mut out = std::io::stdout().lock();
    let _ = serde_json::to_writer(&mut out, &value);
    let _ = out.write_all(b"\n");
    let _ = out.flush();
}
#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    ensure!(
        (5..=6).contains(&args.len()),
        "usage: probe local-ip remote-ip send|receive|check seconds [lan|tailscale|iroh]"
    );
    let local: Ipv4Addr = args[1].parse()?;
    let remote: Ipv4Addr = args[2].parse()?;
    let sender = match args[3].as_str() {
        "send" | "check" => true,
        "receive" => false,
        _ => bail!("invalid role"),
    };
    let duration: u64 = args[4].parse()?;
    let transport = args.get(5).map(String::as_str).unwrap_or("lan").to_string();
    ensure!(
        ["lan", "tailscale", "iroh"].contains(&transport.as_str()),
        "invalid diagnostic route"
    );
    let probe_only = args[3] == "check";
    if transport == "iroh" {
        network::audio_control_iroh_endpoint()
            .await
            .map_err(anyhow::Error::msg)?;
    }
    ensure!(
        audio::available(),
        "place bundled worker and native adapter next to the probe"
    );
    let identity = Arc::new(DeviceIdentity::generate_for_test());
    let settings = Arc::new(Mutex::new(Settings {
        connection_mode: match transport.as_str() {
            "iroh" => "iroh_only",
            "tailscale" => "tailscale_only",
            _ => "lan_only",
        }
        .into(),
        ..Settings::default()
    }));
    emit(
        serde_json::json!({"event":"identity","hostname":network::lan::local_hostname(),"public_key":identity.public_key_base64(),"control_endpoint_id":network::local_iroh_endpoint_id("auto")}),
    );
    let mut input = tailsync_audio::ipc::JsonLines::new(tokio::io::stdin());
    let pin: serde_json::Value = input.read().await?;
    ensure!(pin["command"] == "pin", "pin peer identity first");
    let hostname = pin["hostname"]
        .as_str()
        .ok_or_else(|| anyhow!("missing hostname"))?
        .to_string();
    let public_key = pin["public_key"]
        .as_str()
        .ok_or_else(|| anyhow!("missing public key"))?
        .to_string();
    tailsync_core::identity::decode_public_key(&public_key).map_err(|e| anyhow!(e.to_string()))?;
    settings
        .lock()
        .await
        .trusted_peer_keys
        .insert(hostname.clone(), public_key);
    let route_address = if transport == "iroh" {
        pin["control_endpoint_id"]
            .as_str()
            .context("pin Iroh control endpoint")?
            .to_string()
    } else {
        remote.to_string()
    };
    let mut listener_task = None;
    if sender {
        audio::dispatch(
            if probe_only {
                "audio_evaluate"
            } else {
                "audio_start"
            },
            serde_json::json!({"hostname":hostname,"interface":transport,"address":route_address,"mode":std::env::var("TAILSYNC_AUDIO_TEST_MODE").unwrap_or_else(|_|"compatibility".into())}),
            identity.clone(),
            settings.clone(),
        )
        .await?;
    } else {
        secure::set_audio_health(audio::available());
        let tcp = if transport != "iroh" {
            Some(
                tokio::net::TcpListener::bind(SocketAddr::new(local.into(), network::TCP_PORT))
                    .await?,
            )
        } else {
            None
        };
        let endpoint = if transport == "iroh" {
            Some(
                network::audio_control_iroh_endpoint()
                    .await
                    .map_err(anyhow::Error::msg)?,
            )
        } else {
            None
        };
        let identity = identity.clone();
        let settings = settings.clone();
        listener_task = Some(tokio::spawn(async move {
            loop {
                let (io, source): (Box<dyn secure::SessionIo>, InboundSource) =
                    if let Some(listener) = &tcp {
                        let (io, address) = listener.accept().await?;
                        (Box::new(io), InboundSource::Tcp(address))
                    } else {
                        let accepted = endpoint
                            .as_ref()
                            .unwrap()
                            .accept()
                            .await
                            .map_err(anyhow::Error::msg)?
                            .context("Iroh test listener closed")?;
                        let remote = accepted.remote_endpoint_id.clone();
                        (
                            Box::new(accepted.accept_stream().await.map_err(anyhow::Error::msg)?),
                            InboundSource::Iroh(remote),
                        )
                    };
                let (_, pairing) = tokio::sync::watch::channel(false);
                let accepted = secure::accept_with_pairing_window_and_capabilities(
                    io,
                    &identity,
                    secure::PeerIdentity {
                        hostname: network::lan::local_hostname(),
                        tailscale_ip: String::new(),
                        iroh_endpoint_id: network::local_iroh_endpoint_id("auto"),
                    },
                    pairing,
                    secure::CapabilitySwitches::default(),
                )
                .await
                .map_err(|e| anyhow!(e.to_string()))?;
                ensure!(
                    peer_is_allowed(
                        &*settings.lock().await,
                        &accepted.peer_identity.hostname,
                        &accepted.remote_public_key,
                        &source
                    ),
                    "unpaired test peer"
                );
                let mut stream = accepted.connection;
                secure::write_ready(&mut stream)
                    .await
                    .map_err(|e| anyhow!(e.to_string()))?;
                let first = stream.read_frame().await?;
                if let Err(error) = audio::incoming(
                    &mut stream,
                    first,
                    source,
                    accepted.peer_identity.hostname,
                    accepted.remote_public_key,
                    settings.clone(),
                )
                .await
                {
                    let _ = secure::write_error(&mut stream, &error.to_string()).await;
                    emit(serde_json::json!({"event":"incoming_error","error":error.to_string()}));
                }
            }
            #[allow(unreachable_code)]
            Ok::<_, anyhow::Error>(())
        }));
        emit(serde_json::json!({"event":"listening"}));
    }
    let mut reported = false;
    let mut timer = tokio::time::interval(Duration::from_millis(500));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(duration);
    loop {
        tokio::select! {
            value=input.read::<serde_json::Value>()=>{
                let Ok(value)=value else{break;};let session=audio::status().session;
                match value["command"].as_str(){
                    Some("reports")=>{let reports=audio::dispatch("audio_reports",serde_json::json!({}),identity.clone(),settings.clone()).await?;emit(serde_json::json!({"event":"reports","result":reports}));},
                    Some("export_report")=>{let report=audio::dispatch("audio_export_report",serde_json::json!({"report_id":value.get("report_id")}),identity.clone(),settings.clone()).await?;emit(serde_json::json!({"event":"report_export","result":report}));},
                    Some("accept")=>{audio::dispatch("audio_accept",serde_json::json!({"session":session.ok_or_else(||anyhow!("no session"))?,"volume":value.get("volume").and_then(|v|v.as_f64()).unwrap_or(0.8)}),identity.clone(),settings.clone()).await?;},
                    Some("stop")=>{if let Some(session)=session{audio::stop(session)?;}},
                    Some("revoke")=>audio::revoke_peer(&hostname),
                    Some("start_again")=>{let result=audio::dispatch("audio_start",serde_json::json!({"hostname":hostname,"interface":transport,"address":route_address,"mode":std::env::var("TAILSYNC_AUDIO_TEST_MODE").unwrap_or_else(|_|"compatibility".into())}),identity.clone(),settings.clone()).await;emit(serde_json::json!({"event":"repeat_result","error":result.err().map(|e|e.to_string())}));},
                    Some("volume")=>audio::volume(session.ok_or_else(||anyhow!("no session"))?,value["volume"].as_f64().ok_or_else(||anyhow!("missing volume"))? as f32)?,
                    Some("exit")=>break,_=>bail!("unknown diagnostic command"),
                }
            },
            _=timer.tick()=>{
                let snapshot=audio::dispatch("audio_status",serde_json::json!({}),identity.clone(),settings.clone()).await?;
                if sender && probe_only && snapshot["phase"]=="idle" && snapshot["networks"].as_array().is_some_and(|items|items.iter().any(|item|item["interface"]==transport && item["address"]==route_address && item["phase"]=="ready")) {
                    if !reported{emit(serde_json::json!({"event":"network_ready","audio":snapshot}));reported=true;}
                }
                emit(serde_json::json!({"event":"status","audio":snapshot}));if tokio::time::Instant::now()>=deadline{break;}
            },
        }
    }
    if let Some(session) = audio::status().session {
        let _ = audio::stop(session);
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    if let Some(task) = listener_task {
        if task.is_finished() {
            match task.await {
                Ok(Ok(())) => {}
                other => emit(
                    serde_json::json!({"event":"listener_result","result":format!("{other:?}")}),
                ),
            };
        } else {
            task.abort();
        }
    }
    emit(serde_json::json!({"event":"finished","audio":audio::status()}));
    Ok(())
}
