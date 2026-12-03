//! The A2–G1 gate: a title allocation made through the bound kernelx entry points backs a shipping
//! window, and the title's own mutations stay refused until the window and its GPU work retire.
//!
//! The fixture takes the three entry points from the production import rule table, allocates a whole
//! 64 KiB private buffer through them, opens a [`WindowPolicy::SHIPPING`] window over it with the
//! process `title_memory` provider, and admits a real 64 KiB copy from an upload buffer. It then
//! closes the window and lets the completion thread collect close's own retirement reference; the
//! admitted recording keeps the range through its job and allocator references, so free, decommit
//! and reprotect must be refused. Only then does it submit the recording, held behind a title
//! fence, and prove the copied bytes and the success of reprotect and free after the recording's
//! retirement. Only the memory and the staging bytes are synthetic; the rule table, the registry
//! and the window table are the production ones.

#![allow(clippy::expect_used)]

use std::ffi::c_void;
use std::sync::Arc;
use std::time::{Duration, Instant};

use emax_core::TitleVa;
use emax_core::switches::TestAdapter;
use emax_gpu::GpuDevice;
use emax_gpu::GpuError;
use emax_gpu::create_device;
use emax_gpu::memory::{TitleMemory, WindowPolicy, WindowTable};
use emax_gpu::ownership::QueueKind;
use emax_gpu::submit::{Item, Spine, SpineConfig, SubmissionTicket, TitleFence};
use emax_hle::imports::{ImportKey, Rule, lookup};
use emax_hle::kernelx;
use windows::Win32::Foundation::{ERROR_BUSY, GetLastError, WIN32_ERROR};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_DESC,
    D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_STATE_GENERIC_READ,
    D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows::Win32::System::Memory::{
    MEM_COMMIT, MEM_DECOMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READONLY, PAGE_READWRITE,
};

/// The page size every Win32 memory call rounds to.
const PAGE: usize = 0x1000;
/// The title's one window: a whole 64 KiB private read-write allocation.
const WINDOW_BYTES: usize = 0x1_0000;
/// The value the fixture's title fences are signalled to.
const SIGNAL: u64 = 1;
/// The deadline for every bounded wait in the fixture.
const WAIT: Duration = Duration::from_secs(30);
/// A `VirtualProtect` output no real protection uses, so a refusal that wrote it would be visible.
const SENTINEL_PROTECT: u32 = 0xDEAD_BEEF;

/// `VirtualAlloc`'s Win32 x64 ABI, as the title's import declares it.
type VirtualAllocFn = unsafe extern "system" fn(*mut c_void, usize, u32, u32) -> *mut c_void;
/// `VirtualFree`'s Win32 x64 ABI; `i32` is the Win32 `BOOL`.
type VirtualFreeFn = unsafe extern "system" fn(*mut c_void, usize, u32) -> i32;
/// `VirtualProtect`'s Win32 x64 ABI; `i32` is the Win32 `BOOL`.
type VirtualProtectFn = unsafe extern "system" fn(*mut c_void, usize, u32, *mut u32) -> i32;

fn device() -> GpuDevice {
    create_device(TestAdapter::from_env().expect("EMAX_TEST_ADAPTER must be valid"))
        .expect("device creation must succeed")
}

/// The address the production rule table binds `kernelx!name` to.
fn import_entry(name: &str) -> *const () {
    match lookup("kernelx", ImportKey::Name(name)) {
        Some(source) => match source.rule {
            Rule::Hle(address) => address,
            other => panic!("kernelx!{name} must bind to own HLE, not {other:?}"),
        },
        None => panic!("kernelx!{name} must have a rule"),
    }
}

/// The copy check's pattern: byte `i` is `(i * 31 + 7) as u8`, distinct from the zero fill a fresh
/// allocation starts with.
fn pattern() -> Vec<u8> {
    (0..WINDOW_BYTES)
        .map(|index| (index * 31 + 7) as u8)
        .collect()
}

/// The copy's result and the last error it left, read back to back so no other call can overwrite
/// the calling thread's last-error value between them.
fn mutation(call: impl FnOnce() -> i32) -> (i32, WIN32_ERROR) {
    let result = call();
    // SAFETY: `GetLastError` only reads this thread's last-error value, which the call just set.
    (result, unsafe { GetLastError() })
}

