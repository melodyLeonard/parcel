use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
    time::Duration,
};

use astro_dnssd::{
    BrowseError, DNSServiceBuilder, Service, ServiceBrowserBuilder, ServiceEventType,
};
use data_encoding::BASE32_NOPAD;
use futures_util::FutureExt;
use iroh::{Endpoint, EndpointId, address_lookup::UserData};

use super::{AddressBook, Contact, MAX_HINTS, local};

const TYPE: &str = if cfg!(test) {
    "_parcel-test-v1._udp"
} else {
    "_parcel-v1._udp"
};
const NAME: &str = "user-data";
const V6_PORT: &str = "port6";

pub fn start(endpoint: &Endpoint, name: Option<UserData>, book: Arc<Mutex<AddressBook>>) -> bool {
    start_on(endpoint, name, book, None)
}

pub(crate) fn start_on(
    endpoint: &Endpoint,
    name: Option<UserData>,
    book: Arc<Mutex<AddressBook>>,
    usb_index: Option<u32>,
) -> bool {
    let own = endpoint.id();
    let port = endpoint
        .bound_sockets()
        .into_iter()
        .min_by_key(|a| a.is_ipv6())
        .map_or(0, |addr| addr.port());
    let port6 = endpoint
        .bound_sockets()
        .into_iter()
        .find(|a| a.is_ipv6())
        .map_or(0, |a| a.port());
    let name = name.filter(|_| port != 0);
    let native_only = cfg!(target_os = "macos") && name.is_none();
    let mut closed = Box::pin(endpoint.closed());
    std::thread::Builder::new()
        .name("parcel-bonjour".into())
        .spawn(move || {
            while closed.as_mut().now_or_never().is_none() {
                if let Ok((registration, browser)) = browse(own, port, port6, name.as_ref()) {
                    let mut seen = BTreeSet::new();
                    while registration.as_ref().is_none_or(|r| r.is_alive()) {
                        if closed.as_mut().now_or_never().is_some() {
                            return;
                        }
                        match browser.recv_timeout(Duration::from_millis(500)) {
                            Ok(service) => {
                                update(service, own, &book, native_only, &mut seen, usb_index)
                            }
                            Err(BrowseError::Timeout) => continue,
                            Err(_) => break,
                        }
                    }
                    for id in seen {
                        book.lock().unwrap().expire(id);
                    }
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        })
        .is_ok()
}

fn browse(
    own: EndpointId,
    port: u16,
    port6: u16,
    name: Option<&UserData>,
) -> anyhow::Result<(
    Option<astro_dnssd::RegisteredDnsService>,
    astro_dnssd::ServiceBrowser,
)> {
    let browser = ServiceBrowserBuilder::new(TYPE)
        .with_domain("local.")
        .browse()?;
    let registration = name
        .map(|name| {
            let instance = BASE32_NOPAD.encode(own.as_bytes()).to_ascii_lowercase();
            DNSServiceBuilder::new(TYPE, port)
                .with_name(&instance)
                .with_key_value(NAME.into(), name.to_string())
                .with_key_value("native".into(), "1".into())
                .with_key_value(V6_PORT.into(), port6.to_string())
                .register()
        })
        .transpose()?;
    Ok((registration, browser))
}

fn update(
    mut service: Service,
    own: EndpointId,
    book: &Mutex<AddressBook>,
    native_only: bool,
    seen: &mut BTreeSet<EndpointId>,
    usb_index: Option<u32>,
) {
    let Ok(id) = service.name.parse::<EndpointId>() else {
        return;
    };
    if id == own {
        return;
    }
    if service.event_type == ServiceEventType::Removed {
        if seen.remove(&id) {
            book.lock().unwrap().expire(id);
        }
        return;
    }
    let Some(txt) = service.txt_record.as_ref() else {
        return;
    };
    if native_only && !txt.contains_key("native") {
        return;
    }
    let Some(name) = txt.get(NAME) else {
        return;
    };
    if !crate::valid_name(name) || service.port == 0 {
        return;
    }
    if let Some(index) = usb_index {
        service.interface_index = Some(index);
    }
    let Ok(addrs) = service.resolve_socket_addrs(Duration::from_secs(2)) else {
        return;
    };
    // Bonjour has one SRV port, but QUIC binds each address family separately.
    let port6 = txt
        .get(V6_PORT)
        .and_then(|port| port.parse().ok())
        .unwrap_or(service.port);
    let hints: Vec<_> = addrs
        .into_iter()
        .map(|mut addr| {
            if addr.is_ipv6() {
                addr.set_port(port6);
            }
            addr
        })
        .filter(local)
        .filter(|addr| {
            usb_index.is_none()
                || matches!(addr.ip(), std::net::IpAddr::V4(ip) if ip.is_link_local())
        })
        .take(MAX_HINTS)
        .collect();
    if hints.is_empty() || seen.len() >= crate::contacts::MAX_PEERS && !seen.contains(&id) {
        return;
    }
    seen.insert(id);
    book.lock().unwrap().observe(
        id,
        Contact {
            name: name.clone(),
            hints,
        },
    );
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use crate::Network;
    use anyhow::Context;
    use std::{
        net::{Ipv4Addr, Ipv6Addr, SocketAddr},
        time::Instant,
    };

    #[tokio::test]
    #[ignore = "uses live multicast on the isolated parcel-test-v1 service"]
    async fn native_and_iroh_discover_each_other() -> anyhow::Result<()> {
        check_peers(false).await
    }

    #[tokio::test]
    #[ignore = "uses live multicast on the isolated parcel-test-v1 service"]
    async fn native_and_iroh_advertise_listening_ports() -> anyhow::Result<()> {
        check_peers(true).await
    }

    async fn check_peers(loopback: bool) -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let mac = Network::bind(&tmp.path().join("a"), "Mac", true).await?;
        let tablet = Network::bind_transport(
            &tmp.path().join("b"),
            "Tablet",
            crate::NetworkMode::LocalOnly,
            true,
            None,
        )
        .await?;
        assert!(start(
            &tablet.endpoint,
            Some("Tablet".parse()?),
            tablet.contacts.clone()
        ));
        let until = Instant::now() + Duration::from_secs(18);
        loop {
            let a = mac.peers();
            let b = tablet.peers();
            if a.iter().any(|p| p.id == tablet.id() && p.name == "Tablet")
                && b.iter().any(|p| p.id == mac.id() && p.name == "Mac")
            {
                break;
            }
            assert!(Instant::now() < until, "Mac sees {a:?}, Tablet sees {b:?}");
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        for (sender, receiver) in [(&mac, &tablet), (&tablet, &mac)] {
            let remote = receiver.id();
            let id = receiver.endpoint.id();
            let addr = sender.dial_addr(id)?;
            let bound = receiver.endpoint.bound_sockets();
            let mut hints = vec![];
            for hint in addr.ip_addrs() {
                anyhow::ensure!(
                    bound
                        .iter()
                        .any(|a| a.is_ipv4() == hint.is_ipv4() && a.port() == hint.port()),
                    "Advertised port does not match socket"
                );
                let ip = if hint.is_ipv4() {
                    Ipv4Addr::LOCALHOST.into()
                } else {
                    Ipv6Addr::LOCALHOST.into()
                };
                hints.push(SocketAddr::new(ip, hint.port()));
            }
            anyhow::ensure!(!hints.is_empty(), "No advertised ports");
            if loopback {
                sender.contacts.lock().unwrap().observe(
                    id,
                    Contact {
                        name: receiver.name().into(),
                        hints,
                    },
                );
            }
            let (conn, incoming) = tokio::time::timeout(Duration::from_secs(8), async {
                tokio::try_join!(sender.dial(&remote), async {
                    Ok(receiver.endpoint.accept().await.unwrap().await?)
                })
            })
            .await
            .with_context(|| {
                format!(
                    "Cannot connect from {} to {}",
                    sender.name(),
                    receiver.name()
                )
            })??;
            assert_eq!(conn.remote_id(), receiver.endpoint.id());
            assert_eq!(incoming.remote_id(), sender.endpoint.id());
        }
        mac.close().await;
        tablet.close().await;
        Ok(())
    }
}
