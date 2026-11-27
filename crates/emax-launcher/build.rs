//! Links `emax-host` at a fixed base far from the addresses titles are linked for.
//!
//! R9: the host image is fixed at `0x7_0000_0000` with ASLR off, so the title's preferred range (`0x1_4000_0000` for
//! the test title) is deterministically free and the preferred-base run is not a right-place-right-time reservation;
//! `--relocate` is then the only way the title moves.

fn main() {
    // ASLR off for the host image on purpose: its address must be known before title code runs.
    println!("cargo:rustc-link-arg-bin=emax-host=/DYNAMICBASE:NO");
    println!("cargo:rustc-link-arg-bin=emax-host=/BASE:0x700000000");
    // Exported so the integration test can tell the host's own TLS callback apart from the static CRT's.
    println!("cargo:rustc-link-arg-bin=emax-host=/EXPORT:emax_host_tls_callback");
    println!("cargo:rerun-if-changed=build.rs");
}
