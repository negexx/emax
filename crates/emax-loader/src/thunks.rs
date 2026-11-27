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
//! Dispatch reads one process-global table, which [`build_page`] fills before the page's protection is flipped to
//! executable: a thunk carries only its index, so the index has to name something global, and nothing can call a
//! thunk before that flip (the slots that point into the page are written only after `build_page` returns).
//!
//! The table is a fixed array of `OnceLock` slots: claiming a run of slots takes a lock, but only while a page is
//! being built, and `emax_thunk_dispatch`'s read path is one atomic load per slot and takes no lock at all. A page
//! built later simply claims slots after the earlier ones, so a second page in one process still dispatches to its own
//! entries; only running out of slots is an error ([`BindError::ThunkTableFull`]), which A1's handful of imports never
//! approaches.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Mutex, OnceLock, PoisonError};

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
use crate::events::{Event, EventSink, StdoutSink, TRAP_PANIC, TRAP_UNRESOLVED, flush_stdout};

/// Bytes one thunk occupies: `mov r10d, imm32` (6) + `mov rax, imm64` (10) + `jmp rax` (2).
const THUNK_LEN: usize = 18;
/// `VirtualAlloc` rounds a reservation up to this, so a page always holds at least a few hundred thunks.
const PAGE_LEN: usize = 0x1000;
/// Dispatch slots the process can ever have. A1 binds a handful of imports; this is the size that makes the table a
/// fixed static (so its read path is lock-free) while leaving room for a later page or a much larger title.
pub(crate) const MAX_THUNKS: usize = 4096;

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

/// One thunk to build: the import it stands for, what it does, and where its call is reported.
pub(crate) struct ThunkInput {
    pub(crate) dll: String,
    pub(crate) import: String,
    pub(crate) action: Action,
    pub(crate) sink: &'static dyn EventSink,
}

/// One entry of the frozen dispatch table.
struct DispatchEntry {
    dll: String,
    import: String,
    action: Action,
    sink: &'static dyn EventSink,
}

/// Every thunk of the process, by index: each slot is written once, before the thunk that names it can execute.
/// `OnceLock::get` after `set` is a single atomic load, so `emax_thunk_dispatch` takes no lock.
static DISPATCH: [OnceLock<DispatchEntry>; MAX_THUNKS] = [const { OnceLock::new() }; MAX_THUNKS];

/// The first slot no page has claimed. Taken while a page is built (setup only), never on the call path.
static NEXT_SLOT: Mutex<usize> = Mutex::new(0);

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

