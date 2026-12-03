//! The `TitleMemory` test double: real allocations and the ranges they acquire.

#![allow(clippy::expect_used)]

#[cfg(not(debug_assertions))]
use std::sync::atomic::Ordering;
use std::sync::{Arc, Barrier, Mutex, mpsc};
use std::time::Duration;

use emax_core::TitleVa;
use emax_gpu::GpuError;
use emax_gpu::memory::{Backing, Event, TestTitleMemory, TitleMemory, TitleRange};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::GetCurrentProcess;

const MIB: u64 = 1 << 20;

/// This process's own commit charge (`PagefileUsage`). A refused allocation must not move it.
fn process_commit() -> u64 {
    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: `counters` is a valid out slot whose `cb` is its size, and `GetCurrentProcess`
    // returns this process's pseudo-handle; the call only reads the process's counters.
    unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) }
        .expect("the process memory counters must be available");
    counters.PagefileUsage as u64
}

#[test]
fn try_pin_reports_each_backing() {
    let memory = TestTitleMemory::new();

    let whole = memory.alloc_whole(MIB).expect("a whole allocation");
    let range = memory
        .try_pin(whole, MIB)
        .expect("a whole allocation must pin");
    assert_eq!(
        range,
        TitleRange {
            va: whole,
            len: MIB,
            backing: Backing::WholeAllocation,
        }
    );
    // SAFETY: `range` is the acquire above, it is released here once, and nothing uses the
    // range afterwards.
    unsafe { memory.unpin(&range) };

    let (_, part) = memory
        .alloc_with_part(4 * MIB, MIB, MIB)
        .expect("an allocation with a private part");
    let range = memory.try_pin(part, MIB).expect("a private part must pin");
    assert_eq!(
        range,
        TitleRange {
            va: part,
            len: MIB,
            backing: Backing::PrivatePart,
        }
    );
    // SAFETY: `range` is the acquire above, released here once, with no later use.
    unsafe { memory.unpin(&range) };

    let view = memory.alloc_section(MIB, true).expect("a section view");
    let range = memory.try_pin(view, MIB).expect("a section view must pin");
    assert_eq!(
        range,
        TitleRange {
            va: view,
            len: MIB,
            backing: Backing::SectionView {
                section: memory
                    .section_handle(view)
                    .expect("the fixture's section handle"),
                offset: 0,
            },
        }
    );
    // SAFETY: `range` is the acquire above, released here once, with no later use.
    unsafe { memory.unpin(&range) };
}

#[test]
fn try_pin_refuses_what_is_not_one_range() {
    let memory = TestTitleMemory::new();
    let whole = memory.alloc_whole(MIB).expect("a whole allocation");

    assert_eq!(memory.try_pin(TitleVa::new(0), 4096), None, "an unknown va");
    assert_eq!(
        memory.try_pin(whole, MIB + 4096),
        None,
        "a length past the allocation's end"
    );
    assert_eq!(memory.try_pin(whole, 0), None, "a zero length");
    assert!(
        memory.events().is_empty(),
        "a refused acquire must record nothing: {:?}",
        memory.events()
    );
    assert_eq!(
        memory.pinned_len(),
        0,
        "a refused acquire must hold nothing"
    );
}

#[test]
fn an_acquire_and_its_release_are_recorded_in_order() {
    let memory = TestTitleMemory::new();
    let whole = memory.alloc_whole(MIB).expect("a whole allocation");
    let range = memory.try_pin(whole, MIB).expect("a whole allocation");

    // SAFETY: `range` is the acquire above and this is its one release.
    unsafe { memory.unpin(&range) };

    assert_eq!(
        memory.events(),
        vec![(Event::Pinned, whole), (Event::Unpinned, whole)]
    );
    assert_eq!(memory.pinned_len(), 0);
}

