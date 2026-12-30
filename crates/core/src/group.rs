use std::{fs::File, sync::Arc};

use anyhow::Result;
use iroh::EndpointId;
use parcel_torrent::{self as torrent, Torrent};
use parking_lot::Mutex;
use tokio::sync::OnceCell;

use crate::{Network, NetworkMode, swarm};

pub(super) fn supported(net: &Network, size: u64) -> bool {
    size >= swarm::MIN_SIZE && !net.usb_only() && net.mode() != NetworkMode::InternetOnly
}

pub(super) struct Group {
    pub id: [u8; 16],
    pub count: usize,
    members: Mutex<Vec<EndpointId>>,
    manifest: OnceCell<(Torrent, [u8; 32])>,
}

impl Group {
    pub fn new(count: usize) -> Self {
        Self {
            id: rand::random(),
            count,
            members: Default::default(),
            manifest: OnceCell::new(),
        }
    }

    pub async fn prepare(&self, file: Arc<File>, name: String) -> Result<(Torrent, [u8; 32])> {
        self.manifest
            .get_or_try_init(|| torrent::prepare(file, name))
            .await
            .cloned()
    }

    // Only the later recipient gets the grant for each bidirectional link.
    pub fn join(&self, peer: EndpointId) -> Membership<'_> {
        let mut members = self.members.lock();
        let helpers = members.clone();
        members.push(peer);
        Membership {
            group: self,
            peer,
            helpers,
        }
    }
}

pub(super) struct Membership<'a> {
    group: &'a Group,
    peer: EndpointId,
    pub helpers: Vec<EndpointId>,
}

impl Drop for Membership<'_> {
    fn drop(&mut self) {
        self.group.members.lock().retain(|id| *id != self.peer);
    }
}