/// An upload buffer of `bytes`, ready for the GPU to copy out. The caller keeps it alive until every
/// copy that names it has finished.
fn upload_of(dev: &GpuDevice, bytes: &[u8]) -> ID3D12Resource {
    let props = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_UPLOAD,
        CreationNodeMask: 1,
        VisibleNodeMask: 1,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: bytes.len() as u64,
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
    };
    let mut resource: Option<ID3D12Resource> = None;
    // SAFETY: the properties, description and out slot outlive the call, the device is live, and an
    // upload buffer passes no optimized clear value.
    unsafe {
        dev.device.CreateCommittedResource(
            &props,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            D3D12_RESOURCE_STATE_GENERIC_READ,
            None,
            &mut resource,
        )
    }
    .expect("a 64 KiB upload buffer must be created");
    let resource = resource.expect("a successful create reports a resource");

    let mut mapped = std::ptr::null_mut();
    // SAFETY: `mapped` is a valid out slot and subresource 0 of a buffer is its only subresource.
    unsafe { resource.Map(0, None, Some(&mut mapped)) }.expect("an upload buffer must map");
    // SAFETY: Map succeeded, so `mapped` points at `bytes.len()` writable bytes that stay mapped
    // until the Unmap below, and nothing else references them.
    unsafe { std::slice::from_raw_parts_mut(mapped.cast::<u8>(), bytes.len()) }
        .copy_from_slice(bytes);
    // SAFETY: the buffer is mapped (above) and the slice is not used past this point.
    unsafe { resource.Unmap(0, None) };
    resource
}

/// Waits for one empty submission to complete, which proves the completion thread finished a loop
/// iteration. A ticket is published inside an iteration *before* that iteration collects retirement,
/// so two sequential calls — the second submitted only after the first resolved — prove that an
/// iteration's collection has already run.
fn settle(spine: &Spine) {
    spine
        .submit(QueueKind::Compute, vec![Item::OnComplete(Box::new(|| {}))])
        .expect("an empty submission must be accepted")
        .wait(WAIT)
        .expect("an empty submission must complete");
}

/// Releases the fixture's held title fence when it drops, so a failed assertion cannot leave the
/// Direct queue blocked behind a wait nothing will signal while the spine's shutdown drains it. The
/// explicit release uses the same fence and value, so the guard's drop is a no-op after it.
struct ReleaseHoldOnDrop<'a> {
    spine: &'a Spine,
    hold: Option<TitleFence>,
}

impl<'a> ReleaseHoldOnDrop<'a> {
    fn new(spine: &'a Spine, hold: &TitleFence) -> Self {
        Self {
            spine,
            hold: Some(hold.clone()),
        }
    }

    /// The release submission, or `None` when the fence was already released or the spine refused
    /// the enqueue. A refused enqueue leaves the fence armed, so the guard can try again on drop.
    fn release(&mut self) -> Option<SubmissionTicket> {
        let hold = self.hold.as_ref()?.clone();
        let ticket = self
            .spine
            .submit(QueueKind::Compute, vec![Item::Signal(hold, SIGNAL)])
            .ok()?;
        self.hold = None;
        Some(ticket)
    }
}

impl Drop for ReleaseHoldOnDrop<'_> {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

