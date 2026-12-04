# Mutation triage — emax-pe and emax-formats

Audit C left 82 emax-pe survivors and 69 emax-formats survivors. This page
records every one, so later runs do not report a triaged equivalent as a new
gap. Run with `.cargo/mutants.toml`:

```pwsh
cargo mutants -p emax-pe -j 6
cargo mutants -p emax-formats -j 6
```

The 82 emax-pe count is the union of the run that reached 542 of 770 mutants
and a clean-tree run of the four files it did not finish (`tls`, `relocs`,
`sections`, `load_config`); the overlap is the nine load-config mutants, so
61 + 30 − 9 = 82. The formats run completed at 699 mutants with exactly 69
missed. The `exceptions.rs` line numbers are the audit baseline's: the
boundary tests moved the row cap from 421 to 431 and the cached-depth check
from 540 to 550.

## emax-pe: 82 survivors

### Closed by boundary and offset tests

| Survivor | Covered by |
|---|---|
| `exceptions.rs:250:42` parse_work `+` → `-` | `the_work_budget_is_inclusive_at_its_exact_limit` (spells out 32 + 256 + 8, so the test does not reuse `parse_work`) |
| `exceptions.rs:421:18` row cap `>` → `>=` | `the_row_cap_is_inclusive_and_past_it_no_work_is_charged` (small cap through the private bounded parser) |
| `exceptions.rs:540:37` cached depth `>` → `>=` | `a_cached_record_exactly_at_the_link_bound_is_accepted` (second row at links 0 + depth 32) |
| `imports.rs` 14 survivors: the ordinal flag shift; descriptor/thunk `base + len` and `base + index * width`; the delay `||`; delay name/table | `even_ordinals_decode_as_ordinals`, `import_errors_name_the_exact_entry`, `import_descriptor_truncation_names_the_table_end`, `delay_import_errors_name_the_exact_descriptor`, `delay_descriptor_needs_both_a_name_and_a_name_table` |
| `exports.rs` 7 survivors: function cap `>=`; `functions * 4` and `names * 2`; `ordinals_at + 2 * index` | `export_function_cap_is_inclusive`, `export_tables_are_sized_by_their_element_width`, `export_name_ordinal_error_names_the_exact_entry` |
| `tls.rs` 9 survivors: cap `!=`; callback `<=` base; `start == 0 \|\| end == 0`; callback `base + 8 * index` and `base + table.len()`; `MAX_TLS_BLOCK_BYTES = 1 << 20` -> `1 >> 20`; template `size > 0` -> `>=` | `tls_callback_cap_is_inclusive`, `tls_callback_at_image_base_is_valid`, `one_zero_template_end_is_malformed`, `tls_callback_errors_name_the_exact_entry`, `max_tls_block_bytes_is_one_mebibyte`, `a_zero_size_template_is_not_range_checked` |
| `image.rs` 5 survivors: `mapped_tail` and `name_at` header-end `<`; `MAX_NAME_LEN + 1` `-` and `*` | `mapped_tail_starts_at_a_section_at_the_header_end`, `names_start_at_the_header_end_and_not_one_byte_below`, `name_length_cap_is_inclusive` |
| `sections.rs:119:28` overlap `<` → `<=` | `sections_touching_at_their_raw_end_are_not_an_overlap` (both table orders) |
| `sections.rs:79:29` raw size `>` → `>=` | `a_zero_raw_size_section_may_point_past_eof` |
| `relocs.rs` 7 survivors: entry `entries_at + 2 * index`; block size `base + position`; `base + position + header` both sides | `an_empty_relocation_block_is_valid`, `relocation_entry_errors_name_the_exact_entry`, `relocation_block_size_errors_name_the_later_block`, `relocation_entry_errors_name_the_second_block` |
| `load_config.rs` 7 survivors: `read_u16` returns `None`/`Some(0)`; the `+` -> `*` width variants at 143:28 and 145:25; `at + 2` -> `at - 2` at 145:25; `section_remaining` `<` → `<=`; `va_is_backed` `start + len` → `start - len` | `every_field_width_is_decoded_at_its_exact_size`, `a_cf_table_at_a_section_end_is_not_interpreted`, `a_cookie_that_runs_past_its_section_is_unbacked` |

