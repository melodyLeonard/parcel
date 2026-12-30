use std::{
    collections::VecDeque,
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, ensure};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

pub const COUNTS: [usize; 6] = [1, 2, 4, 8, 16, 32];
const FILE: &str = "tuning-v1.json";
const MAX_PROFILES: usize = 64;
const MAX_AGE: u64 = 7 * 24 * 60 * 60;

#[derive(Clone, Serialize, Deserialize)]
struct Profile {
    key: [u8; 32],
    updated: u64,
    rates: [u64; 6],
    // A complete benchmark is kept separate from ordinary transfer samples.
    samples: Option<u32>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn key(peer: &str, route: &str) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(&(peer.len() as u64).to_le_bytes());
    hash.update(peer.as_bytes());
    hash.update(route.as_bytes());
    *hash.finalize().as_bytes()
}

impl Profile {
    fn fresh(&self, time: u64) -> bool {
        time.checked_sub(self.updated)
            .is_some_and(|age| age < MAX_AGE)
    }

    fn pick(&self, limit: usize) -> Option<usize> {
        let best = (0..limit).rev().max_by_key(|&i| self.rates[i])?;
        if self.rates[best] == 0 {
            return None;
        }
        if let Some(samples) = self.samples {
            // Explore nearby counts first, then occasionally recheck old measurements.
            if samples.is_multiple_of(3)
                && let Some(i) = (0..limit)
                    .filter(|&i| self.rates[i] == 0)
                    .min_by_key(|&i| best.abs_diff(i))
            {
                return Some(COUNTS[i]);
            }
            if samples.is_multiple_of(12) {
                return Some(COUNTS[(samples / 12) as usize % limit]);
            }
        }
        Some(COUNTS[best])
    }
}

pub struct Tuning {
    state: PathBuf,
    profiles: Mutex<VecDeque<Profile>>,
}

impl Tuning {
    pub fn open(state: &Path) -> Self {
        let time = now();
        let profiles = File::open(state.join(FILE))
            .ok()
            .and_then(|file| {
                if file.metadata().ok()?.len() > 64 << 10 {
                    return None;
                }
                let mut bytes = Vec::new();
                file.take(64 << 10).read_to_end(&mut bytes).ok()?;
                serde_json::from_slice::<VecDeque<Profile>>(&bytes).ok()
            })
            .filter(|profiles| profiles.len() <= MAX_PROFILES)
            .map(|mut profiles| {
                profiles.retain(|p| {
                    p.fresh(time) && (p.samples.is_some() || p.rates.iter().any(|rate| *rate > 0))
                });
                profiles
            })
            .unwrap_or_default();
        Self {
            state: state.into(),
            profiles: Mutex::new(profiles),
        }
    }

    pub fn baseline(&self, tls: bool, bytes_per_sec: [u64; 6]) -> Result<usize> {
        self.benchmark(
            "local benchmark",
            if tls { "tls" } else { "quic" },
            bytes_per_sec,
        )
    }

    pub(crate) fn initial(&self, tls: bool, cap: usize) -> usize {
        self.pick(
            "local benchmark",
            if tls { "tls" } else { "quic" },
            cap,
            if tls { 4 } else { 2 },
        )
    }

    pub(crate) fn latest(&self, peer: &str, first: &str, second: &str) -> bool {
        let (a, b) = (key(peer, first), key(peer, second));
        let time = now();
        self.profiles
            .lock()
            .iter()
            .find(|p| (p.key == a || p.key == b) && p.fresh(time))
            .is_some_and(|p| p.key == a)
    }

    pub fn calibrated(&self, peer: &str, route: &str) -> bool {
        self.lookup(peer, route)
            .is_some_and(|p| p.samples.is_none())
    }

    pub fn pick(&self, peer: &str, route: &str, cap: usize, default: usize) -> usize {
        let cap = cap.max(1);
        let limit = COUNTS.partition_point(|&n| n <= cap);
        self.lookup(peer, route)
            .and_then(|p| p.pick(limit))
            .unwrap_or_else(|| 1 << default.clamp(1, COUNTS[limit - 1]).ilog2())
    }

    fn lookup(&self, peer: &str, route: &str) -> Option<Profile> {
        let key = key(peer, route);
        let time = now();
        self.profiles
            .lock()
            .iter()
            .find(|p| p.key == key && p.fresh(time))
            .cloned()
    }

    pub fn benchmark(&self, peer: &str, route: &str, bytes_per_sec: [u64; 6]) -> Result<usize> {
        ensure!(
            !peer.is_empty() && !route.is_empty(),
            "Missing peer or route"
        );
        ensure!(!bytes_per_sec.contains(&0), "Incomplete helper benchmark");
        self.series(peer, route, bytes_per_sec)
    }

    pub(crate) fn series(&self, peer: &str, route: &str, bytes_per_sec: [u64; 6]) -> Result<usize> {
        ensure!(
            bytes_per_sec.iter().any(|&rate| rate > 0),
            "No completed trials"
        );
        let mut profiles = self.profiles.lock();
        let profile = Profile {
            key: key(peer, route),
            updated: now(),
            rates: bytes_per_sec,
            samples: None,
        };
        let best = profile.pick(COUNTS.len()).unwrap();
        self.save(&mut profiles, profile)?;
        Ok(best)
    }

