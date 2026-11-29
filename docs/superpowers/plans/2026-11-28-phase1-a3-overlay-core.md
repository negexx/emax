# Phase 1 A3 copy-on-write overlay core implementation plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal** Provide a reopenable, synthetic-tested filesystem view that preserves title files and persists writes and whiteouts in a separate directory.

**Architecture** Put the checked namespace, session state, and core filesystem operations in a new `emax-loader::overlay` module. Keep a read-only base and a private NTFS overlay with separate data, marker, and staging directories. Per-path leases guard publication and open handles.

**Tech stack** Rust stable, edition 2024, Windows 11 and local NTFS, the workspace `windows` bindings and nextest.

**Spec** [Approved A3 overlay design](../specs/2026-11-28-phase1-a3-overlay-design.md)

## Global constraints

- Use explicit disjoint roots. The base remains read-only and unchanged for the lifetime of the overlay. An in-place update requires a fresh overlay. Reopen checks base directory identity and format, with no full-tree content scan.
- The visible order is published overlay entry, exact whiteout, then base entry. Only absence falls through. Stage new data and markers on the overlay volume. Preserve native flush semantics for ordinary writes.
- Use ordinary case-insensitive Win32 names on local NTFS. Reject unsupported paths, reparse points, ambiguous aliases, and multi-link mutable files. Use typed errors and documented FFI invariants.
- Use synthetic files and Windows tests. Assert zero writes through the base, including when copy, publication or deletion fails. Assert copy counts and bytes deterministically.
- KERNELBASE hooks, host/bootstrap changes, launch-profile selection, rename, directory removal, delete-on-close, writable mappings, and full Win32 sharing behavior belong to the separate A3 integration follow-up.

## Review focus

- A path using another spelling of the same root or file cannot acquire a second logical identity or lead writes outside the overlay (Tasks 1–3).
- A crash while initializing, or stale staging data next to a live save, cannot cause reopen to discard published content (Tasks 2 and 6).
- A live file handle keeps its path lease and root session lock after the original overlay owner is dropped (Tasks 2–3).
- A failed delete after marker publication preserves the prior visible overlay file, and a later successful delete keeps the underlying base hidden across reopen (Tasks 5–6).
- Enumeration and copy-up may run concurrently. A staged partial write stays invisible, and unrelated paths can make progress during a large copy (Tasks 4–6).

## Files and order

| Task | Files | Responsibility |
|---|---|---|
| 1 | `crates/emax-loader/src/overlay/{mod,path,winfs,error}.rs`, `crates/emax-loader/src/lib.rs`, `crates/emax-loader/Cargo.toml` | Checked relative paths, verified roots and safe Windows filesystem wrappers |
| 2 | `crates/emax-loader/src/overlay/{mod,store,error}.rs` | Session lock, root record, state directories and reopen |
| 3 | `crates/emax-loader/src/overlay/{mod,resolve,lease,error}.rs` | Layer selection, typed file handles and per-path leases |
| 4 | `crates/emax-loader/src/overlay/{mod,store,write}.rs` | Writable opens, copy-up, publication and bounded work |
| 5 | `crates/emax-loader/src/overlay/{mod,store,resolve,directory}.rs` | Whiteouts, file deletion, directory creation and enumeration |
| 6 | `crates/emax-loader/src/overlay/recovery_tests.rs`, `crates/emax-loader/tests/overlay_core.rs`, and overlay-local test seams | Child-process recovery and the full synthetic integrity gate |

Sequence Tasks 1–5 through the shared module and storage interfaces. Draft Task 6 fixture infrastructure in parallel once the API below is fixed, with file ownership separate from the core tasks. Tests live beside their implementation or in the named integration test. Reserve any required manifest and module-registration edits with the A5 owner. Use the configured implementation and review workflow, with a fresh reviewer per completed task. Keep A5 and pre-existing working changes out of the A3 task commits.

### Task 1 — Define and validate the Windows namespace

**Consumes** Current workspace `windows` version and Windows-specific test helpers where available.

