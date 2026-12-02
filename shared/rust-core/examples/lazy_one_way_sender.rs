use std::sync::Arc;
use tailsync_core::identity::DeviceIdentity;
use tailsync_core::peer::delivery::{
    deliver_pending_frame, DeliveryConfig, PendingFrame, SharedEvent,
};
use tailsync_core::protocol::Command;
use tailsync_core::secure::{self, CapabilitySwitches, PeerIdentity};
use tailsync_core::sync::lazy::LazyOfferStore;
use tokio::net::TcpStream;
use tokio::time::{timeout, Duration};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if std::env::var_os("TAILSYNC_DATA_DIR").is_none() {
        return Err("set TAILSYNC_DATA_DIR to a disposable fixture directory".into());
    }
    let identity = DeviceIdentity::load_or_create()?;
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("key") => println!("{}", identity.public_key_base64()),
        Some(action @ ("send" | "send-eager")) => {
            let expect_offer = action == "send";
            let address = args.next().ok_or("missing receiver address")?;
            let receiver_key =
                secure::decode_trusted_key(&args.next().ok_or("missing receiver key")?)?;
            let mut connection = timeout(Duration::from_secs(8), async {
                let tcp = TcpStream::connect(address).await?;
                secure::connect_with_capabilities(
                    tcp,
                    &identity,
                    PeerIdentity {
                        hostname: "lazy-one-way-source".into(),
                        tailscale_ip: String::new(),
                        iroh_endpoint_id: None,
                    },
                    "lazy-one-way-receiver",
                    &receiver_key,
                    CapabilitySwitches {
                        lazy_clipboard: true,
                        ..Default::default()
                    },
                )
                .await
            })
            .await??;
            if connection.negotiated_capabilities().allows_lazy_offers() != expect_offer {
                return Err("receiver advertised an unexpected Lazy Offer policy".into());
            }
            let store = LazyOfferStore::new();
            let receiver_digest = *blake3::hash(&receiver_key).as_bytes();
            let config = DeliveryConfig::try_new(Duration::from_secs(2), Duration::from_secs(10))?;
            let text = "tailsync-one-way-regression\n".repeat(3000).into_bytes();
            let image =
                tailsync_core::protocol::pack_rgba_image(1536, 1024, &vec![127; 1536 * 1024 * 4])?;
            for (command, bytes, sequence) in [
                (Command::TextPayload, text, 1),
                (Command::ImagePayload, image, 2),
            ] {
                let event = SharedEvent::encode_shared_with_lazy_async(
                    command,
                    Arc::from(bytes),
                    true,
                    Some(store.clone()),
                )
                .await?;
                let offer_id = event.lazy_offer().ok_or("missing test offer")?.offer_id;
                let frame = PendingFrame::new(event.queued(), sequence);
                timeout(
                    Duration::from_secs(8),
                    deliver_pending_frame(&mut connection, &frame, &config),
                )
                .await?
                .map_err(|error| error.to_string())?;
                let issued = store.lookup_for_peer(offer_id, receiver_digest).is_ok();
                if issued != expect_offer {
                    return Err("delivery did not follow the advertised Lazy Offer policy".into());
                }
                let marker = if issued { "LAZY_OFFER_DELIVERY_ACKED" } else { "EAGER_DELIVERY_ACKED" };
                println!("{marker} {command:?} {}", offer_id.as_hex());
            }
        }
        _ => {
            return Err(
                "usage: lazy_one_way_sender key | (send | send-eager) <receiver-address> <receiver-key>".into(),
            )
        }
    }
    Ok(())
}
