#![allow(clippy::expect_used)]

use std::time::{Duration, Instant};

use emax_core::switches::TestAdapter;
use windows::Win32::Foundation::S_OK;
use windows::Win32::Graphics::Direct3D12::{
    D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_DESC,
    D3D12_RESOURCE_DIMENSION_TEXTURE2D, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
    D3D12_RESOURCE_STATE_COMMON, D3D12_TEXTURE_LAYOUT_UNKNOWN, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};

use crate::error::GpuError;
use crate::ownership::QueueKind;
use crate::submit::{Item, Spine, SpineConfig, SubmissionId, TitleFence};
use crate::{GpuDevice, create_device};

use super::{ClearTarget, Readback, submit_clear};

const WIDTH: u32 = 3;
const HEIGHT: u32 = 2;
const WAIT: Duration = Duration::from_secs(30);
const RED: [f32; 4] = [1.0, 0.0, 0.0, 1.0];
const BLUE: [f32; 4] = [0.0, 0.0, 1.0, 1.0];
const RED_RGBA8: [u8; 4] = [255, 0, 0, 255];
const BLUE_RGBA8: [u8; 4] = [0, 0, 255, 255];

fn device() -> GpuDevice {
    create_device(TestAdapter::from_env().expect("EMAX_TEST_ADAPTER must be valid"))
        .expect("device creation must succeed")
}

fn spine(dev: &GpuDevice) -> Spine {
    Spine::new(dev, SpineConfig::default()).expect("the spine must start")
}

fn render_target(dev: &GpuDevice) -> ID3D12Resource {
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_DEFAULT,
        CreationNodeMask: 1,
        VisibleNodeMask: 1,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(WIDTH),
        Height: HEIGHT,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        ..Default::default()
    };
    let mut resource: Option<ID3D12Resource> = None;
    // SAFETY: the heap properties, the description and the out slot outlive the call, the
    // device is live, and a render target passes no optimized clear value.
    unsafe {
        dev.device.CreateCommittedResource(
            &heap,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut resource,
        )
    }
    .expect("a committed render target must be created");
    resource.expect("a successful create reports a resource")
}