    pub fn observe(&self, peer: &str, route: &str, count: usize, bytes: u64, elapsed: Duration) {
        if peer.is_empty()
            || route.is_empty()
            || bytes < 8 << 20
            || elapsed < Duration::from_millis(100)
        {
            return;
        }
        let Ok(i) = COUNTS.binary_search(&count) else {
            return;
        };
        let rate =
            (u128::from(bytes) * 1_000_000_000 / elapsed.as_nanos()).min(u64::MAX as u128) as u64;
        if rate == 0 {
            return;
        }
        let mut profiles = self.profiles.lock();
        let key = key(peer, route);
        let updated = now();
        let mut profile = profiles
            .iter()
            .find(|p| p.key == key && p.fresh(updated))
            .cloned()
            .unwrap_or(Profile {
                key,
                updated,
                rates: [0; 6],
                samples: Some(0),
            });
        let Some(samples) = profile.samples else {
            return;
        };
        profile.updated = updated;
        profile.samples = Some(samples.wrapping_add(1));
        let old = profile.rates[i];
        profile.rates[i] = if old == 0 {
            rate
        } else {
            ((u128::from(old) * 3 + u128::from(rate)) / 4) as u64
        };
        let _ = self.save(&mut profiles, profile);
    }

    fn save(&self, profiles: &mut VecDeque<Profile>, profile: Profile) -> Result<()> {
        let mut next = profiles.clone();
        next.retain(|p| p.key != profile.key && p.fresh(profile.updated));
        next.push_front(profile);
        next.truncate(MAX_PROFILES);
        fs::create_dir_all(&self.state)?;
        let mut tmp = NamedTempFile::new_in(&self.state)?;
        tmp.write_all(&serde_json::to_vec(&next)?)?;
        tmp.persist(self.state.join(FILE))?;
        *profiles = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAN: &str = "LAN TLS";
    const RATES: [u64; 6] = [5, 12, 10, 35, 35, 42];

    #[test]
    fn benchmark_persists_and_compares_only_allowed_counts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let t = Tuning::open(dir.path());
        assert_eq!(t.benchmark("a", LAN, RATES)?, 32);
        assert!(t.benchmark("a", LAN, [0, 1, 2, 3, 4, 5]).is_err());
        t.observe("a", LAN, 1, 1 << 30, Duration::from_secs(1));
        let t = Tuning::open(dir.path());
        assert!(t.calibrated("a", LAN));
        for (cap, expected) in [(1, 1), (6, 2), (16, 8), (31, 8), (usize::MAX, 32)] {
            assert_eq!(t.pick("a", LAN, cap, 4), expected);
        }
        assert_eq!(t.pick("b", LAN, 32, 4), 4);
        assert_eq!(t.pick("a", "Relay QUIC", 1, 8), 1);
        assert!(!t.calibrated("a", "Relay QUIC"));
        Ok(())
    }

    #[test]
    fn freshness_excludes_a_full_week_and_future_timestamps() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let t = Tuning::open(dir.path());
        t.benchmark("a", LAN, RATES)?;
        {
            let mut profiles = t.profiles.lock();
            let p = &mut profiles[0];
            p.updated = 100;
            assert!(p.fresh(100 + MAX_AGE - 1));
            assert!(!p.fresh(100 + MAX_AGE));
            assert!(!p.fresh(99));
        }
        assert!(!t.calibrated("a", LAN));
        assert_eq!(t.pick("a", LAN, 32, 4), 4);
        t.observe("a", LAN, 8, 24 << 20, Duration::from_secs(1));
        assert_eq!(t.pick("a", LAN, 32, 4), 8);
        Ok(())
    }

    #[test]
    fn learns_during_real_transfers_then_accepts_calibration() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let t = Tuning::open(dir.path());
        t.observe("a", LAN, 1, 1024, Duration::from_secs(1));
        t.observe("a", LAN, 3, 1 << 30, Duration::from_secs(1));
        t.observe("a", LAN, 2, 1 << 30, Duration::ZERO);
        assert_eq!(t.pick("a", LAN, 32, 4), 4);
        let mut trials = [0; 6];
        for _ in 0..24 {
            let count = t.pick("a", LAN, 32, 4);
            let i = COUNTS.binary_search(&count).unwrap();
            trials[i] += 1;
            let mb = if count == 8 { 96 } else { 32 };
            t.observe("a", LAN, count, mb << 20, Duration::from_secs(1));
        }
        assert!(!trials.contains(&0));
        assert!(trials[3] > 12);
        let t = Tuning::open(dir.path());
        assert!(!t.calibrated("a", LAN));
        assert_eq!(t.benchmark("a", LAN, RATES)?, 32);
        assert_eq!(t.pick("a", LAN, 32, 4), 32);
        Ok(())
    }

    #[test]
    fn corrupt_cache_recovers_and_old_profiles_are_evicted() -> Result<()> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join(FILE), b"[{")?;
        let t = Tuning::open(dir.path());
        assert_eq!(t.pick("a", LAN, 6, 8), 4);
        for i in 0..=MAX_PROFILES {
            t.benchmark(&i.to_string(), LAN, RATES)?;
        }
        let t = Tuning::open(dir.path());
        assert_eq!(t.profiles.lock().len(), MAX_PROFILES);
        assert!(!t.calibrated("0", LAN));
        assert!(t.calibrated(&MAX_PROFILES.to_string(), LAN));
        Ok(())
    }
}
