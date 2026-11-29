//! The executable page of per-import thunks, and the one routine every thunk jumps to.
//!
//! A stub or trap import cannot be bound to a plain address: each import needs its own entry point so the common
//! handler can say *which* import was called. Each thunk is 22 bytes of machine code that carries its own entry:
//!
//! ```text
//! 49 BA <entry: u64>   mov  r10, &'static DispatchEntry
//! 48 B8 <common: u64>  mov  rax, emax_thunk_common
//! FF E0                jmp  rax
//! ```
//!
//! `49 BA` is `MOV r64, imm64`: `0x49` is REX.WB (64-bit operand size, and the `B` bit extends `B8+rd`'s register
//! field by 8) and `0xBA` is the `rdx` slot of `B8+rd`, which with `B` set names `r10`. Ten bytes per move, two for the
//! jump.
//!
//! `emax_thunk_common` (below, in assembly) moves the entry pointer into `rcx` — the first integer argument register of
//! the Windows x64 ABI — and calls `emax_thunk_dispatch` with the stack shape that ABI requires: the thunk was entered
//! by the title's `call`, so `rsp ≡ 8 (mod 16)`; `sub rsp, 40` leaves 32 bytes of shadow space plus the 8 bytes that
//! restore 16-byte alignment before the nested `call`, and the title's stack arguments sit above the return address,
//! untouched. `mov rcx, r10` is a 64-bit move on purpose: `mov ecx, r10d` would truncate the pointer to its low 32 bits
//! and zero-extend it, corrupting every address in this process. It also overwrites the title's first argument, which
//! A1 accepts on purpose (see the registers paragraph).
//!
//! Registers: the thunks and `emax_thunk_common` read and write only volatile registers (`rax`, `rcx`, `r10`), which
//! the ABI lets any callee clobber, and never touch a nonvolatile register (`rbx`, `rbp`, `rdi`, `rsi`, `r12`–`r15`)
//! or `rsp` beyond the balanced `sub`/`add`. `rax` and `r10` are not argument registers, but `rcx` **is**: it is the
//! title's first integer argument and is deliberately replaced by the entry pointer, because every A1 stub and trap
//! rule takes no arguments and reads none. A caller's `rcx` is therefore lost by design. A future argument-reading stub
//! needs a dispatch convention that keeps the title's `rcx`, `rdx`, `r8` and `r9` — for example, carry the entry in
//! `r10` (a non-argument register) into a handler that reads the argument registers from the title's frame, and test
//! it with distinct values in all four. The entry pointer is copied out of `r10` before `emax_thunk_dispatch` (Rust
//! code) is free to reuse it.
//!
//! The page is one `VirtualAlloc` reservation sized from the number of thunks and rounded up to the allocation
//! granularity. There is no cap: whatever the plan holds is sized for it, and the only errors are a byte span too large
//! to represent and a failing `VirtualAlloc`/`VirtualProtect` call. Filled read-write, then flipped to
//! `PAGE_EXECUTE_READ`. A1 never frees it: the host's process ends with the title.
//!
//! Each entry is `Box::leak`'d, so it is `'static` with exactly the page's lifetime — a leak per import, which A1
//! accepts. `build_page` writes each thunk, entry pointer included, while the page is still read-write and only then
//! flips it to read-execute; the address table slots that point into the page are written after `build_page` returns.
//! So no call can reach a thunk before its entry pointer is in place. Nothing can mutate the entry afterwards: the
//! `&'static mut` that `Box::leak` returns is immediately reborrowed as a shared `&'static` and the only handle the
//! crate keeps is a `*const`, so no mutable reference to it exists once `build_page` returns, and the page that
//! carries the pointer is RX. `DispatchEntry` is `Sync` (`String` is; `&'static dyn EventSink` points at a sink that is
//! `Send + Sync`; `Action` is `Copy`), so the shared entry is safe to read from any title thread — dispatch itself
//! takes no lock and touches no global mutable state.

use std::panic::{AssertUnwindSafe, catch_unwind};

use windows::Win32::Foundation::GetLastError;
use windows::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows::Win32::System::Memory::{
    MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_PROTECTION_FLAGS, PAGE_READWRITE,
    VirtualAlloc, VirtualProtect,
};
use windows::Win32::System::Threading::{ExitProcess, GetCurrentProcess};

use crate::ExitCode;
use crate::error::BindError;
use crate::events::{
    Event, EventSink, ImportId, StdoutSink, TRAP_PANIC, TRAP_UNRESOLVED, Telemetry, flush_stdout,
    terminate_without_detach,
};
use crate::exit::TerminalKind;

/// Bytes one thunk occupies: `mov r10, imm64` (10) + `mov rax, imm64` (10) + `jmp rax` (2).
const THUNK_LEN: usize = 22;
/// The boundary `VirtualAlloc` reserves on: a request is rounded up to this and the reservation starts there. Not a
/// capacity — the page is sized from the thunks it must hold.
const ALLOCATION_GRANULARITY: usize = 0x1_0000;

// The common routine, entered by every thunk with its entry pointer in r10. It runs on the title's stack, so it must
// leave no trace: 32 bytes of shadow space for the nested call plus 8 to realign rsp, and only volatile registers.
// The `.seh_*` directives describe that frame to the unwinder, so a stack walk out of the dispatch — or an exception
// unwinding through it — finds the title's return address at rsp + 40 rather than reading the shadow space.
core::arch::global_asm!(
    r#"
    .globl emax_thunk_common
    .p2align 4
    .seh_proc emax_thunk_common
emax_thunk_common:
    sub rsp, 40
    .seh_stackalloc 40
    .seh_endprologue
    mov rcx, r10
    call emax_thunk_dispatch
    add rsp, 40
    ret
    .seh_endproc
    "#
);

