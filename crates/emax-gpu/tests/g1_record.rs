//! Record workers closing command lists, the queues executing them, and the title's own fence.

#![allow(clippy::expect_used)]

use std::mem::ManuallyDrop;
use std::sync::mpsc;
use std::sync::{Arc, Barrier};
use std::time::Duration;

use emax_core::switches::TestAdapter;
use emax_gpu::ownership::QueueKind;
use emax_gpu::submit::test_support::{TestQueues, raw, wait_recording};
use emax_gpu::submit::{Recorded, Recorder, TitleFence};
use emax_gpu::{GpuDevice, GpuError, create_device};
use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE, D3D12_HEAP_TYPE_DEFAULT,
    D3D12_HEAP_TYPE_READBACK, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_BARRIER,
    D3D12_RESOURCE_BARRIER_0, D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
    D3D12_RESOURCE_BARRIER_FLAG_NONE, D3D12_RESOURCE_BARRIER_TYPE_TRANSITION, D3D12_RESOURCE_DESC,
    D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST,
    D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_RESOURCE_STATES,
    D3D12_RESOURCE_TRANSITION_BARRIER, D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ID3D12CommandList,
    ID3D12Fence, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{Interface, PCWSTR};

const COPY_BYTES: usize = 64 << 10;
const FENCE_WAIT_MS: u32 = 10_000;

fn device() -> GpuDevice {
    create_device(TestAdapter::from_env().expect("EMAX_TEST_ADAPTER must be valid"))
        .expect("device creation must succeed")
}

/// The copy check's pattern: byte `i` is `(i * 37 + 11) as u8`.
fn pattern() -> Vec<u8> {
    (0..COPY_BYTES)
        .map(|index| (index.wrapping_mul(37).wrapping_add(11)) as u8)
        .collect()
}

fn buffer_desc(bytes: u64) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: bytes,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    }
}

fn committed(
    dev: &GpuDevice,
    heap_type: D3D12_HEAP_TYPE,
    state: D3D12_RESOURCE_STATES,
    bytes: u64,
) -> ID3D12Resource {
    let props = D3D12_HEAP_PROPERTIES {
        Type: heap_type,
        CreationNodeMask: 1,
        VisibleNodeMask: 1,
        ..Default::default()
    };
    let mut resource: Option<ID3D12Resource> = None;
    // SAFETY: the properties, description and out slot outlive the call; the device is live.
    unsafe {
        dev.device.CreateCommittedResource(
            &props,
            D3D12_HEAP_FLAG_NONE,
            &buffer_desc(bytes),
            state,
            None,
            &mut resource,
        )
    }
    .expect("a committed buffer must be created");
    resource.expect("a successful create reports a resource")
}

