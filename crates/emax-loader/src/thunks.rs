//! The executable page of per-import thunks, and the one routine every thunk jumps to.
//!
//! A stub or trap import cannot be bound to a plain address: each import needs its own entry point so the common
//! handler can say *which* import was called. Each thunk is 18 bytes of machine code:
//!
//! ```text
//! 41 BA <index: u32>   mov  r10d, index
//! 48 B8 <common: u64>  mov  rax, emax_thunk_common
//! FF E0                jmp  rax
//! ```
//!
//! `emax_thunk_common` (below, in assembly) copies the index into `ecx` and calls `emax_thunk_dispatch` with the
//! Windows x64 stack shape: the thunk was entered by the title's `call`, so `rsp ≡ 8 (mod 16)`; `sub rsp, 40` leaves
//! 32 bytes of shadow space plus the 8 bytes that restore 16-byte alignment before the nested `call`, and the title's
//! stack arguments sit above the return address, untouched.
//!
//! Registers: the thunks and `emax_thunk_common` read and write only volatile registers (`rax`, `rcx`, `r10`), which
//! the ABI lets any callee clobber, and never touch a nonvolatile register (`rbx`, `rbp`, `rdi`, `rsi`, `r12`–`r15`)
//! or `rsp` beyond the balanced `sub`/`add`. `r10` survives the `mov ecx, r10d` because the only instructions between
//! `mov r10d, index` and that move are `mov rax, imm64` and `jmp rax`, neither of which writes `r10`, and the copy
//! happens before `emax_thunk_dispatch` (Rust code) is free to reuse it.
//!
//! The page is one `VirtualAlloc` reservation, filled read-write and then flipped to `PAGE_EXECUTE_READ`. A1 never
//! frees it: the host's process ends with the title.
//!
//! Dispatch goes through one process-global, append-only table: a thunk carries only its index, so the index has to
//! name something global. Production builds it once (`bind_imports` is called once per host), but building a second
//! page — as the unit tests do — only appends to the table, so a page can never be made to dispatch through another
//! page's entries.

use std::sync::{Mutex, PoisonError};

use windows::Win32::Foundation::{
    ERROR_ARITHMETIC_OVERFLOW, ERROR_NOT_ENOUGH_MEMORY, GetLastError,
};
use windows::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows::Win32::System::Memory::{
    MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_PROTECTION_FLAGS, PAGE_READWRITE,
    VirtualAlloc, VirtualProtect,
};
use windows::Win32::System::Threading::{ExitProcess, GetCurrentProcess};

use crate::ExitCode;
use crate::error::BindError;
use crate::events::{Event, EventSink};

/// Bytes one thunk occupies: `mov r10d, imm32` (6) + `mov rax, imm64` (10) + `jmp rax` (2).
const THUNK_LEN: usize = 18;
/// `VirtualAlloc` rounds a reservation up to this, so a page always holds at least a few hundred thunks.
const PAGE_LEN: usize = 0x1000;

// The common routine, entered by every thunk with the index in r10d. It runs on the title's stack, so it must leave
// no trace: 32 bytes of shadow space for the nested call plus 8 to realign rsp, and only volatile registers.
core::arch::global_asm!(
    r#"
    .globl emax_thunk_common
    .p2align 4
emax_thunk_common:
    sub rsp, 40
    mov ecx, r10d
    call emax_thunk_dispatch
    add rsp, 40
    ret
    "#
);

unsafe extern "C" {
    /// Defined by the `global_asm!` above; every thunk jumps here with its index in `r10d`.
    fn emax_thunk_common();
}

/// What a thunk does when the title calls it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    /// Report the call and return `ret`.
    Stub { ret: u64 },
    /// Report the call and end the process with [`ExitCode::UnresolvedImport`].
    Trap,
}

/// One entry of the dispatch table: which import a thunk stands for, what it does, and where its call is reported.
struct DispatchEntry {
    dll: String,
    import: String,
    action: Action,
    sink: &'static dyn EventSink,
}

/// Every thunk of the process, by index. Append-only: an index never changes meaning, so a page built earlier keeps
/// dispatching to its own entries after another page is built.
static DISPATCH: Mutex<Vec<DispatchEntry>> = Mutex::new(Vec::new());

/// A committed, executable page of thunks, one per stub or trap import. A1 never frees it.
#[derive(Debug)]
pub struct ThunkPage {
    base: *mut u8,
    /// Bytes of thunks written, `0` when the page holds none.
    len: usize,
}

impl ThunkPage {
    /// The address of this page's thunk `index`, which the binder writes into that import's address table slot.
    ///
    /// # Panics
    /// When `index` names a thunk the page does not hold; the binder derives the index from the page's own entries.
    pub(crate) fn thunk_address(&self, index: usize) -> *const u8 {
        assert!(
            index * THUNK_LEN < self.len,
            "thunk index {index} is inside the page"
        );
        // SAFETY: the assertion holds `index * THUNK_LEN` below `len`, which counts bytes written to a committed
        // allocation at least that long, so the addition cannot leave it.
        unsafe { self.base.add(index * THUNK_LEN) }
    }

