# A5a loader hardening implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking. This plan is for a later implementation session.

**Goal** Make the dedicated Windows host safe to prepare and use for the bounded A5 observation, with a verified synthetic boot and trap.

**Architecture** A shared PE validator precedes owned writable preparation and one-way publication of protected title code. The launcher consumes a bounded manifest and a fixed shared snapshot from a dedicated child. S3 gives the existing GPU worker an owned pin across heap lifetime.

**Tech stack** Rust stable edition 2024, Windows 11 x64, workspace `windows` bindings, nextest, WARP, existing synthetic title and PE fixtures.

**Spec** [Loader hardening and A5 observation](../specs/2026-11-28-loader-hardening-and-a5-observation-design.md)

## Global constraints

- Use the Windows workspace toolchain. Keep typed library errors, `#![deny(unsafe_op_in_unsafe_fn)]` and an invariant in each `// SAFETY:` comment. Reuse workspace dependencies and verify Win32 signatures against the locked binding version before implementing.
- The child runs supplied, trusted, ABI-compatible title code. Unknown imports trap. Keep forwarding data-driven and the system-DLL load policy unchanged.
- Bound the prefix to 64 KiB, the file and mapping independently to 2 GiB, relocations to 4,194,304 entries including padding, import rows to 262,144 combined, and TLS template plus zero fill to 1 MiB.
- Use a 64 KiB frame cap, 64 MiB cumulative wire, retained-decoder and persisted-report budgets, a fixed counter mapping and a 120-second default process timeout. The address space and diagnostics channel are shared with native title code.
- Use only synthetic inputs here. Keep generated-title tests ignored with `test_title` in their paths and leave changed snapshot files pending for owner review. G1 work beyond S3, ADR 0006, track C, title DLLs, PEB changes, alternate stack and detach forwarding are later slices.

## Review focus

- A valid-looking second PE cannot change the writable mapping or make an earlier reservation unsafe (Tasks 1–2).
- Page rounding, truncated unwind trailers and chained metadata cannot make validation disagree with what Windows reads (Tasks 1 and 3).
- A failed or gated GPU open releases its pin exactly once even when a concurrent mutation waits for the range (Task 4).
- A stub called at high volume or a trap inside a TLS callback still produces one fixed-cost, coherent report (Tasks 5 and 7).
- A descendant that holds a writer, a conflicting status, or a half-written manifest cannot produce a false gate pass or hang the launcher (Tasks 5–7).

## File responsibilities and order

| Task | Paths | Responsibility |
|---|---|---|
| 1 | `crates/emax-core/src/title_va.rs`, `crates/emax-core/src/lib.rs`, `crates/emax-pe/Cargo.toml`, `crates/emax-pe/src/{lib,headers,image,sections,relocs,tls,error,test_builder}.rs` and affected consumers | Typed addresses, one bounded layout parser and relocation walk |
| 2 | `crates/emax-loader/src/{lib,run,map,bind,tls,error,carrier_writer}.rs`, `crates/emax-launcher/src/bin/emax-host.rs` | File/VM lifetime, callback publication and the unsafe execution boundary |
| 3 | `crates/emax-pe/src/{exceptions,load_config,lib,error}.rs`, `crates/emax-loader/src/{unwind,run,error}.rs`, `crates/emax-loader/Cargo.toml` | Validated runtime metadata and supported-image gate |
| 4 | `crates/emax-gpu/src/memory/{range,window,test_memory,mod}.rs`, `crates/emax-gpu/Cargo.toml` and affected test providers | S3 atomic acquire and pin release |
| 5 | `crates/emax-loader/src/{events,bind,thunks,exit}.rs`, `crates/emax-launcher/src/{run,protocol,lib}.rs` | Versioned wire, terminal and count semantics, bounded fold |
| 6 | `crates/emax-launcher/src/{run,cli,spawn,boot,protocol}.rs`, `crates/emax-launcher/src/bin/emax-host.rs`, `crates/emax-launcher/Cargo.toml`, `crates/emax-core/src/switches.rs`, `crates/emax-loader/src/run.rs` | Windows child and IPC ownership, public CLI |
| 7 | `test-titles/basic/src/{main,imports,tls}.rs`, `test-titles/basic/build.rs`, `xtask/src/gen_test_title.rs`, `crates/emax-launcher/tests/{run_test_title,host_tls_registration}.rs` | Verified generated-title startup, life-cycle and reporting |

