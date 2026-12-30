use std::env::{self, VarError};

use anyhow::{Context, Result, bail, ensure};
use iroh::{
    Endpoint, RelayConfig, RelayMode, RelayProtocolVersion, RelayUrl, SecretKey,
    address_lookup::{DnsAddressLookup, PkarrResolver},
    endpoint::{
        BindOpts, Builder, NetReportConfig, PortmapperConfig, QuicTransportConfig, presets,
    },
    tls::CaTlsConfig,
};

use crate::{ALPN, NetworkMode};

pub(super) enum Deployment {
    DirectOnly,
    Private(PrivateRelay),
}

impl Deployment {
    pub fn configured(mode: NetworkMode) -> Result<Option<Self>> {
        Self::resolve(
            mode,
            env::var("PARCEL_DIRECT_ONLY"),
            option_env!("PARCEL_DIRECT_ONLY"),
            env::var("PARCEL_RELAY_URL"),
            option_env!("PARCEL_RELAY_URL"),
        )
    }

    fn resolve(
        mode: NetworkMode,
        direct: Result<String, VarError>,
        compiled_direct: Option<&str>,
        relay: Result<String, VarError>,
        compiled_relay: Option<&str>,
    ) -> Result<Option<Self>> {
        if mode == NetworkMode::LocalOnly {
            return Ok(None);
        }
        if Self::direct(mode, direct, compiled_direct)? {
            return Ok(Some(Self::DirectOnly));
        }
        Ok(PrivateRelay::resolve(mode, relay, compiled_relay)?.map(Self::Private))
    }

    fn direct(
        mode: NetworkMode,
        runtime: Result<String, VarError>,
        compiled: Option<&str>,
    ) -> Result<bool> {
        let value = match &runtime {
            Ok(value) => Some(value.as_str()),
            Err(VarError::NotPresent) => compiled,
            Err(VarError::NotUnicode(_)) => bail!("PARCEL_DIRECT_ONLY must be 0 or 1"),
        };
        match value {
            None | Some("0") => Ok(false),
            Some("1") if mode == NetworkMode::InternetOnly => {
                bail!("Direct-only mode cannot use --internet-only")
            }
            Some("1") => Ok(true),
            _ => bail!("PARCEL_DIRECT_ONLY must be 0 or 1"),
        }
    }
}

pub(super) struct PrivateRelay {
    pub url: RelayUrl,
    ca: CaTlsConfig,
}

impl PrivateRelay {
    fn resolve(
        mode: NetworkMode,
        runtime: Result<String, VarError>,
        compiled: Option<&str>,
    ) -> Result<Option<Self>> {
        if mode == NetworkMode::LocalOnly {
            return Ok(None);
        }
        let value = match &runtime {
            Ok(value) => Some(value.as_str()),
            Err(VarError::NotPresent) => compiled,
            Err(VarError::NotUnicode(_)) => bail!("PARCEL_RELAY_URL must be valid UTF-8"),
        };
        value.map(Self::parse).transpose()
    }

    fn parse(value: &str) -> Result<Self> {
        const INVALID: &str =
            "PARCEL_RELAY_URL must be an HTTPS origin without credentials or a path";
        let (scheme, authority) = value.split_once("://").context(INVALID)?;
        let authority = authority.strip_suffix('/').unwrap_or(authority);
        ensure!(
            scheme.eq_ignore_ascii_case("https")
                && value.len() <= 1024
                && !authority.is_empty()
                && !authority.ends_with(':')
                && !authority.contains(['/', '\\', '@', '?', '#', '%'])
                && !authority
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace()),
            INVALID
        );
        let url = value.parse::<RelayUrl>().context(INVALID)?;
        ensure!(
            url.port() != Some(0) && url.signature_canonical().is_some(),
            INVALID
        );
        if let Some(domain) = url.domain() {
            let domain = domain.strip_suffix('.').unwrap_or(domain);
            ensure!(
                domain.len() <= 253
                    && domain.split('.').all(|label| {
                        (1..=63).contains(&label.len())
                            && !label.starts_with('-')
                            && !label.ends_with('-')
                            && label
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    }),
                INVALID
            );
        }
        Ok(Self {
            url,
            ca: CaTlsConfig::default(),
        })
    }
}