/// Builds a page holding one thunk per entry, in order, and claims their dispatch slots.
///
/// The slots are written before the page becomes executable, and each is written once; a later page claims slots after
/// them, so a page always dispatches to its own entries.
pub(crate) fn build_page(entries: Vec<ThunkInput>) -> Result<ThunkPage, BindError> {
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

    // Claiming the run takes the slot lock, which is setup work; the call path never takes it.
    let mut next = NEXT_SLOT.lock().unwrap_or_else(PoisonError::into_inner);
    let first = *next;
    let Some(end) = first.checked_add(entries.len()) else {
        return Err(BindError::ThunkPage(ERROR_ARITHMETIC_OVERFLOW.0 as i32));
    };
    if end > MAX_THUNKS {
        return Err(BindError::ThunkTableFull);
    }
    *next = end;

    // SAFETY: a null address lets Windows choose; the whole page is reserved and committed read-write, and the
    // protection is one of the documented flag combinations. A null return is the failure case.
    let base = unsafe { VirtualAlloc(None, PAGE_LEN, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
    if base.is_null() {
        return Err(BindError::ThunkPage(last_error()));
    }
    let base = base.cast::<u8>();

    let common = emax_thunk_common as unsafe extern "C" fn() as *const () as u64;
    for (offset, entry) in entries.into_iter().enumerate() {
        let index = first + offset;
        let mut code = [0u8; THUNK_LEN];
        code[0..2].copy_from_slice(&[0x41, 0xBA]);
        code[2..6].copy_from_slice(&(index as u32).to_le_bytes());
        code[6..8].copy_from_slice(&[0x48, 0xB8]);
        code[8..16].copy_from_slice(&common.to_le_bytes());
        code[16..18].copy_from_slice(&[0xFF, 0xE0]);
        // SAFETY: `offset` thunks plus `THUNK_LEN` bytes lie inside the page committed above, and the page is
        // read-write and owned by this call, so nothing can execute or observe a half-written thunk.
        unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr(), base.add(offset * THUNK_LEN), THUNK_LEN)
        };
        // The slot was claimed above and has never been set; a page's entries are its own run.
        let _ = DISPATCH[index].set(DispatchEntry {
            dll: entry.dll,
            import: entry.import,
            action: entry.action,
            sink: entry.sink,
        });
    }
    drop(next);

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

/// What a thunk calls: looks up its frozen entry and either reports-and-returns, reports-and-exits, or reports a panic
/// and exits with [`ExitCode::LoaderFailed`].
///
/// Called only from `emax_thunk_common`, on a title thread, with an index this crate wrote into the thunk. The read
/// path is one `OnceLock::get` (an atomic load) plus a slice index: no lock is taken.
///
/// The body is wrapped in `catch_unwind`. A panic cannot cross an `extern "system"` frame anyway — since Rust 1.81
/// that aborts the process — so the catch is not what prevents undefined behaviour; it exists to keep the diagnostic,
/// turning an abort with no event stream into a `trap` line with `reason: panic` and the reserved loader exit code.
/// `AssertUnwindSafe` is sound here because dispatch only reads: the table is frozen before any thunk can run and a
/// call mutates nothing in it, so a panic that unwinds through the read leaves no invariant broken. A sink whose own
/// state a panic left inconsistent is not this crate's to repair, and the process is about to end.
#[unsafe(no_mangle)]
extern "system" fn emax_thunk_dispatch(index: u32) -> u64 {
    match catch_unwind(AssertUnwindSafe(|| dispatch(index))) {
        Ok(value) => value,
        Err(_payload) => {
            // The payload's message is not repeated here: the default panic hook has already written it to stderr, and
            // this crate does not print. What the launcher needs is the import, the reason and the exit code.
            report_panic(index);
            exit_failed()
        }
    }
}

/// The dispatch proper, separated so `catch_unwind` wraps all of it.
fn dispatch(index: u32) -> u64 {
    let Some(entry) = DISPATCH.get(index as usize).and_then(OnceLock::get) else {
        // Unreachable by construction: the index came from a thunk whose slot was set before the page became
        // executable. End the process loudly rather than return a value the title would mistake for a result.
        flush_stdout();
        exit_unresolved()
    };
    match entry.action {
        Action::Stub { ret } => {
            // `clone` is `Event`'s shape: its `dll`/`import` fields own their `String`s. The table is reached from a
            // `&'static` `OnceLock`, so this copies two short names; it is not a borrow workaround and no lock is
            // held either side of it.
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
                reason: TRAP_UNRESOLVED,
            });
            // `ExitProcess` does not drain a buffered writer; make the ordering explicit even though `StdoutSink`
            // flushes every line it writes.
            flush_stdout();
            exit_unresolved()
        }
    }
}

/// Reports a panic that unwound out of a stub call, for the caller to exit afterwards.
///
/// The entry's own sink may be what panicked, so its emit is guarded too; when it panics again the line is written
/// through [`StdoutSink`] directly, which is what the launcher reads.
fn report_panic(index: u32) {
    let Some(entry) = DISPATCH.get(index as usize).and_then(OnceLock::get) else {
        flush_stdout();
        return;
    };
    let event = Event::Trap {
        dll: entry.dll.clone(),
        import: entry.import.clone(),
        reason: TRAP_PANIC,
    };
    // The sink is the likely panic source; a second panic escaping here would abort and lose the diagnostic.
    if catch_unwind(AssertUnwindSafe(|| entry.sink.emit(&event))).is_err() {
        StdoutSink.emit(&event);
    }
    flush_stdout();
}

