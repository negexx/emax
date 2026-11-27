use super::patterns::{CONFIGS, PatternKey, pattern};

/// Every (mode, thick, block_log2) row the generated tables must cover.
const MODES: [(u32, bool, usize); 20] = [
    (1, false, 8),
    (2, false, 8),
    (5, false, 12),
    (6, false, 12),
    (21, false, 12),
    (22, false, 12),
    (9, false, 16),
    (10, false, 16),
    (17, false, 16),
    (18, false, 16),
    (24, false, 16),
    (25, false, 16),
    (26, false, 16),
    (27, false, 16),
    (5, true, 12),
    (21, true, 12),
    (9, true, 16),
    (25, true, 16),
    (17, true, 16),
    (26, true, 16),
];

fn pattern_or_fail(key: PatternKey) -> &'static [u64] {
    match pattern(key) {
        Some(pattern) => pattern,
        None => panic!("no pattern row for {key:?}"),
    }
}

#[test]
fn every_mode_has_a_row_per_element_size_and_config() {
    for (mode, thick, block_log2) in MODES {
        for element_log2 in 0..=4 {
            for &(pipes_log2, packers_log2) in CONFIGS {
                let key = PatternKey {
                    mode,
                    thick,
                    element_log2,
                    pipes_log2,
                    packers_log2,
                };
                let pattern = pattern_or_fail(key);
                assert_eq!(
                    pattern.len(),
                    block_log2,
                    "wrong pattern length for {key:?}"
                );
            }
        }
    }
}

#[test]
fn the_console_configs_have_rows() {
    assert!(
        CONFIGS.contains(&(5, 3)),
        "Series X's 32 pipes / 8 packers is missing"
    );
    assert!(
        CONFIGS.contains(&(3, 2)),
        "Series S's 8 pipes / 4 packers is missing"
    );
}

#[test]
fn non_xor_rows_do_not_depend_on_the_config() {
    const NON_XOR_MODES: [(u32, bool); 8] = [
        (1, false),
        (2, false),
        (5, false),
        (6, false),
        (9, false),
        (10, false),
        (5, true),
        (9, true),
    ];

    for (mode, thick) in NON_XOR_MODES {
        for element_log2 in 0..=4 {
            let base = PatternKey {
                mode,
                thick,
                element_log2,
                pipes_log2: 0,
                packers_log2: 0,
            };
            for &(pipes_log2, packers_log2) in CONFIGS {
                let key = PatternKey {
                    pipes_log2,
                    packers_log2,
                    ..base
                };
                assert_eq!(
                    pattern(key),
                    pattern(base),
                    "{key:?} differs from the one-pipe, one-packer row"
                );
            }
        }
    }
}

#[test]
fn element_bits_are_never_coordinates() {
    for (mode, thick, _) in MODES {
        for element_log2 in 0..=4 {
            for &(pipes_log2, packers_log2) in CONFIGS {
                let key = PatternKey {
                    mode,
                    thick,
                    element_log2,
                    pipes_log2,
                    packers_log2,
                };
                let pattern = pattern_or_fail(key);
                for (bit, &mask) in pattern.iter().enumerate().take(usize::from(element_log2)) {
                    assert_eq!(
                        mask, 0,
                        "address bit {bit} depends on coordinates for {key:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn standard_64k_4_byte_matches_victorys_hand_pattern() {
    // VIctory's per-axis pattern for SW_64KB_S and 4-byte elements is
    // "----x0x1y0y1y2x2", so address bits 2..8 are x0, x1, y0, y1, y2 and x2.
    let key = PatternKey {
        mode: 9,
        thick: false,
        element_log2: 2,
        pipes_log2: 0,
        packers_log2: 0,
    };
    let expected: [u64; 6] = [0x1, 0x2, 0x1_0000, 0x2_0000, 0x4_0000, 0x4];
    assert_eq!(
        pattern_or_fail(key).get(2..8),
        Some(&expected[..]),
        "SW_64KB_S, 4-byte elements, one pipe and one packer"
    );
}