fn transition(
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: ManuallyDrop::new(Some(resource.clone())),
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

/// An upload buffer holding the pattern, and the pattern itself.
fn filled_upload(dev: &GpuDevice, bytes: u64) -> (ID3D12Resource, Vec<u8>) {
    let expected = pattern();
    let upload = committed(
        dev,
        D3D12_HEAP_TYPE_UPLOAD,
        D3D12_RESOURCE_STATE_GENERIC_READ,
        bytes,
    );
    let mut mapped = std::ptr::null_mut();
    // SAFETY: `mapped` is a valid out slot; subresource 0 of a buffer is its only one.
    unsafe { upload.Map(0, None, Some(&mut mapped)) }.expect("an upload buffer must map");
    // SAFETY: Map succeeded, so `mapped` points at `COPY_BYTES` writable bytes that stay mapped
    // until the Unmap below; nothing else references them.
    unsafe { std::slice::from_raw_parts_mut(mapped.cast::<u8>(), COPY_BYTES) }
        .copy_from_slice(&expected);
    // SAFETY: the buffer is mapped (above) and the slice is not used past this point.
    unsafe { upload.Unmap(0, None) };
    (upload, expected)
}

/// Blocks until `fence` reaches `value`, through an event created for this wait only.
fn wait_for(fence: &ID3D12Fence, value: u64) {
    // SAFETY: no security attributes and no name are passed; the handle is owned here until it
    // is closed below.
    let event = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
        .expect("an event must be created");
    // SAFETY: `fence` and `event` are live.
    unsafe { fence.SetEventOnCompletion(value, event) }.expect("the fence must be armed");
    // SAFETY: `event` is a valid event handle owned here.
    let wait = unsafe { WaitForSingleObject(event, FENCE_WAIT_MS) };
    // SAFETY: `event` is the handle created above and is closed only here.
    let _ = unsafe { CloseHandle(event) };
    assert_eq!(
        wait, WAIT_OBJECT_0,
        "the GPU must reach fence value {value}"
    );
}

/// Executes one closed recording on its queue, signals the queue's fence and waits for it. The
/// recording, and with it the allocator, outlives the GPU work it covers.
fn execute(queues: &TestQueues, kind: QueueKind, recorded: Recorded, value: u64) {
    let recording = wait_recording(recorded).expect("the recording must close");
    let list: ID3D12CommandList = recording
        .list
        .cast()
        .expect("a graphics list is a command list");
    // SAFETY: the list is closed and its resources and allocator are alive; the wait below
    // covers every command it recorded before `recording` is dropped.
    unsafe { queues.queue(kind).ExecuteCommandLists(&[Some(list)]) };
    // SAFETY: the queue and the fence are live.
    unsafe { queues.queue(kind).Signal(queues.fence(kind), value) }.expect("the queue must signal");
    wait_for(queues.fence(kind), value);
    assert!(
        queues.completed()[kind as usize] >= value,
        "queue {kind:?} must report the value it signalled"
    );
}

fn record_error(recorded: Recorded) -> String {
    match wait_recording(recorded) {
        Err(GpuError::Record(message)) => message,
        Err(other) => panic!("expected Record, got {other}"),
        Ok(_) => panic!("the recording must fail"),
    }
}

#[test]
fn recordings_close_and_execute() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let queues = TestQueues::new(&dev).expect("the queues must be created");
    let recorder = Recorder::new(&dev, 2).expect("the record workers must start");

    let bytes = COPY_BYTES as u64;
    let (upload, expected) = filled_upload(&dev, bytes);
    let source = committed(
        &dev,
        D3D12_HEAP_TYPE_DEFAULT,
        D3D12_RESOURCE_STATE_COMMON,
        bytes,
    );
    let dest = committed(
        &dev,
        D3D12_HEAP_TYPE_DEFAULT,
        D3D12_RESOURCE_STATE_COMMON,
        bytes,
    );
    let readback = committed(
        &dev,
        D3D12_HEAP_TYPE_READBACK,
        D3D12_RESOURCE_STATE_COPY_DEST,
        bytes,
    );

    // Fill the source buffer from the upload buffer on the direct queue.
    let fill = {
        let upload = upload.clone();
        let source = source.clone();
        recorder.record(
            QueueKind::Direct,
            Box::new(move |list| {
                let to_dest = transition(
                    &source,
                    D3D12_RESOURCE_STATE_COMMON,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                );
                let to_common = transition(
                    &source,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_COMMON,
                );
                // SAFETY: the list is recording, and every resource and barrier it names is
                // live for the whole call.
                unsafe {
                    list.ResourceBarrier(&[to_dest]);
                    list.CopyBufferRegion(&source, 0, &upload, 0, bytes);
                    list.ResourceBarrier(&[to_common]);
                }
                Ok(())
            }),
        )
    };
    execute(&queues, QueueKind::Direct, fill, 1);

    // One 64 KiB copy between the two DEFAULT buffers, then out through the readback buffer, on
    // each queue kind in turn.
    let plan = [
        (QueueKind::Direct, 2u64),
        (QueueKind::Compute, 1),
        (QueueKind::Copy, 1),
    ];
    for (kind, value) in plan {
        let source = source.clone();
        let dest = dest.clone();
        let readback = readback.clone();
        let recorded = recorder.record(
            kind,
            Box::new(move |list| {
                let source_to_copy = transition(
                    &source,
                    D3D12_RESOURCE_STATE_COMMON,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                );
                let source_to_common = transition(
                    &source,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_COMMON,
                );
                let dest_to_dest = transition(
                    &dest,
                    D3D12_RESOURCE_STATE_COMMON,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                );
                let dest_to_source = transition(
                    &dest,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                );
                let dest_to_common = transition(
                    &dest,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_COMMON,
                );
                // SAFETY: the list is recording, and every resource and barrier it names is
                // live for the whole call.
                unsafe {
                    list.ResourceBarrier(&[source_to_copy]);
                    list.ResourceBarrier(&[dest_to_dest]);
                    list.CopyBufferRegion(&dest, 0, &source, 0, bytes);
                    list.ResourceBarrier(&[dest_to_source]);
                    list.CopyBufferRegion(&readback, 0, &dest, 0, bytes);
                    list.ResourceBarrier(&[dest_to_common]);
                    list.ResourceBarrier(&[source_to_common]);
                }
                Ok(())
            }),
        );
        execute(&queues, kind, recorded, value);
    }

    let mut mapped = std::ptr::null_mut();
    // SAFETY: `mapped` is a valid out slot; subresource 0 of a buffer is its only one.
    unsafe { readback.Map(0, None, Some(&mut mapped)) }.expect("a readback buffer must map");
    // SAFETY: Map succeeded, so `mapped` points at `COPY_BYTES` readable bytes that stay mapped
    // until the Unmap below, and every copy into the buffer has completed.
    let out = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), COPY_BYTES) }.to_vec();
    // SAFETY: the buffer is mapped (above) and the slice is not used past this point.
    unsafe { readback.Unmap(0, None) };
    assert_eq!(out, expected, "the readback must hold the pattern");

    drop(recorder);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn a_failing_record_job_fails_only_its_submission() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let recorder = Recorder::new(&dev, 2).expect("the record workers must start");
    send_sync(&recorder);

    let failing = recorder.record(
        QueueKind::Direct,
        Box::new(|_| Err(GpuError::Record("the job refused".to_owned()))),
    );
    let panicking = recorder.record(
        QueueKind::Direct,
        Box::new(|_| panic!("the job panicked on purpose")),
    );
    let succeeding = recorder.record(QueueKind::Direct, Box::new(|_| Ok(())));

    assert!(
        record_error(failing).contains("the job refused"),
        "the job's own message must survive"
    );
    assert!(
        record_error(panicking).contains("the job panicked on purpose"),
        "a caught panic must become a recording error"
    );
    drop(wait_recording(succeeding).expect("a later job must still record"));

    let after = recorder.record(QueueKind::Compute, Box::new(|_| Ok(())));
    drop(wait_recording(after).expect("the recorder must keep working"));

    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