Tasks 1–3 are ordered. Task 4 consumes Task 1 and can be reviewed separately. Tasks 5–7 are ordered and integration in Task 6 depends on Task 3. Include each test with its owning task.

### Task 1 — Share validated PE layout and limits

**Consumes** Current `PeImage::parse`, read helpers, directory walkers and `test_builder`.

**Produces** `TitleVa::new(u64) -> TitleVa`, `TitleVa::get(self) -> u64`; `PePrefix::parse(&[u8]) -> Result<PePrefix, PeError>`, `PePrefix::layout(&self) -> Result<ImageLayout, PeError>`, `PeImage::layout(&self) -> Result<ImageLayout, PeError>`; shared `MAX_IMAGE_BYTES: u64`. `ImageLayout` carries the validated preferred VA, image length, header extent and page-level section spans. The prefix exposes the validated headers and section table for equivalence checks.

- [ ] Write `prefix_and_full_image_share_layout` with an image whose raw section starts past the prefix and whose headers fit. Assert the same layout, including stack and heap reserve/commit from the optional header. Write `invalid_image_extents_are_typed_errors` for zero, unaligned, below-header, below-section, rounded section overlap and image cap plus one. Write `relocation_limit_counts_padding_in_both_views` to assert scanning and collection make the same decision at the boundary and reject one extra entry, including an `ABSOLUTE` entry.
- [ ] Run `cargo nextest run -p emax-pe`; expect the new interfaces or boundary assertions to fail.
- [ ] Add a transparent, copyable `TitleVa` with checked addition and explicit extraction. Change title VA fields consumed across the touched PE and loader interfaces, including preferred VA and TLS VAs. Reuse one prefix parser for the prefix and complete parse. Keep file-backed section validation in the complete parse. Enforce page-rounded non-overlap for conflicting virtual spans, checked extents, separate cap checks, and shared relocation validation before collection. Include TLS template and zero-fill arithmetic before allocating. Update the loader and inspector's existing VA consumers for the new type.
- [ ] Run `cargo nextest run -p emax-core -p emax-pe -p emax-loader -p emax-launcher`; expect all selected non-ignored tests to pass.
- [ ] Review the parser changes and commit with `feat: validate bounded PE layout and relocations`.

### Task 2 — Put reservation, fixups and callbacks under one owner

**Consumes** Task 1's prefix/layout interface and typed VA. Reuse current relocation, import-resolution and TLS-carrier helpers.

**Produces** `BasePolicy::{AllowRelocate, RequirePreferred, ForceRelocate}`, `BootOptions<'a> { image: &'a Path, scratch: &'a Path, base_policy: BasePolicy }`, `unsafe fn boot(options: BootOptions<'_>, sink: &'static dyn EventSink) -> Result<Infallible, LoaderError>`. Inside the loader, a writable image owns the reservation and validated PE for the setup phase, and consumes or transfers access when finalized. Keep the constructor, in-progress state and raw callback publication internal.

- [ ] Add compile-fail coverage for forging the image, independently calling the changing setup operations from outside the crate, and invoking native boot from safe code. Add `reserve_precedes_second_read` at the exact seam between reading the prefix and reading the remaining bytes. Assert `VirtualQuery` sees `MEM_RESERVE` there. Add `second_read_failure_releases_reservation`, `changed_prefix_is_rejected_before_commit`, `oversize_read_is_bounded`, `preferred_collision_respects_base_policy` and `carrier_rejects_tls_block_over_one_mib`. Assert a cross-boundary IAT slot or TLS index fails by full write width, a failed bind leaves all slots unchanged, and an invalid entry/callback never sets the callback-ready marker.
- [ ] Run `cargo test -p emax-loader --doc` and `cargo nextest run -p emax-loader`; expect the newly documented API and failing preparation cases to expose the old behavior.
- [ ] Use one boot handle with deny-write/delete sharing. Parse and validate the 64 KiB prefix, reserve by policy before input-sized allocation, read bounded bytes with fallible reservations, compare validated full headers and section table to the prefix, then commit. Keep current forced-relocation and fallback behavior where allowed. Release resources on setup errors. Use private stages to prevent callers from mixing PE and mapping or mutating final protections. Check all normal and delay slots before writing and keep the TLS carrier allocation and padding checked. Use the actual executable protection to validate rebased entry/callbacks. Publish callbacks once with process lifetime and document the host's one unsafe call.
- [ ] Re-run the prior commands and `cargo check --workspace --all-targets`; expect passing tests and no old public setup call sites.
- [ ] Review the lifetime and error paths and commit with `fix: own the loader preparation and execution boundary`.

