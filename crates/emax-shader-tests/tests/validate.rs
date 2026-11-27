//! A module our writer emits is accepted by the same `dxil.dll` validator D3D12 uses.
//!
//! The program is built with our own [`Module`] builder and encoder, never with DXC and never
//! from a title's shader; the PC validator only reads the finished container (ADR 0005).
#![cfg(feature = "shader-oracle")]

use emax_shader::dxil::{Attr, ContainerMeta, Md, Module, Rmw, Term, V, container, write_bitcode};
use emax_shader_tests::validate::validate;

/// `i32 <v>` as a metadata value, the shape DXC uses for shader-model properties.
fn int_md(m: &mut Module, v: u32) -> Option<Md> {
    let constant = m.i32(v);
    Some(
        m.md_value(constant)
            .unwrap_or_else(|error| panic!("an i32 constant has a type: {error}")),
    )
}

/// The named metadata DXC's validator requires of a `cs 6.6` entry point `main`.
fn compute_metadata(m: &mut Module, main: V, ident: &str) {
    let ops = vec![int_md(m, 1), int_md(m, 1), int_md(m, 1)];
    let threads = m.md_node(ops);
    let ops = vec![int_md(m, 4), Some(threads)];
    let properties = m.md_node(ops);
    let main_value = m
        .md_value(main)
        .unwrap_or_else(|error| panic!("the main function has a pointer type: {error}"));
    let main_name = m.md_str("main");
    let ops = vec![
        Some(main_value),
        Some(main_name),
        None,
        None,
        Some(properties),
    ];
    let entry_point = m.md_node(ops);
    m.named_md("dx.entryPoints", vec![entry_point]);

    let one = int_md(m, 1);
    let six = int_md(m, 6);
    let version = m.md_node(vec![one, six]);
    m.named_md("dx.version", vec![version]);
    m.named_md("dx.valver", vec![version]);

    let cs = m.md_str("cs");
    let ops = vec![Some(cs), int_md(m, 6), int_md(m, 6)];
    let shader_model = m.md_node(ops);
    m.named_md("dx.shaderModel", vec![shader_model]);

    let ident = m.md_str(ident);
    let ident = m.md_node(vec![Some(ident)]);
    m.named_md("llvm.ident", vec![ident]);
}

/// A compute shader with the smallest metadata DXC's validator requires: `cs 6.6`, validator
/// 1.6, one `numthreads` group of 1×1×1, and a body that reads `SV_DispatchThreadID.x`.
fn minimal_compute_module() -> Module {
    minimal_compute_module_with_ident("emax")
}

/// [`minimal_compute_module`] with a chosen `llvm.ident` string: its length changes the
/// bitcode's dword length without changing what the shader does.
fn minimal_compute_module_with_ident(ident: &str) -> Module {
    let mut m = Module::default();
    let void = m.void();
    let i32t = m.int(32);

    let main_ty = m.func_ty(void, vec![]);
    m.ptr(main_ty);
    let main = m.function("main", main_ty, None, true);

    let thread_id_ty = m.func_ty(i32t, vec![i32t, i32t]);
    m.ptr(thread_id_ty);
    let thread_id = m.function(
        "dx.op.threadId.i32",
        thread_id_ty,
        Some(Attr::ReadNone),
        false,
    );

    let entry = m.new_block();
    let zero = m.i32(0);
    // DXIL opcode 93 is `ThreadId`; the validator checks it against the function name.
    let opcode = m.i32(93);
    let _ = m
        .call(entry, thread_id, vec![opcode, zero])
        .unwrap_or_else(|error| panic!("the thread id call: {error}"));
    m.terminate(entry, Term::Ret)
        .unwrap_or_else(|error| panic!("the function returns: {error}"));

    compute_metadata(&mut m, main, ident);
    m
}

/// A compute shader that reaches the writer's pointer records: a `groupshared` array, an
/// element GEP, a store, a load, an atomic add and a compare-exchange there.
fn memory_ops_module() -> Module {
    let mut m = Module::default();
    let void = m.void();
    let i32t = m.int(32);

    let main_ty = m.func_ty(void, vec![]);
    m.ptr(main_ty);
    let main = m.function("main", main_ty, None, true);

    let entry = m.new_block();
    let array = m.array(16, i32t);
    // Thread-group shared memory is address space 3 in DXIL.
    let shared = m.global("emax.shared", array, 3);
    let index = m.i32(2);
    let element = m
        .element(entry, shared, index)
        .unwrap_or_else(|error| panic!("the shared element: {error}"));
    let value = m.i32(7);
    m.store(entry, element, value)
        .unwrap_or_else(|error| panic!("the shared store: {error}"));
    let loaded = m
        .load(entry, element)
        .unwrap_or_else(|error| panic!("the shared load: {error}"));
    m.atomic(entry, Rmw::Add, element, loaded)
        .unwrap_or_else(|error| panic!("the shared atomic add: {error}"));
    m.cmpxchg(entry, element, loaded, value)
        .unwrap_or_else(|error| panic!("the shared compare-exchange: {error}"));
    m.terminate(entry, Term::Ret)
        .unwrap_or_else(|error| panic!("the function returns: {error}"));

    compute_metadata(&mut m, main, "emax");
    m
}

