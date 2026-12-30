use std::{
    collections::BTreeMap,
    fs,
    io::{ErrorKind, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use iroh::{EndpointId, SecretKey, Signature};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::{Peer, Profile, direct, discovery, profile::valid_kind, valid_name};

const PREFIX: &str = "parcel1-";
const DIRECT_PREFIX: &str = "parcel-direct1-";
const DIRECT_TTL: Duration = Duration::from_secs(300);
pub(super) const MAX_PEERS: usize = 128;

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Contact {
    pub name: String,
    pub hints: Vec<SocketAddr>,
}

impl Contact {
    pub fn encode(&self, id: EndpointId) -> String {
        let data = postcard::to_allocvec(&(id, self)).expect("serializable address");
        format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(data))
    }

    pub fn encode_direct(&self, key: &SecretKey) -> String {
        let mut data = postcard::to_allocvec(&(key.public(), self)).expect("serializable address");
        let signature = key.sign(&[DIRECT_PREFIX.as_bytes(), &data].concat());
        data.extend_from_slice(&signature.to_bytes());
        format!("{DIRECT_PREFIX}{}", URL_SAFE_NO_PAD.encode(data))
    }

    pub fn decode(text: &str) -> Result<(EndpointId, Self)> {
        ensure!(text.len() <= 512, "Device code too long");
        if let Some(body) = text.strip_prefix(DIRECT_PREFIX) {
            let raw = URL_SAFE_NO_PAD.decode(body)?;
            let len = raw
                .len()
                .checked_sub(Signature::LENGTH)
                .context("Invalid device code")?;
            let (data, sig) = raw.split_at(len);
            let ((id, contact), rest) = postcard::take_from_bytes::<(EndpointId, Self)>(data)?;
            ensure!(
                rest.is_empty() && contact.valid_with(direct::public),
                "Invalid direct address"
            );
            id.verify(
                &[DIRECT_PREFIX.as_bytes(), data].concat(),
                &Signature::from_bytes(sig.try_into()?),
            )?;
            return Ok((id, contact));
        }
        let raw = URL_SAFE_NO_PAD.decode(text.strip_prefix(PREFIX).context("Invalid prefix")?)?;
        let ((id, contact), rest) = postcard::take_from_bytes::<(EndpointId, Self)>(&raw)?;
        ensure!(
            rest.is_empty() && contact.valid_with(discovery::local),
            "Invalid contact"
        );
        Ok((id, contact))
    }

    fn valid_with(&self, check: fn(&SocketAddr) -> bool) -> bool {
        valid_name(&self.name)
            && self.hints.len() <= discovery::MAX_HINTS
            && self.hints.iter().all(check)
    }

    fn valid_saved(&self) -> bool {
        self.valid_with(discovery::local) || self.valid_with(direct::public)
    }
}

type Contacts = BTreeMap<EndpointId, Contact>;
type Profiles = BTreeMap<EndpointId, (u64, Option<String>)>;

pub struct AddressBook {
    dir: PathBuf,
    saved: Contacts,
    profiles: Profiles,
    nearby: Contacts,
    changes: tokio::sync::watch::Sender<()>,
    direct: BTreeMap<EndpointId, (SocketAddr, Instant)>,
}

impl AddressBook {
    pub fn open(dir: &Path) -> Result<(SecretKey, Self)> {
        fs::create_dir_all(dir)?;
        let key = identity(dir)?;
        let path = dir.join("devices");
        let (saved, profiles) = if path.try_exists()? {
            ensure!(fs::metadata(&path)?.len() <= 65536, "Invalid device list");
            let bytes = fs::read(path)?;
            let (entries, extra) = postcard::take_from_bytes::<Contacts>(&bytes)?;
            ensure!(
                entries.len() <= MAX_PEERS && entries.values().all(Contact::valid_saved),
                "Invalid device list"
            );
            let mut profiles = if extra.is_empty() {
                Profiles::new()
            } else {
                postcard::from_bytes(extra)?
            };
            profiles.retain(|id, (_, kind)| {
                entries.contains_key(id) && kind.as_deref().is_none_or(valid_kind)
            });
            (entries, profiles)
        } else {
            (Contacts::new(), Profiles::new())
        };
        Ok((
            key,
            Self {
                dir: dir.to_owned(),
                saved,
                profiles,
                nearby: Contacts::new(),
                changes: tokio::sync::watch::Sender::default(),
                direct: BTreeMap::new(),
            },
        ))
    }

    pub fn changes(&self) -> tokio::sync::watch::Receiver<()> {
        self.changes.subscribe()
    }

    pub fn observe(&mut self, id: EndpointId, contact: Contact) {
        if contact.valid_with(discovery::local)
            && !contact.hints.is_empty()
            && (self.nearby.len() < MAX_PEERS || self.nearby.contains_key(&id))
        {
            if self.nearby.get(&id) == Some(&contact) {
                return;
            }
            self.nearby.insert(id, contact);
            self.changes.send_replace(());
        }
    }

    pub fn observe_profile(&mut self, id: EndpointId, name: &str, proof: &str) {
        let previous = self.profiles.get(&id).map_or(0, |p| p.0);
        if self.nearby.contains_key(&id)
            && let Some(profile) = Profile::verify(id, name, proof, previous)
        {
            self.apply_profile(id, name, (profile.revision, profile.kind));
        }
    }

    pub fn record_sender(&mut self, id: EndpointId, name: &str, kind: Option<&str>) {
        if !self.saved.contains_key(&id) && !self.nearby.contains_key(&id) {
            return;
        }
        let mut metadata = self.profiles.get(&id).cloned().unwrap_or_default();
        if let Some(kind) = kind {
            metadata.1 = Some(kind.to_owned());
        }
        self.apply_profile(id, name, metadata);
    }

    fn apply_profile(&mut self, id: EndpointId, name: &str, metadata: (u64, Option<String>)) {
        if let Some(nearby) = self.nearby.get_mut(&id) {
            nearby.name = name.to_owned();
        }
        let changed = self.profiles.get(&id) != Some(&metadata);
        if changed {
            self.profiles.insert(id, metadata);
        }
        if let Some(saved) = self.saved.get(&id)
            && (changed || saved.name != name)
        {
            let mut updated = self.saved.clone();
            updated.get_mut(&id).unwrap().name = name.to_owned();
            let _ = self.commit(updated);
        }
    }

    pub fn expire(&mut self, id: EndpointId) {
        self.nearby.remove(&id);
        if !self.saved.contains_key(&id) {
            self.profiles.remove(&id);
        }
    }

    pub fn remember_direct(&mut self, id: EndpointId, addr: SocketAddr) {
        if self.saved.contains_key(&id) && direct::public(&addr) {
            self.direct.insert(id, (addr, Instant::now()));
        }
    }

    pub fn last_direct(&mut self, id: EndpointId) -> Option<SocketAddr> {
        self.direct
            .retain(|_, (_, seen)| seen.elapsed() < DIRECT_TTL);
        self.direct.get(&id).map(|(addr, _)| *addr)
    }

    pub fn hints(&self, id: EndpointId) -> Result<Vec<SocketAddr>> {
        let nearby = self.nearby.get(&id);
        let saved = self.saved.get(&id);
        ensure!(
            nearby.is_some() || saved.is_some(),
            "Device is no longer available"
        );
        // A refreshed invite can reach a restarted device before mDNS drops the old port.
        let mut hints = Vec::new();
        for contact in nearby.into_iter().chain(saved) {
            for &addr in &contact.hints {
                if !hints.contains(&addr) {
                    hints.push(addr);
                }
            }
        }
        Ok(hints)
    }

    pub fn peers(&self) -> Vec<Peer> {
        let mut list = self
            .saved
            .keys()
            .chain(
                self.nearby
                    .keys()
                    .filter(|id| !self.saved.contains_key(*id)),
            )
            .map(|id| self.peer(*id))
            .collect::<Vec<_>>();
        list.sort_by_cached_key(|p| (!p.nearby, !p.saved, p.name.to_lowercase()));
        list
    }

    fn peer(&self, id: EndpointId) -> Peer {
        let saved = self.saved.get(&id);
        let nearby = self.nearby.get(&id);
        Peer {
            id: id.to_string(),
            name: saved.or(nearby).unwrap().name.clone(),
            kind: self.profiles.get(&id).and_then(|p| p.1.clone()),
            nearby: nearby.is_some(),
            saved: saved.is_some(),
        }
    }

    pub fn save(&mut self, id: EndpointId, contact: Contact) -> Result<Peer> {
        ensure!(
            self.saved.len() < MAX_PEERS || self.saved.contains_key(&id),
            "Device list is full"
        );
        let mut updated = self.saved.clone();
        updated.insert(id, contact);
        self.commit(updated)?;
        self.direct.remove(&id);
        Ok(self.peer(id))
    }

    pub fn forget(&mut self, id: EndpointId) -> Result<()> {
        let mut updated = self.saved.clone();
        updated.remove(&id);
        self.commit(updated)?;
        if !self.nearby.contains_key(&id) {
            self.profiles.remove(&id);
        }
        self.direct.remove(&id);
        Ok(())
    }

    fn commit(&mut self, updated: Contacts) -> Result<()> {
        let mut tmp = NamedTempFile::new_in(&self.dir)?;
        // Older clients read the contacts prefix and ignore the optional profile map.
        let profiles: BTreeMap<_, _> = self
            .profiles
            .iter()
            .filter(|(id, _)| updated.contains_key(*id))
            .collect();
        tmp.write_all(&postcard::to_allocvec(&(&updated, profiles))?)?;
        tmp.as_file().sync_all()?;
        tmp.persist(self.dir.join("devices"))?;
        self.saved = updated;
        Ok(())
    }
}

fn identity(dir: &Path) -> Result<SecretKey> {
    let path = dir.join("identity");
    if !path.try_exists()? {
        let mut tmp = NamedTempFile::new_in(dir)?;
        tmp.write_all(&SecretKey::generate().to_bytes())?;
        tmp.as_file().sync_all()?;
        if let Err(e) = tmp.persist_noclobber(&path)
            && e.error.kind() != ErrorKind::AlreadyExists
        {
            return Err(e.into());
        }
    }
    ensure!(
        fs::symlink_metadata(&path)?.is_file(),
        "Invalid device identity"
    );
    let raw = fs::read(path)?;
    Ok(SecretKey::from_bytes(
        raw.as_slice()
            .try_into()
            .context("Invalid device identity")?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_invite_authenticates_only_public_hints() -> Result<()> {
        let key = SecretKey::generate();
        let public = "[2606:4700:4700::1111]:55000".parse()?;
        let mut contact = Contact {
            name: "a".repeat(96),
            hints: vec![public; discovery::MAX_HINTS],
        };
        let code = contact.encode_direct(&key);
        assert!(code.len() <= 512);
        let (id, saved) = Contact::decode(&code)?;
        assert_eq!(id, key.public());
        assert_eq!(saved.hints, contact.hints);
        let mut raw = URL_SAFE_NO_PAD.decode(code.strip_prefix(DIRECT_PREFIX).unwrap())?;
        *raw.last_mut().unwrap() ^= 1;
        assert!(
            Contact::decode(&format!("{DIRECT_PREFIX}{}", URL_SAFE_NO_PAD.encode(raw))).is_err()
        );
        assert!(Contact::decode(&contact.encode(id)).is_err());
        for invalid in [
            "127.0.0.1:55000",
            "100.64.0.1:55000",
            "10.1.1.1:55000",
            "8.8.8.8:53",
            "198.18.0.1:55000",
            "224.0.0.1:55000",
            "[::ffff:127.0.0.1]:55000",
            "[fd00::1]:55000",
            "[2001:db8::1]:55000",
        ] {
            contact.hints = vec![invalid.parse()?];
            assert!(Contact::decode(&contact.encode_direct(&key)).is_err());
        }
        Ok(())
    }

    #[test]
    fn direct_cache_is_temporary_and_bound_to_saved_contacts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (_, mut book) = AddressBook::open(dir.path())?;
        let addr = "1.2.3.4:55000".parse()?;
        let id = SecretKey::generate().public();
        book.remember_direct(id, addr);
        assert_eq!(book.last_direct(id), None);
        book.save(
            id,
            Contact {
                name: "Other".into(),
                hints: Vec::new(),
            },
        )?;
        book.remember_direct(id, addr);
        assert_eq!(book.last_direct(id), Some(addr));
        let (_, mut reopened) = AddressBook::open(dir.path())?;
        assert_eq!(reopened.last_direct(id), None);
        book.direct.get_mut(&id).unwrap().1 -= DIRECT_TTL;
        assert_eq!(book.last_direct(id), None);
        book.remember_direct(id, addr);
        book.forget(id)?;
        assert_eq!(book.last_direct(id), None);
        Ok(())
    }

    #[test]
    fn dial_recent_invite_before_stale_advertisement_expires() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (_, mut book) = AddressBook::open(tmp.path())?;
        let id = SecretKey::generate().public();
        let old = "10.0.0.1:1234".parse()?;
        let new = "10.0.0.1:5678".parse()?;
        let contact = |addr| Contact {
            name: "Tablet".into(),
            hints: vec![addr],
        };
        book.observe(id, contact(old));
        book.save(id, contact(new))?;
        assert_eq!(book.hints(id)?, [old, new]);
        book.observe(id, contact(new));
        assert_eq!(book.hints(id)?, [new]);
        Ok(())
    }

    #[test]
    fn saved_name_wins_over_discovery_and_survives_expiry() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (_, mut book) = AddressBook::open(temp.path())?;
        let id = SecretKey::generate().public();
        book.save(
            id,
            Contact {
                name: "Phone".into(),
                hints: vec![],
            },
        )?;
        book.observe(
            id,
            Contact {
                name: "Other".into(),
                hints: vec!["10.0.0.1:1234".parse()?],
            },
        );
        assert_eq!(book.peers().len(), 1);
        assert_eq!(book.peers()[0].name, "Phone");
        assert!(book.peers()[0].nearby);
        book.expire(id);
        assert!(!book.peers()[0].nearby);
        assert!(book.peers()[0].saved);
        Ok(())
    }

    #[test]
    fn only_newer_signed_profiles_can_rename_a_saved_peer() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let key = SecretKey::generate();
        let id = key.public();
        let contact = Contact {
            name: "Old".into(),
            hints: vec!["10.0.0.1:2222".parse()?],
        };
        let path = dir.path().join("devices");
        fs::write(
            &path,
            postcard::to_allocvec(&Contacts::from([(id, contact.clone())]))?,
        )?;
        let (_, mut book) = AddressBook::open(dir.path())?;
        book.observe(id, contact.clone());
        let profile = Profile {
            name: "Camera".into(),
            kind: Some("tablet".into()),
            revision: 2,
        };
        let proof = profile.proof(&key);
        book.observe_profile(id, "Forged", &proof);
        book.observe_profile(id, "Camera", &profile.proof(&SecretKey::generate()));
        assert_eq!(book.peers()[0].name, "Old");
        book.observe_profile(id, "Camera", &proof);
        let legacy: Contacts = postcard::from_bytes(&fs::read(&path)?)?;
        assert_eq!(legacy[&id].name, "Camera");
        let (_, mut book) = AddressBook::open(dir.path())?;
        book.observe(id, contact);
        let stale = Profile {
            name: "Old".into(),
            kind: None,
            revision: 1,
        };
        book.observe_profile(id, "Old", &stale.proof(&key));
        let peer = book.peer(id);
        assert_eq!(peer.name, "Camera");
        assert_eq!(peer.kind.as_deref(), Some("tablet"));
        assert!(peer.saved && peer.nearby);
        Ok(())
    }

    #[test]
    fn reject_invalid_hints_names_and_trailing_garbage() -> Result<()> {
        let id = SecretKey::generate().public();
        for name in ["", "  ", "A\nB", "A\u{202e}B", &"x".repeat(97)] {
            assert!(
                Contact::decode(
                    &Contact {
                        name: name.to_owned(),
                        hints: vec![]
                    }
                    .encode(id)
                )
                .is_err()
            );
        }
        for address in ["224.0.0.1:9000", "[::]:1234", "127.0.0.1:0", "1.2.3.4:5678"] {
            let contact = Contact {
                name: "A".into(),
                hints: vec![address.parse()?],
            };
            assert!(Contact::decode(&contact.encode(id)).is_err());
        }
        let invite = Contact {
            name: "A".into(),
            hints: vec![],
        }
        .encode(id);
        assert!(Contact::decode(&format!("{invite}AAAA")).is_err());
        Ok(())
    }
}