pub(super) async fn bind(
    key: SecretKey,
    mode: NetworkMode,
    listen: bool,
    deployment: Option<&Deployment>,
) -> Result<Endpoint> {
    let build = || builder(mode, listen, deployment).secret_key(key.clone());
    if listen && matches!(deployment, Some(Deployment::DirectOnly)) {
        // Stable ports keep a direct invite useful after a restart.
        let [a, b, ..] = *key.public().as_bytes();
        let port = 49152 | u16::from_be_bytes([a, b]);
        let preferred = build()
            .bind_addr((std::net::Ipv4Addr::UNSPECIFIED, port))?
            .bind_addr_with_opts(
                (std::net::Ipv6Addr::UNSPECIFIED, port),
                BindOpts::default().set_is_required(false),
            )?;
        if let Ok(endpoint) = preferred.bind().await {
            return Ok(endpoint);
        }
    }
    Ok(build().bind().await?)
}

pub(super) fn builder(mode: NetworkMode, listen: bool, deployment: Option<&Deployment>) -> Builder {
    let mut builder = match (mode, deployment) {
        (NetworkMode::LocalOnly, _) | (_, Some(Deployment::DirectOnly)) => {
            Endpoint::builder(presets::Minimal).net_report_config(NetReportConfig::minimal())
        }
        // N0's peer lookup could supply public relay URLs even with a custom relay map.
        (_, Some(Deployment::Private(relay))) => {
            let mut probes = NetReportConfig::default();
            probes.captive_portal_check = false;
            let relay_mode = if mode == NetworkMode::InternetOnly {
                RelayMode::Custom(RelayConfig::new(relay.url.clone(), None).into())
            } else {
                RelayMode::custom([relay.url.clone()])
            };
            Endpoint::builder(presets::Minimal)
                .relay_mode(relay_mode)
                .net_report_config(probes)
                .min_relay_protocol_version(RelayProtocolVersion::V3)
                .ca_tls_config(relay.ca.clone())
        }
        (_, None) if listen => Endpoint::builder(presets::N0),
        (_, None) => Endpoint::builder(presets::N0)
            .clear_address_lookup()
            .address_lookup(PkarrResolver::n0_dns())
            .address_lookup(DnsAddressLookup::n0_dns()),
    };
    if listen {
        builder = builder.alpns(vec![ALPN.to_vec()]);
    }
    if mode == NetworkMode::InternetOnly {
        builder = builder.clear_ip_transports();
    }
    // UPnP sends raw SSDP multicasts, unavailable to ordinary iOS apps.
    if mode != NetworkMode::Automatic || cfg!(target_os = "ios") {
        builder = builder.portmapper_config(PortmapperConfig::Disabled);
    }

    const MIB: u32 = 1024 * 1024;
    let budget = if !listen {
        16 * MIB
    } else if cfg!(any(target_os = "ios", target_os = "android")) {
        24 * MIB
    } else {
        32 * MIB
    };
    let quic = QuicTransportConfig::builder()
        .congestion_controller_factory(std::sync::Arc::new(
            noq_proto::congestion::Bbr3Config::default(),
        ))
        .stream_receive_window((16 * MIB).into())
        .receive_window(budget.into())
        .send_window(budget.into())
        .build();
    builder.transport_config(quic)
}

impl crate::Network {
    /// Single-host transport without LAN discovery or internet services.
    pub async fn loopback(dir: &std::path::Path, name: &str) -> Result<Self> {
        Self::bind_loopback(dir, name, true).await
    }

    pub async fn loopback_sender(dir: &std::path::Path, name: &str) -> Result<Self> {
        Self::bind_loopback(dir, name, false).await
    }

    async fn bind_loopback(dir: &std::path::Path, name: &str, listen: bool) -> Result<Self> {
        let name = name.trim();
        ensure!(
            crate::valid_name(name),
            "Choose a device name of 1–96 bytes"
        );
        let (key, book) = crate::AddressBook::open(dir)?;
        let mode = NetworkMode::LocalOnly;
        let endpoint = builder(mode, listen, None)
            .secret_key(key)
            .clear_ip_transports()
            .bind_addr("127.0.0.1:0")?
            .bind()
            .await?;
        Ok(Self {
            endpoint,
            profile: crate::Profile::channel(name),
            contacts: std::sync::Arc::new(std::sync::Mutex::new(book)),
            mode,
            private_relay: None,
            direct_only: false,
            discovery: None,
            #[cfg(target_os = "macos")]
            usb: None,
        })
    }
}

