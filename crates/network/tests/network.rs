use std::{fs, time::Duration};

use anyhow::{Context, Result};
use parcel_network::{ALPN, Network};
use tempfile::tempdir;
use tokio::time::timeout;

#[tokio::test]
async fn private_identity_and_contacts_survive_restart() -> Result<()> {
    let dir = tempdir()?;
    let other = tempdir()?;
    let a = Network::loopback(dir.path(), "A").await?;
    let b = Network::loopback(other.path(), "B").await?;
    let aid = a.id();
    let bid = b.id();
    let invite = b.invite();
    assert!(a.add(&a.invite()).is_err());
    assert!(a.add("parcel1-wrong").is_err());
    assert!(a.add(&"x".repeat(1024)).is_err());
    assert!(a.add(&invite).is_ok());
    assert_eq!(a.add(&invite)?.id, bid);
    a.close().await;
    b.close().await;
    let a = Network::loopback(dir.path(), "New Name").await?;
    assert_eq!(a.id(), aid);
    assert_eq!(
        a.peers().iter().filter(|p| p.saved && p.id == bid).count(),
        1
    );
    a.forget(&bid)?;
    a.close().await;
    let a = Network::loopback(dir.path(), "New Name").await?;
    assert!(!a.peers().iter().any(|p| p.saved));
    a.close().await;
    let key = dir.path().join("identity");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&key)?.permissions().mode() & 0o077, 0);
    }
    fs::write(&key, b"invalid")?;
    assert!(Network::loopback(dir.path(), "A").await.is_err());
    assert_eq!(fs::read(&key)?, b"invalid");
    Ok(())
}

#[tokio::test]
async fn invite_connects_two_authenticated_endpoints_without_internet() -> Result<()> {
    let dir = tempdir()?;
    let a = Network::loopback(&dir.path().join("a"), "A").await?;
    let b = Network::loopback(&dir.path().join("b"), "B").await?;
    for net in [&a, &b] {
        assert!(!net.can_discover());
        assert!(net.endpoint.address_lookup()?.is_empty());
        assert!(net.endpoint.addr().relay_urls().next().is_none());
        let sockets = net.endpoint.bound_sockets();
        assert_eq!(sockets.len(), 1);
        assert!(sockets[0].ip().is_loopback());
    }
    let peer = a.add(&b.invite())?;
    let (outbound, inbound) = timeout(Duration::from_secs(5), async {
        tokio::try_join!(a.dial(&peer.id), async {
            let incoming = b.endpoint.accept().await.context("closed")?;
            Ok(incoming.await?)
        })
    })
    .await??;
    assert_eq!(inbound.alpn(), ALPN);
    assert_eq!(outbound.remote_id(), b.endpoint.id());
    assert_eq!(inbound.remote_id(), a.endpoint.id());
    a.close().await;
    b.close().await;
    Ok(())
}