#[test]
fn a_pinned_section_keeps_its_handle_and_checked_view() {
    let memory = TestTitleMemory::new();
    let view = memory.alloc_section(2 * MIB, true).expect("a section view");
    let handle = memory
        .section_handle(view)
        .expect("the fixture's section handle");
    let second = TitleVa::new(view.get() + MIB);

    assert_eq!(
        memory.try_pin(second, 2 * MIB),
        None,
        "a view that would run past the section's end must not pin"
    );
    let range = memory
        .try_pin(second, MIB)
        .expect("the section's second half must pin");
    match &range.backing {
        Backing::SectionView { section, offset } => {
            assert_eq!(
                *section, handle,
                "the pin must hold the section's own handle"
            );
            assert_eq!(*offset, MIB, "the pin must carry the checked view offset");
        }
        other => panic!("the second half must describe as a section view: {other:?}"),
    }

    // SAFETY: `second` lies inside the view `alloc_section` mapped and keeps mapped until the
    // pin is released, so writing one byte through it is in bounds.
    unsafe { std::ptr::write_volatile(second.get() as usize as *mut u8, 0x5A) };
    assert!(
        !memory.close_section(view),
        "a pinned section's handle must stay open until the pin is released"
    );

    // SAFETY: `range` is the acquire above and this is its one release.
    unsafe { memory.unpin(&range) };
    let released_byte = {
        // SAFETY: the same byte through the same live view, which the release left mapped.
        unsafe { std::ptr::read_volatile(second.get() as usize as *const u8) }
    };
    assert_eq!(
        released_byte, 0x5A,
        "the pin must keep the section's pages valid through its release"
    );
    assert!(
        memory.close_section(view),
        "the release must let the title close the section"
    );
    assert!(memory.section_handle(view).is_none());
}

#[test]
fn a_pinned_part_keeps_its_containing_allocation_alive() {
    let memory = TestTitleMemory::new();
    let (base, part) = memory
        .alloc_with_part(2 * MIB, MIB, MIB)
        .expect("an allocation with a private part");
    let range = memory
        .try_pin(part, MIB)
        .expect("the private part must pin");

    assert!(
        !memory.free_private(base),
        "freeing the allocation under a pinned part must be refused"
    );

    // SAFETY: `range` is the acquire above and this is its one release.
    unsafe { memory.unpin(&range) };
    assert!(
        memory.free_private(base),
        "the release must let the title free the allocation"
    );
}

/// A [`TitleMemory`] that parks a `try_pin` before it delegates, so the test can make the
/// title's mutation land in the window between the acquisition arriving and taking the range.
struct ParkingMemory {
    inner: Arc<TestTitleMemory>,
    entered: mpsc::Sender<()>,
    proceed: Mutex<mpsc::Receiver<()>>,
}

// SAFETY: the wrapper only delays the delegate call; the acquire and its one release are the
// double's own, under the double's lock, so it keeps the double's contract.
unsafe impl TitleMemory for ParkingMemory {
    fn try_pin(&self, va: TitleVa, len: u64) -> Option<TitleRange> {
        let _ = self.entered.send(());
        match self.proceed.lock() {
            Ok(proceed) => {
                let _ = proceed.recv_timeout(Duration::from_secs(10));
            }
            Err(poisoned) => {
                let _ = poisoned.into_inner().recv_timeout(Duration::from_secs(10));
            }
        }
        self.inner.try_pin(va, len)
    }

    unsafe fn unpin(&self, range: &TitleRange) {
        // SAFETY: `range` came from this wrapper's `try_pin`, which delegates to `inner`, and
        // this is its one release; the wrapper adds no other acquire or release.
        unsafe { self.inner.unpin(range) };
    }
}

