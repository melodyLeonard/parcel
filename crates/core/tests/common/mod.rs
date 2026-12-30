use std::path::Path;

use anyhow::Result;
use parcel_core::{Network, Service};

pub async fn local(state: &Path, inbox: &Path, name: &str) -> Result<Service> {
    let net = Network::loopback(state, name).await?;
    Service::from_network(state, Some(inbox), &[], net).await
}