/// Ends the process with the reserved code for an unresolved import, so the launcher sees why the title died.
fn exit_unresolved() -> ! {
    // SAFETY: ExitProcess accepts any code and does not return; it terminates every thread of this process, which is
    // what a trap means (the title cannot be allowed to continue past a call no rule answers).
    unsafe { ExitProcess(ExitCode::UnresolvedImport as u32) }
}

/// Ends the process with the reserved "loader failed" code, after a stub panicked.
fn exit_failed() -> ! {
    // SAFETY: ExitProcess accepts any code and does not return. The loader cannot continue past a stub whose call
    // panicked, and the reserved code tells the launcher the failure was the loader's, not the title's.
    unsafe { ExitProcess(ExitCode::LoaderFailed as u32) }
}

/// The Win32 error code of the last failed call on this thread.
fn last_error() -> i32 {
    // SAFETY: GetLastError only reads the calling thread's last-error value.
    unsafe { GetLastError() }.0 as i32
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

    fn input(dll: &str, import: &str, action: Action, sink: &'static dyn EventSink) -> ThunkInput {
        ThunkInput {
            dll: dll.to_owned(),
            import: import.to_owned(),
            action,
            sink,
        }
    }

    /// The two children's full libtest names. `--exact` matches the module path, not the bare function, so the name is
    /// spelled once here and used by both the parent and the selection.
    const TRAP_CHILD: &str = "thunks::tests::trap_child_process";
    const PANIC_CHILD: &str = "thunks::tests::panic_child_process";

    /// Runs this test binary again with one ignored child test, capturing both streams.
    fn run_child(name: &str) -> std::process::Output {
        let exe = std::env::current_exe().expect("the test binary has a path");
        std::process::Command::new(exe)
            .args(["--exact", name, "--ignored", "--nocapture"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .expect("the child starts")
    }

    fn exit_code(output: &std::process::Output) -> Option<u32> {
        output.status.code().map(|code| code as u32)
    }

    /// A sink whose every emit panics: what the panic child needs to drive `catch_unwind`.
    struct PanickingSink;

    impl EventSink for PanickingSink {
        fn emit(&self, _event: &Event) {
            panic!("the sink panics on purpose");
        }
    }

    /// The trap child: one thunk for `kernelx!ExitProcess`, reported through stdout, called once. It cannot return.
    #[test]
    #[ignore = "child of calling_a_trap_thunk_reports_the_import_and_exits: it ends the process"]
    fn trap_child_process() {
        let page = build_page(vec![input(
            "kernelx.dll",
            "ExitProcess",
            Action::Trap,
            &StdoutSink,
        )])
        .expect("the child's page is built");
        // SAFETY: the page is executable once `build_page` returns, and a thunk is an `extern "system"` entry point
        // with the title's argument registers (none here) returning in `rax`.
        let thunk: extern "system" fn() -> u64 =
            unsafe { std::mem::transmute(page.thunk_address(0)) };
        thunk();
        // Reached only if the trap returned instead of exiting: fail loudly rather than report a fake success.
        eprintln!("the trap thunk returned instead of exiting");
        std::process::exit(1);
    }

    /// The panic child: one stub whose sink panics, called once. It cannot return.
    #[test]
    #[ignore = "child of a_panicking_stub_is_reported_and_exits_as_a_loader_failure: it ends the process"]
    fn panic_child_process() {
        let page = build_page(vec![input(
            "xgameruntime.dll",
            "XTaskQueueCreate",
            Action::Stub { ret: 0 },
            &PanickingSink,
        )])
        .expect("the child's page is built");
        // SAFETY: as `trap_child_process`.
        let thunk: extern "system" fn() -> u64 =
            unsafe { std::mem::transmute(page.thunk_address(0)) };
        thunk();
        eprintln!("the dispatch returned after a panicking stub");
        std::process::exit(1);
    }

    #[test]
    fn a_stub_thunk_returns_its_value_and_reports_the_call() {
        let sink = sink();
        let page = build_page(vec![input(
            "xgameruntime.dll",
            "XGameRuntimeInitialize",
            Action::Stub { ret: E_NOTIMPL },
            sink,
        )])
        .expect("a one-entry page is built");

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
        let page = build_page(vec![input(
            "xgameruntime.dll",
            "ReturnsItsArguments",
            Action::Stub { ret: 0x1234_5678 },
            sink,
        )])
        .expect("a one-entry page is built");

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
    fn calling_a_trap_thunk_reports_the_import_and_exits() {
        let output = run_child(TRAP_CHILD);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert_eq!(
            exit_code(&output),
            Some(ExitCode::UnresolvedImport as u32),
            "the child exits with the unresolved-import code; stdout:\n{stdout}\nstderr:\n{stderr}"
        );
        let trap = stdout
            .lines()
            .find(|line| line.contains("\"event\":\"trap\""))
            .unwrap_or_else(|| panic!("no trap line in the child's output:\n{stdout}"));
        assert!(trap.contains("\"dll\":\"kernelx.dll\""), "{trap}");
        assert!(trap.contains("\"import\":\"ExitProcess\""), "{trap}");
        assert!(trap.contains("\"reason\":\"unresolved_import\""), "{trap}");
    }

    #[test]
    fn a_panicking_stub_is_reported_and_exits_as_a_loader_failure() {
        let output = run_child(PANIC_CHILD);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);

        assert_eq!(
            exit_code(&output),
            Some(ExitCode::LoaderFailed as u32),
            "the child exits as a loader failure, not an abort; stdout:\n{stdout}\nstderr:\n{stderr}"
        );
        let trap = stdout
            .lines()
            .find(|line| line.contains("\"event\":\"trap\""))
            .unwrap_or_else(|| panic!("no panic trap line in the child's output:\n{stdout}"));
        assert!(
            trap.contains("\"dll\":\"xgameruntime.dll\"")
                && trap.contains("\"import\":\"XTaskQueueCreate\"")
                && trap.contains("\"reason\":\"panic\""),
            "the trap names the import and the reason:\n{trap}"
        );
        assert!(
            stderr.contains("panics on purpose"),
            "the panic message reaches stderr (the default hook, not this crate):\n{stderr}"
        );
    }

    #[test]
    fn a_second_page_dispatches_to_its_own_entries() {
        // Slots are claimed per page, so a later page in the same process keeps its own entries rather than
        // overwriting (or being overwritten by) the first page's.
        let first_sink = sink();
        let second_sink = sink();
        let first = build_page(vec![input(
            "a.dll",
            "First",
            Action::Stub { ret: 1 },
            first_sink,
        )])
        .expect("the first page is built");
        let second = build_page(vec![input(
            "b.dll",
            "Second",
            Action::Stub { ret: 2 },
            second_sink,
        )])
        .expect("the second page is built");

        // SAFETY: both pages are executable and hold one thunk each; the stub's return value crosses in `rax`.
        let first_thunk: extern "system" fn() -> u64 =
            unsafe { std::mem::transmute(first.thunk_address(0)) };
        // SAFETY: as above, for the second page's thunk.
        let second_thunk: extern "system" fn() -> u64 =
            unsafe { std::mem::transmute(second.thunk_address(0)) };

        assert_eq!(first_thunk(), 1);
        assert_eq!(second_thunk(), 2);
        assert_eq!(
            first_sink.events(),
            [Event::StubCalled {
                dll: "a.dll".to_owned(),
                import: "First".to_owned(),
            }]
        );
        assert_eq!(
            second_sink.events(),
            [Event::StubCalled {
                dll: "b.dll".to_owned(),
                import: "Second".to_owned(),
            }]
        );
    }
}