    /// How many thunks the page holds.
    pub fn thunk_count(&self) -> usize {
        self.len / THUNK_LEN
    }
}

/// Builds a page holding one thunk per entry, in order, and registers the entries for dispatch.
pub(crate) fn build_page(
    entries: Vec<ThunkInput>,
    sink: &'static dyn EventSink,
) -> Result<ThunkPage, BindError> {
    if entries.is_empty() {
        return Ok(ThunkPage {
            base: std::ptr::null_mut(),
            len: 0,
        });
    }
    let len = entries.len() * THUNK_LEN;
    if len > PAGE_LEN {
        // A1 binds a handful of imports; a page smaller than the plan is a self-check, not a limit worth a variant.
        return Err(BindError::ThunkPage(ERROR_NOT_ENOUGH_MEMORY.0 as i32));
    }

    // The index base is claimed under the table lock; a claim that could not be numbered is refused before anything is
    // allocated, so no error path below leaks a page.
    let mut dispatch = DISPATCH.lock().unwrap_or_else(PoisonError::into_inner);
    let first = dispatch.len();
    let Some(end) = first.checked_add(entries.len()) else {
        return Err(BindError::ThunkPage(ERROR_ARITHMETIC_OVERFLOW.0 as i32));
    };
    if u32::try_from(end).is_err() {
        return Err(BindError::ThunkPage(ERROR_ARITHMETIC_OVERFLOW.0 as i32));
    }

    // SAFETY: a null address lets Windows choose; the whole page is reserved and committed read-write, and the
    // protection is one of the documented flag combinations. A null return is the failure case.
    let base = unsafe { VirtualAlloc(None, PAGE_LEN, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
    if base.is_null() {
        return Err(BindError::ThunkPage(last_error()));
    }
    let base = base.cast::<u8>();

    let common = emax_thunk_common as unsafe extern "C" fn() as *const () as u64;
    for (offset, entry) in entries.into_iter().enumerate() {
        let index = (first + offset) as u32;
        let mut code = [0u8; THUNK_LEN];
        code[0..2].copy_from_slice(&[0x41, 0xBA]);
        code[2..6].copy_from_slice(&index.to_le_bytes());
        code[6..8].copy_from_slice(&[0x48, 0xB8]);
        code[8..16].copy_from_slice(&common.to_le_bytes());
        code[16..18].copy_from_slice(&[0xFF, 0xE0]);
        // SAFETY: `offset` thunks plus `THUNK_LEN` bytes lie inside the page committed above, and the page is
        // read-write and owned by this call, so nothing can execute or observe a half-written thunk.
        unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr(), base.add(offset * THUNK_LEN), THUNK_LEN)
        };
        dispatch.push(DispatchEntry {
            dll: entry.dll,
            import: entry.import,
            action: entry.action,
            sink,
        });
    }
    drop(dispatch);

    let mut previous = PAGE_PROTECTION_FLAGS(0);
    // SAFETY: `base` is the page just committed and owned by this call; `PAGE_EXECUTE_READ` is valid for it and
    // `previous` is a valid out slot.
    let protected =
        unsafe { VirtualProtect(base.cast(), PAGE_LEN, PAGE_EXECUTE_READ, &mut previous) };
    if protected.is_err() {
        return Err(BindError::ThunkPage(last_error()));
    }
    // SAFETY: the range is inside the page just written; `GetCurrentProcess`'s pseudo-handle is always valid.
    let flushed = unsafe { FlushInstructionCache(GetCurrentProcess(), Some(base.cast()), len) };
    if flushed.is_err() {
        return Err(BindError::ThunkPage(last_error()));
    }

    Ok(ThunkPage { base, len })
}

/// What a thunk calls: looks up its entry and either reports-and-returns or reports-and-exits.
///
/// Called only from `emax_thunk_common`, on a title thread, with an index this crate wrote into the thunk. The table
/// lock is held across the report because the entry's names are borrowed from it; A1 calls stubs a handful of times
/// per run, so the lock costs nothing measurable.
#[unsafe(no_mangle)]
extern "system" fn emax_thunk_dispatch(index: u32) -> u64 {
    let dispatch = DISPATCH.lock().unwrap_or_else(PoisonError::into_inner);
    let entry = match dispatch.get(index as usize) {
        Some(entry) => entry,
        // Unreachable by construction: the index came from a thunk built against this table. End the process loudly
        // rather than return a value the title would mistake for a result.
        None => exit_unresolved(),
    };
    match entry.action {
        Action::Stub { ret } => {
            entry.sink.emit(&Event::StubCalled {
                dll: entry.dll.clone(),
                import: entry.import.clone(),
            });
            ret
        }
        Action::Trap => {
            entry.sink.emit(&Event::Trap {
                dll: entry.dll.clone(),
                import: entry.import.clone(),
            });
            exit_unresolved()
        }
    }
}

