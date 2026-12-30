use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use iroh::{EndpointId, SecretKey, Signature, endpoint::Connection};
use tokio::sync::watch;

use crate::{Network, valid_name};

#[derive(Clone, PartialEq)]
pub(super) struct Profile {
    pub name: String,
    pub kind: Option<String>,
    pub revision: u64,
}

pub(super) fn valid_kind(kind: &str) -> bool {
    matches!(
        kind,
        "iphone" | "smartphone" | "tablet" | "laptop" | "monitor"
    )
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

impl Profile {
    pub fn channel(name: &str) -> watch::Sender<Self> {
        watch::Sender::new(Self {
            name: name.to_owned(),
            kind: None,
            revision: now(),
        })
    }

    // Keep the legacy user-data TXT entry readable. Only this companion proof can rename a saved peer.
    pub fn proof(&self, key: &SecretKey) -> String {
        let header = format!("{}:{}", self.revision, self.kind.as_deref().unwrap_or(""));
        let sig = key.sign(format!("parcel-profile-v1:{header}:{}", self.name).as_bytes());
        format!("{header}:{}", URL_SAFE_NO_PAD.encode(sig.to_bytes()))
    }

    pub fn verify(id: EndpointId, name: &str, proof: &str, previous: u64) -> Option<Self> {
        let (header, sig) = proof.rsplit_once(':')?;
        let (revision, kind) = header.split_once(':')?;
        let revision = revision.parse::<u64>().ok()?;
        if revision <= previous || !valid_name(name) || !(kind.is_empty() || valid_kind(kind)) {
            return None;
        }
        let sig = Signature::from_bytes(&URL_SAFE_NO_PAD.decode(sig).ok()?.try_into().ok()?);
        id.verify(
            format!("parcel-profile-v1:{header}:{name}").as_bytes(),
            &sig,
        )
        .ok()?;
        Some(Self {
            name: name.to_owned(),
            kind: (!kind.is_empty()).then(|| kind.to_owned()),
            revision,
        })
    }
}

impl Network {
    pub fn name(&self) -> String {
        self.profile.borrow().name.clone()
    }

    pub fn kind(&self) -> Option<String> {
        self.profile.borrow().kind.clone()
    }

    pub fn set_name(&self, name: &str) -> Result<()> {
        let name = name.trim();
        ensure!(valid_name(name), "Choose a device name of 1–96 bytes");
        self.profile.send_if_modified(|profile| {
            if profile.name == name {
                return false;
            }
            profile.name = name.to_owned();
            profile.revision = now().max(profile.revision + 1);
            true
        });
        Ok(())
    }

    pub fn set_kind(&self, kind: &str) -> Result<()> {
        ensure!(valid_kind(kind), "Unknown device type");
        self.profile.send_if_modified(|profile| {
            if profile.kind.as_deref() == Some(kind) {
                return false;
            }
            profile.kind = Some(kind.to_owned());
            profile.revision = now().max(profile.revision + 1);
            true
        });
        Ok(())
    }

    pub fn record_sender(&self, conn: &Connection, name: &str, kind: Option<&str>) {
        if valid_name(name) {
            self.contacts.lock().unwrap().record_sender(
                conn.remote_id(),
                name,
                kind.filter(|k| valid_kind(k)),
            );
        }
    }
}
