mod benchmark;

use std::{
    collections::HashMap,
    fs::File,
    io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use parcel_core::{NetworkMode, Phase, Service, Transfer};

#[derive(Parser)]
#[command(
    about = "Send and receive files with Parcel",
    version,
    after_help = "Set PARCEL_RELAY_URL to the same private HTTPS origin on each device. Use id or id PEER to get full device IDs for the relay allowlist."
)]
struct Options {
    #[arg(
        long,
        default_value_t = parcel_core::device_name(),
        help = "Device name shown to peers"
    )]
    name: String,
    #[arg(long, help = "Directory for accepted files")]
    inbox: Option<PathBuf>,
    #[arg(long, help = "Directory for this identity and contacts")]
    state: Option<PathBuf>,
    #[arg(
        long,
        help = "Import verified virtual helper benchmark medians and exit"
    )]
    apply_benchmark: Option<PathBuf>,
    #[arg(long, help = "Disable internet lookup and relays")]
    local_only: bool,
    #[cfg(target_os = "macos")]
    #[arg(long, conflicts_with_all = ["local_only", "internet_only", "direct_only"], help = "Send only over an attached iPad’s USB network interface")]
    usb_only: bool,
    #[cfg(target_os = "macos")]
    #[arg(
        long,
        requires = "usb_only",
        help = "Use the iPad’s Parcel UDP port instead of discovering it via Bonjour"
    )]
    usb_port: Option<u16>,
    #[arg(long, conflicts_with_all = ["local_only","internet_only"], help = "Disable all relays and public lookup. Invites include this device’s reachable IP addresses")]
    direct_only: bool,
    #[arg(
        long,
        conflicts_with = "local_only",
        help = "Send and receive only via encrypted internet relays, even for nearby peers"
    )]
    internet_only: bool,
}

const HELP: &str =
    "devices  |  id [PEER]  |  ping PEER  |  invite  |  add CODE  |  forget PEER  |  send PEER PATH  |  benchmark-apple PEER PATH  |  bench-internet PEER
transfers  |  accept ID  |  decline ID  |  pause ID  |  resume ID  |  cancel ID
seed ID  |  unseed ID  |  quit";

fn resolve(service: &Service, prefix: &str) -> Result<String> {
    let prefix = prefix.to_ascii_lowercase();
    let mut matches = service
        .network()
        .peers()
        .into_iter()
        .filter(|p| p.id.starts_with(&prefix));
    let peer = matches
        .next()
        .context("Device not found. Type devices to list peers.")?;
    ensure!(
        prefix.len() >= 6 && matches.next().is_none(),
        "Use a longer device ID"
    );
    Ok(peer.id)
}

fn report(t: &Transfer) {
    let action = if t.incoming { "from" } else { "to" };
    let detail = match t.phase {
        Phase::Offered => format!("accept {} or decline {}", t.id, t.id),
        Phase::Failed => t.error.clone().unwrap_or_default(),
        Phase::Complete | Phase::Transferring if !t.incoming => {
            let seconds = t.elapsed_ms.unwrap_or(0).max(1) as f64 / 1000.0;
            let bytes = t.bytes - t.resumed_bytes;
            if t.relay.is_some() {
                format!(
                    "{bytes} B payload · {seconds:.3} s · {:.3} MB/s · {}",
                    bytes as f64 / seconds / 1e6,
                    t.route
                )
            } else {
                format!(
                    "{seconds:.3} s · {:.2} MB/s · {} workers · {}",
                    bytes as f64 / seconds / 1e6,
                    t.workers,
                    t.route
                )
            }
        }
        Phase::Complete => t
            .saved_as
            .as_deref()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        _ => format!("{} / {} bytes", t.bytes, t.size),
    };
    println!(
        "#{} {:?}  {} ({} bytes) {action} {} [{}]  {detail}",
        t.id,
        t.phase,
        t.file,
        t.size,
        t.peer,
        &t.peer_id[..10]
    );
    if t.virtual_helpers != 0 && t.phase == Phase::Complete {
        println!("  {} virtual helpers", t.virtual_helpers);
        if t.quic_connections > 0 {
            println!("  {} QUIC connections", t.quic_connections);
        }
    }
    if t.sources > 1 {
        println!(
            "  {} sources · {} B from helpers",
            t.sources, t.helper_bytes
        );
    }
    if t.seeding {
        println!("  Helping saved devices until Parcel exits");
    }
    if let Some(relay) = &t.relay {
        if t.phase.finished() {
            println!(
                "  {} · QUIC sent {} B · received {} B · file payload {} B",
                relay.url,
                relay.sent,
                relay.received,
                t.bytes - t.resumed_bytes
            );
        } else if matches!(t.phase, Phase::Waiting | Phase::Offered) {
            println!("  Verified relay path via {}", relay.url);
        }
    }
    if let Some(path) = &t.quic_path {
        println!(
            "  Selected {} · {} B sent · {} B received · RTT {} ms · window {} B · {} congestion events · {} packets lost",
            t.route,
            path.sent,
            path.received,
            path.rtt_ms,
            path.cwnd,
            path.congestion_events,
            path.lost_packets
        );
    }
}

