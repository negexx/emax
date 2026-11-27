//! Detile and retile throughput on three representative textures.
//!
//! The test prints MB/s per case and direction and asserts nothing: F2 has no
//! throughput floor, and the figures belong in the branch report.

#![allow(clippy::print_stdout)] // the figures are the test's only output
#![allow(clippy::expect_used)] // tests may expect; the library returns typed errors

use std::time::Instant;

use emax_formats::{Desc, Dimension, Layout, LinearRows, PipeConfig, Swizzle};

const REPEATS: usize = 10;

struct Case {
    name: &'static str,
    desc: Desc,
    all_mips: bool,
}

fn cases() -> [Case; 3] {
    [
        Case {
            name: "bc7-2048-12mip-64kb-s",
            desc: Desc {
                dimension: Dimension::Tex2d,
                width: 2048,
                height: 2048,
                depth: 1,
                mips: 12,
                element_bytes: 16,
                block: 4,
                samples: 1,
                swizzle: Swizzle::SW_64KB_S,
                pipe: PipeConfig::SERIES_X,
                pipe_bank_xor: 0,
            },
            all_mips: true,
        },
        Case {
            name: "rgba8-4096-64kb-d",
            desc: Desc {
                dimension: Dimension::Tex2d,
                width: 4096,
                height: 4096,
                depth: 1,
                mips: 1,
                element_bytes: 4,
                block: 1,
                samples: 1,
                swizzle: Swizzle::SW_64KB_D,
                pipe: PipeConfig::SERIES_X,
                pipe_bank_xor: 0,
            },
            all_mips: false,
        },
        Case {
            name: "rgba8-4096-64kb-r-x",
            desc: Desc {
                dimension: Dimension::Tex2d,
                width: 4096,
                height: 4096,
                depth: 1,
                mips: 1,
                element_bytes: 4,
                block: 1,
                samples: 1,
                swizzle: Swizzle::SW_64KB_R_X,
                pipe: PipeConfig::SERIES_X,
                pipe_bank_xor: 0x300,
            },
            all_mips: false,
        },
    ]
}

#[test]
fn throughput_is_reported() {
    for case in cases() {
        let layout = Layout::new(&case.desc).expect("a valid GFX10 texture");
        measure(&case, &layout);
    }
}

fn measure(case: &Case, layout: &Layout) {
    let mips: Vec<u32> = if case.all_mips {
        (0..layout.mips.len() as u32).collect()
    } else {
        vec![0]
    };
    let mut tiled = vec![0u8; layout.size as usize];
    for (at, byte) in tiled.iter_mut().enumerate() {
        *byte = ((at as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) as u8;
    }
    let max_linear = mips.iter().map(|&mip| linear_bytes(layout, mip)).max();
    let mut linear = vec![0u8; max_linear.unwrap_or(0)];

    let mut bytes = 0u64;
    let started = Instant::now();
    for _ in 0..REPEATS {
        for &mip in &mips {
            layout
                .detile(&tiled, mip, 0, &mut linear, rows(layout, mip))
                .expect("the case's buffers fit");
            bytes += element_bytes(layout, mip);
        }
    }
    report("detile", case.name, bytes, started);

    let mut bytes = 0u64;
    let started = Instant::now();
    for _ in 0..REPEATS {
        for &mip in &mips {
            layout
                .retile(&mut tiled, mip, 0, &linear, rows(layout, mip))
                .expect("the case's buffers fit");
            bytes += element_bytes(layout, mip);
        }
    }
    report("retile", case.name, bytes, started);
}

fn rows(layout: &Layout, mip: u32) -> LinearRows {
    let m = layout.mips[mip as usize];
    let row_pitch = m.width as usize * layout.desc.element_bytes as usize;
    LinearRows {
        row_pitch,
        depth_pitch: row_pitch * m.height as usize,
    }
}

fn linear_bytes(layout: &Layout, mip: u32) -> usize {
    let m = layout.mips[mip as usize];
    m.height as usize * m.width as usize * layout.desc.element_bytes as usize
}

fn element_bytes(layout: &Layout, mip: u32) -> u64 {
    let m = layout.mips[mip as usize];
    u64::from(m.width)
        * u64::from(m.height)
        * u64::from(m.depth)
        * u64::from(layout.desc.element_bytes)
}

fn report(direction: &str, name: &str, bytes: u64, started: Instant) {
    let seconds = started.elapsed().as_secs_f64();
    // Decimal megabytes.
    println!(
        "{direction} {name}: {:.1} MB/s",
        bytes as f64 / seconds / 1e6
    );
}
