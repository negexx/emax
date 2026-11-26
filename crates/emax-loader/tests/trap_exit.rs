//! `calling_a_trap_thunk_reports_the_import_and_exits`, as its own binary: a trap ends the process with `ExitProcess`,
//! which a libtest harness cannot survive. The test spawns this same executable with a marker argument; the child maps
//! an image whose only import has no rule, binds it, calls the bound thunk, and dies inside `ExitProcess`. The parent
//! asserts the exit code and the `trap` line.
//!
//! A hand-written harness (`harness = false`) because the child path must run before libtest would. It implements the
//! commands nextest runs a harness with: `--list --format terse`, the same with `--ignored`, and
//! `<name> --nocapture --exact`. Its `main` is not a `#[test]` function, so the workspace's test-only allowances do
//! not reach it: the crate-level attributes below hand them back, as every assertion in this file is test code.

#![allow(
    clippy::expect_used,
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "this whole binary is one test; its main is the harness"
)]

use std::process::Command;

use emax_loader::ExitCode;
use emax_loader::bind::bind_imports;
use emax_loader::events::StdoutSink;
use emax_loader::map::map;
use emax_pe::PeImage;

const TEST_NAME: &str = "calling_a_trap_thunk_reports_the_import_and_exits";
const CHILD_FLAG: &str = "--emax-trap-child";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == CHILD_FLAG) {
        child();
    }
    if args.iter().any(|arg| arg == "--list") {
        if !args.iter().any(|arg| arg == "--ignored") {
            println!("{TEST_NAME}: test");
        }
        return;
    }
    parent();
}

/// The child: bind a hand-built image whose only import (`kernelx!ExitProcess`) has no table entry, then call it.
fn child() -> ! {
    let bytes = image_with_unknown_import();
    let pe = PeImage::parse(&bytes).expect("the fixture parses");
    let image = map(&pe, true).expect("the fixture maps elsewhere");
    let _thunks = bind_imports(&pe, &image, &StdoutSink).expect("binding succeeds");
    let module = pe
        .imports()
        .expect("imports parse")
        .into_iter()
        .next()
        .expect("the fixture has one module");
    let slot = image.base + u64::from(module.iat_rva.0);
    // SAFETY: the slot is inside the mapping, which `map` left writable; binding has just written it.
    let thunk = unsafe { std::ptr::read_unaligned(slot as *const u64) };
    // SAFETY: the slot holds the address of a thunk built for this import; an `extern "system" fn()` call is exactly
    // how the title calls through an IAT entry, and the trap never returns.
    let call: extern "system" fn() = unsafe { std::mem::transmute(thunk) };
    call();
    // Reached only if the trap returned, which it must not: report a failure rather than a fake title exit code.
    eprintln!("the trap thunk returned instead of exiting");
    std::process::exit(1);
}