### Task 3 — Register validated x64 unwind and refuse unsupported guarded images

**Consumes** Task 2's writable-to-protected transition. Use Task 1's checked RVA backing and layout.

**Produces** `PeImage::exception_table(&self) -> Result<Option<RuntimeFunctionTable>, PeError>`, `PeImage::load_config(&self) -> Result<Option<LoadConfig>, PeError>`, `LoadConfig::boot_support(&self) -> Result<(), UnsupportedLoadConfig>`. The table supplies its RVA and validated entries. Both parsers expose structural errors separately from typed readiness blockers for the A5b report.

- [ ] Add `valid_x64_unwind_metadata_is_reportable` with a version 1 prolog and handler/chain variants. Add `rejects_bad_unwind_metadata_before_registration` for misalignment, unsorted/overlapping ranges, nonexecuting function/handler addresses, inaccessible unwind records, a truncated multi-slot opcode or trailer, a repeated chain address, a 33rd link and fixups that alter validated unwind bytes. Verify absent tables are valid. Add `size_versioned_load_config_has_typed_readiness` with absent, metadata-only with a valid cookie slot, short, guard-instrumented, dynamic-relocation and hybrid cases. Add `unwind_registration_recovers_the_synthetic_caller_at_both_bases` asserting lookup is absent before registration, the OS resolves the mapped entry afterward, and virtual unwind restores a known return PC and stack pointer from the fixture. Assert failed readiness never publishes callbacks.
- [ ] Run `cargo nextest run -p emax-pe -p emax-loader`; expect the new metadata and runtime tests to fail on the baseline.
- [ ] Implement those parsers using checked spans, documented version 1 opcodes and backed trailers. Validate and classify guard flags and referenced load-config features with a typed error for unsupported forms. Verify the mapped metadata still matches the validated bytes after relocation and IAT/TLS writes. Register with `RtlAddFunctionTable` after protections are finalized and before any title callback or entry. Use an owned guard to unregister before mapping release on recoverable errors. Keep its backing read-only and alive. Preserve host CFG policy.
- [ ] Re-run `cargo nextest run -p emax-pe -p emax-loader`; expect both synthetic bases and negative readiness cases to pass on Windows.
- [ ] Review Win32 input and unwind lifetime, then commit with `feat: validate and register title unwind metadata`.

### Task 4 — Replace describe-then-pin with an acquired S3 range

**Consumes** `TitleVa` from Task 1, the existing backing kinds and `WindowTable` open/retire path.

**Produces** `pub unsafe trait TitleMemory: Send + Sync` with `fn try_pin(&self, va: TitleVa, len: u64) -> Option<TitleRange>` and `unsafe fn unpin(&self, range: &TitleRange)`. `TitleRange::va` is `TitleVa`. Inside the GPU module, `RangePin` owns the acquired range and an `Arc<dyn TitleMemory>`, and releases once when dropped. Every successful acquire has one matching release after last use. Only the GPU guard issues this release in production.