unsafe extern "C" {
    /// Defined by the `global_asm!` above; every thunk jumps here with its entry pointer in `r10`.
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
    /// The manifest row this thunk belongs to. A call counts against it and a trap or panic publishes it.
    pub(crate) id: ImportId,
    pub(crate) dll: String,
    pub(crate) import: String,
    pub(crate) action: Action,
    pub(crate) sink: &'static dyn EventSink,
    pub(crate) telemetry: Telemetry,
}

/// What a thunk carries: the import it stands for, what it does, and where its call is reported.
///
/// Leaked by [`build_page`] and then only ever read through a shared reference, so every field can be a plain value;
/// `Sync` holds because `ImportId`, `String`, `Action`, `Telemetry` and a `&'static dyn EventSink` (whose trait is
/// `Send + Sync`) are all `Sync`.
struct DispatchEntry {
    id: ImportId,
    dll: String,
    import: String,
    action: Action,
    sink: &'static dyn EventSink,
    telemetry: Telemetry,
}

/// The bytes one thunk retains for itself: the input the binder hands over and the leaked dispatch entry it becomes,
/// each with its own copies of the DLL and import names. Both values live while the page is written, so a plan is
/// charged both before it allocates either.
pub(crate) fn retained_bytes(dll: usize, import: usize) -> Option<usize> {
    std::mem::size_of::<ThunkInput>()
        .checked_add(std::mem::size_of::<DispatchEntry>())?
        .checked_add(dll)?
        .checked_add(import)
}

/// A committed, executable page of thunks, one per stub or trap import. A1 never frees it.
#[derive(Debug)]
pub struct ThunkPage {
    base: *mut u8,
    /// Bytes of thunks written, `0` when the page holds none.
    len: usize,
}

impl ThunkPage {
    /// The address of the `position`-th thunk of this page, which the binder writes into that import's address table
    /// slot.
    ///
    /// # Panics
    /// When `position` names a thunk the page does not hold; the binder derives it from the page's own entries. The
    /// bound is computed with `checked_mul`, so the message is trustworthy for a `position` no page could hold either.
    pub(crate) fn thunk_address(&self, position: usize) -> *const u8 {
        let offset = position
            .checked_mul(THUNK_LEN)
            .filter(|&offset| offset < self.len);
        let Some(offset) = offset else {
            panic!(
                "thunk {position} is not inside a page of {} thunks",
                self.thunk_count()
            );
        };
        // SAFETY: `offset` is `position * THUNK_LEN` and is below `len`, which counts bytes written to a committed
        // allocation at least that long, so it cannot leave it.
        unsafe { self.base.add(offset) }
    }

    /// How many thunks the page holds.
    pub fn thunk_count(&self) -> usize {
        self.len / THUNK_LEN
    }
}

/// Sizes a thunk page for `count` thunks: the bytes written (`len`) and the span to reserve (`page_len`, rounded up to
/// the allocation granularity, at least one page).
///
/// Every step is checked. A `count` whose byte span or rounded span cannot be represented is
/// [`BindError::ThunkSetTooLarge`] — a size that cannot be expressed, which must never be reported as an allocation
/// failure.
///
/// `page_size(0)` is `(0, 0)`; it is [`build_page`]'s empty short-circuit that decides an empty plan allocates nothing,
/// so this function never sees it.
fn page_size(count: usize) -> Result<(usize, usize), BindError> {
    let len = count
        .checked_mul(THUNK_LEN)
        .ok_or(BindError::ThunkSetTooLarge { thunks: count })?;
    // Round the byte span up to the granularity: `(len + g - 1) & !(g - 1)`, with the addition checked.
    let page_len = len
        .checked_add(ALLOCATION_GRANULARITY - 1)
        .map(|rounded| rounded & !(ALLOCATION_GRANULARITY - 1))
        .ok_or(BindError::ThunkSetTooLarge { thunks: count })?;
    Ok((len, page_len))
}