#[test]
fn title_mutations_wait_for_window_retirement() {
    let dev = device();
    dev.clear_validation_messages()
        .expect("the info queue must be available");
    let spine = Spine::new(&dev, SpineConfig::default()).expect("the spine must start");

    // The three entry points the loader writes into a title's import table, taken by name from the
    // production rule table and checked against the forwards they must be.
    let alloc_entry = import_entry("VirtualAlloc");
    let free_entry = import_entry("VirtualFree");
    let protect_entry = import_entry("VirtualProtect");
    assert_eq!(
        alloc_entry,
        kernelx::VirtualAlloc as *const (),
        "the rule table must bind kernelx!VirtualAlloc to the production forward"
    );
    assert_eq!(
        free_entry,
        kernelx::VirtualFree as *const (),
        "the rule table must bind kernelx!VirtualFree to the production forward"
    );
    assert_eq!(
        protect_entry,
        kernelx::VirtualProtect as *const (),
        "the rule table must bind kernelx!VirtualProtect to the production forward"
    );
    // SAFETY: each raw address is the address of the `extern "system"` forward named by the
    // assertion just above, so the transmute keeps that function's exact Win32 x64 ABI.
    let virtual_alloc: VirtualAllocFn = unsafe { std::mem::transmute(alloc_entry) };
    // SAFETY: as above, for `VirtualFree`'s forward.
    let virtual_free: VirtualFreeFn = unsafe { std::mem::transmute(free_entry) };
    // SAFETY: as above, for `VirtualProtect`'s forward.
    let virtual_protect: VirtualProtectFn = unsafe { std::mem::transmute(protect_entry) };

    let provider: Arc<dyn TitleMemory> = kernelx::title_memory();
    assert!(
        Arc::ptr_eq(&provider, &kernelx::title_memory()),
        "the fixture must use the one process registry the bound entry points consult"
    );
    let table = WindowTable::new(&dev, provider.clone(), WindowPolicy::SHIPPING);

    // One whole private read-write allocation, made the way a title makes it.
    // SAFETY: the entry point is `VirtualAlloc`'s own address and ABI (proved above); a null address
    // lets Windows choose a fresh region, and the flags are the documented reserve-and-commit pair.
    let base = unsafe {
        virtual_alloc(
            std::ptr::null_mut(),
            WINDOW_BYTES,
            MEM_RESERVE.0 | MEM_COMMIT.0,
            PAGE_READWRITE.0,
        )
    };
    assert!(
        !base.is_null(),
        "the bound VirtualAlloc must reserve and commit the buffer"
    );
    let va = TitleVa::new(base as usize as u64);
    let id = table
        .open(va, WINDOW_BYTES as u64)
        .expect("a whole 64 KiB allocation must open a shipping window");

    let expected = pattern();
    let staging = upload_of(&dev, &expected);
    let job_staging = staging.clone();
    let recording = table
        .record_window(
            &spine,
            id,
            QueueKind::Direct,
            Box::new(move |list, buffer, _gpu_va| {
                // SAFETY: the list is recording, `buffer` is the window's live placed buffer, and
                // `job_staging` is a clone of the 64 KiB upload source the fixture retires against
                // the Direct submission as soon as it is accepted, so the source outlives the
                // queued copy even if a later assertion unwinds.
                unsafe { list.CopyBufferRegion(buffer, 0, &job_staging, 0, WINDOW_BYTES as u64) };
                Ok(())
            }),
        )
        .expect("the open window must admit a managed recording");

    // Armed before the first submission, so every later assertion runs with the guard already able to
    // release the fence: a panic in the close, settle or held-window block must not leave the Direct
    // queue parked behind an unsignalled wait for the spine's drain to time out.
    let hold = TitleFence::new(&dev).expect("the held title fence must be created");
    let sentinel = TitleFence::new(&dev).expect("the sentinel title fence must be created");
    let mut release = ReleaseHoldOnDrop::new(&spine, &hold);

    // Close the window while its recording is admitted but not yet submitted. Nothing has been
    // submitted, so close's own retirement is already due; two settles let the completion thread
    // collect that reference, and the admitted recording still keeps the window through its job and
    // allocator references.
    table.close(id, &spine);
    assert!(
        matches!(
            table.open(va, WINDOW_BYTES as u64),
            Err(GpuError::WindowOverlap { .. })
        ),
        "a closing window keeps its range reserved"
    );
    settle(&spine);
    settle(&spine);

    // No GPU work is queued yet: the remaining recording-owned references keep the range
    // registered, so an extra acquire succeeds, and every mutation the pin could refuse is refused
    // before Win32 sees it. A regression that dropped every recording-owned reference — the job's
    // and the allocator's — fails here, cleanly, before the fixture submits or releases anything.
    // This block proves only the pre-submission pin: the allocator hold across a blocked private
    // fence is proven by `managed_window_record_outlives_close` in `g1_windows.rs`, while the
    // submit and fence assertions below cover only the queue being held before that fence.
    let extra = provider
        .try_pin(va, WINDOW_BYTES as u64)
        .expect("the admitted recording must still hold its range against the provider");
    // SAFETY: `extra` is the range the successful call above armed, and this is its one release; no
    // GPU or CPU use of it was ever made — the fixture only asked whether the provider would pin —
    // so every use has finished, as the trait requires.
    unsafe { provider.unpin(&extra) };
    let unaligned = base.cast::<u8>().wrapping_add(1).cast::<c_void>();
    let mut old = SENTINEL_PROTECT;
    let (freed, error) = mutation(|| {
        // SAFETY: the entry point is the production `VirtualFree`; this names the fixture's live
        // allocation and must be refused by the pin before Win32 runs.
        unsafe { virtual_free(base, 0, MEM_RELEASE.0) }
    });
    assert_eq!(freed, 0, "a free under a held window must be refused");
    assert_eq!(error, ERROR_BUSY, "a refused free must leave ERROR_BUSY");
    let (decommitted, error) = mutation(|| {
        // SAFETY: the entry point is the production `VirtualFree`; this names one page of the
        // fixture's live allocation and must be refused by the pin before Win32 runs.
        unsafe {
            virtual_free(
                base.cast::<u8>().add(PAGE).cast::<c_void>(),
                PAGE,
                MEM_DECOMMIT.0,
            )
        }
    });
    assert_eq!(
        decommitted, 0,
        "a decommit under a held window must be refused"
    );
    assert_eq!(
        error, ERROR_BUSY,
        "a refused decommit must leave ERROR_BUSY"
    );
    let (protected, error) = mutation(|| {
        // SAFETY: the entry point is the production `VirtualProtect`; `old` is a valid out-parameter
        // and this names one page of the fixture's live allocation.
        unsafe { virtual_protect(unaligned, PAGE, PAGE_READONLY.0, &mut old) }
    });
    assert_eq!(
        protected, 0,
        "a reprotect under a held window must be refused"
    );
    assert_eq!(
        error, ERROR_BUSY,
        "a refused reprotect must leave ERROR_BUSY"
    );
    assert_eq!(
        old, SENTINEL_PROTECT,
        "a refused reprotect must preserve its output"
    );

    // Hold the Direct queue behind the admitted recording with its GPU-side wait queued before the
    // copy: the wait parks the queue before the lists, and the private fence (signalled after the
    // copy) cannot pass. The Compute signal is submitted afterwards on the same spine, so its
    // completion proves the submit worker reached and dispatched the held work — the wait is on the
    // Direct queue and the copy is queued behind it, still unrun. The recording's allocator hold
    // keeps the window, and with it the pin, for as long as the queue can reach its buffer; the
    // job's own reference covered only the recording itself.
    let direct = spine
        .submit(
            QueueKind::Direct,
            vec![
                Item::Wait(hold.clone(), SIGNAL),
                Item::Lists(vec![recording]),
            ],
        )
        .expect("the held window work must be accepted");

    // The upload source must outlive the queued copy even if a later assertion panics: the release
    // guard lets the Direct queue resume during unwinding. Retire it against the Direct submission
    // through the existing path, so it drops only after the queue passes that value; a fatal spine
    // keeps it conservatively. No other queue uses it.
    let mut staging_last_use = [0; 3];
    staging_last_use[QueueKind::Direct as usize] = direct.id().value;
    spine.retire(Box::new(staging), staging_last_use);

    let sentinel_ticket = spine
        .submit(
            QueueKind::Compute,
            vec![Item::Signal(sentinel.clone(), SIGNAL)],
        )
        .expect("the sentinel signal must be accepted");
    sentinel_ticket
        .wait(WAIT)
        .expect("the sentinel submission must complete");
    assert!(
        sentinel
            .wait(SIGNAL, WAIT)
            .expect("the sentinel fence must be readable"),
        "the sentinel must be signalled by the GPU"
    );
    assert_eq!(
        spine.completed()[QueueKind::Direct as usize],
        0,
        "the Direct queue must still be blocked behind the held title fence"
    );

    // The Direct wait is ahead of the copy, so the sentinel proves dispatch while the copy is still
    // parked. Re-run the bound mutation refusals now: a production pin released after dispatch would
    // let the idempotent reprotect succeed, and that assertion fails before any destructive call can
    // touch the queued copy's backing. The remaining refusals then prove the pin is still the one
    // refusing the title's mutations after dispatch.
    let mut post_old = SENTINEL_PROTECT;
    let (protected, error) = mutation(|| {
        // SAFETY: the entry point is the production `VirtualProtect`; `post_old` is a valid
        // out-parameter, and this names the fixture's live whole allocation with its current
        // protection, so a missing pin cannot damage the queued copy's backing.
        unsafe { virtual_protect(base, WINDOW_BYTES, PAGE_READWRITE.0, &mut post_old) }
    });
    assert_eq!(
        protected, 0,
        "an idempotent reprotect after dispatch must be refused by the live pin"
    );
    assert_eq!(
        error, ERROR_BUSY,
        "the live pin must refuse the idempotent reprotect with ERROR_BUSY"
    );
    assert_eq!(
        post_old, SENTINEL_PROTECT,
        "a refused post-dispatch reprotect must preserve its output"
    );
    let (freed, error) = mutation(|| {
        // SAFETY: the entry point is the production `VirtualFree`; this names the fixture's live
        // allocation and must be refused by the pin before Win32 runs.
        unsafe { virtual_free(base, 0, MEM_RELEASE.0) }
    });
    assert_eq!(
        freed, 0,
        "a free after dispatch must still be refused by the live pin"
    );
    assert_eq!(
        error, ERROR_BUSY,
        "a refused post-dispatch free must leave ERROR_BUSY"
    );
    let (decommitted, error) = mutation(|| {
        // SAFETY: the entry point is the production `VirtualFree`; this names one page of the
        // fixture's live allocation and must be refused by the pin before Win32 runs.
        unsafe {
            virtual_free(
                base.cast::<u8>().add(PAGE).cast::<c_void>(),
                PAGE,
                MEM_DECOMMIT.0,
            )
        }
    });
    assert_eq!(
        decommitted, 0,
        "a decommit after dispatch must still be refused by the live pin"
    );
    assert_eq!(
        error, ERROR_BUSY,
        "a refused post-dispatch decommit must leave ERROR_BUSY"
    );
    let mut changed_old = SENTINEL_PROTECT;
    let (protected, error) = mutation(|| {
        // SAFETY: the entry point is the production `VirtualProtect`; `changed_old` is a valid
        // out-parameter and this names one page of the fixture's live allocation.
        unsafe { virtual_protect(unaligned, PAGE, PAGE_READONLY.0, &mut changed_old) }
    });
    assert_eq!(
        protected, 0,
        "a reprotect after dispatch must still be refused by the live pin"
    );
    assert_eq!(
        error, ERROR_BUSY,
        "a refused post-dispatch reprotect must leave ERROR_BUSY"
    );
    assert_eq!(
        changed_old, SENTINEL_PROTECT,
        "a refused post-dispatch reprotect must preserve its output"
    );

    // Release the held fence: the Direct queue runs the queued copy, and retirement collects (drops)
    // the recording's allocator hold once its private fence passes.
    let released = release
        .release()
        .expect("the release signal must be accepted");
    direct.wait(WAIT).expect("the Direct ticket must complete");
    released
        .wait(WAIT)
        .expect("the release ticket must complete");
    // SAFETY: `va` is the fixture's live allocation, kept mapped until the free at the end, and the
    // Direct ticket has passed the fence that covers the GPU's copy into it.
    let copied = unsafe { std::slice::from_raw_parts(base.cast::<u8>(), WINDOW_BYTES) };
    assert_eq!(
        copied,
        &expected[..],
        "the bound allocation must hold the bytes the GPU copied"
    );

    // The ticket resolves before retirement collects the window, so the release is observed through
    // the mutation path: every failure must be the pin's `ERROR_BUSY`, never another error.
    let deadline = Instant::now() + WAIT;
    loop {
        let mut old = 0u32;
        let (protected, error) = mutation(|| {
            // SAFETY: the entry point is the production `VirtualProtect`; `old` is a valid
            // out-parameter and this names the fixture's whole live allocation.
            unsafe { virtual_protect(base, WINDOW_BYTES, PAGE_READONLY.0, &mut old) }
        });
        if protected != 0 {
            assert_eq!(
                old, PAGE_READWRITE.0,
                "the whole range must still have been read-write"
            );
            break;
        }
        assert_eq!(
            error, ERROR_BUSY,
            "only the live pin may refuse the reprotect, and it must refuse with ERROR_BUSY"
        );
        assert!(
            Instant::now() < deadline,
            "the window's pin must release after its queue passed the held value"
        );
        std::thread::sleep(Duration::from_millis(2));
    }

    // The retired range is the title's again: reprotect and free both succeed.
    let mut restored_old = 0u32;
    let (restored, _) = mutation(|| {
        // SAFETY: the entry point is the production `VirtualProtect`; `restored_old` is a valid
        // out-parameter and the range is the fixture's live allocation.
        unsafe { virtual_protect(base, WINDOW_BYTES, PAGE_READWRITE.0, &mut restored_old) }
    });
    assert_ne!(
        restored, 0,
        "the retirement must let the range be reprotected"
    );
    assert_eq!(
        restored_old, PAGE_READONLY.0,
        "the previous protection is reported"
    );
    let (freed, _) = mutation(|| {
        // SAFETY: the entry point is the production `VirtualFree`; this is the fixture's allocation,
        // unpinned after retirement, and this is its only release.
        unsafe { virtual_free(base, 0, MEM_RELEASE.0) }
    });
    assert_ne!(freed, 0, "the retirement must let the range be released");

    drop(release);
    drop(table);
    drop(spine);
    let errors = dev
        .validation_errors()
        .expect("the info queue must be available");
    assert!(errors.is_empty(), "validation errors: {errors:#?}");
}