- [ ] Add a compile-fail trait example. Add `pin_linearizes_against_range_mutation` with deterministic barriers around both race orders, and `every_successful_acquire_is_released_once` for gated, partial open failure and normal retirement with resource-release order assertions. Include a pinned section handle and checked offset/length, and a repeat acquisition of the same range.
- [ ] Run `cargo test -p emax-gpu --doc` and `cargo nextest run -p emax-gpu -E 'test(/pin|window|range/)'`; expect the new contract or assertions to fail.
- [ ] Document the provider's synchronization and kind-specific backing lifetime. Have the worker acquire before gating or opening. Transfer the guard to the window only on success and drop heap/view resources before the guard. Update the current synthetic providers with `unsafe impl` and checked fixture lifetimes. Leave real registry implementation to roadmap A2.
- [ ] Re-run the filtered commands on WARP and run `cargo check --workspace --all-targets`; expect passing tests and every provider converted at the intended boundary.
- [ ] Review the unsafe trait/guard and commit with `fix: acquire title ranges before GPU heap open`.

### Task 5 — Define a bounded manifest and a fixed runtime snapshot

**Consumes** Existing `Bound`, `Mapped`, unresolved-import and stub-panic distinctions. Task 6 owns Win32 IPC setup.

**Produces** Wire v2 as newline-delimited `Session { version }`, `Bound { id, dll, import, rule }`, and terminal manifest frame `Mapped { preferred_base, actual_base, relocated, import_count }`. Startup refusal may send one typed `Refused { reason }` in place of `Mapped`. All fields following `Session` use the same version. `ImportId(u32)` is the manifest index. `decode_manifest<R: Read>(reader: R) -> ManifestDecode` retains partial evidence and a bounded failure reason. A validated runtime snapshot holds the first terminal word and acquired counts. `fold_outcome(manifest: ManifestDecode, snapshot: Option<RuntimeSnapshot>, child_status: ChildStatus) -> RunReport` is pure.

- [ ] Add `manifest_limits_and_order_are_enforced` with duplicate IDs, count mismatch, missing final frame or newline, excess string bytes, unknown version and oversized frame/total. Assert retained capacities stay under their caps and error diagnostics are bounded. Add `terminal_record_requires_matching_status_and_declared_rule` covering no record, out-of-range ID, inconsistent base/relocation flag, unresolved-vs-panic distinction, bad tags, successful return including code zero, refusal, timeout and conflicting raw status. Add `runtime_counter_and_terminal_layout_are_fixed` covering 4 KiB alignment offset, one first-writer winner, maximum index, saturating count and lack of per-call frame production.
- [ ] Run `cargo nextest run -p emax-loader -p emax-launcher -E 'test(/manifest|terminal|counter|fold/)'`; expect the new v2 interfaces or assertions to fail.
- [ ] Implement the wire limits and stable IDs. Freeze the bind manifest before publishing its final `Mapped` frame. Permit only bounded, diagnosed startup refusal reasons before native execution. Allocate `4096 + 262_144 * 8` bytes of mapped-layout storage. Encode the single terminal word as `kind << 32 | payload`, using kind values 1/2/3 and the spec's payloads. Model trusted views and atomic access in a narrow runtime snapshot API, with no public raw mutation. Fold exit/timeout using the independently observed process state, and label unknown exits and protocol damage explicitly. Record possible counter saturation. Keep the legacy host in place until Task 6 wires both ends together.
- [ ] Re-run the filtered command; expect every frame, terminal and cap test to pass.
- [ ] Review the wire invariants and commit with `feat: define bounded A5 launch telemetry`.

### Task 6 — Connect the launcher and host over owned Windows IPC

**Consumes** Task 2 boot config and base modes, Task 3 readiness errors, Task 5 wire and snapshot.

**Produces** `RunOptions<'a> { base_policy: BasePolicy, timeout: Duration, title_args: &'a [OsString] }` and `run_title(title_dir: &Path, exe: Option<&str>, host: &Path, scratch: &Path, options: RunOptions<'_>) -> Result<RunReport, RunError>`. Persist run schema version 2 with raw optional child exit code, outcome, timeout, protocol completeness, mapped/relocated flags, bounded import rows, per-import counts, saturation and an optional first trap. Missing confirmation produces an explicit incomplete report when the launcher can write it. Return the verified title/host status for confirmed outcomes, `0xE0A0_0004` for a parent timeout, and `1` for a launcher or protocol failure. Preserve the raw code independently of the launcher result.

