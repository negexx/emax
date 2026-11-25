use emax_diag::{DiagConfig, DiagError, init};

#[test]
fn second_init_reports_already_initialised() -> Result<(), DiagError> {
    let _first = init(DiagConfig {
        stderr: false,
        ..DiagConfig::default()
    })?;

    assert_eq!(
        init(DiagConfig {
            stderr: false,
            ..DiagConfig::default()
        })
        .err(),
        Some(DiagError::AlreadyInitialised)
    );
    Ok(())
}