**Produces** `OverlayPath::parse(path: &Path) -> Result<OverlayPath, OverlayError>` for nonempty title-relative paths and `OverlayPath::root() -> OverlayPath` for root enumeration. Internal `CheckedRoots::open(base: &Path, overlay: &Path) -> Result<CheckedRoots, OverlayError>` accepts caller-created directories and carries verified roots and the base volume/file ID. `OverlayError` exposes invalid or unsupported path, root overlap, unsupported backing, and typed I/O failures.

- [ ] Add `relative_path_rejects_win32_aliases_that_change_resolution` with table-driven assertions for rooted, drive-relative, parent, namespace/device, ADS, reserved-device, trailing-dot/space, and ordinary Unicode names. Add `roots_reject_overlap_before_creating_state` for same root, case alias, both nesting directions and a junction ancestor. Add `checked_entries_refuse_reparse_points_and_mutable_hard_links` for final and intermediate reparses, a symlink or junction to an off-root sentinel, and a mutable hard link to the base. Verify sentinels and parents remain unchanged.
- [ ] Run `cargo nextest run -p emax-loader -E 'test(/overlay::path|overlay::winfs/)'`. Expect the new path and identity assertions to expose the missing implementation.
- [ ] Register the overlay module and implement its checked Windows filesystem access. Validate original components before accidental normalization and retain the actual long-name identity of opened components. Apply the same case-insensitive name comparison to both layers, while letting native lookup detect aliases and refusing unsupported collisions or case-sensitive directories. Verify containment by root and ancestor identity. Refuse reparse ancestors before use, and check type/link metadata on the same mutable file handle before writing or truncating it. Add only the binding features used by this module.
- [ ] Re-run the filtered suite. Expect all invalid paths and link cases to fail closed, legitimate paths to resolve, and the fixture base to remain unchanged.
- [ ] Review the path and handle boundary, then commit with `feat: validate A3 overlay paths and roots`.

### Task 2 — Open and reopen a private overlay session

**Consumes** `CheckedRoots` and literal path validation.

**Produces** `Overlay::open(base: &Path, overlay: &Path) -> Result<Overlay, OverlayError>`. Internal `Session` owns root handles and the exclusive lock. Storage exposes `data`, `whiteouts`, and `staging` areas to later tasks. A whiteout is an empty regular file under `whiteouts` at the validated relative path. Distinct typed outcomes cover root busy, wrong base identity, and unsupported or unfinished format.

- [ ] Add `overlay_session_reopens_with_its_base_identity`, `second_overlay_session_is_busy`, and `overlay_init_refuses_unknown_state_without_modifying_it`. Assert successful create/reopen against one base, rejection of a different base, no metadata modification on a rejected reopen, and simultaneous contenders yield exactly one owner. Add `reopen_discards_only_unpublished_staging` and cover a recognized interrupted init, an unexpected root entry and a staged reparse or hard link. Assert data and whiteout trees are untouched by startup cleanup.
- [ ] Run `cargo nextest run -p emax-loader -E 'test(/overlay::store/)'`. Expect session and reopen tests to fail until ownership and storage exist.
- [ ] Claim a private existing root under an exclusive OS handle and publish a bounded version-1 root record containing base volume and directory file ID. Allow recognized partial initialization after a crash and refuse unrelated content. Initialize internal data, whiteout and staging directories. Validate their types, locations and identities. On reopen inspect root metadata and recognized unpublished staging only. Share the session guard with the file handles added in Task 3.
- [ ] Re-run the filtered suite. Expect one active session per root, correct typed refusal paths, and no data-tree traversal or edits on reopen.
- [ ] Review partial init, session lifetime and cleanup, then commit with `feat: persist and reopen an A3 overlay session`.

### Task 3 — Resolve existing files and hold logical path leases

**Consumes** `OverlayPath` and `Session` from Tasks 1–2.

