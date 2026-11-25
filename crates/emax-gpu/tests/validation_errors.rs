use emax_core::switches::TestAdapter;
use emax_gpu::create_device;
use windows::Win32::Foundation::S_OK;

#[test]
fn validation_errors_reports_an_invalid_call() {
    let dev = create_device(TestAdapter::Warp).expect("device creation must succeed");
    assert_eq!(
        dev.validation_errors()
            .expect("info queue must be available"),
        Vec::<String>::new(),
        "queue must start clean so the assertion below proves detection"
    );

    dev.provoke_validation_error();

    let errors = dev
        .validation_errors()
        .expect("info queue must be available");
    assert!(
        !errors.is_empty(),
        "the invalid call must be stored as an error"
    );
    eprintln!("stored validation errors: {errors:#?}");
    assert_eq!(
        dev.removed_reason(),
        S_OK,
        "an invalid call must not remove the device"
    );
}