fn wait_until(what: &str, cond: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn wait_for_completed(spine: &Spine, ids: &[SubmissionId]) {
    let deadline = Instant::now() + WAIT;
    loop {
        let completed = spine.completed();
        if ids
            .iter()
            .all(|id| completed[id.queue as usize] >= id.value)
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the completed fences must cover {ids:?}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn assert_pixels(readback: &Readback, expected: [u8; 4], frame: &str) {
    let pixels = readback
        .pixels()
        .expect("a completed frame must be readable");
    assert_eq!(
        pixels.len(),
        (WIDTH * HEIGHT) as usize,
        "the {frame} frame must report every pixel"
    );
    for (index, pixel) in pixels.iter().enumerate() {
        let row = index / WIDTH as usize;
        let column = index % WIDTH as usize;
        assert_eq!(
            pixel, &expected,
            "the {frame} frame pixel ({column}, {row}) must match"
        );
    }
}

#[test]
fn offscreen_clear_reads_both_rows_and_retires_frames() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);
    let target =
        ClearTarget::new(&dev, render_target(&dev)).expect("the clear target must be created");
    let readback = Readback::new(&dev, &target.desc()).expect("the readback must be created");

    let footprint = readback.footprint();
    assert_eq!(
        footprint.Footprint.Width, WIDTH,
        "the device footprint must cover the texture's width"
    );
    assert_eq!(
        readback.row_count(),
        HEIGHT,
        "the device footprint must cover both rows"
    );
    assert!(
        footprint.Footprint.RowPitch > WIDTH * 4,
        "a {WIDTH}-texel RGBA8 row must arrive padded, got pitch {}",
        footprint.Footprint.RowPitch
    );
    assert!(
        readback.total_bytes() > u64::from(WIDTH) * u64::from(HEIGHT) * 4,
        "the copy must reserve its padded rows, got {} bytes",
        readback.total_bytes()
    );

    let red = submit_clear(
        &spine,
        &target,
        RED,
        D3D12_RESOURCE_STATE_COMMON,
        Some(&readback),
    )
    .expect("the red clear must be accepted");
    let red_id = red.id();
    red.wait(WAIT).expect("the red clear must complete");
    assert_eq!(
        spine.end_frame(),
        1,
        "a successful red clear must end frame 1"
    );
    assert_pixels(&readback, RED_RGBA8, "red");

    let blue = submit_clear(
        &spine,
        &target,
        BLUE,
        D3D12_RESOURCE_STATE_COMMON,
        Some(&readback),
    )
    .expect("the blue clear must be accepted");
    let blue_id = blue.id();
    blue.wait(WAIT).expect("the blue clear must complete");
    assert_eq!(
        spine.end_frame(),
        2,
        "a successful blue clear must end frame 2"
    );
    assert_pixels(&readback, BLUE_RGBA8, "blue");

    wait_for_completed(&spine, &[red_id, blue_id]);

    drop(spine);
    assert_eq!(dev.removed_reason(), S_OK, "the device must stay healthy");
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn clear_resources_survive_a_timed_out_ticket() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = spine(&dev);
    let gate = TitleFence::new(&dev).expect("the gate fence must be created");
    let mut release = ReleaseOnDrop::new(&spine, gate.clone());
    spine
        .submit(QueueKind::Direct, vec![Item::Wait(gate.clone(), 1)])
        .expect("the held submission must be accepted");

    let target =
        ClearTarget::new(&dev, render_target(&dev)).expect("the clear target must be created");
    let witness = target.drop_witness();
    let readback = Readback::new(&dev, &target.desc()).expect("the readback must be created");
    let clear = submit_clear(
        &spine,
        &target,
        RED,
        D3D12_RESOURCE_STATE_COMMON,
        Some(&readback),
    )
    .expect("the clear must be accepted while the queue is held");
    let clear_id = clear.id();
    assert_eq!(
        clear_id.queue,
        QueueKind::Direct,
        "an offscreen clear runs on the direct queue"
    );

    let later_gate = TitleFence::new(&dev).expect("the later gate fence must be created");
    let mut later_release = ReleaseOnDrop::new(&spine, later_gate.clone());
    let later = spine
        .submit(QueueKind::Direct, vec![Item::Wait(later_gate.clone(), 1)])
        .expect("the later direct submission must be accepted");
    let later_id = later.id();
    assert!(
        later_id.value > clear_id.value,
        "the later direct submission must follow the clear's value"
    );

    match clear.wait(Duration::ZERO) {
        Err(GpuError::SubmissionTimedOut { id }) => assert_eq!(
            id, clear_id,
            "the timeout must name the submission that is still held"
        ),
        other => panic!("a clear held behind a wait must time out, got {other:?}"),
    }

    drop(readback);
    drop(target);
    assert_eq!(
        witness.drops(),
        0,
        "dropping caller ownership must not free the accepted clear's resources"
    );

    release.release().expect("the gate signal must be accepted");
    wait_until("the direct queue to reach the clear's value", || {
        spine.completed()[QueueKind::Direct as usize] >= clear_id.value
    });
    let completed = spine.completed();
    assert!(
        completed[QueueKind::Direct as usize] < later_id.value,
        "the later direct submission must still be blocked, got {completed:?}"
    );
    wait_until(
        "the clear's resource bundle to retire at its own fence",
        || witness.drops() == 1,
    );
    assert_eq!(
        witness.drops(),
        1,
        "the clear's bundle must retire exactly once"
    );

    later_release
        .release()
        .expect("the later gate signal must be accepted");
    later
        .wait(WAIT)
        .expect("the later direct submission must complete");

    drop(later_release);
    drop(release);
    drop(spine);
    assert_eq!(dev.removed_reason(), S_OK, "the device must stay healthy");
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

struct ReleaseOnDrop<'a> {
    spine: &'a Spine,
    gate: TitleFence,
    released: bool,
}

impl<'a> ReleaseOnDrop<'a> {
    fn new(spine: &'a Spine, gate: TitleFence) -> Self {
        Self {
            spine,
            gate,
            released: false,
        }
    }

    fn release(&mut self) -> Result<(), GpuError> {
        if self.released {
            return Ok(());
        }
        self.spine
            .submit(QueueKind::Compute, vec![Item::Signal(self.gate.clone(), 1)])
            .map(|_| ())?;
        self.released = true;
        Ok(())
    }
}

impl Drop for ReleaseOnDrop<'_> {
    fn drop(&mut self) {
        let _ = self.release();
    }
}
