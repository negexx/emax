//! The harness drains the debug layer around every run (ADR 0005): an error or corruption
//! message from pipeline creation, either dispatch or a readback fails the run, and a clean run
//! leaves none behind.
#![cfg(feature = "shader-oracle")]

use emax_shader::generated::{Encoding, Opcode};
use emax_shader::isa::{Instr, encode};
use emax_shader::lower::ComputeInterface;
use emax_shader_tests::harness::{Harness, HarnessError, OUTPUT_WINDOW};

fn iface() -> ComputeInterface {
    ComputeInterface {
        wave64: false,
        vgprs: 32,
        user_sgprs: 8,
        threads: [64, 1, 1],
    }
}

fn instr(opcode: Opcode, fields: &[(&str, u32)]) -> Instr {
    let mut instr = Instr::canonical(opcode);
    for (name, value) in fields {
        assert!(instr.fields.set(name, *value), "no field {name}");
    }
    instr
}

fn lit_v(dst: u8, value: u32) -> Instr {
    let mut instr = Instr::new(Opcode::VMovB32, Encoding::Vop1InstLiteral);
    assert!(instr.fields.set("VDST", u32::from(dst)));
    assert!(instr.fields.set_literal(value));
    instr
}

/// `v_mov_b32 v0, 0x3F000000`, store v0 to output word 0, end.
fn program() -> Vec<u32> {
    let address = u64::from(OUTPUT_WINDOW) << 32;
    let instrs = [
        lit_v(0, 0x3F00_0000),
        lit_v(20, address as u32),
        lit_v(21, (address >> 32) as u32),
        instr(
            Opcode::GlobalStoreDword,
            &[("ADDR", 20), ("DATA", 0), ("SADDR", 125), ("OFFSET", 0)],
        ),
        Instr::canonical(Opcode::SEndpgm),
    ];
    instrs.iter().flat_map(encode).collect()
}

#[test]
fn a_run_leaves_no_debug_layer_errors() {
    let harness = Harness::new().expect("the WARP differential harness starts");
    harness
        .run(&program(), &iface(), &[])
        .expect("a straight-line program runs");
    assert_eq!(
        harness
            .debug_layer_errors()
            .expect("the info queue is available"),
        Vec::<String>::new(),
        "a clean run must leave no error or corruption message"
    );
}

#[test]
fn a_debug_layer_error_fails_the_run() {
    let harness = Harness::new().expect("the WARP differential harness starts");
    // Provoked after the run's clear and before the root signature and either pipeline, so this
    // fails only if the window covers pipeline creation.
    harness.inject_debug_layer_error_on_next_run();
    match harness.run(&program(), &iface(), &[]) {
        Err(HarnessError::DebugLayer(messages)) => {
            assert!(
                !messages.is_empty(),
                "the error must carry the debug layer's text"
            );
        }
        other => panic!("expected a debug-layer error, got {other:?}"),
    }
}