#[test]
fn a_minimal_compute_module_passes_the_validator() {
    let module = minimal_compute_module();
    let bitcode = write_bitcode(&module).expect("the module writes");
    let meta = ContainerMeta {
        stage: 5,
        features: 0,
        flag: false,
        inputs: &[],
        outputs: &[],
        prims: &[],
        mesh: None,
        geometry: None,
        bindings: &[],
        threads: [1, 1, 1],
        wave_size: None,
    };
    let bytes = container(&bitcode, &meta).expect("the container writes");
    if let Err(error) = validate(&bytes) {
        panic!("the pinned dxil.dll rejected the module: {error}");
    }
}

/// The writer's GEP, load, store, atomic and compare-exchange records, validated: a module that
/// uses them, not just straight-line arithmetic, must be bitcode `dxil.dll` accepts.
#[test]
fn shared_memory_pointer_operations_pass_the_validator() {
    let module = memory_ops_module();
    let bitcode = write_bitcode(&module).expect("the module writes");
    let meta = ContainerMeta {
        stage: 5,
        features: 0,
        flag: false,
        inputs: &[],
        outputs: &[],
        prims: &[],
        mesh: None,
        geometry: None,
        bindings: &[],
        threads: [1, 1, 1],
        wave_size: None,
    };
    let bytes = container(&bitcode, &meta).expect("the container writes");
    if let Err(error) = validate(&bytes) {
        panic!("the pinned dxil.dll rejected the module: {error}");
    }
}

/// Which hash-tail block DXC builds for a container: `ComputeHashRetail` places the bit count
/// in the last or second-to-last block depending on `(len - 20) % 64`.
#[derive(Debug, Clone, Copy)]
enum Tail {
    /// `(len - 20) % 64 < 56`: the bit count starts the final block.
    SingleBlock,
    /// `(len - 20) % 64 >= 56`: the bit count starts a second tail block.
    TwoBlocks,
}

impl Tail {
    fn holds(self, tail: usize) -> bool {
        match self {
            Self::SingleBlock => tail < 56,
            Self::TwoBlocks => tail >= 56,
        }
    }
}

/// [`minimal_compute_module`] plus an `llvm.ident` string of `pad` bytes. The string changes
/// the bitcode's dword length; appending raw zero dwords instead makes `dxil.dll` reject the
/// stream ("Unused bits in buffer"), so the length is steered with valid content.
fn padded_module(pad: usize) -> Module {
    minimal_compute_module_with_ident(&"x".repeat(pad))
}

/// A validateable container whose bitcode length puts `(container.len() - 20) % 64` on
/// `tail`'s side of 56.
fn container_in_tail(tail: Tail) -> Vec<u8> {
    let meta = ContainerMeta {
        stage: 5,
        features: 0,
        flag: false,
        inputs: &[],
        outputs: &[],
        prims: &[],
        mesh: None,
        geometry: None,
        bindings: &[],
        threads: [1, 1, 1],
        wave_size: None,
    };
    for pad in 0..=512usize {
        let bitcode = write_bitcode(&padded_module(pad))
            .unwrap_or_else(|error| panic!("the padded module writes: {error}"));
        let bytes = container(&bitcode, &meta)
            .unwrap_or_else(|error| panic!("the padded container writes: {error}"));
        if tail.holds((bytes.len() - 20) % 64) {
            return bytes;
        }
    }
    panic!("no valid bitcode length reaches the {tail:?} hash branch");
}

/// The hash we put in bytes 4..20 must equal the one the pinned `dxil.dll` signs into its copy,
/// in both paddings DXC's `ComputeHashRetail` builds.
#[test]
fn the_container_hash_matches_the_one_dxil_dll_signs() {
    for tail in [Tail::SingleBlock, Tail::TwoBlocks] {
        let ours = container_in_tail(tail);
        let signed = validate(&ours).unwrap_or_else(|error| {
            panic!("the pinned dxil.dll rejected the {tail:?} container: {error}")
        });
        assert_eq!(signed.len(), ours.len(), "{tail:?}: the signed length");
        assert_eq!(
            &signed[4..20],
            &ours[4..20],
            "{tail:?}: our digest {:02x?} is not the validator's {:02x?} \
             (container length {}, tail {})",
            &ours[4..20],
            &signed[4..20],
            ours.len(),
            (ours.len() - 20) % 64,
        );

        // Permanent negative control: hand the validator a copy with our digest zeroed. It
        // recomputes the digest from the rest of the container, so the signed copy must still
        // carry ours; a comparison that merely echoed the input would fail here.
        let mut zeroed = ours.clone();
        zeroed[4..20].fill(0);
        let resigned = validate(&zeroed).unwrap_or_else(|error| {
            panic!("the pinned dxil.dll rejected the {tail:?} zeroed copy: {error}")
        });
        assert_ne!(
            &zeroed[4..20],
            &resigned[4..20],
            "{tail:?}: the validator must have recomputed the digest"
        );
        assert_eq!(
            &resigned[4..20],
            &ours[4..20],
            "{tail:?}: the recomputed digest is not the one we computed"
        );
    }
}