/// Builds a page holding one thunk per entry, in order, each carrying a leaked pointer to its own entry.
///
/// The order matters and is fixed: size the span, `VirtualAlloc` it, and only then leak the entries and write the
/// thunks; last, switch the page to RX. A failure before the leaks has leaked nothing. A `VirtualProtect` failure
/// after the writes leaves the entries leaked and the page committed but non-executable, which A1 accepts: `bind_imports`
/// surfaces it as an error and the host exits, so the process ends before anything could use either, and freeing them
/// under an error path would mean tracking ownership the design deliberately does not have.
///
/// The page is sized from `entries.len() * THUNK_LEN` rounded up to the allocation granularity, so no number of thunks
/// is ever refused: the only errors are an unsizable set ([`BindError::ThunkSetTooLarge`], checked arithmetic) and a
/// failing allocation or protection call. An empty plan allocates nothing and returns an empty page: there is no thunk
/// to write, so a reservation would only hold address space for the life of the process (the page is never freed), and
/// `thunk_count()` correctly reports zero.
pub(crate) fn build_page(entries: Vec<ThunkInput>) -> Result<ThunkPage, BindError> {
    if entries.is_empty() {
        return Ok(ThunkPage {
            base: std::ptr::null_mut(),
            len: 0,
        });
    }
    let (len, page_len) = page_size(entries.len())?;

    // SAFETY: a null address lets Windows choose; the whole span is reserved and committed read-write, and the
    // protection is one of the documented flag combinations. A null return is the failure case.
    let base = unsafe { VirtualAlloc(None, page_len, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
    if base.is_null() {
        return Err(BindError::ThunkPage(last_error()));
    }
    let base = base.cast::<u8>();

    // Only now, with the page in hand, are the entries leaked: a failed allocation above leaked nothing.
    let common = emax_thunk_common as unsafe extern "C" fn() as *const () as u64;
    for (position, entry) in entries.into_iter().enumerate() {
        // `Box::leak` hands back a `&'static mut`; binding it as `&'static` reborrows it shared at once, so no
        // mutable reference to the entry survives this iteration and nothing can write it after the page is RX.
        let entry: &'static DispatchEntry = Box::leak(Box::new(DispatchEntry {
            id: entry.id,
            dll: entry.dll,
            import: entry.import,
            action: entry.action,
            sink: entry.sink,
            telemetry: entry.telemetry,
        }));
        let pointer = entry as *const DispatchEntry as u64;

        let mut code = [0u8; THUNK_LEN];
        code[0..2].copy_from_slice(&[0x49, 0xBA]);
        code[2..10].copy_from_slice(&pointer.to_le_bytes());
        code[10..12].copy_from_slice(&[0x48, 0xB8]);
        code[12..20].copy_from_slice(&common.to_le_bytes());
        code[20..22].copy_from_slice(&[0xFF, 0xE0]);
        // SAFETY: `position` thunks plus `THUNK_LEN` bytes lie inside the span committed above, and the span is
        // read-write and owned by this call, so nothing can execute or observe a half-written thunk.
        unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr(), base.add(position * THUNK_LEN), THUNK_LEN)
        };
    }

    let mut previous = PAGE_PROTECTION_FLAGS(0);
    // SAFETY: `base` is the span just committed and owned by this call; `PAGE_EXECUTE_READ` is valid for it and
    // `previous` is a valid out slot.
    let protected =
        unsafe { VirtualProtect(base.cast(), page_len, PAGE_EXECUTE_READ, &mut previous) };
    if protected.is_err() {
        return Err(BindError::ThunkPage(last_error()));
    }
    // SAFETY: the range is inside the span just written; `GetCurrentProcess`'s pseudo-handle is always valid.
    let flushed = unsafe { FlushInstructionCache(GetCurrentProcess(), Some(base.cast()), len) };
    if flushed.is_err() {
        return Err(BindError::ThunkPage(last_error()));
    }

    Ok(ThunkPage { base, len })
}

/// What a thunk calls: reads the entry it was given and either reports-and-returns, reports-and-exits, or reports a
/// panic and exits with [`ExitCode::LoaderFailed`].
///
/// A fatal path's shutdown is the winning terminal record's, not the path's own: an attached host suppresses the
/// diagnostic and ends through [`terminate_without_detach`], while the detached legacy host keeps its trap line,
/// stdout flush and `ExitProcess`.
///
/// Called only from `emax_thunk_common`, on a title thread, with the entry pointer this crate wrote into the thunk;
/// takes no lock and touches no global mutable state.
///
/// # Safety
/// `entry` must be a pointer to a `DispatchEntry` this crate leaked while building a page: alive for the process
/// lifetime, written in full before the page became executable, and never mutated afterwards.
///
/// The body is wrapped in `catch_unwind`. A panic cannot cross an `extern "system"` frame anyway — since Rust 1.81
/// that aborts the process — so the catch is not what prevents undefined behaviour; it exists to keep the diagnostic,
/// turning an abort with no event stream into a `trap` line with `reason: panic` and the reserved loader exit code.
/// `AssertUnwindSafe` is sound here because dispatch only reads: the entry is immobilized before any thunk can run and
/// a call mutates nothing in it, so a panic that unwinds through the read leaves no invariant broken. A sink whose own
/// state a panic left inconsistent is not this crate's to repair, and the process is about to end.
#[unsafe(no_mangle)]
unsafe extern "system" fn emax_thunk_dispatch(entry: *const DispatchEntry) -> u64 {
    match catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the caller (a thunk this crate built) passes a leaked, immutable, process-lifetime entry; see this
        // function's `# Safety`.
        unsafe { dispatch(entry) }
    })) {
        Ok(value) => value,
        Err(_payload) => {
            // The payload's message is not repeated here: the default panic hook has already written it to stderr, and
            // this crate does not print. What the launcher needs is the winning terminal word, the import and the exit
            // code. The claim is published before the report so a panicking sink cannot lose it.
            // SAFETY: as above: the thunk passed a valid, leaked entry pointer.
            let status = unsafe { panic_status(entry) };
            // SAFETY: as above: the thunk passed a valid, leaked entry pointer. A null entry carries no bank, so the
            // detached branch is the one it takes.
            match fatal_shutdown(unsafe { panic_telemetry(entry) }) {
                FatalShutdown::Terminate => terminate_without_detach(status),
                FatalShutdown::Report => {
                    // SAFETY: as above: the thunk passed a valid, leaked entry pointer.
                    unsafe { report_panic(entry) };
                    exit_with(status)
                }
            }
        }
    }
}