**Produces** `Overlay::open_read(&self, path: &OverlayPath) -> Result<OverlayFile, OverlayError>`. Internal `resolve(&Session, &OverlayPath) -> Result<ResolvedEntry, OverlayError>` distinguishes overlay, whiteout, base and missing entries with file kind. Provide a checked base-layer lookup for deletion to use when a visible overlay file shadows a base file. `OverlayFile` implements `Read` and `Seek` for a read handle. It owns the path lease and a session reference. Internal `LeaseTable::try_read` and `LeaseTable::try_write` acquire shared or exclusive leases by validated logical path.

- [ ] Add `resolve_uses_overlay_then_whiteout_then_base`, `resolve_never_falls_back_after_a_backing_error`, and `base_read_creates_no_overlay_content`. Add `case_aliases_share_one_path_lease` and `file_handle_keeps_session_busy_after_overlay_drop`. Assert multiple readers coexist, a competing exclusive lease returns `Busy`, unrelated paths can acquire leases, and closing the final handle releases the OS session lock. Test invalid file/directory collisions and an overlay path where lookup fails for a reason other than absence.
- [ ] Run `cargo nextest run -p emax-loader -E 'test(/overlay::resolve|overlay::lease/)'`. Expect the new resolution and locking behavior to be missing.
- [ ] Implement merged precedence and apply lease ownership while resolving and opening a file. Reuse the same relative name identity for leases, markers and layer lookup. Open base files for read only. Keep owned file handles private inside the lease wrapper. Release the Windows file handle before releasing the path lease and session lock. Give directory/file conflicts and backing I/O errors separate typed results.
- [ ] Re-run the filtered tests. Expect correct visibility and busy behavior and zero overlay-content writes for reads.
- [ ] Review lease ownership and error fall-through, then commit with `feat: resolve A3 overlay reads under path leases`.

### Task 4 — Implement bounded copy-up and writable opens

**Consumes** `Overlay::open_read`, the path lease and layer selection.

**Produces** `Overlay::open_write(&self, path: &OverlayPath, disposition: WriteDisposition, access: WriteAccess) -> Result<OverlayFile, OverlayError>`. `WriteDisposition` is `OpenExisting`, `CreateNew`, `OpenOrCreate`, `Replace` or `Truncate`. `WriteAccess` is `ReadWrite` or `Append`. Append is content-preserving and writes at end of file. `OverlayFile` gains write and flush operations scoped to its access.

- [ ] Add `first_writable_open_copies_once_and_reopen_copies_nothing` using a 1 MiB synthetic file, asserting one copy-up and 1 MiB of source bytes on the first content-preserving writable open and zero on repeat and reopen. Add `truncate_and_replace_copy_zero_base_bytes` and `write_dispositions_respect_merged_visibility` for visible, missing, replaced and whiteouted entries, append, and an existing directory. Add `failed_copy_never_publishes_partial_data` and `a_stalled_copy_does_not_block_an_unrelated_writer` with a deterministic barrier. Assert a losing first writer or case alias cannot publish another copy over the winner.
- [ ] Run `cargo nextest run -p emax-loader -E 'test(/overlay::write/)'`. Expect the writable-open tests to fail on the missing behavior.
- [ ] Implement the disposition table. Claim the exclusive path before deciding whether a copy is necessary. Stream preserved data with a 64 KiB buffer into a new independent file in staging. Close or retain handles as needed for same-volume publication, and publish only when a usable destination handle can be handed to the caller. A failed pre-publication step preserves the previous view. Use a non-overwriting publish for a missing destination and fail on an unexpected collision. Build empty files for base truncation/replacement and preserve native flush semantics for subsequent writes. Avoid holding a global lock during streaming. Add test-local accounting for base bytes and copy-ups.
- [ ] Re-run the filtered tests. Expect exact copy counts, no partial visibility, no off-root writes, and independent-path progress.
- [ ] Review all mutation and failure paths, then commit with `feat: copy up A3 overlay files on first write`.

### Task 5 — Persist whiteouts and merge directory views

**Consumes** Checked paths, exclusive leases, resolver and staged publication from Tasks 1–4.

