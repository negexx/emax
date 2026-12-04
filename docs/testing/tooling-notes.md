# Test-quality tooling notes

Audit C follow-ups that are not a code change in this slice.

## `cargo deny` reports two `syn` majors

`Cargo.lock` carries `syn 2.0.119` and `syn 3.0.10`:

| `syn` | Pulled in by | Reached from |
|---|---|---|
| 2.0.119 | `tracing-attributes 0.1.31` | `tracing 0.1.44` (workspace dependency used by `emax-diag`, `emax-gpu`, ...) |
| 2.0.119 | `windows-implement 0.60.2` | `windows-core 0.62.2` / `windows 0.62.2` |
| 2.0.119 | `windows-interface 0.59.3` | `windows-core 0.62.2` / `windows 0.62.2` |
| 3.0.10 | `serde_derive 1.0.229` | `serde 1.0.229` (`emax-launcher` direct, `insta` dev-dependency) |

No direct dependency can drop either major: the workspace's `tracing` and
`windows` pins select `syn` 2 through their proc-macro crates, and
`serde_derive` 1.0.229 selects `syn` 3. `crates/emax-pe` and
`crates/emax-formats` do not depend on `serde` at all. Leave both; revisit
when `tracing-attributes`, `windows-implement` or `windows-interface` move to
`syn` 3.

## `quality.yml` has not run on GitHub yet

The test-quality workflow is unmerged and has only been run locally. Its
first real execution is the pull request that lands this branch; re-check the
deny, fuzz, Miri and coverage jobs there, not in this slice.

## Local fuzzing on Windows

`cargo fuzz` needs the MSVC include and library paths. The `vcvars64` step and
the seed/corpus commands are in `fuzz/README.md`.

## Release-only GPU leak test

The pinned-range drop leak guard is compiled only in release, so the normal
nextest and mutation profiles never run it. Run it by hand:

```
cargo nextest run -p emax-gpu --features test-memory --release -E 'test(drop_leaks_instead_of_freeing_a_pinned_range_in_release)'
```

The recorded run passed: `1 test run: 1 passed, 247 skipped`.

## Pre-push hook on Git Bash

In Git Bash, `/usr/bin/link` can shadow MSVC's `link.exe` when cargo relinks
`xtask`, so the hook's `cargo xtask policy` fails before the push. Run the hook
from PowerShell, or put the MSVC `Hostx64\x64` directory first on `PATH` for
that shell. The hook's checks are unchanged.
