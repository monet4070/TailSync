//! Read-only connectivity probe: ephemeral identity, RTT ALPN, no app data,
//! pairing, clipboard or audio. Optional address hints isolate lookup failures.
use iroh::{endpoint::presets, Endpoint, EndpointAddr, EndpointId};
use std::{
    str::FromStr,
    time::{Duration, Instant},
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let target = EndpointId::from_str(&args.next().ok_or("endpoint ID required")?)?;
    let mut address = EndpointAddr::new(target);
    let mut hints = Vec::new();
    for argument in args {
        if argument.starts_with("https:") {
            address = address.with_relay_url(argument.parse()?);
        } else {
            address = address.with_ip_addr(argument.parse()?);
        }
        hints.push(argument);
    }
    let endpoint = Endpoint::builder(presets::N0)
        .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
        .bind()
        .await?;
    let online = tokio::time::timeout(Duration::from_secs(10), endpoint.online())
        .await
        .is_ok();
    println!(
        "{}",
        serde_json::json!({"event":"bound", "online":online, "local":format!("{:?}",endpoint.addr()), "target":target.to_string(), "hints":hints})
    );
    let started = Instant::now();
    let outcome = match tokio::time::timeout(
        Duration::from_secs(15),
        endpoint.connect(address, tailsync_core::iroh_transport::RTT_ALPN),
    )
    .await
    {
        Ok(Ok(connection)) => {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let paths = connection.paths().iter().map(|p| serde_json::json!({"selected":p.is_selected(),"direct":p.is_ip(),"rtt_ms":p.rtt().as_secs_f64()*1000.})).collect::<Vec<_>>();
            connection.close(0u32.into(), b"probe complete");
            serde_json::json!({"connected":true,"paths":paths})
        }
        Ok(Err(error)) => {
            serde_json::json!({"connected":false,"error":error.to_string(),"debug":format!("{error:?}")})
        }
        Err(_) => serde_json::json!({"connected":false,"error":"15s connect timeout"}),
    };
    println!(
        "{}",
        serde_json::json!({"event":"result","elapsed_ms":started.elapsed().as_millis(),"outcome":outcome})
    );
    endpoint.close().await;
    Ok(())
}
