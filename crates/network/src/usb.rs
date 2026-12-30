use std::{
    ffi::CString,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    os::fd::AsRawFd,
    path::Path,
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use iroh::{
    EndpointAddr, EndpointId, TransportAddr,
    endpoint::{BindOpts, Connection, LocalTransportAddr},
};
use tokio::{
    net::TcpSocket,
    task::spawn_blocking,
    time::{Instant, timeout},
};

use crate::{ALPN, AddressBook, Network, NetworkMode, discovery, transport};

unsafe extern "C" {
    fn parcel_link_index(ip: *const std::ffi::c_char) -> u32;
    fn parcel_bound_if(fd: i32, index: u32) -> i32;
}

fn index(ip: Ipv4Addr) -> u32 {
    let text = CString::new(ip.to_string()).unwrap();
    unsafe { parcel_link_index(text.as_ptr()) }
}

pub(super) fn pin_link_local(socket: &TcpSocket, local: IpAddr) -> Result<()> {
    if let IpAddr::V4(ip) = local
        && ip.is_link_local()
    {
        let interface = index(ip);
        ensure!(interface != 0, "Local interface disappeared");
        if unsafe { parcel_bound_if(socket.as_raw_fd(), interface) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Link {
    interface: String,
    index: u32,
    local: Ipv4Addr,
    port: Option<u16>,
}

fn output(path: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(path).args(args).env("LC_ALL", "C").output()?;
    ensure!(
        out.status.success(),
        "Could not inspect USB link with {path}"
    );
    Ok(String::from_utf8(out.stdout)?)
}

fn interface(tree: &str) -> Result<String> {
    let mut links = tree.lines().filter_map(|line| {
        let name = line.split_once("+-o ")?.1.split_whitespace().next()?;
        (line.contains("<class IOEthernetInterface,")
            && name.strip_prefix("en")?.parse::<u32>().is_ok())
        .then(|| name.to_owned())
    });
    let link = links
        .next()
        .context("Connect one iPad by USB and unlock it")?;
    ensure!(links.next().is_none(), "Connect only one iPad by USB");
    Ok(link)
}

fn neighbor(arp: &str, device: &str) -> Result<Ipv4Addr> {
    let mut ips = arp.lines().filter_map(|line| {
        let mut columns = line.split_whitespace();
        let ip = columns
            .nth(1)?
            .trim_matches(['(', ')'])
            .parse::<Ipv4Addr>()
            .ok()?;
        let address = columns.nth(1)?;
        (ip.is_link_local() && address.contains(':') && columns.nth(1)? == device).then_some(ip)
    });
    let ip = ips
        .next()
        .context("No USB IPv4 neighbor yet. Keep Parcel open on the iPad and retry")?;
    ensure!(ips.next().is_none(), "Ambiguous USB peer");
    Ok(ip)
}

impl Link {
    fn detect(port: Option<u16>) -> Result<Self> {
        let tree = output(
            "/usr/sbin/ioreg",
            &["-p", "IOService", "-w0", "-n", "iPad", "-r", "-d", "7"],
        )?;
        let interface = interface(&tree)?;
        let info = output("/sbin/ifconfig", &[&interface])?;
        let local = info
            .lines()
            .filter_map(|line| {
                line.trim()
                    .strip_prefix("inet ")?
                    .split_whitespace()
                    .next()?
                    .parse::<Ipv4Addr>()
                    .ok()
            })
            .find(Ipv4Addr::is_link_local)
            .context("iPad USB IPv4 link is not ready")?;
        let index = index(local);
        ensure!(
            index != 0 && info.contains("status: active"),
            "USB interface is down"
        );
        Ok(Self {
            interface,
            index,
            local,
            port,
        })
    }

    fn override_addr(&self) -> Option<SocketAddr> {
        let port = self.port?;
        let arp = output("/usr/sbin/arp", &["-an", "-i", &self.interface]).ok()?;
        let peer = neighbor(&arp, &self.interface).ok()?;
        Some(SocketAddr::from((peer, port)))
    }

    fn verify(&self, target: SocketAddr) -> Result<()> {
        ensure!(
            matches!(target.ip(), IpAddr::V4(ip) if ip.is_link_local() && ip != self.local),
            "Expected a USB link-local address"
        );
        ensure!(
            Self::detect(self.port)? == *self,
            "USB link changed, reconnect"
        );
        let route = output("/sbin/route", &["-n", "get", &target.ip().to_string()])?;
        ensure!(
            route
                .lines()
                .any(|line| line.trim().strip_prefix("interface: ") == Some(&self.interface)),
            "iPad address is not routed over USB"
        );
        Ok(())
    }

    fn selected(&self, conn: &Connection, peer: SocketAddr) -> bool {
        conn.paths().iter().any(|path| {
            path.is_selected() && path.remote_addr() == &TransportAddr::Ip(peer)
                && matches!(path.local_addr(), LocalTransportAddr::Ip(ip) if ip.is_none_or(|ip| ip == self.local))
        })
    }

    pub(super) async fn dial(&self, net: &Network, id: EndpointId) -> Result<Connection> {
        let link = self.clone();
        let manual = spawn_blocking(move || link.override_addr()).await?;
        let mut changes = net.contacts.lock().unwrap().changes();
        let target = timeout(Duration::from_secs(8), async {
            loop {
                let hints = net.contacts.lock().unwrap().hints(id)?;
                if let Some(mut target) = manual.or_else(|| {
                    hints.into_iter().find(|a| {
                    matches!(a.ip(), IpAddr::V4(ip) if ip.is_link_local() && ip != self.local)
                })
                }) {
                    if let Some(port) = self.port {
                        target.set_port(port);
                    }
                    return anyhow::Ok(target);
                }
                changes.changed().await?;
            }
        })
        .await
        .context("No Parcel USB address. Keep Parcel open on the connected iPad")??;
        let link = self.clone();
        spawn_blocking(move || link.verify(target)).await??;
        let addr = EndpointAddr::new(id).with_ip_addr(target);
        let conn = timeout(Duration::from_secs(6), net.endpoint.connect(addr, ALPN))
            .await
            .context("No USB response from Parcel")??;
        ensure!(
            conn.remote_id() == id && self.selected(&conn, target),
            "Expected an authenticated iPad USB path"
        );
        let link = self.clone();
        let weak = conn.weak_handle();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(300)).await;
                let Some(conn) = weak.upgrade() else {
                    break;
                };
                if conn.close_reason().is_some() {
                    break;
                }
                if !link.selected(&conn, target) || index(link.local) != link.index {
                    conn.close(1u32.into(), b"USB route lost");
                    break;
                }
            }
        });
        eprintln!(
            "Verified USB QUIC on {} · {} → {}",
            self.interface, self.local, target
        );
        Ok(conn)
    }
}

