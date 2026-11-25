use emax_core::switches::TestAdapter;
use emax_gpu::create_device;
use windows::Win32::Foundation::S_OK;

const MICROSOFT_VENDOR_ID: u32 = 0x1414;

#[test]
fn device_on_selected_adapter_round_trips_a_fence() {
    let kind = TestAdapter::from_env().expect("EMAX_TEST_ADAPTER must be valid");
    let dev = create_device(kind).expect("device creation must succeed");

    eprintln!(
        "adapter: {} (vendor {:#06x}, software: {})",
        dev.adapter().name,
        dev.adapter().vendor_id,
        dev.adapter().is_software
    );

    match kind {
        TestAdapter::Warp => {
            assert!(dev.adapter().is_software, "WARP must be a software adapter");
            assert_eq!(dev.adapter().vendor_id, MICROSOFT_VENDOR_ID);
        }
        TestAdapter::Hardware => assert!(!dev.adapter().is_software, "hw must not be software"),
    }
    assert_eq!(
        dev.device_luid(),
        dev.adapter().luid,
        "device must run on the adapter that was selected"
    );

    dev.fence_round_trip()
        .expect("fence round trip must complete");
    assert_eq!(dev.removed_reason(), S_OK);

    let errors = dev
        .validation_errors()
        .expect("debug layer info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}