/// Ends the process with the reserved code for an unresolved import, so the launcher sees why the title died.
fn exit_unresolved() -> ! {
    // SAFETY: ExitProcess accepts any code and does not return; it terminates every thread of this process, which is
    // what a trap means (the title cannot be allowed to continue past a call no rule answers).
    unsafe { ExitProcess(ExitCode::UnresolvedImport as u32) }
}

/// The Win32 error code of the last failed call on this thread.
fn last_error() -> i32 {
    // SAFETY: GetLastError only reads the calling thread's last-error value.
    unsafe { GetLastError() }.0 as i32
}

/// One thunk to build: the import it stands for and what it does.
#[derive(Debug)]
pub(crate) struct ThunkInput {
    pub(crate) dll: String,
    pub(crate) import: String,
    pub(crate) action: Action,
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::events::test_support::RecordingSink;

    /// `E_NOTIMPL`: the value a stub reports when it is called.
    const E_NOTIMPL: u64 = 0x8000_4001;

    fn sink() -> &'static RecordingSink {
        Box::leak(Box::new(RecordingSink::new()))
    }

    fn stub_page(sink: &'static RecordingSink, ret: u64) -> ThunkPage {
        build_page(
            vec![ThunkInput {
                dll: "xgameruntime.dll".to_owned(),
                import: "XGameRuntimeInitialize".to_owned(),
                action: Action::Stub { ret },
            }],
            sink,
        )
        .expect("a one-entry thunk page is built")
    }

    #[test]
    fn a_stub_thunk_returns_its_value_and_reports_the_call() {
        let sink = sink();
        let page = stub_page(sink, E_NOTIMPL);

        // SAFETY: the page is executable once `build_page` returns; a thunk is an `extern "system"` entry point that
        // takes the title's argument registers (none here) and returns its stub's value in `rax`, a `u64`.
        let thunk: extern "system" fn() -> u64 =
            unsafe { std::mem::transmute(page.thunk_address(0)) };

        assert_eq!(thunk(), E_NOTIMPL);
        assert_eq!(
            sink.events(),
            [Event::StubCalled {
                dll: "xgameruntime.dll".to_owned(),
                import: "XGameRuntimeInitialize".to_owned(),
            }]
        );
    }

    #[test]
    fn a_thunk_leaves_the_callers_stack_and_arguments_alone() {
        let sink = sink();
        let page = stub_page(sink, 0x1234_5678);

        // SAFETY: as `a_stub_thunk_returns_its_value_and_reports_the_call`. Six integer arguments put four in
        // registers and two on the caller's stack: the common routine's frame goes below them, so the return must
        // leave both the caller's frame bookkeeping and the stack arguments intact.
        let thunk: extern "system" fn(u64, u64, u64, u64, u64, u64) -> u64 =
            unsafe { std::mem::transmute(page.thunk_address(0)) };

        let sentinel = 0xAAAA_BBBB_CCCC_DDDDu64;
        let result = thunk(sentinel, 2, 3, 4, 5, 6);

        assert_eq!(result, 0x1234_5678);
        assert_eq!(sentinel, 0xAAAA_BBBB_CCCC_DDDD);
        assert_eq!(sink.events().len(), 1);
    }

    #[test]
    fn a_second_page_dispatches_to_its_own_entries() {
        let first_sink = sink();
        let second_sink = sink();
        let first = build_page(
            vec![ThunkInput {
                dll: "a.dll".to_owned(),
                import: "First".to_owned(),
                action: Action::Stub { ret: 1 },
            }],
            first_sink,
        )
        .expect("the first page is built");
        let second = build_page(
            vec![ThunkInput {
                dll: "b.dll".to_owned(),
                import: "Second".to_owned(),
                action: Action::Stub { ret: 2 },
            }],
            second_sink,
        )
        .expect("the second page is built");

        // SAFETY: both pages are executable and hold one thunk each; the stub's return value crosses in `rax`.
        let first_thunk: extern "system" fn() -> u64 =
            unsafe { std::mem::transmute(first.thunk_address(0)) };
        // SAFETY: as above, for the second page's thunk.
        let second_thunk: extern "system" fn() -> u64 =
            unsafe { std::mem::transmute(second.thunk_address(0)) };

        assert_eq!(first_thunk(), 1);
        assert_eq!(second_thunk(), 2);
        assert_eq!(first_sink.events().len(), 1, "the first sink saw one call");
        assert_eq!(
            second_sink.events().len(),
            1,
            "the second sink saw one call"
        );
    }
}
