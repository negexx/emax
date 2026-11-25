use emax_diag::{DiagConfig, init};
use tracing::info;

#[test]
fn init_installs_global_subscriber_that_feeds_the_ring() -> Result<(), emax_diag::DiagError> {
    let guard = init(DiagConfig {
        stderr: false,
        ..DiagConfig::default()
    })?;

    info!(frame = 3, "present");

    let events = guard.ring().snapshot();
    assert!(
        events
            .iter()
            .any(|e| e.message.contains("present") && e.message.contains("frame=3"))
    );
    Ok(())
}