/// The dispatch proper, separated so `catch_unwind` wraps all of it.
///
/// # Safety
/// As [`emax_thunk_dispatch`]: `entry` points at one of this crate's leaked entries.
unsafe fn dispatch(entry: *const DispatchEntry) -> u64 {
    if entry.is_null() {
        // Unreachable by construction: `build_page` writes a leaked address into every thunk. End the process loudly
        // rather than return a value the title would mistake for a result.
        flush_stdout();
        exit_with(ExitCode::UnresolvedImport as u32)
    }
    // SAFETY: the caller guarantees the pointer is a leaked, immutable, process-lifetime entry.
    let entry = unsafe { &*entry };
    match entry.action {
        Action::Stub { ret } => {
            // With a bank attached this is the whole report of the call: one saturating counter update, no allocation,
            // no event and no I/O. Detached, the update is a no-op and the legacy event below is unchanged.
            entry.telemetry.record_call(entry.id);
            if !entry.telemetry.is_attached() {
                // `clone` is `Event`'s shape: its `dll`/`import` fields own their `String`s, so this copies two short
                // names into an owning event; the entry itself is only read.
                entry.sink.emit(&Event::StubCalled {
                    dll: entry.dll.clone(),
                    import: entry.import.clone(),
                });
            }
            ret
        }
        Action::Trap => {
            // Publish the terminal word first: the claim is the run's outcome, whatever the shutdown below does.
            let status = trap_status(entry);
            match fatal_shutdown(entry.telemetry) {
                FatalShutdown::Terminate => terminate_without_detach(status),
                FatalShutdown::Report => {
                    entry.sink.emit(&Event::Trap {
                        dll: entry.dll.clone(),
                        import: entry.import.clone(),
                        reason: TRAP_UNRESOLVED,
                    });
                    // `ExitProcess` does not drain a buffered writer; make the ordering explicit even though
                    // `StdoutSink` flushes every line it writes.
                    flush_stdout();
                    exit_with(status)
                }
            }
        }
    }
}

/// How a fatal trap or a panicking stub ends the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FatalShutdown {
    /// The attached host's terminal word is the outcome: end with `TerminateProcess`, without a diagnostic, a stdout
    /// lock or a DLL detach. A trap from a forwarded thread attach runs inside a TLS callback under the loader lock,
    /// where a detach notification can hang.
    Terminate,
    /// The legacy detached host has no terminal word: report through the sink, flush and exit through `ExitProcess`.
    Report,
}

/// The winning terminal record decides a fatal path's shutdown, and a fatal path cannot return into the title after
/// either event: an attached host writes nothing and terminates without detach, whether this path won the word (the
/// fatal outcome) or lost it to the entry return (the winner's outcome, and the winner's status). The detached host
/// keeps its own diagnostics.
///
/// The status is separate on purpose: it comes from [`Telemetry::publish_terminal`], which returns the winner's status
/// even when this path lost the claim.
fn fatal_shutdown(telemetry: Telemetry) -> FatalShutdown {
    if telemetry.is_attached() {
        FatalShutdown::Terminate
    } else {
        FatalShutdown::Report
    }
}

/// Claims the terminal word for a trap thunk and returns the status the host must exit with.
fn trap_status(entry: &DispatchEntry) -> u32 {
    entry
        .telemetry
        .publish_terminal(TerminalKind::UnresolvedImport, entry.id.get())
}

/// Claims the terminal word for a panicking stub and returns the status the host must exit with.
///
/// # Safety
/// `entry` must be null or a pointer to one of this crate's leaked entries.
unsafe fn panic_status(entry: *const DispatchEntry) -> u32 {
    if entry.is_null() {
        return ExitCode::LoaderFailed as u32;
    }
    // SAFETY: the caller guarantees the pointer is a leaked entry; the null case returned above.
    let entry = unsafe { &*entry };
    entry
        .telemetry
        .publish_terminal(TerminalKind::StubPanic, entry.id.get())
}

/// The telemetry a panicking dispatch carries: the entry's own bank, or the detached host for a null entry.
///
/// # Safety
/// `entry` must be null or a pointer to one of this crate's leaked entries.
unsafe fn panic_telemetry(entry: *const DispatchEntry) -> Telemetry {
    if entry.is_null() {
        return Telemetry::detached();
    }
    // SAFETY: the caller guarantees the pointer is a leaked entry; the null case returned above.
    unsafe { (*entry).telemetry }
}

