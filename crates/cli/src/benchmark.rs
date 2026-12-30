use std::{
    fs::File,
    io::{BufRead, BufReader},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use parcel_core::tuning::{COUNTS, Tuning};
use serde::Deserialize;

#[derive(Deserialize)]
struct Row {
    event: String,
    transport: String,
    requested: usize,
    actual: usize,
    runs: usize,
    median_us: u64,
    verified_bytes: u64,
}

fn medians(input: impl BufRead) -> Result<[[u64; 6]; 2]> {
    let mut rates = [[0; 6]; 2];
    for line in input.lines() {
        let line = line?;
        let Ok(row) = serde_json::from_str::<Row>(&line) else {
            continue;
        };
        if row.event != "median" {
            continue;
        }
        let t = match row.transport.as_str() {
            "quic" => 0,
            "lan_tls" => 1,
            _ => continue,
        };
        let i = COUNTS
            .binary_search(&row.requested)
            .ok()
            .context("Unexpected helper count")?;
        ensure!(
            rates[t][i] == 0 && row.actual == row.requested && row.runs >= 3 && row.median_us > 0,
            "Invalid or duplicate measurement"
        );
        rates[t][i] = row
            .verified_bytes
            .checked_mul(1_000_000)
            .context("Sample too large")?
            / row.median_us;
    }
    ensure!(
        rates.iter().flatten().all(|&n| n > 0),
        "Need all six verified medians for QUIC and TLS"
    );
    Ok(rates)
}

pub fn apply(state: &Path, path: &Path) -> Result<()> {
    let file = File::open(path)?;
    ensure!(
        file.metadata()?.len() <= 4 << 20,
        "Benchmark log exceeds 4 MiB"
    );
    let [quic, tls] = medians(BufReader::new(file))?;
    let tuning = Tuning::open(state);
    let q = tuning.baseline(false, quic)?;
    let t = tuning.baseline(true, tls)?;
    println!("Selected {q} QUIC and {t} TLS helpers for new connections");
    Ok(())
}

#[test]
fn rejects_incomplete_results() {
    assert!(medians(b"incomplete\n".as_slice()).is_err());
}
