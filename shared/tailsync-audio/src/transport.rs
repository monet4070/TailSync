use anyhow::{ensure, Result};
use quinn::{
    crypto::rustls::{QuicClientConfig, QuicServerConfig},
    Endpoint,
};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use std::{
    net::{SocketAddr, UdpSocket},
    sync::Arc,
    time::Duration,
};
const ALPN: &[u8] = b"tailsync-audio/1";
pub struct Identity {
    pub certificate: Vec<u8>,
    key: Vec<u8>,
}
impl Identity {
    pub fn generate() -> Result<Self> {
        let key = rcgen::KeyPair::generate()?;
        let mut params = rcgen::CertificateParams::new(vec!["audio.tailsync.invalid".into()])?;
        params.extended_key_usages = vec![
            rcgen::ExtendedKeyUsagePurpose::ServerAuth,
            rcgen::ExtendedKeyUsagePurpose::ClientAuth,
        ];
        let cert = params.self_signed(&key)?;
        Ok(Self {
            certificate: cert.der().to_vec(),
            key: key.serialize_der(),
        })
    }
    pub fn endpoint(
        &self,
        socket: UdpSocket,
        peer_cert: &[u8],
        receiver: bool,
    ) -> Result<Endpoint> {
        ensure!(
            (100..=2048).contains(&peer_cert.len()),
            "invalid peer audio certificate"
        );
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut roots = rustls::RootCertStore::empty();
        roots.add(CertificateDer::from(peer_cert.to_vec()))?;
        let mut transport = quinn::TransportConfig::default();
        transport
            .max_concurrent_bidi_streams(0u32.into())
            .max_concurrent_uni_streams(1u32.into())
            .stream_receive_window(128u32.into())
            .receive_window(1024u32.into())
            .datagram_receive_buffer_size(Some(1200 * 8))
            .datagram_send_buffer_size(1200 * 2)
            .max_idle_timeout(Some(Duration::from_secs(2).try_into()?))
            .keep_alive_interval(Some(Duration::from_millis(250)));
        let transport = Arc::new(transport);
        let certs = vec![CertificateDer::from(self.certificate.clone())];
        let key = PrivatePkcs8KeyDer::from(self.key.clone());
        let server = if receiver {
            let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
                Arc::new(roots.clone()),
                provider.clone(),
            )
            .build()?;
            let mut tls = rustls::ServerConfig::builder_with_provider(provider.clone())
                .with_protocol_versions(&[&rustls::version::TLS13])?
                .with_client_cert_verifier(verifier)
                .with_single_cert(certs.clone(), key.clone_key().into())?;
            tls.alpn_protocols = vec![ALPN.to_vec()];
            tls.max_early_data_size = 0;
            let mut config =
                quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
            config.transport_config(transport.clone());
            config.migration(false);
            Some(config)
        } else {
            None
        };
        let mut tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_root_certificates(roots)
            .with_client_auth_cert(certs, key.into())?;
        tls.alpn_protocols = vec![ALPN.to_vec()];
        tls.enable_early_data = false;
        let mut client = quinn::ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
        client.transport_config(transport);
        let mut endpoint = Endpoint::new(
            quinn::EndpointConfig::default(),
            server,
            socket,
            Arc::new(quinn::TokioRuntime),
        )?;
        endpoint.set_default_client_config(client);
        Ok(endpoint)
    }
}
pub async fn connect(
    endpoint: &Endpoint,
    remote: SocketAddr,
    receiver: bool,
    certificate: &[u8],
) -> Result<quinn::Connection> {
    let conn = tokio::time::timeout(Duration::from_secs(5), async {
        if receiver {
            loop {
                let incoming = endpoint
                    .accept()
                    .await
                    .ok_or_else(|| anyhow::anyhow!("audio endpoint closed"))?;
                if incoming.remote_address() != remote {
                    incoming.refuse();
                    continue;
                }
                break incoming.await.map_err(anyhow::Error::from);
            }
        } else {
            Ok(endpoint.connect(remote, "audio.tailsync.invalid")?.await?)
        }
    })
    .await??;
    ensure!(
        conn.remote_address() == remote,
        "audio peer address changed"
    );
    let identity = conn
        .peer_identity()
        .ok_or_else(|| anyhow::anyhow!("missing audio identity"))?;
    let certs = identity
        .downcast::<Vec<CertificateDer<'static>>>()
        .map_err(|_| anyhow::anyhow!("invalid audio identity"))?;
    ensure!(
        certs
            .first()
            .is_some_and(|cert| cert.as_ref() == certificate),
        "audio certificate not pinned"
    );
    ensure!(
        conn.max_datagram_size()
            .is_some_and(|size| size >= crate::MAX_DATAGRAM),
        "audio DATAGRAM unsupported"
    );
    Ok(conn)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn mutual_tls_datagram_and_wrong_identity() {
        let a = Identity::generate().unwrap();
        let b = Identity::generate().unwrap();
        let intruder = Identity::generate().unwrap();
        let sa = UdpSocket::bind("127.0.0.1:0").unwrap();
        sa.set_nonblocking(true).unwrap();
        let sb = UdpSocket::bind("127.0.0.1:0").unwrap();
        sb.set_nonblocking(true).unwrap();
        let ea = a.endpoint(sa, &b.certificate, false).unwrap();
        let eb = b.endpoint(sb, &a.certificate, true).unwrap();
        let (ca, cb) = tokio::join!(
            connect(&ea, eb.local_addr().unwrap(), false, &b.certificate),
            connect(&eb, ea.local_addr().unwrap(), true, &a.certificate)
        );
        let ca = ca.unwrap();
        let cb = cb.unwrap();
        ca.send_datagram(bytes::Bytes::from_static(b"stereo"))
            .unwrap();
        assert_eq!(cb.read_datagram().await.unwrap().as_ref(), b"stereo");
        ca.close(0u32.into(), b"stop");
        let sc = UdpSocket::bind("127.0.0.1:0").unwrap();
        sc.set_nonblocking(true).unwrap();
        let ec = intruder.endpoint(sc, &b.certificate, false).unwrap();
        let incoming = async {
            let i = eb.accept().await.unwrap();
            assert!(i.await.is_err());
        };
        let attempt = async {
            if let Ok(conn) = connect(&ec, eb.local_addr().unwrap(), false, &b.certificate).await {
                conn.closed().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(7), async {
            tokio::join!(incoming, attempt);
        })
        .await
        .unwrap();
    }
}