/// Polls `cond` until it holds, failing after a generous wait.
fn wait_until(what: &str, cond: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !cond() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn failed_and_panicked_jobs_return_their_pairs() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let recorder = Recorder::new(&dev, 2).expect("the record workers must start");
    assert_eq!(
        recorder.free_pairs(QueueKind::Direct),
        0,
        "a fresh recorder has no free pairs"
    );

    // Both jobs must hold their pair before either finishes. A pair released early goes back to
    // the pool and can be reused by the other job, and then only one pair ever exists.
    let gate = Arc::new(Barrier::new(3));
    let (started, started_rx) = mpsc::channel();
    let failing_gate = Arc::clone(&gate);
    let test_gate = Arc::clone(&gate);
    let failing_started = started.clone();
    let failing = recorder.record(
        QueueKind::Direct,
        Box::new(move |_| {
            failing_started
                .send(())
                .expect("the test waits for both jobs");
            failing_gate.wait();
            Err(GpuError::Record("the job refused".to_owned()))
        }),
    );
    let panicking = recorder.record(
        QueueKind::Direct,
        Box::new(move |_| {
            started.send(()).expect("the test waits for both jobs");
            gate.wait();
            panic!("the job panicked on purpose")
        }),
    );
    for _ in 0..2 {
        started_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("both jobs must reach their gate");
    }
    test_gate.wait();

    assert_eq!(
        record_error(failing),
        "the job refused",
        "the job's own message must survive without a doubled prefix"
    );
    assert!(
        record_error(panicking).contains("the job panicked on purpose"),
        "a caught panic must become a recording error"
    );
    wait_until("both failed pairs to return to the pool", || {
        recorder.free_pairs(QueueKind::Direct) == 2
    });
    assert_eq!(
        recorder.free_pairs(QueueKind::Direct),
        2,
        "a failed and a panicking job must each return their allocator and list"
    );

    let after = recorder.record(QueueKind::Copy, Box::new(|_| Ok(())));
    let recording = wait_recording(after).expect("the recorder must keep working");
    assert_eq!(
        recorder.free_pairs(QueueKind::Copy),
        0,
        "a pair in use is not in its pool"
    );
    drop(recording);
    wait_until("the copy pair to return", || {
        recorder.free_pairs(QueueKind::Copy) == 1
    });

    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

#[test]
fn title_fence_reports_the_gpu_value() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let queues = TestQueues::new(&dev).expect("the queues must be created");
    let fence = TitleFence::new(&dev).expect("the title fence must be created");
    assert_eq!(fence.completed(), 0, "a new fence starts at zero");

    // SAFETY: the queue and the fence are live.
    unsafe { queues.queue(QueueKind::Direct).Signal(raw(&fence), 3) }
        .expect("the queue must signal the title fence");

    assert!(
        fence
            .wait(3, Duration::from_secs(5))
            .expect("the wait must not fail"),
        "the fence must reach 3"
    );
    assert_eq!(fence.completed(), 3, "the GPU value must be visible");

    assert!(
        !fence
            .wait(4, Duration::from_millis(50))
            .expect("a timeout is not an error"),
        "4 is never signalled"
    );

    let copy = shareable(&fence);
    assert_eq!(copy.completed(), 3, "a clone shares the same fence");

    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}

fn shareable<T: Clone + Send + Sync>(value: &T) -> T {
    value.clone()
}

fn send_sync<T: Send + Sync>(_: &T) {}
