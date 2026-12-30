pub mod bulk;
mod contacts;
mod direct;
pub use direct::public as public_address;
mod discovery;
pub mod helpers;
mod profile;
mod transport;
#[cfg(target_os = "macos")]
mod usb;

use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayUrl, TransportAddr, endpoint::Connection};
use serde::Serialize;
use tokio::time::{Instant, timeout, timeout_at};

use contacts::{AddressBook, Contact};
use profile::Profile;
use transport::Deployment;

pub const ALPN: &[u8] = b"parcel/1";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkMode {
    Automatic,
    LocalOnly,
    InternetOnly,
}

impl NetworkMode {
    pub fn standard(local_only: bool) -> Self {
        if local_only {
            Self::LocalOnly
        } else {
            Self::Automatic
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Peer {
    pub id: String,
    pub name: String,
    pub kind: Option<String>,
    pub nearby: bool,
    pub saved: bool,
}

#[derive(Clone)]
pub struct Network {
    pub endpoint: Endpoint,
    profile: tokio::sync::watch::Sender<Profile>,
    contacts: Arc<Mutex<AddressBook>>,
    mode: NetworkMode,
    private_relay: Option<RelayUrl>,
    direct_only: bool,
    discovery: Option<Instant>,
    #[cfg(target_os = "macos")]
    usb: Option<usb::Link>,
}

impl Network {
    pub async fn bind(dir: &Path, name: &str, offline: bool) -> Result<Self> {
        Self::bind_mode(dir, name, NetworkMode::standard(offline)).await
    }

    pub async fn bind_mode(dir: &Path, name: &str, mode: NetworkMode) -> Result<Self> {
        Self::open(dir, name, mode, true, Deployment::configured(mode)?).await
    }

    pub async fn bind_direct(dir: &Path, name: &str) -> Result<Self> {
        Self::open(
            dir,
            name,
            NetworkMode::Automatic,
            true,
            Some(Deployment::DirectOnly),
        )
        .await
    }

    pub async fn sender(dir: &Path, name: &str) -> Result<Self> {
        let mode = NetworkMode::Automatic;
        Self::open(dir, name, mode, false, Deployment::configured(mode)?).await
    }

    async fn open(
        dir: &Path,
        name: &str,
        mode: NetworkMode,
        listen: bool,
        deployment: Option<Deployment>,
    ) -> Result<Self> {
        let mut net = Self::bind_transport(dir, name, mode, listen, deployment).await?;
        let announce = listen && mode != NetworkMode::InternetOnly;
        let profile = announce.then(|| net.profile.subscribe());
        net.discovery = discovery::start(&net.endpoint, profile, net.contacts.clone())
            .await
            .then(Instant::now);
        Ok(net)
    }

    async fn bind_transport(
        dir: &Path,
        name: &str,
        mode: NetworkMode,
        listen: bool,
        deployment: Option<Deployment>,
    ) -> Result<Self> {
        let name = name.trim();
        ensure!(valid_name(name), "Choose a device name of 1–96 bytes");
        let (key, book) = AddressBook::open(dir)?;
        let contacts = Arc::new(Mutex::new(book));
        let direct_only = matches!(deployment, Some(Deployment::DirectOnly));
        let endpoint = transport::bind(key, mode, listen, deployment.as_ref()).await?;
        let private_relay = match deployment {
            Some(Deployment::Private(relay)) => Some(relay.url),
            _ => None,
        };
        Ok(Self {
            endpoint,
            profile: Profile::channel(name),
            contacts,
            mode,
            private_relay,
            direct_only,
            discovery: None,
            #[cfg(target_os = "macos")]
            usb: None,
        })
    }

    pub fn id(&self) -> String {
        self.endpoint.id().to_string()
    }

    pub fn usb_only(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.usb.is_some()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    pub fn can_discover(&self) -> bool {
        self.discovery.is_some()
    }

    pub fn mode(&self) -> NetworkMode {
        self.mode
    }

    pub fn has_private_relay(&self) -> bool {
        self.private_relay.is_some()
    }

    pub fn peers(&self) -> Vec<Peer> {
        self.contacts.lock().unwrap().peers()
    }

    pub fn invite(&self) -> String {
        if self.direct_only {
            return Contact {
                name: self.name(),
                hints: self
                    .endpoint
                    .addr()
                    .ip_addrs()
                    .copied()
                    .filter(direct::public)
                    .take(discovery::MAX_HINTS)
                    .collect(),
            }
            .encode_direct(self.endpoint.secret_key());
        }
        let hints = if self.mode == NetworkMode::LocalOnly {
            discovery::local_hints(&self.endpoint)
        } else {
            Vec::new()
        };
        Contact {
            name: self.name(),
            hints,
        }
        .encode(self.endpoint.id())
    }

    pub fn inspect_invite(text: &str) -> Result<(String, String)> {
        let (id, contact) = Contact::decode(text.trim()).context("Invalid device code")?;
        Ok((id.to_string(), contact.name))
    }

    pub fn add(&self, invite: &str) -> Result<Peer> {
        let (id, contact) = Contact::decode(invite.trim()).context("Invalid device code")?;
        ensure!(id != self.endpoint.id(), "This is your own device");
        self.contacts.lock().unwrap().save(id, contact)
    }

    pub fn forget(&self, id: &str) -> Result<()> {
        self.contacts.lock().unwrap().forget(id.parse()?)
    }

    fn dial_addr(&self, id: EndpointId) -> Result<EndpointAddr> {
        let mut book = self.contacts.lock().unwrap();
        let mut hints = book.hints(id)?;
        match self.mode {
            NetworkMode::LocalOnly => hints.retain(discovery::local),
            NetworkMode::InternetOnly => hints.clear(),
            NetworkMode::Automatic => {
                if let Some(addr) = book.last_direct(id) {
                    hints.push(addr);
                }
            }
        }
        ensure!(
            !self.direct_only || !hints.is_empty(),
            "No direct address. Use a fresh invite or connect on the same Wi-Fi."
        );
        ensure!(
            self.mode != NetworkMode::LocalOnly || !hints.is_empty(),
            "Device is not nearby"
        );
        let mut addr = EndpointAddr::from_parts(id, hints.into_iter().map(TransportAddr::Ip));
        if let Some(url) = &self.private_relay {
            addr = addr.with_relay_url(url.clone());
        }
        Ok(addr)
    }

    async fn lan_addr(&self, id: EndpointId) -> Result<Option<EndpointAddr>> {
        let mut changes = self.contacts.lock().unwrap().changes();
        loop {
            let hints = self.contacts.lock().unwrap().hints(id)?;
            let addr = EndpointAddr::from_parts(
                id,
                hints
                    .into_iter()
                    .filter(discovery::local)
                    .map(TransportAddr::Ip),
            );
            if addr.ip_addrs().next().is_some() {
                return Ok(Some(addr));
            }
            // Saved contacts are immediately visible, even before Bonjour's first answers.
            let Some(start) = self.discovery else {
                return Ok(None);
            };
            let deadline = start + Duration::from_millis(1100);
            if Instant::now() >= deadline || timeout_at(deadline, changes.changed()).await.is_err()
            {
                return Ok(None);
            }
        }
    }

    pub async fn dial(&self, id: &str) -> Result<Connection> {
        #[cfg(target_os = "macos")]
        if let Some(usb) = &self.usb {
            return usb.dial(self, id.parse()?).await;
        }
        if self.mode == NetworkMode::InternetOnly {
            return self.dial_internet(id).await;
        }
        let peer = id.parse()?;
        if let Some(lan) = self.lan_addr(peer).await? {
            // Only offer local hints first. Iroh can still reuse a previously selected path.
            let deadline = Instant::now() + Duration::from_millis(750);
            if let Ok(Ok(conn)) = timeout_at(deadline, self.endpoint.connect(lan, ALPN)).await {
                let _ = timeout_at(
                    deadline,
                    conn.paths_stream().wait_any(|path| {
                        path.is_selected()
                            && matches!(path.remote_addr(), TransportAddr::Ip(a) if discovery::local(a))
                    }),
                ).await;
                if conn.close_reason().is_none() {
                    return Ok(conn);
                }
            }
        }
        self.dial_internet(id).await
    }

    pub async fn dial_internet(&self, id: &str) -> Result<Connection> {
        ensure!(
            !self.usb_only(),
            "Internet dialing disabled for USB transfers"
        );
        let addr = self.dial_addr(id.parse()?)?;
        timeout(Duration::from_secs(30), self.endpoint.connect(addr, ALPN))
            .await
            .context("Device did not respond")?
            .context("Could not connect to device")
    }

    pub async fn close(&self) {
        self.endpoint.close().await;
    }
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name == name.trim()
        && name.len() <= 96
        && !name.chars().any(|c| {
            c.is_control() || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::endpoint::presets;

    #[tokio::test]
    async fn saved_contact_uses_late_bonjour_on_sender_endpoint() -> Result<()> {
        let state = tempfile::tempdir()?;
        let mut sender = Network::loopback_sender(state.path(), "Sender").await?;
        sender.mode = NetworkMode::Automatic;
        sender.direct_only = true;
        let receiver = Network::loopback(&state.path().join("receiver"), "Mac")
            .await?
            .endpoint;
        let id = receiver.id();
        let mut contact = Contact {
            name: "Mac".into(),
            hints: vec![],
        };
        let peer = sender.add(&contact.encode(id))?;
        sender.discovery = Some(Instant::now());
        assert!(sender.dial_internet(&peer.id).await.is_err());
        let local = receiver.bound_sockets()[0];
        let (client, server) = timeout(Duration::from_secs(3), async {
            tokio::try_join!(sender.dial(&peer.id), async {
                tokio::time::sleep(Duration::from_millis(25)).await;
                contact.hints.push(local);
                sender.contacts.lock().unwrap().observe(id, contact);
                anyhow::Ok(receiver.accept().await.context("closed")?.await?)
            })
        })
        .await??;
        assert_eq!(server.remote_id(), sender.endpoint.id());
        assert_eq!(client.remote_id(), id);
        assert!(
            client
                .paths()
                .iter()
                .any(|path| path.is_selected() && path.remote_addr() == &TransportAddr::Ip(local))
        );
        let stale = "1.2.3.4:51000".parse()?;
        sender.contacts.lock().unwrap().remember_direct(id, stale);
        let preferred = sender.lan_addr(id).await?.unwrap();
        assert_eq!(preferred.ip_addrs().copied().collect::<Vec<_>>(), [local]);
        assert!(sender.dial_addr(id)?.ip_addrs().any(|ip| *ip == stale));
        sender.discovery = Some(Instant::now() - Duration::from_secs(3));
        sender.contacts.lock().unwrap().expire(id);
        assert!(
            timeout(Duration::from_millis(50), sender.lan_addr(id))
                .await??
                .is_none()
        );
        tokio::join!(sender.close(), receiver.close());
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires public relay and address lookup"]
    async fn saved_peer_reachable_by_relay_without_lan() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let sender = Network::live_relay(dir.path(), "Sender").await?;
        let receiver = Endpoint::builder(presets::N0)
            .clear_ip_transports()
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await?;
        let invite = Contact {
            name: "Receiver".into(),
            hints: vec![],
        }
        .encode(receiver.id());
        let peer = sender.add(&invite)?;
        assert!(!peer.nearby);
        timeout(Duration::from_secs(25), receiver.online())
            .await
            .context("Relay unavailable")?;
        tokio::time::sleep(Duration::from_secs(3)).await;
        let (client, server) = timeout(Duration::from_secs(35), async {
            tokio::try_join!(sender.dial(&peer.id), async {
                let incoming = receiver.accept().await.context("closed")?;
                Ok(incoming.await?)
            })
        })
        .await??;
        assert_eq!(client.remote_id(), receiver.id());
        assert_eq!(server.remote_id(), sender.endpoint.id());
        let mut send = client.open_uni().await?;
        send.write_all(b"parcel").await?;
        send.finish()?;
        let mut recv = server.accept_uni().await?;
        assert_eq!(recv.read_to_end(6).await?, b"parcel");
        sender.close().await;
        receiver.close().await;
        Ok(())
    }
}
