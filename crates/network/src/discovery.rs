use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex},
};

use iroh::{Endpoint, address_lookup::UserData};

#[cfg(not(target_os = "ios"))]
use futures_util::StreamExt;
#[cfg(not(target_os = "ios"))]
use iroh::{
    TransportAddr, Watcher,
    address_lookup::{AddressLookup, EndpointData},
};
#[cfg(not(target_os = "ios"))]
use iroh_mdns_address_lookup::{DiscoveryEvent, MdnsAddressLookup};

use crate::contacts::{AddressBook, Contact};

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
    name: Option<UserData>,
    book: Arc<Mutex<AddressBook>>,
) -> bool {
    bonjour::start(endpoint, name, book)
}

#[cfg(not(target_os = "ios"))]
pub async fn start(
    endpoint: &Endpoint,
    name: Option<UserData>,
    book: Arc<Mutex<AddressBook>>,
) -> bool {
    let Ok(mdns) = MdnsAddressLookup::builder()
        .service_name(if cfg!(test) {
            "parcel-test-v1"
        } else {
            "parcel-v1"
        })
        .advertise(name.is_some())
        .build(endpoint.id())
    else {
        #[cfg(target_os = "macos")]
        return bonjour::start(endpoint, name, book);
        #[cfg(not(target_os = "macos"))]
        return false;
    };
    // Bonjour can return the SRV and TXT records as additionals, which swarm-discovery skips.
    #[cfg(target_os = "macos")]
    let _ = bonjour::start(endpoint, None, book.clone());
    let mut events = mdns.subscribe().await;
    let mut addrs = endpoint.watch_addr().stream();
    // Attach the display name only to LAN announcements, never to public records.
    tokio::spawn(endpoint.closed().run_until(async move {
        loop {
            tokio::select! {
                Some(addr) = addrs.next() => {
                    let Some(name) = &name else { continue; };
                    let hints = addr.ip_addrs().copied().filter(local).take(MAX_HINTS);
                    let data = EndpointData::from_iter(hints.map(TransportAddr::Ip));
                    mdns.publish(&data.with_user_data(name.clone()));
                }
                event = events.next() => match event {
                    Some(DiscoveryEvent::Discovered { endpoint_info, .. }) => {
                        let Some(name) = endpoint_info.user_data() else { continue; };
                        let hints = endpoint_info.ip_addrs().copied().filter(local).take(MAX_HINTS).collect();
                        book.lock().unwrap().observe(endpoint_info.endpoint_id, Contact { name: name.to_string(), hints });
                    }
                    Some(DiscoveryEvent::Expired { endpoint_id }) => book.lock().unwrap().expire(endpoint_id),
                    Some(_) => {},
                    None => break,
                }
            }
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
        a.close().await;
        b.close().await;
        Ok(())
    }
}
