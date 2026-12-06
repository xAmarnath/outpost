use anyhow::Result;
use outpost_transport::{
    identity::load_or_create,
    relay::{RelayConfig, RelayService},
};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    if std::env::args().nth(1).as_deref() == Some("fingerprint") {
        let identity = std::env::var("OUTPOST_RELAY_IDENTITY")
            .unwrap_or("/var/lib/outpost-relay/host_ed25519".into());
        let key = load_or_create(std::path::Path::new(&identity))?;
        println!(
            "{}",
            key.public_key().fingerprint(russh::keys::HashAlg::Sha256)
        );
        return Ok(());
    }
    let service = RelayService::start(RelayConfig::from_env()?).await?;
    tracing::info!(control = %service.control_address, http = ?service.http_address, "Outpost relay ready");
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    service.shutdown().await;
    Ok(())
}
