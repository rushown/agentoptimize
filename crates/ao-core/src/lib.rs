//! Shared foundations for `ao`: configuration, storage, ledger and pricing.

pub mod blobs;
pub mod config;
pub mod db;
pub mod ledger;
pub mod paths;
pub mod pricing;
pub mod tokens;

pub use config::Config;
pub use db::Db;

/// Apply the configured retention limits. Run by the proxy periodically and by the
/// session-start hook, so hook-only installs are bounded too.
pub fn maintain(db: &Db, cfg: &Config) -> anyhow::Result<()> {
    blobs::purge(db, cfg.server.blob_ttl_days, cfg.server.blob_max_mb)?;
    ledger::purge(db, cfg.server.ledger_ttl_days)?;
    Ok(())
}

/// Seconds since the Unix epoch.
pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Hex SHA-256 of arbitrary bytes.
pub fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(data))
}
