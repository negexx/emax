use std::io;

use tracing_subscriber::fmt;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::{EnvFilter, Registry};

use crate::error::DiagError;
use crate::ring::RingBuffer;

/// Settings for [`init`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagConfig {
    /// `EnvFilter` directive such as `"info"` or `"gpu=debug,warn"`. The filter gates the
    /// whole subscriber, so events it drops never reach the crash ring either.
    pub filter: String,
    /// Maximum number of events kept in the crash ring.
    pub ring_capacity: usize,
    /// Also write formatted events to stderr.
    pub stderr: bool,
}

impl Default for DiagConfig {
    fn default() -> Self {
        Self {
            filter: "info".to_owned(),
            ring_capacity: 4096,
            stderr: true,
        }
    }
}

/// Keeps the crash ring reachable for the life of the process.
///
/// Dropping the guard does nothing: the global subscriber cannot be uninstalled, so the
/// ring lives until the process exits.
#[derive(Debug)]
pub struct DiagGuard {
    ring: RingBuffer,
}

impl DiagGuard {
    /// Returns the crash ring that `init` installed.
    pub fn ring(&self) -> &RingBuffer {
        &self.ring
    }
}

/// Installs the process-wide subscriber: the filter from `cfg.filter`, an optional stderr
/// fmt layer, and the crash ring. The filter is parsed before anything is installed, so an
/// invalid filter leaves no subscriber behind. A second call returns `AlreadyInitialised`.
pub fn init(cfg: DiagConfig) -> Result<DiagGuard, DiagError> {
    let filter = EnvFilter::try_new(&cfg.filter).map_err(|e| DiagError::InvalidFilter {
        filter: cfg.filter.clone(),
        reason: e.to_string(),
    })?;
    let ring = RingBuffer::new(cfg.ring_capacity);
    let stderr = cfg.stderr.then(|| fmt::layer().with_writer(io::stderr));
    let subscriber = Registry::default()
        .with(filter)
        .with(stderr)
        .with(ring.layer());
    #[cfg(feature = "tracy")]
    let subscriber = subscriber.with(tracing_tracy::TracyLayer::default());
    tracing::subscriber::set_global_default(subscriber)
        .map_err(|_| DiagError::AlreadyInitialised)?;
    Ok(DiagGuard { ring })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_filter() {
        let cfg = DiagConfig {
            filter: "[[[".to_owned(),
            stderr: false,
            ..DiagConfig::default()
        };

        match init(cfg).err() {
            Some(DiagError::InvalidFilter { filter, reason }) => {
                assert_eq!(filter, "[[[");
                assert!(!reason.is_empty());
            }
            other => panic!("expected InvalidFilter, got {other:?}"),
        }
    }
}