struct RelayMeter {
    at: Instant,
    sent: u64,
    received: u64,
}

impl RelayMeter {
    fn read(service: &Service) -> Self {
        let metrics = &service.network().endpoint.metrics().socket;
        Self {
            at: Instant::now(),
            sent: metrics.send_relay.get(),
            received: metrics.recv_data_relay.get(),
        }
    }

    fn update(&mut self, service: &Service, active: bool, finished: bool) {
        if active && !finished && self.at.elapsed() < Duration::from_secs(5) {
            return;
        }
        let now = Self::read(service);
        if active || finished {
            let seconds = now.at.duration_since(self.at).as_secs_f64().max(0.001);
            let metrics = &service.network().endpoint.metrics().socket;
            println!(
                "Relay total {} B up · {} B down · last {seconds:.1} s {:.3} MB/s up · {:.3} MB/s down · direct {} B · throttled connections {}",
                now.sent,
                now.received,
                (now.sent - self.sent) as f64 / seconds / 1e6,
                (now.received - self.received) as f64 / seconds / 1e6,
                metrics.send_ipv4.get()
                    + metrics.send_ipv6.get()
                    + metrics.recv_data_ipv4.get()
                    + metrics.recv_data_ipv6.get(),
                metrics.relay_conns_ratelimited.get(),
            );
        }
        *self = now;
    }
}

async fn ping(service: Service, id: String) -> Result<()> {
    let started = Instant::now();
    let conn = service.network().dial(&id).await?;
    let handshake = started.elapsed().as_millis();
    service
        .network()
        .prefer_direct(&conn, Duration::from_secs(3))
        .await;
    let mut paths = conn.paths_stream();
    let path = tokio::time::timeout(Duration::from_secs(3), paths.wait_any(|p| p.is_selected()))
        .await?
        .context("No selected path")?;
    let route = if path.remote_addr().is_relay() {
        "Relay"
    } else {
        "Direct"
    };
    println!(
        "{route} QUIC · authenticated in {handshake} ms · RTT {} ms",
        path.stats().rtt.as_millis()
    );
    conn.close(0u32.into(), b"ping");
    Ok(())
}