#[test]
fn pin_linearizes_against_range_mutation() {
    // The acquisition reaches the range first: the mutation must lose and wait for the release.
    let memory = TestTitleMemory::new();
    let whole = memory.alloc_whole(MIB).expect("a whole allocation");
    let pin = memory
        .try_pin(whole, MIB)
        .expect("the acquisition must take a live range");
    let start = Barrier::new(2);
    let mutated = std::thread::scope(|scope| {
        let mutation = scope.spawn(|| {
            start.wait();
            memory.free_whole(whole)
        });
        start.wait();
        mutation.join().expect("the mutation must not panic")
    });
    assert!(
        !mutated,
        "a mutation must not take a range an acquisition holds"
    );
    assert_eq!(
        memory.pinned_len(),
        1,
        "the acquisition must still hold the range"
    );
    // SAFETY: `pin` is the acquire above and this is its one release.
    unsafe { memory.unpin(&pin) };
    assert!(
        memory.free_whole(whole),
        "the release must let the mutation win"
    );

    // The mutation reaches the range first: the acquisition must lose cleanly.
    let memory = Arc::new(TestTitleMemory::new());
    let whole = memory.alloc_whole(MIB).expect("a whole allocation");
    let (entered, entered_rx) = mpsc::channel();
    let (proceed, proceed_rx) = mpsc::channel();
    let parking = Arc::new(ParkingMemory {
        inner: memory.clone(),
        entered,
        proceed: Mutex::new(proceed_rx),
    });
    let refused = std::thread::scope(|scope| {
        let acquisition = {
            let parking = Arc::clone(&parking);
            scope.spawn(move || parking.try_pin(whole, MIB))
        };
        entered_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the acquisition must arrive at the range");
        assert!(
            memory.free_whole(whole),
            "the mutation must take the live range first"
        );
        proceed
            .send(())
            .expect("the acquisition must still be waiting");
        acquisition.join().expect("the acquisition must not panic")
    });
    assert!(refused.is_none(), "a freed range must not pin");
    assert_eq!(
        memory.pinned_len(),
        0,
        "a refused acquisition holds nothing"
    );
    assert!(
        memory.events().is_empty(),
        "a refused acquisition records nothing: {:?}",
        memory.events()
    );
}

#[test]
fn a_reserved_section_commits_its_view() {
    let memory = TestTitleMemory::new();
    let view = memory
        .alloc_section(MIB, false)
        .expect("a reserved section view");

    // SAFETY: `view` is the base of the view mapped and committed by `alloc_section`, which
    // stays mapped until `memory` drops; writing one byte proves the SEC_RESERVE path
    // committed the page instead of leaving it reserved.
    unsafe { std::ptr::write_volatile(view.get() as usize as *mut u8, 0x5A) };
    let read_back = {
        // SAFETY: as above; the same byte is read back through the same live view.
        unsafe { std::ptr::read_volatile(view.get() as usize as *const u8) }
    };
    assert_eq!(read_back, 0x5A);
}

#[test]
fn allocations_refuse_without_headroom_and_commit_nothing() {
    let memory = TestTitleMemory::new();
    let before = process_commit();

    memory.set_headroom_override(Some(0));
    for (what, result) in [
        ("a whole allocation", memory.alloc_whole(MIB).map(|_| ())),
        (
            "a part",
            memory.alloc_with_part(2 * MIB, 0, MIB).map(|_| ()),
        ),
        ("a section", memory.alloc_section(MIB, true).map(|_| ())),
    ] {
        match result {
            Err(GpuError::CommitHeadroom { available: 0, .. }) => {}
            other => panic!("{what} without headroom must be refused: {other:?}"),
        }
    }

    let after = process_commit();
    assert!(
        after.saturating_sub(before) < 16 * MIB,
        "a refused allocation must commit nothing: {before} -> {after}"
    );

    memory.set_headroom_override(None);
    memory
        .alloc_whole(MIB)
        .expect("the override must restore the system's headroom");
}

/// In a release build the double must leak, not free, an allocation a live pin still names:
/// freeing it would end the range under the pin. The probe makes the leak observable without
/// touching the freed memory.
#[cfg(not(debug_assertions))]
#[test]
fn drop_leaks_instead_of_freeing_a_pinned_range_in_release() {
    let memory = TestTitleMemory::new();
    let whole = memory.alloc_whole(MIB).expect("a whole allocation");
    let range = memory
        .try_pin(whole, MIB)
        .expect("the allocated range must pin");
    let probe = memory.leak_probe_for_test();

    // Deliberately break the trait contract: drop the provider while the pin is still out. The
    // drop must leak its state; the range is then meaningless and is never used or released.
    drop(memory);
    assert_eq!(
        probe.load(Ordering::SeqCst),
        1,
        "the drop must leak a range a live pin still names"
    );
    drop(range);
}
