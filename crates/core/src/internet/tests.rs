use std::{fs, time::Duration};

use anyhow::{Context, Result, ensure};
use parcel_network::Network;
use tempfile::{TempDir, tempdir};
use tokio::time::{sleep, timeout};

use crate::{Phase, Service, Transfer};

struct Pair {
    sender: Service,
    receiver: Service,
    outgoing: u64,
    incoming: u64,
    _dir: TempDir,
}

async fn wait(peer: &Service, phase: Phase) -> Result<Transfer> {
    timeout(Duration::from_secs(20), async {
        loop {
            let transfers = peer.transfers();
            ensure!(transfers.len() <= 1, "Expected one test session");
            if let Some(t) = transfers.into_iter().next() {
                if t.phase == phase {
                    return Ok(t);
                }
                ensure!(!t.phase.finished(), "Expected {phase:?}, got {t:?}");
            }
            sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .with_context(|| {
        format!(
            "Waiting for {phase:?} on {}: {:?}",
            peer.network().name(),
            peer.transfers()
        )
    })?
}

impl Pair {
    async fn offer() -> Result<Self> {
        let dir = tempdir()?;
        let root = dir.path();
        let start = async |name: &str| {
            let state = root.join(name);
            let net = Network::loopback(&state, name).await?;
            assert!(!net.can_discover());
            let sockets = net.endpoint.bound_sockets();
            assert_eq!(sockets.len(), 1);
            assert_eq!(sockets[0].ip(), std::net::Ipv4Addr::LOCALHOST);
            Service::from_network(&state, Some(&state.join("inbox")), &[], net).await
        };
        let sender = start("Sender").await?;
        let receiver = start("Receiver").await?;
        sender.network().add(&receiver.network().invite())?;
        let outgoing = sender.benchmark_internet(&receiver.network().id())?;
        let offer = wait(&receiver, Phase::Offered).await?;
        assert!(offer.incoming);
        assert_eq!(offer.peer_id, sender.network().id());
        let incoming = offer.id;
        let request = sender.transfers().pop().context("Missing request")?;
        assert_eq!(request.id, outgoing);
        for t in [request, offer] {
            assert_eq!(t.internet_trial, 1);
            assert_eq!(t.bytes, 0);
            assert!(!t.can_pause);
        }
        Ok(Self {
            sender,
            receiver,
            outgoing,
            incoming,
            _dir: dir,
        })
    }

    async fn finish(self, phase: Phase) -> Result<[Transfer; 2]> {
        let (sent, received) =
            tokio::try_join!(wait(&self.sender, phase), wait(&self.receiver, phase))?;
        assert_eq!(sent.id, self.outgoing);
        assert_eq!(received.id, self.incoming);
        for t in [&sent, &received] {
            assert!(t.saved_as.is_none());
            assert!(!t.can_seed && !t.can_pause);
        }
        for peer in [&self.sender, &self.receiver] {
            assert!(fs::read_dir(peer.inbox())?.next().is_none());
            assert!(fs::read_dir(&peer.0.receipts)?.next().is_none());
            let socket = &peer.network().endpoint.metrics().socket;
            assert_eq!(socket.send_relay.get(), 0);
            assert_eq!(socket.recv_data_relay.get(), 0);
        }
        tokio::join!(self.sender.close(), self.receiver.close());
        Ok([sent, received])
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_acceptance_runs_both_trials_without_saving_files() -> Result<()> {
    let pair = Pair::offer().await?;
    pair.receiver.decide(pair.incoming, true)?;
    let first = wait(&pair.receiver, Phase::Transferring).await?;
    assert_eq!(first.internet_trial, 1);
    assert_eq!(first.virtual_helpers, 1);
    assert_eq!(first.quic_connections, 1);
    assert!(pair.receiver.set_paused(pair.incoming, true).is_err());
    let results = pair.finish(Phase::Complete).await?;
    assert_eq!(results[0].bytes, results[1].bytes);
    for t in results {
        assert_eq!(t.internet_trial, 2);
        assert_eq!(t.virtual_helpers, 8);
        assert_eq!(t.quic_connections, 8);
        assert!((1..=64 << 20).contains(&t.bytes));
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn declining_sends_no_test_data() -> Result<()> {
    let pair = Pair::offer().await?;
    pair.receiver.decide(pair.incoming, false)?;
    for t in pair.finish(Phase::Declined).await? {
        assert_eq!(t.bytes, 0);
        assert_eq!(t.internet_trial, 1);
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_the_first_trial_cancels_the_session() -> Result<()> {
    let pair = Pair::offer().await?;
    pair.receiver.decide(pair.incoming, true)?;
    wait(&pair.receiver, Phase::Transferring).await?;
    pair.receiver.cancel(pair.incoming)?;
    for t in pair.finish(Phase::Cancelled).await? {
        assert_eq!(t.internet_trial, 1);
    }
    Ok(())
}