/// The parent: run the child and assert on its exit code and its trap line.
fn parent() {
    let exe = std::env::current_exe().expect("the test binary has a path");
    let output = Command::new(exe)
        .arg(CHILD_FLAG)
        .output()
        .expect("the child starts");
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        output.status.code().map(|code| code as u32),
        Some(ExitCode::UnresolvedImport as u32),
        "the child exits with the unresolved-import code; stderr: {stderr}"
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let trap = stdout
        .lines()
        .find(|line| line.contains(r#""event":"trap""#))
        .unwrap_or_else(|| panic!("no trap line in the child's output:\n{stdout}"));
    assert!(trap.contains(r#""dll":"kernelx.dll""#), "{trap}");
    assert!(trap.contains(r#""import":"ExitProcess""#), "{trap}");
    assert!(
        stdout.lines().any(|line| line.contains(r#""rule":"trap""#)),
        "the import is reported as bound to a trap:\n{stdout}"
    );
    assert_eq!(
        stdout
            .lines()
            .filter(|line| line.contains(r#""event":"trap""#))
            .count(),
        1,
        "the trap is reported once:\n{stdout}"
    );
}

/// A PE32+ image with one section pair, one import (`kernelx.dll!ExitProcess`) and one `DIR64` relocation so it can
/// move. Layout: `.text` at RVA 0x1000, `.idata` at RVA 0x2000 holding the descriptors, the thunks, the names and the
/// relocation block.
fn image_with_unknown_import() -> Vec<u8> {
    let mut bytes = vec![0u8; 0x700];
    put(&mut bytes, 0, b"MZ");
    put(&mut bytes, 0x3C, &0x40u32.to_le_bytes());
    put(&mut bytes, 0x40, b"PE\0\0");
    put(&mut bytes, 0x44, &0x8664u16.to_le_bytes());
    put(&mut bytes, 0x46, &2u16.to_le_bytes());
    put(&mut bytes, 0x54, &0xF0u16.to_le_bytes());
    put(&mut bytes, 0x56, &0x0022u16.to_le_bytes());
    put(&mut bytes, 0x58, &0x020Bu16.to_le_bytes());
    put(&mut bytes, 0x58 + 16, &0x1000u32.to_le_bytes());
    put(&mut bytes, 0x58 + 24, &0x1_4000_0000u64.to_le_bytes());
    put(&mut bytes, 0x58 + 32, &0x1000u32.to_le_bytes());
    put(&mut bytes, 0x58 + 36, &0x200u32.to_le_bytes());
    put(&mut bytes, 0x58 + 56, &0x3000u32.to_le_bytes());
    put(&mut bytes, 0x58 + 60, &0x400u32.to_le_bytes());
    put(&mut bytes, 0x58 + 68, &2u16.to_le_bytes());
    put(&mut bytes, 0x58 + 108, &16u32.to_le_bytes());
    // Import directory: one descriptor plus a terminator.
    put(&mut bytes, 0x58 + 112 + 8, &0x2000u32.to_le_bytes());
    put(&mut bytes, 0x58 + 112 + 12, &40u32.to_le_bytes());
    // Base relocation directory: one block holding one DIR64 entry.
    put(&mut bytes, 0x58 + 112 + 40, &0x2100u32.to_le_bytes());
    put(&mut bytes, 0x58 + 112 + 44, &10u32.to_le_bytes());

    let section_table = 0x148;
    put(&mut bytes, section_table, b".text\0\0\0");
    put(&mut bytes, section_table + 8, &0x100u32.to_le_bytes());
    put(&mut bytes, section_table + 12, &0x1000u32.to_le_bytes());
    put(&mut bytes, section_table + 16, &0x100u32.to_le_bytes());
    put(&mut bytes, section_table + 20, &0x200u32.to_le_bytes());
    put(
        &mut bytes,
        section_table + 36,
        &0x6000_0020u32.to_le_bytes(),
    );
    put(&mut bytes, section_table + 40, b".idata\0\0");
    put(&mut bytes, section_table + 48, &0x400u32.to_le_bytes());
    put(&mut bytes, section_table + 52, &0x2000u32.to_le_bytes());
    put(&mut bytes, section_table + 56, &0x400u32.to_le_bytes());
    put(&mut bytes, section_table + 60, &0x300u32.to_le_bytes());
    put(
        &mut bytes,
        section_table + 76,
        &0x4000_0040u32.to_le_bytes(),
    );

    bytes[0x200] = 0xC3;

    // .idata, at file 0x300 = RVA 0x2000.
    let idata = 0x300;
    put(&mut bytes, idata, &0x2040u32.to_le_bytes());
    put(&mut bytes, idata + 12, &0x2060u32.to_le_bytes());
    put(&mut bytes, idata + 16, &0x2050u32.to_le_bytes());
    put(&mut bytes, idata + 0x40, &0x2080u64.to_le_bytes());
    put(&mut bytes, idata + 0x50, &0x2080u64.to_le_bytes());
    put(&mut bytes, idata + 0x60, b"kernelx.dll\0");
    put(&mut bytes, idata + 0x82, b"ExitProcess\0");
    // The relocation block: page RVA 0x2000, one DIR64 entry at offset 0x140.
    put(&mut bytes, idata + 0x100, &0x2000u32.to_le_bytes());
    put(&mut bytes, idata + 0x104, &10u32.to_le_bytes());
    put(&mut bytes, idata + 0x108, &0xA140u16.to_le_bytes());
    bytes
}

fn put(bytes: &mut [u8], offset: usize, value: &[u8]) {
    bytes[offset..offset + value.len()].copy_from_slice(value);
}