**Produces** `Overlay::delete_file(&self, path: &OverlayPath) -> Result<(), OverlayError>`, `Overlay::create_dir(&self, path: &OverlayPath) -> Result<(), OverlayError>`, and `Overlay::list_dir(&self, path: &OverlayPath) -> Result<Vec<DirectoryEntry>, OverlayError>`. `DirectoryEntry` gives the visible long name and file/directory kind.

- [ ] Add `base_delete_stays_hidden_after_reopen_and_recreate_is_visible`, including create-new over a whiteout and deleting the recreation. Add `overlay_only_delete_creates_no_whiteout` and `failed_delete_preserves_the_previous_visible_entry` for failure after whiteout commit. Add `list_dir_merges_names_once_with_case_aliases_and_whiteouts`, `list_dir_never_shows_staging_or_walks_descendants`, and `new_directories_have_no_copied_children`. Assert busy on deletion with a live handle, forbid v1 directory removal or file-to-directory replacement over a whiteout, and verify physical base paths and bytes are identical.
- [ ] Run `cargo nextest run -p emax-loader -E 'test(/overlay::directory/)'`. Expect the new directory and deletion tests to fail on missing behavior.
- [ ] Publish an exact marker before removing an overlay file that has a base counterpart. Keep that marker if the overlay file remains visible or is recreated. Delete overlay-only files directly. Create ordinary directories under visible parents, materializing overlay parents as needed. Merge only immediate children using the resolver's name identity. Skip masked base names and keep deterministic order for a quiescent namespace. A listing may observe either side of a concurrent mutation and cannot expose staging data.
- [ ] Re-run the filtered tests. Expect correct whiteout persistence, directory visibility, explicit unsupported results and an unchanged base.
- [ ] Review delete ordering and namespace merge, then commit with `feat: persist A3 whiteouts and merge directories`.

### Task 6 — Prove recovery and the synthetic acceptance gate

**Consumes** Tasks 1–5 and their public overlay APIs.

**Produces** A Windows integration suite that proves clean reopen, interrupted publication and byte-identical install behavior. This completes the core slice.

- [ ] Add `overlay_core_survives_interrupted_publication` as a crate unit test in `src/overlay/recovery_tests.rs`. Spawn the current test executable with a named child test and private fixture state. Synchronize termination after staging a partial copy, before publishing a base-only whiteout, after publishing it, and after publishing the whiteout for a shadowing overlay file but before removing the file. Assert the respective visible results are unchanged base, unchanged base, hidden base and intact prior overlay content. Confirm the session lock is released and staging is never listed. In `tests/overlay_core.rs`, add `overlay_core_preserves_read_only_install_across_reopen` using the public API, mixed file operations and a before/after manifest of all base paths and bytes. Use an OS-enforced read-only base for that fixture and restore any test ACL changes at cleanup.
- [ ] Run `cargo nextest run -p emax-loader -E 'test(/overlay_core/)'`. Expect new failure oracles to identify any missing recovery seam before adding it.
- [ ] Add only the test-local publication and synchronization seams needed for those fixtures. Keep the fault injection under `cfg(test)` and use a bounded wait and reap each test child. Record source bytes for initial read, first copy-up, repeated writable open, reopen and truncate. Verify no install or data-tree scan occurred on reopen. Keep synthetic fixtures outside shared working data.
- [ ] Re-run the integration suite and the Windows gate below. Record the actual output and deterministic workload results. Get the required task and branch reviews before marking the core complete.
- [ ] Commit the recovery tests with `test: verify A3 overlay recovery and install integrity`.

## Windows verification gate

```powershell
cargo check --workspace --all-targets
cargo nextest run --workspace
cargo test --doc --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
cargo xtask policy
```

If required by the repository's branch-review workflow, also run the existing generated-title gate:

```powershell
cargo xtask gen-test-title
cargo nextest run --workspace --run-ignored only -E 'test(/test_title/)' --no-tests=fail
```

The generated test title still uses A5's existing file behavior at this point. Record the A3 core result and open the integration follow-up only after A5a settles and the team can agree on hook scope from local evidence. Carry forward the core's mount, path, and lease contracts and add a hooked synthetic-title test before counting the roadmap A3 gate as met.