impl Network {
    pub async fn bind_usb(dir: &Path, name: &str, port: Option<u16>) -> Result<Self> {
        ensure!(
            crate::valid_name(name) && port != Some(0),
            "Invalid device name or USB port"
        );
        let link = spawn_blocking(move || Link::detect(port)).await??;
        let (key, book) = AddressBook::open(dir)?;
        let mode = NetworkMode::LocalOnly;
        let endpoint = transport::builder(mode, false, None)
            .secret_key(key)
            .clear_ip_transports()
            .bind_addr_with_opts(
                (link.local, 0),
                BindOpts::default()
                    .set_prefix_len(16)
                    .set_is_default_route(false),
            )?
            .bind()
            .await?;
        let sockets = endpoint.bound_sockets();
        ensure!(
            sockets.len() == 1 && sockets[0].ip() == link.local,
            "USB socket binding failed"
        );
        let contacts = Arc::new(Mutex::new(book));
        let discovery =
            discovery::bonjour::start_on(&endpoint, None, contacts.clone(), Some(link.index))
                .then(Instant::now);
        Ok(Self {
            endpoint,
            profile: crate::Profile::channel(name),
            contacts,
            mode,
            private_relay: None,
            direct_only: false,
            discovery,
            usb: Some(link),
        })
    }

    pub fn usb_interface(&self) -> Option<&str> {
        self.usb.as_ref().map(|link| link.interface.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_ordinary_ipad_interface_and_link_local_peer() -> Result<()> {
        let restricted = "+-o anri0  <class AppleUSBHostNCMRestrictedEthernetInterface, id 1>";
        let primary = "+-o en19  <class IOEthernetInterface, id 2>";
        assert!(interface(restricted).is_err());
        assert!(interface(&format!("{primary}\n{primary}")).is_err());
        assert_eq!(interface(&format!("{restricted}\n{primary}"))?, "en19");
        let arp = "? (169.254.1.9) at 00:00:00:00:00:01 on en19 [ethernet]\n? (239.255.255.250) at 00:00:00:00:00:02 on en19 ifscope permanent [ethernet]";
        assert_eq!(neighbor(arp, "en19")?, Ipv4Addr::new(169, 254, 1, 9));
        assert!(neighbor(arp, "en0").is_err());
        assert!(neighbor(&format!("{arp}\n{arp}"), "en19").is_err());
        assert!(neighbor("? (169.254.1.9) at (incomplete) on en19", "en19").is_err());
        Ok(())
    }

    #[tokio::test]
    async fn scoped_endpoint_authenticates_and_detects_path_changes() -> Result<()> {
        let local = Ipv4Addr::LOCALHOST;
        let sender = transport::builder(NetworkMode::LocalOnly, false, None)
            .clear_ip_transports()
            .bind_addr_with_opts(
                (local, 0),
                BindOpts::default()
                    .set_prefix_len(16)
                    .set_is_default_route(false),
            )?
            .bind()
            .await?;
        let receiver = transport::builder(NetworkMode::LocalOnly, true, None)
            .clear_ip_transports()
            .bind_addr((local, 0))?
            .bind()
            .await?;
        let peer = receiver.bound_sockets()[0];
        let addr = EndpointAddr::new(receiver.id()).with_ip_addr(peer);
        let (tx, rx) = timeout(Duration::from_secs(5), async {
            tokio::try_join!(
                async { anyhow::Ok(sender.connect(addr, ALPN).await?) },
                async { anyhow::Ok(receiver.accept().await.context("closed")?.await?) }
            )
        })
        .await??;
        assert_eq!(sender.bound_sockets().len(), 1);
        assert!(sender.address_lookup()?.is_empty());
        assert!(sender.addr().relay_urls().next().is_none());
        assert_eq!(rx.remote_id(), sender.id());
        let link = Link {
            interface: "lo0".into(),
            index: index(local),
            local,
            port: None,
        };
        assert!(link.selected(&tx, peer));
        assert!(!link.selected(&tx, SocketAddr::from((local, 0))));
        assert!(crate::bulk::on_lan(&tx));
        let socket = TcpSocket::new_v4()?;
        assert_ne!(link.index, 0);
        assert_eq!(
            unsafe { parcel_bound_if(socket.as_raw_fd(), link.index) },
            0
        );
        tokio::join!(sender.close(), receiver.close());
        Ok(())
    }
}
