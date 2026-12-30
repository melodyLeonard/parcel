use std::{net::SocketAddr, path::PathBuf};

use anyhow::{Context, Result};
use clap::Parser;
use iroh_base::{EndpointId, RelayUrl};
use parcel_relay::TlsFiles;

#[derive(Parser)]
#[command(about = "Private Parcel relay for registered devices")]
struct Args {
    /// Public HTTPS origin used by Parcel clients, e.g. https://relay.example.com
    #[arg(long)]
    url: RelayUrl,

    /// TCP listen address
    #[arg(long, default_value = "127.0.0.1:8443")]
    bind: SocketAddr,

    /// Optional UDP address for QUIC address discovery, e.g. 0.0.0.0:7842
    #[arg(long, requires = "cert")]
    quic_bind: Option<SocketAddr>,

    /// Allowed endpoint ID. Repeat for each device.
    #[arg(long, required = true, value_name = "ENDPOINT_ID")]
    allow: Vec<EndpointId>,

    /// PEM certificate chain
    #[arg(long, requires = "key", required_unless_present = "behind_proxy")]
    cert: Option<PathBuf>,

    /// PEM private key
    #[arg(long, requires = "cert")]
    key: Option<PathBuf>,

    /// Serve loopback HTTP behind a TLS reverse proxy with WebSocket support
    #[arg(long, conflicts_with_all = ["cert", "key"])]
    behind_proxy: bool,
}

async fn stop_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let tls = args
        .cert
        .zip(args.key)
        .map(|(cert, key)| TlsFiles { cert, key });
    let mut server = parcel_relay::spawn(
        args.bind,
        args.allow,
        tls.as_ref(),
        Some(args.url),
        args.quic_bind,
    )
    .await?;
    let addr = server
        .https_addr()
        .or_else(|| server.http_addr())
        .context("No relay listener")?;
    eprintln!("Parcel relay listening on {addr} for registered devices");
    tokio::select! {
        result = server.join() => result??,
        signal = stop_signal() => {
            signal?;
            server.shutdown().await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_explicit_devices_and_tls_or_proxy() {
        let id = iroh_base::SecretKey::generate().public().to_string();
        let parse = |args: &[&str]| {
            Args::try_parse_from(
                ["parcel-relay", "--url", "https://relay.example.org"]
                    .into_iter()
                    .chain(args.iter().copied()),
            )
        };
        assert!(parse(&["--behind-proxy"]).is_err());
        assert!(parse(&["--allow", &id]).is_err());
        assert!(parse(&["--allow", &id, "--cert", "cert.pem"]).is_err());
        assert!(parse(&["--allow", &id, "--behind-proxy"]).is_ok());
        assert!(parse(&["--allow", &id, "--cert", "cert.pem", "--key", "key.pem"]).is_ok());
    }
}