Each emax-pe test named above was run once with its mutant applied and failed
for the stated reason; the file was then restored. The two tls additions were
confirmed by the targeted runs recorded at the end of this page.

### Equivalents (28)

`error.rs:39:9` is the `PeError` `Display` impl; `load_config.rs:101:9` is the
`UnsupportedLoadConfig` `Display` impl. The crate only promises the variant,
not the rendered sentence, and no parser test reads either string.

`exceptions.rs` (16). The line numbers are from the audit baseline; the
allocation arithmetic now lives in `exception_table_bounded`, so a fresh run
reports it at 446, 451 and 454, and the handler trailer at 594 and 751:

```
exceptions.rs:69:44   UNW_FLAG_EHANDLER | UNW_FLAG_UHANDLER | UNW_FLAG_CHAININFO: `|` -> `^` (disjoint bits)
exceptions.rs:69:64   same expression, the other `|`
exceptions.rs:160:28  SpanSet::reserve `==` -> `!=`: only makes try_reserve run every insertion; the set is the same
exceptions.rs:335:31  UnwindCache::insert `==` -> `!=`: same, allocation strategy only
exceptions.rs:340:41  CACHE_GROWTH * size_of::<...> `*` -> `+` / `/`: the `bytes` field of an Allocate error that needs `try_reserve` to fail
exceptions.rs:436:30  count * size_of::<RuntimeFunction>() arithmetic: the `bytes` of an allocation-failure error
exceptions.rs:441:48  (MAX_CHAIN_LINKS + 1) * size_of::<Rva>() arithmetic: same
exceptions.rs:444:41  (MAX_CHAIN_LINKS + 1) * size_of::<Rva>() arithmetic: same
exceptions.rs:444:46  same expression, the other `*`/`+`
exceptions.rs:584:46  UNW_FLAG_EHANDLER | UNW_FLAG_UHANDLER: disjoint bits
exceptions.rs:741:46  same expression at the handler trailer
```

Some groups have more than one mutant on the same expression; the list above
accounts for all 16 mutants.

`headers.rs:148:64` is `(optional_len - 112) / 8` -> `*`: `as_chunks` still
stops at the optional-header bytes the builder actually wrote, so `room` can
only be too large, and `count` is capped at 16.

`image.rs` (5): `Debug for PeImage` is not asserted; `layout_of` at
`168:33` and `190:31` computes the offset on the `size of headers`/`section
virtual span` error path, and both checks are unreachable (the first needs
`section_table + 40 * 5` to overflow `usize`, the second a `u32 + u32` sum to
overflow `u64`).

`load_config.rs` (3): `read_u64`/`read_u32`/`read_u16` all receive a slice
that is exactly `size` bytes, so `config.get(at..at + N)?` already enforces
the same bound as the `size >= at + N` test. Only the three size-check
`+` -> `-` mutants remain (119:28, 131:28, 143:28): they still read the
correct bytes from the exact-length slice. The `+` -> `*` mutants and the
`at + 2` -> `at - 2` at 145:25 are killed by
`every_field_width_is_decoded_at_its_exact_size`, because they turn a present
field into `None`. `read_u16`'s two whole-function mutants are real and
closed above.

`relocs.rs:189:23` is `count += 1` -> `*= 1` in the pre-scan: `count` stays
zero, so `reserve_relocations(0)` returns an empty vector and the second pass
pushes every validated entry. The returned list is byte-for-byte the same;
only the exact reservation is lost. The sole divergent path is an allocation
failure: the correct code returns `PeError::Allocate`, while the mutant's
`Vec::push` aborts, and a test cannot induce that failure through the API.

## emax-formats: 69 survivors

### Closed by addrlib reference tests

`layout.rs` 12 real survivors are closed by the fixed cases in
`crates/emax-formats/src/texture/layout.rs`, each citing AMD addrlib (MIT,
`gfx10addrlib.cpp`/`addrlib2.cpp` as shipped in Mesa):

- `z_order` -> `false`: `z_order_tail_fix_shrinks_one_and_two_byte_tail_dimensions`
  (1- and 2-byte `SW_64KB_Z_X`, first tail mip and slice size).
- `layout.rs:382` `!=`, `&` -> `^`, `&` -> `|`: `msaa_block_dimensions_match_addrlib`
  (`ComputeThinBlockDimension` over both multisampled block sizes, 4 KiB and
  64 KiB, every element size and 2x/4x/8x, beside literal addrlib reference
  blocks; odd element log2 makes the width precedent observable).