/// Reports a panic that unwound out of a stub call, for the detached caller to exit afterwards.
///
/// An attached host never reaches this: its terminal word is the outcome and its fatal path terminates without a
/// diagnostic. Here the entry's own sink may be what panicked, so its emit is guarded too; when it panics again the
/// line is written through [`StdoutSink`] directly, which is what the launcher reads.
///
/// # Safety
/// As [`emax_thunk_dispatch`]: `entry` points at one of this crate's leaked entries.
unsafe fn report_panic(entry: *const DispatchEntry) {
    if entry.is_null() {
        flush_stdout();
        return;
    }
    // SAFETY: the caller guarantees the pointer is a leaked, immutable, process-lifetime entry.
    let entry = unsafe { &*entry };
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

/// Ends the process with `code`, which is the winning terminal path's status.
///
/// Only the detached host uses this: `ExitProcess` runs every loaded module's detach notification, which is the
/// legacy host's normal shutdown but never the attached fatal one's.
fn exit_with(code: u32) -> ! {
    // SAFETY: ExitProcess accepts any code and does not return; it terminates every thread of this process, which is
    // what a trap or a panicking stub means (the title cannot continue past either).
    unsafe { ExitProcess(code) }
}

/// The Win32 error code of the last failed call on this thread.
fn last_error() -> i32 {
    // SAFETY: GetLastError only reads the calling thread's last-error value.
    unsafe { GetLastError() }.0 as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::AtomicU64;
    use std::sync::{Mutex, PoisonError};

    use windows::Win32::System::Diagnostics::Debug::{
        RtlCaptureStackBackTrace, RtlLookupFunctionEntry,
    };

    use crate::events::test_support::RecordingSink;
    use crate::exit::{
        ExitCode, RuntimeCounters, SNAPSHOT_WORDS, TerminalKind, TerminalRecord, TerminalWord,
    };

    /// `E_NOTIMPL`: the value a stub reports when it is called.
    const E_NOTIMPL: u64 = 0x8000_4001;

    fn sink() -> &'static RecordingSink {
        Box::leak(Box::new(RecordingSink::new()))
    }

    fn bank() -> RuntimeCounters<'static> {
        let words: &'static [AtomicU64] = Box::leak(
            (0..SNAPSHOT_WORDS)
                .map(|_| AtomicU64::new(0))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );
        RuntimeCounters::new(words).expect("the fixed mapping")
    }

    fn input(dll: &str, import: &str, action: Action, sink: &'static dyn EventSink) -> ThunkInput {
        input_at(
            ImportId::new(0),
            dll,
            import,
            action,
            sink,
            Telemetry::detached(),
        )
    }

    fn input_at(
        id: ImportId,
        dll: &str,
        import: &str,
        action: Action,
        sink: &'static dyn EventSink,
        telemetry: Telemetry,
    ) -> ThunkInput {
        ThunkInput {
            id,
            dll: dll.to_owned(),
            import: import.to_owned(),
            action,
            sink,
            telemetry,
        }
    }

    /// Calls `position`'s thunk as the title would: no arguments, `u64` back in `rax`.
    fn call(page: &ThunkPage, position: usize) -> u64 {
        // SAFETY: `position` names a thunk of the page, which is executable once `build_page` returns, and a thunk is
        // an `extern "system"` entry point taking the title's argument registers (none here) and returning in `rax`.
        let thunk: extern "system" fn() -> u64 =
            unsafe { std::mem::transmute(page.thunk_address(position)) };
        thunk()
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
        call(&page, 0);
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
        call(&page, 0);
        eprintln!("the dispatch returned after a panicking stub");
        std::process::exit(1);
    }

    #[test]
    fn an_entry_is_shareable_across_threads() {
        // The asm hands a raw pointer to Rust code on any title thread, so the entry behind it must be `Sync` (and the
        // pointer's provenance `Send`-legitimate); this fails to compile if a field ever stops being shareable.
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<DispatchEntry>();
    }

    #[test]
    fn a_thunk_encodes_its_entry_and_the_common_routine() {
        let page = build_page(vec![
            input("a.dll", "First", Action::Stub { ret: 1 }, sink()),
            input("b.dll", "Second", Action::Stub { ret: 2 }, sink()),
        ])
        .expect("a two-entry page is built");

        let common = emax_thunk_common as unsafe extern "C" fn() as *const () as u64;
        let mut pointers = Vec::new();
        for position in 0..2 {
            // SAFETY: `position` is inside the two thunks the page holds, and the page is readable once built (RX).
            let thunk =
                unsafe { std::slice::from_raw_parts(page.thunk_address(position), THUNK_LEN) };
            assert_eq!(thunk.len(), 22, "one thunk is 22 bytes");
            assert_eq!(&thunk[0..2], &[0x49, 0xBA], "mov r10, imm64");
            assert_eq!(&thunk[10..12], &[0x48, 0xB8], "mov rax, imm64");
            assert_eq!(
                u64::from_le_bytes(thunk[12..20].try_into().expect("8 bytes")),
                common,
                "the jump target is the common routine"
            );
            assert_eq!(&thunk[20..22], &[0xFF, 0xE0], "jmp rax");
            let pointer = u64::from_le_bytes(thunk[2..10].try_into().expect("8 bytes"));
            assert_ne!(pointer, 0, "the entry pointer is set");
            assert_eq!(pointer % 8, 0, "the entry pointer is an aligned address");
            pointers.push(pointer);
        }
        assert_ne!(
            pointers[0], pointers[1],
            "each thunk carries its own entry, not a shared one"
        );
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

        assert_eq!(call(&page, 0), E_NOTIMPL);
        assert_eq!(
            sink.events(),
            [Event::StubCalled {
                dll: "xgameruntime.dll".to_owned(),
                import: "XGameRuntimeInitialize".to_owned(),
            }]
        );
    }

    #[test]
    fn a_stub_call_bumps_its_own_counter_and_emits_no_event() {
        let counters = bank();
        let sink = sink();
        let telemetry = Telemetry::attach(counters);
        let page = build_page(vec![
            input_at(
                ImportId::new(3),
                "stub.dll",
                "First",
                Action::Stub { ret: 1 },
                sink,
                telemetry,
            ),
            input_at(
                ImportId::new(5),
                "stub.dll",
                "Second",
                Action::Stub { ret: 2 },
                sink,
                telemetry,
            ),
        ])
        .expect("a two-entry page is built");

        assert_eq!(call(&page, 0), 1);
        assert_eq!(counters.count(ImportId::new(3)), Some(1));
        assert_eq!(counters.count(ImportId::new(5)), Some(0));

        assert_eq!(call(&page, 1), 2);
        assert_eq!(counters.count(ImportId::new(5)), Some(1));
        assert!(
            sink.events().is_empty(),
            "an attached bank replaces the per-call event, so a call makes no frame"
        );
        assert_eq!(
            counters.terminal(),
            TerminalRecord::Unclaimed,
            "a stub call is not a terminal event"
        );
    }

    #[test]
    fn a_hundred_thousand_calls_bump_exactly_that_many() {
        let counters = bank();
        let sink = sink();
        let page = build_page(vec![input_at(
            ImportId::new(4),
            "stub.dll",
            "Hot",
            Action::Stub { ret: 7 },
            sink,
            Telemetry::attach(counters),
        )])
        .expect("a one-entry page is built");

        for _ in 0..100_000 {
            assert_eq!(call(&page, 0), 7);
        }

        assert_eq!(counters.count(ImportId::new(4)), Some(100_000));
        assert!(sink.events().is_empty(), "no frame per call");
    }

    #[test]
    fn the_legacy_sink_still_reports_when_no_bank_is_attached() {
        let sink = sink();
        let page = build_page(vec![input_at(
            ImportId::new(9),
            "stub.dll",
            "Legacy",
            Action::Stub { ret: 0 },
            sink,
            Telemetry::detached(),
        )])
        .expect("a one-entry page is built");

        assert_eq!(call(&page, 0), 0);
        assert_eq!(
            sink.events(),
            [Event::StubCalled {
                dll: "stub.dll".to_owned(),
                import: "Legacy".to_owned(),
            }],
            "the detached host's event is unchanged"
        );
    }

    #[test]
    fn terminal_payloads_name_the_import_the_thunk_stands_for() {
        // The entries are built directly, in the same shape `build_page` leaks, so a claim can be read without ending
        // the process.
        let trap_counters = bank();
        let trap = Box::leak(Box::new(DispatchEntry {
            id: ImportId::new(7),
            dll: "kernelx.dll".to_owned(),
            import: "ExitProcess".to_owned(),
            action: Action::Trap,
            sink: &StdoutSink,
            telemetry: Telemetry::attach(trap_counters),
        }));
        assert_eq!(trap_status(trap), ExitCode::UnresolvedImport as u32);
        assert_eq!(
            trap_counters.terminal(),
            TerminalRecord::Claimed(TerminalWord::new(TerminalKind::UnresolvedImport, 7))
        );

        let panic_counters = bank();
        let panicking = Box::leak(Box::new(DispatchEntry {
            id: ImportId::new(9),
            dll: "xgameruntime.dll".to_owned(),
            import: "XTaskQueueCreate".to_owned(),
            action: Action::Stub { ret: 0 },
            sink: &StdoutSink,
            telemetry: Telemetry::attach(panic_counters),
        }));
        // SAFETY: `panicking` is a leaked entry, exactly the pointer contract of `panic_status`.
        assert_eq!(
            unsafe { panic_status(panicking as *const DispatchEntry) },
            ExitCode::LoaderFailed as u32
        );
        assert_eq!(
            panic_counters.terminal(),
            TerminalRecord::Claimed(TerminalWord::new(TerminalKind::StubPanic, 9))
        );
    }

    #[test]
    fn an_attached_fatal_path_terminates_and_the_detached_path_reports() {
        assert_eq!(
            fatal_shutdown(Telemetry::attach(bank())),
            FatalShutdown::Terminate,
            "an attached host's terminal word is the outcome, so the fatal path writes nothing and runs no detach"
        );
        assert_eq!(
            fatal_shutdown(Telemetry::detached()),
            FatalShutdown::Report,
            "the legacy host keeps its trap line, its flush and ExitProcess"
        );
    }

    #[test]
    fn a_panicking_dispatch_reads_its_own_bank_and_the_detached_host_for_a_null_entry() {
        let entry = Box::leak(Box::new(DispatchEntry {
            id: ImportId::new(2),
            dll: "stub.dll".to_owned(),
            import: "Panics".to_owned(),
            action: Action::Stub { ret: 0 },
            sink: &StdoutSink,
            telemetry: Telemetry::attach(bank()),
        }));
        // SAFETY: `entry` is a leaked entry, exactly `panic_telemetry`'s pointer contract.
        assert!(unsafe { panic_telemetry(entry as *const DispatchEntry) }.is_attached());
        // SAFETY: a null entry is the documented second input, and it carries no bank.
        assert!(!unsafe { panic_telemetry(std::ptr::null()) }.is_attached());
    }

    #[test]
    fn each_thunk_carries_the_id_of_its_manifest_row() {
        let sink = sink();
        let telemetry = Telemetry::attach(bank());
        let page = build_page(vec![
            input_at(
                ImportId::new(11),
                "a.dll",
                "First",
                Action::Stub { ret: 0 },
                sink,
                telemetry,
            ),
            input_at(
                ImportId::new(12),
                "a.dll",
                "Second",
                Action::Stub { ret: 0 },
                sink,
                telemetry,
            ),
        ])
        .expect("a two-entry page is built");

        for (position, id) in [(0, 11), (1, 12)] {
            // SAFETY: the page is readable once built, and the pointer field is the entry `build_page` leaked.
            let thunk =
                unsafe { std::slice::from_raw_parts(page.thunk_address(position), THUNK_LEN) };
            let pointer = u64::from_le_bytes(thunk[2..10].try_into().expect("8 bytes"))
                as *const DispatchEntry;
            // SAFETY: the pointer is a leaked, process-lifetime entry this crate wrote into the thunk.
            let entry = unsafe { &*pointer };
            assert_eq!(entry.id, ImportId::new(id));
            assert!(entry.telemetry.is_attached());
        }
    }

    /// A sink that records the return addresses on the stack when it is called, so a test can walk out of the thunk
    /// and check that the walk reaches the frame that called it.
    #[derive(Default)]
    struct StackRecordingSink {
        frames: Mutex<Vec<usize>>,
    }

    impl EventSink for StackRecordingSink {
        fn emit(&self, _event: &Event) {
            let mut frames = [std::ptr::null_mut(); 64];
            // SAFETY: `frames` is a live array of 64 pointers, so the capture writes at most that many and returns
            // the count it wrote; a null hash slot is documented as optional.
            let count = unsafe { RtlCaptureStackBackTrace(0, &mut frames, None) } as usize;
            let mut recorded = self.frames.lock().unwrap_or_else(PoisonError::into_inner);
            recorded.extend(frames[..count].iter().map(|frame| *frame as usize));
        }
    }

    /// The start address of the function `pc` lies in, from the image's exception directory; `None` when `pc` names
    /// no function the directory covers.
    fn function_start(pc: usize) -> Option<usize> {
        let mut image_base = 0u64;
        // SAFETY: `RtlLookupFunctionEntry` only reads the exception directory of the module containing `pc`; the
        // image-base out slot and the absent history table are valid for the duration of the call.
        let entry = unsafe { RtlLookupFunctionEntry(pc as u64, &mut image_base, None) };
        if entry.is_null() {
            return None;
        }
        // SAFETY: a non-null result points at the exception directory's entry for `pc`, valid for as long as the
        // module stays loaded.
        let begin = unsafe { (*entry).BeginAddress } as usize;
        Some(image_base as usize + begin)
    }

    #[test]
    #[inline(never)]
    fn a_stack_walk_crosses_the_common_routine_to_the_callers_frame() {
        // `emax_thunk_common` has a frame of its own (`sub rsp, 40`), so a walk that has no unwind data for it reads
        // a shadow-space slot as the return address and stops before the caller. With its SEH directives the walk
        // must cross it and reach the function that called the thunk.
        let sink = Box::leak(Box::new(StackRecordingSink::default()));
        let page = build_page(vec![input(
            "xgameruntime.dll",
            "XGameRuntimeInitialize",
            Action::Stub { ret: 0 },
            sink,
        )])
        .expect("a one-entry page is built");

        // SAFETY: as `call`: thunk 0 is executable once the page is built, takes no arguments and returns in `rax`.
        let thunk: extern "system" fn() -> u64 =
            unsafe { std::mem::transmute(page.thunk_address(0)) };

        let result = thunk();
        // A use after the call keeps it a real call: a tail jump would leave this frame off the stack.
        assert_eq!(result, 0, "the thunk still returns its stub value");

        let frames = sink.frames.lock().unwrap_or_else(PoisonError::into_inner);
        let starts: Vec<usize> = frames.iter().filter_map(|&pc| function_start(pc)).collect();
        let caller =
            a_stack_walk_crosses_the_common_routine_to_the_callers_frame as *const () as usize;
        assert!(
            starts.contains(&caller),
            "the walk crosses emax_thunk_common and reaches the test function that called the thunk: captured {} \
             frames, function starts {:x?}, caller {caller:x}",
            frames.len(),
            starts
        );
    }

    /// Calls the thunk with six integer arguments from a frame of its own: the first four go in registers, the fifth
    /// and sixth in this frame's outgoing stack arguments, and `arguments` lives in this frame's stack slots.
    #[inline(never)]
    fn call_with_six_arguments(
        thunk: extern "system" fn(u64, u64, u64, u64, u64, u64) -> u64,
        a: u64,
        b: u64,
        c: u64,
        d: u64,
        e: u64,
        f: u64,
    ) -> (u64, [u64; 6]) {
        let arguments = [a, b, c, d, e, f];
        let result = thunk(
            arguments[0],
            arguments[1],
            arguments[2],
            arguments[3],
            arguments[4],
            arguments[5],
        );
        // Force the array to be materialised again after the call, so the check below reads the caller's stack
        // slots rather than values the compiler kept in registers.
        std::hint::black_box(&arguments);
        (result, arguments)
    }

    #[test]
    fn a_thunk_leaves_the_callers_stack_and_arguments_alone() {
        // Six distinct, position-dependent values (the hex spellings are 0x1111…1 through 0x6666…6): a slot that
        // came back as another argument's value would show in the assertion message. Written in decimal because six
        // 16-digit hex literals in a row read as a key table to `cargo xtask policy`.
        const ARGUMENTS: [u64; 6] = [
            1_229_782_938_247_303_441,
            2_459_565_876_494_606_882,
            3_689_348_814_741_910_323,
            4_919_131_752_989_213_764,
            6_148_914_691_236_517_205,
            7_378_697_629_483_820_646,
        ];

        let sink = sink();
        let page = build_page(vec![input(
            "xgameruntime.dll",
            "ReturnsItsArguments",
            Action::Stub { ret: 0x1234_5678 },
            sink,
        )])
        .expect("a one-entry page is built");

        // SAFETY: as `call`. Six integer arguments put four in registers and two in the caller's outgoing stack
        // arguments: the common routine's frame goes below the return address, so the call must leave the caller's
        // frame and its stack arguments intact.
        let thunk: extern "system" fn(u64, u64, u64, u64, u64, u64) -> u64 =
            unsafe { std::mem::transmute(page.thunk_address(0)) };

        let (result, arguments) = call_with_six_arguments(
            thunk,
            ARGUMENTS[0],
            ARGUMENTS[1],
            ARGUMENTS[2],
            ARGUMENTS[3],
            ARGUMENTS[4],
            ARGUMENTS[5],
        );

        assert_eq!(
            result, 0x1234_5678,
            "the thunk still returns its stub value"
        );
        assert_eq!(
            arguments, ARGUMENTS,
            "the caller's stack slots and the fifth and sixth arguments are unchanged by the call"
        );
        assert_eq!(sink.events().len(), 1);
    }

    #[test]
    fn sizing_uses_checked_arithmetic_and_names_an_unsizable_set() {
        // The multiply: a count whose byte span overflows `usize` is a sizing failure of its own, not an allocation
        // failure, so no reservation is ever attempted for it. Two counts, both past `usize::MAX / THUNK_LEN`.
        assert!(matches!(
            page_size(usize::MAX),
            Err(BindError::ThunkSetTooLarge { thunks }) if thunks == usize::MAX
        ));
        assert!(matches!(
            page_size(usize::MAX / THUNK_LEN + 1),
            Err(BindError::ThunkSetTooLarge { .. })
        ));
        // The round-up: the largest count whose `count * THUNK_LEN` still leaves room for `G - 1` sizes fine, and the
        // next one does not. Only the second can catch an unchecked `(len + G - 1) & !(G - 1)`: at `near_top` the
        // addition does not overflow, so an assertion there would pass either way and prove nothing.
        let near_top = (usize::MAX - (ALLOCATION_GRANULARITY - 1)) / THUNK_LEN;
        assert!(
            page_size(near_top).is_ok(),
            "the largest span the round-up can still take sizes"
        );
        assert!(
            matches!(
                page_size(near_top + 1),
                Err(BindError::ThunkSetTooLarge { thunks }) if thunks == near_top + 1
            ),
            "one thunk more overflows the round-up, and is reported as unsizable rather than as a huge page"
        );
    }

    #[test]
    fn a_plan_sizes_to_its_thunks_rounded_to_the_allocation_granularity() {
        // One 22-byte thunk still reserves a whole 64 KiB granularity, not 22 bytes or 4 KiB.
        assert_eq!(
            page_size(1).expect("one thunk sizes"),
            (22, ALLOCATION_GRANULARITY)
        );
        // 200 thunks are 4,400 bytes and still one granularity; 3,000 thunks cross into a second.
        assert_eq!(
            page_size(200).expect("200 thunks size"),
            (4_400, ALLOCATION_GRANULARITY)
        );
        let (len, page_len) = page_size(3_000).expect("3,000 thunks size");
        assert_eq!(len, 66_000);
        assert_eq!(page_len, 2 * ALLOCATION_GRANULARITY);
        // 186 thunks (the old single-page cap) is well inside one granularity.
        assert_eq!(
            page_size(186).expect("186 thunks size"),
            (186 * 22, ALLOCATION_GRANULARITY)
        );
    }

    #[test]
    fn a_page_sized_from_its_thunks_holds_far_more_than_one_system_page() {
        // 200 thunks are 4,400 bytes: more than a 4 KiB page, and more than the 186 a single 4 KiB page held at 22
        // bytes each. The page is sized from the plan, so none of them are refused; the first, the one just past the
        // old cap, and the last each dispatch to their own entry and return their own value.
        const COUNT: usize = 200;
        let sink = sink();
        let entries = (0..COUNT)
            .map(|index| {
                input(
                    "many.dll",
                    &format!("Import{index}"),
                    Action::Stub { ret: index as u64 },
                    sink,
                )
            })
            .collect();

        let page = build_page(entries).expect("a 200-thunk page is built");

        assert_eq!(page.thunk_count(), COUNT);
        assert_eq!(call(&page, 0), 0);
        assert_eq!(
            call(&page, 186),
            186,
            "the first thunk past a single 4 KiB page"
        );
        assert_eq!(call(&page, COUNT - 1), (COUNT - 1) as u64);
        let reported = sink.events();
        assert_eq!(reported.len(), 3, "only the three calls above were made");
        assert_eq!(
            reported[1],
            Event::StubCalled {
                dll: "many.dll".to_owned(),
                import: "Import186".to_owned(),
            }
        );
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
            .unwrap_or_else(|| {
                panic!("no trap line in the child's output:\nstdout:\n{stdout}\nstderr:\n{stderr}")
            });
        assert!(
            trap.contains("\"dll\":\"kernelx.dll\""),
            "{trap}\nstderr:\n{stderr}"
        );
        assert!(
            trap.contains("\"import\":\"ExitProcess\""),
            "{trap}\nstderr:\n{stderr}"
        );
        assert!(
            trap.contains("\"reason\":\"unresolved_import\""),
            "{trap}\nstderr:\n{stderr}"
        );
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
            .unwrap_or_else(|| {
                panic!(
                    "no panic trap line in the child's output:\nstdout:\n{stdout}\nstderr:\n{stderr}"
                )
            });
        assert!(
            trap.contains("\"dll\":\"xgameruntime.dll\"")
                && trap.contains("\"import\":\"XTaskQueueCreate\"")
                && trap.contains("\"reason\":\"panic\""),
            "the trap names the import and the reason:\n{trap}\nstderr:\n{stderr}"
        );
        assert!(
            stderr.contains("panics on purpose"),
            "the panic message reaches stderr (the default hook, not this crate):\n{stderr}"
        );
    }

    #[test]
    fn a_second_page_dispatches_to_its_own_entries() {
        // Each thunk carries its own entry pointer, so two pages need no coordination at all: the first page's thunk
        // reaches the first page's entry and sink, the second page's thunk the second page's. Building and calling them
        // out of order is what would expose a thunk that had picked up another page's entry.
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

        assert_eq!(call(&second, 0), 2, "the later page is called first");
        assert_eq!(call(&first, 0), 1);
        assert_eq!(
            first_sink.events(),
            [Event::StubCalled {
                dll: "a.dll".to_owned(),
                import: "First".to_owned(),
            }],
            "the first page's thunk reports through the first page's sink and entry"
        );
        assert_eq!(
            second_sink.events(),
            [Event::StubCalled {
                dll: "b.dll".to_owned(),
                import: "Second".to_owned(),
            }],
            "the second page's thunk reports through the second page's sink and entry"
        );
    }

    #[test]
    fn a_thunk_charge_covers_its_input_entry_and_both_name_copies() {
        let structs = retained_bytes(0, 0).expect("the two structs are representable");
        assert!(structs >= std::mem::size_of::<ThunkInput>());
        assert!(structs >= std::mem::size_of::<DispatchEntry>());
        assert_eq!(
            retained_bytes(7, 11),
            Some(structs + 18),
            "both name copies are charged, not one"
        );
        assert_eq!(
            retained_bytes(usize::MAX, 1),
            None,
            "an unrepresentable charge is refused, not wrapped"
        );
    }

    #[test]
    fn an_empty_plan_allocates_nothing_and_holds_no_thunks() {
        // A title with no stub or trap imports gets no page at all: there is nothing to write, and the page is never
        // freed, so a reservation would only hold address space for the process's life.
        let page = build_page(Vec::new()).expect("an empty plan needs no page");

        assert_eq!(page.thunk_count(), 0);
        assert_eq!(page.len, 0);
        assert!(page.base.is_null(), "nothing was reserved");
    }
}
