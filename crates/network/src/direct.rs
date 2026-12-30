use std::{net::SocketAddr, time::Duration};

use iroh::{TransportAddr, endpoint::Connection};
use tokio::time::timeout;

use crate::{Network, NetworkMode, discovery};

impl Network {
    pub fn direct_only(&self) -> bool {
        self.direct_only
    }

    pub async fn prefer_direct(&self, conn: &Connection, wait: Duration) -> bool {
        if self.mode == NetworkMode::InternetOnly || conn.close_reason().is_some() {
            return false;
        }
        let mut paths = conn.paths_stream();
        let _ = timeout(wait, paths.wait_any(|p| p.is_selected() && p.is_ip())).await;
        self.remember_direct(conn)
    }

    pub fn remember_direct(&self, conn: &Connection) -> bool {
        if conn.close_reason().is_some() {
            return false;
        }
        let paths = conn.paths();
        let Some(addr) =
            paths
                .iter()
                .find(|p| p.is_selected())
                .and_then(|path| match path.remote_addr() {
                    TransportAddr::Ip(addr) => Some(*addr),
                    _ => None,
                })
        else {
            return false;
        };
        if self.mode == NetworkMode::Automatic {
            self.contacts
                .lock()
                .unwrap()
                .remember_direct(conn.remote_id(), addr);
        }
        true
    }
}

pub fn public(addr: &SocketAddr) -> bool {
    if addr.port() < 1024 || discovery::local(addr) {
        return false;
    }
    match addr {
        SocketAddr::V4(addr) => {
            let ip = addr.ip();
            !ip.is_documentation()
                && !matches!(
                    ip.octets(),
                    [0 | 224.., ..] | [192, 0, 0, _] | [192, 88, 99, _] | [198, 18 | 19, ..]
                )
        }
        SocketAddr::V6(addr) => {
            let ip = addr.ip();
            let [a, b, ..] = ip.segments();
            (0x2000..=0x3fff).contains(&a)
                && a != 0x2002
                && !(a == 0x2001 && b < 0x200)
                && !(a == 0x2001 && b == 0x0db8)
                && !(a == 0x3fff && b < 0x1000)
                && addr.scope_id() == 0
        }
    }
}