async fn command(service: &Service, line: &str) -> Result<()> {
    let (verb, rest) = line.split_once(' ').unwrap_or((line, ""));
    let arg = rest.trim();
    let net = service.network();
    if net.usb_only() {
        ensure!(
            !matches!(
                verb,
                "seed" | "benchmark-apple" | "bench-internet" | "invite"
            ),
            "USB mode supports direct sends only"
        );
    }
    match verb {
        "ping" => {
            let id = resolve(service, arg)?;
            let service = service.clone();
            tokio::spawn(async move {
                if let Err(err) = ping(service, id).await {
                    eprintln!("Ping failed. {err:#}");
                }
            });
        }
        "id" if arg.is_empty() => println!("{}", net.id()),
        "id" => println!("{}", resolve(service, arg)?),
        "invite" => println!("{}", net.invite()),
        "add" => {
            let peer = net.add(arg)?;
            println!("Added {} [{}]", peer.name, &peer.id[..10]);
        }
        "forget" => net.forget(&resolve(service, arg)?)?,
        "devices" => {
            let peers = net.peers();
            if peers.is_empty() {
                println!("No devices yet. Open Parcel nearby or add an invite.");
            }
            for p in peers {
                println!(
                    "{}  {}  {}",
                    &p.id[..10],
                    p.name,
                    if p.nearby { "nearby" } else { "saved" }
                );
            }
        }
        "transfers" => service.transfers().iter().for_each(report),
        "seed" => {
            let id = arg.parse()?;
            service.enable_seeding(id).await?;
            println!("Sharing #{id} with approved saved devices until Parcel exits");
        }
        "unseed" => {
            let id = arg.parse()?;
            service.set_seeding(id, false)?;
            println!("Stopped sharing #{id}");
        }
        "accept" | "decline" => service.decide(arg.parse()?, verb == "accept")?,
        "pause" | "resume" => service.set_paused(arg.parse()?, verb == "pause")?,
        "cancel" => service.cancel(arg.parse()?)?,
        "bench-internet" => {
            service.benchmark_internet(&resolve(service, arg)?)?;
        }
        "send" | "benchmark-apple" => {
            let (id, path) = arg.split_once(' ').context("Use send PEER PATH")?;
            let peer = resolve(service, id)?;
            let path = Path::new(path.trim());
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .context("Invalid filename")?;
            if verb == "benchmark-apple" {
                service.benchmark_apple(&peer, File::open(path)?, name.into())?;
            } else {
                let file = File::open(path)?;
                service.warm_peer(&peer);
                service.send(&peer, file, name.into())?;
            }
        }
        "" => {}
        "help" => println!("{HELP}"),
        _ => bail!("Unknown command. Type help for commands."),
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let opts = Options::parse();
    let state = opts
        .state
        .or_else(|| dirs::data_local_dir().map(|p| p.join("parcel-cli")))
        .context("Specify --state")?;
    if let Some(path) = opts.apply_benchmark {
        return benchmark::apply(&state, &path);
    }
    let inbox = opts
        .inbox
        .or_else(|| dirs::download_dir().map(|p| p.join("Parcel")))
        .context("Specify --inbox")?;
    let mode = if opts.internet_only {
        NetworkMode::InternetOnly
    } else {
        NetworkMode::standard(opts.local_only)
    };
    #[cfg(target_os = "macos")]
    let usb = if opts.usb_only {
        Some(parcel_core::Network::bind_usb(&state, &opts.name, opts.usb_port).await?)
    } else {
        None
    };
    #[cfg(not(target_os = "macos"))]
    let usb: Option<parcel_core::Network> = None;
    let service = if let Some(net) = usb {
        #[cfg(target_os = "macos")]
        println!(
            "USB only · {} · 4 TLS lanes · no Wi-Fi or relay fallback",
            net.usb_interface().context("Missing USB interface")?
        );
        let service = Service::from_network(&state, None, &[], net).await?;
        service.set_virtual_lanes(4)?;
        service
    } else if opts.direct_only {
        let net = parcel_core::Network::bind_direct(&state, &opts.name).await?;
        Service::from_network(&state, Some(&inbox), &[], net).await?
    } else {
        Service::start_with_mode(&state, &inbox, &opts.name, mode).await?
    };
    if service.network().direct_only() {
        println!("Direct only · relays and public lookup disabled");
    }
    let mut meter = opts.internet_only.then(|| RelayMeter::read(&service));
    println!(
        "{} [{}] · {}",
        service.network().name(),
        &service.network().id()[..10],
        inbox.display()
    );
    if opts.internet_only {
        println!("Internet only · all transfers use an encrypted relay path");
    }
    println!("{HELP}");
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    std::thread::spawn(move || {
        for line in io::stdin().lines().map_while(Result::ok) {
            if tx.blocking_send(line).is_err() {
                break;
            }
        }
    });
    let mut ticker = tokio::time::interval(Duration::from_millis(200));
    let mut phases = HashMap::new();
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            line = rx.recv() => {
                let Some(line) = line else { break };
                if line.trim() == "quit" { break }
                if let Err(e) = command(&service,line.trim()).await { eprintln!("{e:#}"); }
            }
            _ = ticker.tick() => {
                let transfers = service.transfers();
                let mut finished = false;
                for t in transfers.iter().rev() {
                    let step = t.bytes * 10 / t.size.max(1);
                    let status = (t.phase, step, t.route);
                    if phases.insert(t.id, status) != Some(status) {
                        report(t);
                        finished |= t.relay.is_some() && t.phase.finished();
                    }
                }
                if let Some(meter) = &mut meter {
                    let active = transfers.iter().any(|t| !t.phase.finished() && t.elapsed_ms.is_some());
                    meter.update(&service, active, finished);
                }
                phases.retain(|id, _| transfers.iter().any(|t| t.id == *id));
            }
        }
    }
    service.close().await;
    Ok(())
}
