use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex},
};

use iroh::Endpoint;
use tokio::sync::watch;

#[cfg(not(target_os = "ios"))]
use futures_util::StreamExt;
#[cfg(not(target_os = "ios"))]
use iroh::{EndpointId, Watcher};
#[cfg(not(target_os = "ios"))]
use swarm_discovery::{Discoverer, IpClass};

use crate::{
    Profile,
    contacts::{AddressBook, Contact},
};

const NAME: &str = "user-data";
const PROOF: &str = "parcel-profile";
type Announcement = watch::Receiver<Profile>;

#[cfg(any(target_os = "ios", target_os = "macos"))]
pub(super) mod bonjour;

pub const MAX_HINTS: usize = 8;

pub fn local(addr: &SocketAddr) -> bool {
    addr.port() != 0
        && match addr.ip() {
            IpAddr::V4(ip) => {
                ip.is_loopback()
                    || ip.is_private()
                    || ip.is_link_local()
                    || (ip.octets()[0] == 100 && (64..128).contains(&ip.octets()[1]))
            }
            IpAddr::V6(ip) => {
                ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local()
            }
        }
}

pub fn local_hints(endpoint: &Endpoint) -> Vec<SocketAddr> {
    let loopback = endpoint.bound_sockets().into_iter().map(|addr| {
        let ip = if addr.is_ipv4() {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            IpAddr::V6(Ipv6Addr::LOCALHOST)
        };
        SocketAddr::new(ip, addr.port())
    });
    loopback
        .chain(endpoint.addr().ip_addrs().copied())
        .filter(local)
        .take(MAX_HINTS)
        .collect()
}

#[cfg(target_os = "ios")]
pub async fn start(
    endpoint: &Endpoint,
    profile: Option<Announcement>,
    book: Arc<Mutex<AddressBook>>,
) -> bool {
    bonjour::start(endpoint, profile, book)
}

#[cfg(not(target_os = "ios"))]
pub async fn start(
    endpoint: &Endpoint,
    profile: Option<Announcement>,
    book: Arc<Mutex<AddressBook>>,
) -> bool {
    let own = endpoint.id();
    let instance = data_encoding::BASE32_NOPAD
        .encode(own.as_bytes())
        .to_ascii_lowercase();
    let service = if cfg!(test) {
        "parcel-test-v1"
    } else {
        "parcel-v1"
    };
    let contacts = book.clone();
    // Use iroh's mDNS backend directly so legacy clients still see plain user-data.
    let Ok(mdns) = Discoverer::new_interactive(service.to_string(), instance)
        .with_ip_class(IpClass::Auto)
        .with_callback(move |id, peer| {
            let Ok(id) = id.parse::<EndpointId>() else {
                return;
            };
            if id == own {
                return;
            }
            if peer.is_expiry() {
                contacts.lock().unwrap().expire(id);
                return;
            }
            let Some(Some(name)) = peer.txt_attribute(NAME) else {
                return;
            };
            let hints = peer
                .addrs()
                .iter()
                .map(|(ip, port)| SocketAddr::new(*ip, *port))
                .filter(local)
                .take(MAX_HINTS)
                .collect();
            let mut book = contacts.lock().unwrap();
            book.observe(
                id,
                Contact {
                    name: name.to_owned(),
                    hints,
                },
            );
            if let Some(Some(proof)) = peer.txt_attribute(PROOF) {
                book.observe_profile(id, name, proof);
            }
        })
        .spawn(&tokio::runtime::Handle::current())
    else {
        #[cfg(target_os = "macos")]
        return bonjour::start(endpoint, profile, book);
        #[cfg(not(target_os = "macos"))]
        return false;
    };
    // Bonjour can return the SRV and TXT records as additionals, which swarm-discovery skips.
    #[cfg(target_os = "macos")]
    let _ = bonjour::start(endpoint, None, book);
    let mut addrs = endpoint.watch_addr().stream();
    let key = endpoint.secret_key().clone();
    tokio::spawn(endpoint.closed().run_until(async move {
        let Some(mut profile) = profile else {
            return std::future::pending().await;
        };
        loop {
            tokio::select! {
                Some(addr) = addrs.next() => {
                    mdns.remove_all();
                    let mut ports = std::collections::BTreeMap::<_, Vec<_>>::new();
                    for hint in addr.ip_addrs().copied().filter(local).take(MAX_HINTS) {
                        ports.entry(hint.port()).or_default().push(hint.ip());
                    }
                    for (port, ips) in ports {mdns.add(port, ips);}
                }
                changed = profile.changed() => if changed.is_err() {break},
            }
            let current = profile.borrow_and_update();
            let _ = mdns.set_txt_attribute(NAME.to_string(), Some(current.name.clone()));
            let _ = mdns.set_txt_attribute(PROOF.to_string(), Some(current.proof(&key)));
        }
    }));
    true
}

#[cfg(test)]
mod tests {
    use crate::Network;
    use anyhow::Result;
    use std::time::Duration;
    use tempfile::tempdir;
    use tokio::time::timeout;

    #[tokio::test]
    #[ignore = "uses live multicast on the isolated parcel-test-v1 service"]
    async fn nearby_devices_appear_without_invites() -> Result<()> {
        let dir = tempdir()?;
        let a = Network::bind(&dir.path().join("a"), "Alpha", true).await?;
        let b = Network::bind(&dir.path().join("b"), "Bravo", true).await?;
        assert!(a.can_discover() && b.can_discover());
        timeout(Duration::from_secs(12), async {
            while !a
                .peers()
                .iter()
                .any(|p| p.nearby && p.id == b.id() && p.name == "Bravo")
            {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await?;
        a.add(&b.invite())?;
        b.set_kind("tablet")?;
        b.set_name("Desk")?;
        timeout(Duration::from_secs(8), async {
            while !a.peers().iter().any(|p| {
                p.id == b.id()
                    && p.nearby
                    && p.saved
                    && p.name == "Desk"
                    && p.kind.as_deref() == Some("tablet")
            }) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await?;
        a.close().await;
        b.close().await;
        Ok(())
    }
}
