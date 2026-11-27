//! The `TitleMemory` test double: real allocations and the ranges they describe.

use emax_gpu::memory::{Backing, Event, TestTitleMemory, TitleMemory, TitleRange};

const MIB: u64 = 1 << 20;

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
