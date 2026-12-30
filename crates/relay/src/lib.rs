#![forbid(unsafe_code)]

use std::{
    collections::HashSet,
    net::{Ipv4Addr, SocketAddr, TcpListener},
    path::PathBuf,
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use iroh_base::{EndpointId, RelayUrl};
use iroh_relay::{
    http::ProtocolVersion,
    server::{
        Access, AccessControl, CertConfig, ClientRequest, QuicConfig, RelayConfig, RelayUrls,
        Server, ServerConfig, TlsConfig,
    },
    tls::default_provider,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};

#[derive(Debug)]
struct Devices(HashSet<EndpointId>);

impl AccessControl for Devices {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        if self.0.contains(&request.endpoint_id()) {
            Access::Allow
        } else {
            Access::Deny {
                reason: Some("Device not registered".into()),
            }
        }
    }
}

pub struct TlsFiles {
    pub cert: PathBuf,
    pub key: PathBuf,
}

impl TlsFiles {
    fn load(&self) -> Result<CertConfig> {
        let chain = CertificateDer::pem_file_iter(&self.cert)
            .context("Cannot open certificate chain")?
            .collect::<Result<Vec<_>, _>>()?;
        let key = PrivateKeyDer::from_pem_file(&self.key).context("Cannot load private key")?;
        let server_config = rustls::ServerConfig::builder_with_provider(default_provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .context("Invalid certificate or private key")?;
        Ok(CertConfig::Manual { server_config })
    }
}

pub async fn start(
    bind: SocketAddr,
    devices: impl IntoIterator<Item = EndpointId>,
    tls: Option<&TlsFiles>,
) -> Result<Server> {
    spawn(bind, devices, tls, None, None).await
}

pub async fn spawn(
    bind: SocketAddr,
    devices: impl IntoIterator<Item = EndpointId>,
    tls: Option<&TlsFiles>,
    public_url: Option<RelayUrl>,
    quic_bind: Option<SocketAddr>,
) -> Result<Server> {
    let devices = Devices(devices.into_iter().collect());
    ensure!(!devices.0.is_empty(), "Allow at least one device");
    ensure!(
        tls.is_some() || bind.ip().is_loopback(),
        "HTTP must bind to loopback"
    );
    ensure!(
        tls.is_some() || quic_bind.is_none(),
        "QUIC discovery requires native TLS"
    );
    if let Some(url) = &public_url {
        ensure!(
            url.scheme() == "https"
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && url.port() != Some(0)
                && url.path() == "/",
            "Expected a public HTTPS origin"
        );
    } else {
        ensure!(bind.ip().is_loopback(), "Specify the public relay URL");
    }

    let cert = tls.map(TlsFiles::load).transpose()?;
    let listener = TcpListener::bind(bind).context("Cannot bind relay")?;
    let url = match public_url {
        Some(url) => url,
        None => {
            let scheme = if cert.is_some() { "https" } else { "http" };
            format!("{scheme}://{}", listener.local_addr()?).parse()?
        }
    };
    let mut relay = if let Some(cert) = cert {
        // iroh's separate HTTP captive-portal probe stays local.
        let mut relay = RelayConfig::new((Ipv4Addr::LOCALHOST, 0));
        relay.tls = Some(TlsConfig::from_https_listener(listener, cert)?);
        relay
    } else {
        RelayConfig::from_http_listener(listener)?
    };
    relay.access = Arc::new(devices);
    relay.min_protocol_version = ProtocolVersion::V3;
    relay.relay_urls = Some(RelayUrls::new([url])?);
    let mut config = ServerConfig::default();
    config.relay = Some(relay);
    config.quic = quic_bind.map(QuicConfig::new);
    Ok(Server::spawn(config).await?)
}