- [ ] Add `title_command_line_round_trips_windows_quoting`, `bootstrap_is_absent_from_the_curated_environment`, `descriptor_is_bounded_and_uses_private_scratch`, `only_allowlisted_handles_are_inherited`, `leaked_writer_does_not_hold_launcher_shutdown`, `timeout_records_partial_report_and_reaps_the_host`, and `oversized_persisted_report_is_explicitly_incomplete`. Check empty, Unicode and backslash/quote arguments, bogus direct-host configuration, reserved timeout status, deadline races, and forced relocation. Add a child fixture that writes fake JSON to stdout and real telemetry over IPC. Assert stdout cannot affect the fold.
- [ ] Run `cargo nextest run -p emax-launcher -E 'test(/command_line|bootstrap|descriptor|handles|writer|timeout|stdout|oversized_persisted/)'`; expect the new launch contract tests to fail.
- [ ] Add `--require-preferred`, `--timeout <positive seconds>` (default 120) and arguments after `--`. Reject conflicting relocation flags and timeout overflow. Build the Win32 command line, canonical CWD and sorted minimal environment with a single registered, expiring `EMAX_BOOT` variable. Pass host-only data in bounded `emax-boot.json` in unique private scratch outside the input tree and scrub the bootstrap variable before any native code. Spawn the host by absolute path with an explicit handle list. Open the report writer, fixed unnamed page-file-backed mapping and bounded stderr transport with scoped ownership. Complete and close the startup manifest before title attach. Update counts and claim terminal outcome atomically without an I/O call from a stub or trap. A fatal trap uses current-process termination with the winning status and skips DLL detach. The launcher waits with a deadline, closes duplicate child ends promptly, cancels pending readers when needed, and reads the snapshot only after confirmed termination. Use a bounded cancellation path for report and stderr. Cap report serialization and persist explicit partial output on a budget overrun, failed readiness, invalid protocol or unsuccessful shutdown.
- [ ] Re-run the filtered command plus `cargo nextest run -p emax-loader -p emax-launcher`; expect all selected tests to pass and direct host/bootstrap failures to remain typed.
- [ ] Review every inherited handle and cleanup path and commit with `feat: run the title host with bounded dedicated IPC`.

### Task 7 — Prove preferred and relocated synthetic boot

**Consumes** Tasks 1–6 and the existing synthetic-title generator.

**Produces** The A5a evidence and a passing synthetic prerequisite for A5b.

- [ ] Extend the fixture with modes that check loading-thread and worker TLS template/zero fill, title command line and CWD, a delay IAT call, an unknown import from ordinary entry and from forwarded thread attach, a bounded hang, and deterministic one-call and 100,000-call stub modes. Assert `0x45` on happy paths at both bases, matching terminal trap and process status for each trap mode, and a partial timed-out report for the hang. In `run_test_title_stub_traffic_is_constant` assert exact count for both workloads, identical startup frame count/wire bytes/report-storage capacity, and no counter saturation. Keep manifest and stub IDs identical across both modes.
- [ ] Run `cargo xtask gen-test-title` then `cargo nextest run -p emax-launcher --run-ignored only -E 'test(/test_title/)' --no-tests=fail`; expect the new fixture modes to expose missing cases before integration.
- [ ] Wire the synthetic imports, modes and assertions through the existing generator. Use synthetic data and neutral fixture names. Confirm the generated title has callable unwind coverage. Keep the existing rule table order and deliberately missing rule separate from legitimate boot APIs.
- [ ] Run the gate below and record measured startup frames, encoded bytes and retained protocol capacity for both stub workloads. Leave any changed snapshots pending for owner review. Ask for the required review before treating the gate as green.
- [ ] Commit the synthetic fixture and its tests with `test: prove bounded loader behavior at both bases`.

## A5a gate

```powershell
cargo check --workspace --all-targets
cargo nextest run --workspace
cargo test --doc --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
cargo xtask policy
cargo xtask gen-test-title
cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)' --no-tests=fail
```

Record exact outputs, Windows build, expected status for each mode and fixture metrics. Keep the A5b work gated on synthetic verification, including owner review of any required snapshot changes. This plan does not authorize a real-title run during A5a.