- `layout.rs:430:21` delete arm 0: `thick_volume_tail_dimensions_depend_on_block_size`
  (4 KiB block, 4x16 mip). The `>>=` mutants in the 0 and 1 arms (430:38,
  431:38) were already caught by the baseline; the third `>>=` mutant, in the
  depth arm at 432:38, is unreachable and stays an equivalent below.
- `layout.rs:454:26`, `454:34`, `455:26` x2, `455:34` (the dsMipmapHtileFix
  divisions): the same z-order test.
- `layout.rs:552:32` and `553:30` (tail pitch/height halving):
  `tail_mip_pitch_and_rows_halve_to_the_micro_tile`.

The other `layout.rs` 11 are equivalents below.

### Equivalents

`error.rs` (3): `InflateError`, `TextureError` and `Unsupported` `Display`
mutants. No test promises the rendered sentence.

`texture/address.rs` (6):

```
address.rs:60:9   Debug for AddressTables is not asserted
address.rs:69:9   PartialEq for AddressTables -> true: a Layout also compares its Desc,
                  and equal Descs always share the one static table
address.rs:230:35 Layout::split's `%` two ways: the second tuple value is discarded;
                  only the slice quotient is read by offset
address.rs:300:49 column_part's LINEAR || !addressable guard -> &&: offset returns
                  early for both cases, so column_part never sees them
address.rs:421:26 tiled_range start `+` -> `-`: block_base(0, 0) is zero for every
                  subresource start (tail coordinates are inside their block)
```

`texture/copy.rs` (37): the chunk-path filter, alignment guards, run
splitting, `row_low`, `copy_chunk` fallback and `copy_xor_run` piece bounds
only choose between copy paths that return identical bytes for the generated
GFX10 patterns. Commit `73782f2` added the detile/retile differential
properties that keep this honest; they pass with each mutant applied.

`texture/layout.rs` (11):

```
layout.rs:432:38  depth arm of GetMipTailDim: unreachable, GFX10 thick blocks
                  have log2 12 or 16, so `log2 % 3` is 0 or 1
layout.rs:440:47  (block_log2 - 8) / 3 -> % 3: identical for 12 (1) and 16 (2)
layout.rs:527:41  element_log2 & 1 != 0 -> == 0: inside the odd-block-log2 branch,
layout.rs:527:37  & -> | and & -> ^: the same branch, unreachable because every
layout.rs:528:38  | -> ^ and | -> &: GFX10 tiled block log2 is even
layout.rs:528:43  & -> | and & -> ^: same unreachable branch
layout.rs:528:32  << -> >>: same
layout.rs:529:27  >>= -> <<=: same
```

### Unstable mutant noted

`zlib.rs:157:39` (`&&` -> `||` in the stall detector) was missed in one early
partial run and caught in the complete 699-mutant run. No deterministic
stream was found that distinguishes the two spellings through
`inflate_to_exact`: the function always enters `feed` with output room, and a
zero-production call without end-of-stream is a stall either way. It is not
part of the 69; keep the `&&` because it names both stalled sides.

## After the fix

Measured after the fix:

- emax-pe: **82 -> 28** missed (772 mutants; 694 caught, 47 unviable, 3
  timeouts), so 54 closed + 28 triaged equivalents = 82. All 28 are in the
  equivalents list above; the two former tls equivalents are closed by
  `max_tls_block_bytes_is_one_mebibyte` and
  `a_zero_size_template_is_not_range_checked`.
- emax-formats: **69 -> 58** on the full 699-mutant run. The extra
  `layout.rs:455:26` (`/= *=`) survivor was then closed by the tall
  z-order case; a targeted rerun of both 455:26 mutants reports 2 caught,
  so the effective count is **57**, all equivalents above.

The formats full run is `cargo mutants -p emax-formats -j 6` from the top
(48 minutes here); the targeted run was
`cargo mutants -p emax-formats --regex 'layout.rs:455:26.*'`. The two tls
mutants were confirmed with
`cargo mutants -p emax-pe --regex 'tls.rs:21.*'` (1 mutant, 1 caught) and
`cargo mutants -p emax-pe --regex 'tls.rs:88.*'` (3 mutants, 3 caught).
