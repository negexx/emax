//! The `TitleMemory` test double: real allocations and the ranges they describe.

#![allow(clippy::expect_used)]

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
fn describe_reports_each_backing() {
    let memory = TestTitleMemory::new();

    let whole = memory.alloc_whole(MIB).expect("a whole allocation");
    assert_eq!(
        memory.describe(whole, MIB),
        Some(TitleRange {
            va: whole,
            len: MIB,
            backing: Backing::WholeAllocation,
        })
    );

    let (_, part) = memory
        .alloc_with_part(4 * MIB, MIB, MIB)
        .expect("an allocation with a private part");
    assert_eq!(
        memory.describe(part, MIB),
        Some(TitleRange {
            va: part,
            len: MIB,
            backing: Backing::PrivatePart,
        })
    );

    let view = memory.alloc_section(MIB, true).expect("a section view");
    match memory.describe(view, MIB) {
        Some(TitleRange {
            va,
            len,
            backing: Backing::SectionView { offset, .. },
        }) => assert_eq!((va, len, offset), (view, MIB, 0)),
        other => panic!("the title view must describe as a section view: {other:?}"),
    }
}

#[test]
fn describe_refuses_what_is_not_one_range() {
    let memory = TestTitleMemory::new();
    let whole = memory.alloc_whole(MIB).expect("a whole allocation");

    assert_eq!(memory.describe(0, 4096), None, "an unknown va");
    assert_eq!(
        memory.describe(whole, MIB + 4096),
        None,
        "a length past the allocation's end"
    );
    assert_eq!(memory.describe(whole, 0), None, "a zero length");
}

#[test]
fn pinned_and_unpinned_are_recorded_in_order() {
    let memory = TestTitleMemory::new();
    let whole = memory.alloc_whole(MIB).expect("a whole allocation");
    let range = memory.describe(whole, MIB).expect("a whole allocation");

    memory.pinned(&range);
    memory.unpinned(&range);

    assert_eq!(
        memory.events(),
        vec![(Event::Pinned, whole), (Event::Unpinned, whole)]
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
    unsafe { std::ptr::write_volatile(view as usize as *mut u8, 0x5A) };
    // SAFETY: as above; the same byte is read back through the same live view.
    assert_eq!(
        unsafe { std::ptr::read_volatile(view as usize as *const u8) },
        0x5A
    );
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