#[cfg(any(test, feature = "relay-tests"))]
impl crate::Network {
    pub fn test_id(dir: &std::path::Path) -> Result<iroh::EndpointId> {
        Ok(crate::contacts::AddressBook::open(dir)?.0.public())
    }

    pub async fn live_relay(dir: &std::path::Path, name: &str) -> Result<Self> {
        let mode = NetworkMode::InternetOnly;
        Self::bind_transport(dir, name, mode, true, Deployment::configured(mode)?).await
    }

    pub async fn loopback_relay(
        dir: &std::path::Path,
        name: &str,
        url: &str,
        ca_der: &[u8],
    ) -> Result<Self> {
        let mut relay = PrivateRelay::parse(url)?;
        let ip = relay
            .url
            .host_str()
            .context("Missing relay IP")?
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()?;
        ensure!(ip.is_loopback(), "Test relay must be a loopback IP");
        relay.ca = CaTlsConfig::custom_roots([ca_der.to_vec().into()]);
        Self::bind_transport(
            dir,
            name,
            NetworkMode::InternetOnly,
            true,
            Some(Deployment::Private(relay)),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Network;
    use iroh::{TransportAddr, Watcher};
    use parcel_relay::TlsFiles;
    use std::{fs, time::Duration};
    use tokio::time::timeout;

    #[test]
    fn private_relay_requires_https_origin() {
        for valid in [
            "https://relay.example",
            "https://relay.example.:443/",
            "https://127.0.0.1:8443/",
            "https://[::1]:8443",
        ] {
            assert!(PrivateRelay::parse(valid).is_ok(), "{valid}");
        }
        for invalid in [
            "",
            "https://",
            "http://127.0.0.1",
            "wss://relay.example",
            "https://name:secret@relay.example",
            "https://@relay.example",
            "https://relay.example/a/..",
            "https://relay.example//",
            "https://relay.example\\",
            "https://relay.example:0",
            "https://relay.example:",
            "https://relay.example:65536",
            "https://relay.example/?token=a",
            "https://relay.example#b",
            "https://relay.example ",
            "https://a..example",
            "https://-a.example",
            "https://a_%40.example",
        ] {
            assert!(PrivateRelay::parse(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn deployment_override_fails_closed() -> Result<()> {
        use NetworkMode::{Automatic, InternetOnly, LocalOnly};
        assert!(!Deployment::direct(
            Automatic,
            Err(VarError::NotPresent),
            None
        )?);
        assert!(Deployment::direct(
            Automatic,
            Err(VarError::NotPresent),
            Some("1")
        )?);
        assert!(!Deployment::direct(Automatic, Ok("0".into()), Some("1"))?);
        assert!(Deployment::direct(Automatic, Ok("1".into()), None)?);
        assert!(Deployment::direct(Automatic, Ok("".into()), None).is_err());
        assert!(Deployment::direct(InternetOnly, Ok("1".into()), None).is_err());
        let compiled = Some("https://first.example");
        let runtime = || Ok("https://second.example".to_owned());
        assert!(PrivateRelay::resolve(Automatic, Err(VarError::NotPresent), None)?.is_none());
        assert!(PrivateRelay::resolve(LocalOnly, runtime(), compiled)?.is_none());
        for mode in [Automatic, InternetOnly] {
            let first = PrivateRelay::resolve(mode, Err(VarError::NotPresent), compiled)?.unwrap();
            assert_eq!(first.url.domain(), Some("first.example"));
            let second = PrivateRelay::resolve(mode, runtime(), compiled)?.unwrap();
            assert_eq!(second.url.domain(), Some("second.example"));
            assert!(PrivateRelay::resolve(mode, Ok(String::new()), compiled).is_err());
            assert!(PrivateRelay::resolve(mode, Err(VarError::NotPresent), Some("bad")).is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn direct_only_has_no_relay_or_peer_lookup() -> Result<()> {
        let deployment = Deployment::resolve(
            NetworkMode::Automatic,
            Ok("1".into()),
            None,
            Ok("https://relay.example".into()),
            Some("https://other.example"),
        )?;
        assert!(matches!(deployment, Some(Deployment::DirectOnly)));
        for listen in [false, true] {
            let ep = builder(NetworkMode::Automatic, listen, deployment.as_ref())
                .portmapper_config(PortmapperConfig::Disabled)
                .clear_ip_transports()
                .bind_addr("127.0.0.1:0")?
                .bind()
                .await?;
            assert!(ep.address_lookup()?.is_empty());
            assert!(ep.home_relay_status().get().is_empty());
            assert!(ep.addr().relay_urls().next().is_none());
            ep.close().await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn direct_wait_recognizes_loopback_and_closed_connection() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut sender = Network::loopback(&dir.path().join("a"), "Sender").await?;
        sender.direct_only = true;
        let receiver = Network::loopback(&dir.path().join("b"), "Receiver").await?;
        assert!(sender.direct_only());
        let id = sender.add(&receiver.invite())?.id;
        let (tx, rx) = timeout(Duration::from_secs(5), async {
            tokio::try_join!(sender.dial(&id), async {
                Ok(receiver.endpoint.accept().await.context("closed")?.await?)
            })
        })
        .await??;
        assert!(sender.prefer_direct(&tx, Duration::from_secs(1)).await);
        assert!(receiver.prefer_direct(&rx, Duration::ZERO).await);
        assert!(!receiver.direct_only());
        tx.close(0u32.into(), b"done");
        assert!(!sender.prefer_direct(&tx, Duration::ZERO).await);
        tokio::join!(sender.close(), receiver.close());
        Ok(())
    }

    #[tokio::test]
    async fn sender_rejects_untrusted_private_relay_without_public_fallback() -> Result<()> {
        use tokio_rustls::{
            TlsAcceptor,
            rustls::{self, pki_types::PrivatePkcs8KeyDer},
        };

        let dir = tempfile::tempdir()?;
        let pair = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
        let tls = rustls::ServerConfig::builder_with_provider(iroh::tls::default_provider())
            .with_protocol_versions(&[&rustls::version::TLS13])?
            .with_no_client_auth()
            .with_single_cert(
                vec![pair.cert.der().clone()],
                PrivatePkcs8KeyDer::from(pair.signing_key.serialize_der()).into(),
            )?;
        let acceptor = TlsAcceptor::from(std::sync::Arc::new(tls));
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("https://{}", server.local_addr()?);
        let relay = PrivateRelay::parse(&origin)?;
        let sender = Network::bind_transport(
            dir.path(),
            "Sender",
            NetworkMode::InternetOnly,
            false,
            Some(Deployment::Private(relay)),
        )
        .await?;
        assert!(sender.endpoint.address_lookup()?.is_empty());
        let failure = timeout(Duration::from_secs(5), async {
            let (tcp, _) = server.accept().await?;
            anyhow::Ok(acceptor.accept(tcp).await.unwrap_err())
        })
        .await??;
        assert_eq!(failure.kind(), std::io::ErrorKind::InvalidData);
        for home in sender.endpoint.home_relay_status().get() {
            assert_eq!(home.url(), sender.private_relay.as_ref().unwrap());
            assert!(!home.is_connected());
        }
        sender.close().await;
        Ok(())
    }

    async fn automatic_loopback(
        dir: &std::path::Path,
        name: &str,
        url: &RelayUrl,
        ca: &[u8],
    ) -> Result<Network> {
        let (key, book) = crate::AddressBook::open(dir)?;
        let deployment = Deployment::Private(PrivateRelay {
            url: url.clone(),
            ca: CaTlsConfig::custom_roots([ca.to_vec().into()]),
        });
        let endpoint = builder(NetworkMode::Automatic, true, Some(&deployment))
            .secret_key(key)
            .portmapper_config(PortmapperConfig::Disabled)
            .relay_mode(RelayMode::Custom(
                RelayConfig::new(url.clone(), None).into(),
            ))
            .clear_ip_transports()
            .bind_addr("127.0.0.1:0")?
            .bind()
            .await?;
        Ok(Network {
            endpoint,
            profile: crate::Profile::channel(name),
            contacts: std::sync::Arc::new(std::sync::Mutex::new(book)),
            mode: NetworkMode::Automatic,
            private_relay: Some(url.clone()),
            direct_only: false,
            discovery: None,
            #[cfg(target_os = "macos")]
            usb: None,
        })
    }

    #[tokio::test]
    async fn private_relay_dials_by_saved_id_without_public_discovery() -> Result<()> {
        check_relay(false, false).await
    }

    #[tokio::test]
    async fn automatic_upgrades_a_relay_only_hint_to_ip() -> Result<()> {
        check_relay(true, false).await
    }

    #[tokio::test]
    async fn unreachable_lan_hint_falls_back_to_private_relay() -> Result<()> {
        check_relay(false, true).await
    }

    async fn check_relay(upgrade: bool, stale: bool) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let a = dir.path().join("sender");
        let b = dir.path().join("receiver");
        let ids = [Network::test_id(&a)?, Network::test_id(&b)?];
        let pair = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()])?;
        let tls = TlsFiles {
            cert: dir.path().join("cert.pem"),
            key: dir.path().join("key.pem"),
        };
        fs::write(&tls.cert, pair.cert.pem())?;
        fs::write(&tls.key, pair.signing_key.serialize_pem())?;
        let ca = pair.cert.der();
        let server = parcel_relay::start("127.0.0.1:0".parse()?, ids, Some(&tls)).await?;
        let origin = format!("https://{}", server.https_addr().unwrap());
        let url = origin.parse::<RelayUrl>()?;
        assert!(
            Network::loopback_relay(&a, "Sender", "https://192.0.2.1", ca)
                .await
                .is_err()
        );
        let sender = automatic_loopback(&a, "Sender", &url, ca).await?;
        let receiver = if upgrade {
            automatic_loopback(&b, "Receiver", &url, ca).await?
        } else {
            Network::loopback_relay(&b, "Receiver", &origin, ca).await?
        };
        let peer = sender.add(&receiver.invite())?;
        let addr = sender.dial_addr(ids[1])?;
        assert_eq!(addr.relay_urls().collect::<Vec<_>>(), [&url]);
        assert!(addr.ip_addrs().next().is_none());
        let sink = std::net::UdpSocket::bind("127.0.0.1:0")?;
        if stale {
            sender.contacts.lock().unwrap().observe(
                ids[1],
                crate::Contact {
                    name: receiver.name(),
                    hints: vec![sink.local_addr()?],
                },
            );
            let local = sender
                .lan_addr(ids[1])
                .await?
                .context("Missing local hint")?;
            assert!(local.relay_urls().next().is_none());
        }
        timeout(Duration::from_secs(10), async {
            tokio::join!(sender.endpoint.online(), receiver.endpoint.online());
            for net in [&sender, &receiver] {
                assert!(net.has_private_relay());
                assert!(!net.can_discover());
                assert_eq!(
                    net.endpoint.bound_sockets().is_empty(),
                    net.mode == NetworkMode::InternetOnly
                );
                assert!(net.endpoint.address_lookup()?.is_empty());
                let homes = net.endpoint.home_relay_status().get();
                assert_eq!(homes.len(), 1);
                assert_eq!(homes[0].url(), &url);
                assert!(homes[0].is_connected());
            }
            let (client, incoming) = tokio::try_join!(sender.dial(&peer.id), async {
                Ok(receiver.endpoint.accept().await.context("closed")?.await?)
            })?;
            assert_eq!(client.remote_id(), ids[1]);
            assert_eq!(incoming.remote_id(), ids[0]);
            if upgrade {
                assert!(sender.prefer_direct(&client, Duration::from_secs(4)).await);
                assert!(
                    receiver
                        .prefer_direct(&incoming, Duration::from_secs(4))
                        .await
                );
                assert!(client.paths().iter().any(|p| p.is_selected() && p.is_ip()));
            } else {
                assert!(
                    !receiver
                        .prefer_direct(&incoming, Duration::from_secs(30))
                        .await
                );
                let grace = Duration::from_millis(20);
                let start = std::time::Instant::now();
                assert!(!sender.prefer_direct(&client, grace).await);
                assert!(start.elapsed() >= grace);
                let expected = TransportAddr::Relay(url);
                assert!(
                    client
                        .paths()
                        .iter()
                        .any(|p| p.is_selected() && p.remote_addr() == &expected)
                );
            }
            let mut tx = client.open_uni().await?;
            tx.write_all(b"private").await?;
            tx.finish()?;
            let mut rx = incoming.accept_uni().await?;
            assert_eq!(rx.read_to_end(7).await?, b"private");
            anyhow::Ok(())
        })
        .await??;
        tokio::join!(sender.close(), receiver.close());
        server.shutdown().await?;
        Ok(())
    }
}
