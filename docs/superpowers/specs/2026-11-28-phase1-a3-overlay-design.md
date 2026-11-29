# Phase 1 A3 copy-on-write overlay core

**Date** 2026-11-28

**Status** Approved. See the [A3 overlay core implementation plan](../plans/2026-11-28-phase1-a3-overlay-core.md).

**Roadmap** Phase 1 A3 (files) and review finding A5 (missing hooks and overlay). See the [Phase 1 scope](2026-11-26-phase1-scope-and-slice-a1-design.md) and the [A5a/A5b design](2026-11-28-loader-hardening-and-a5-observation-design.md).

## Goal and delivery

Give a title a writable view of its install while keeping the install read-only. Keep new files, changed files, and deletions when the same overlay is reopened. The core can be built and verified with synthetic directories while A5 work continues. The roadmap's full A3 gate also requires KERNELBASE integration and a synthetic title run.

- **Core slice.** Implement file and directory resolution, file opens and mutations, copy-up, persistent whiteouts and immediate-child enumeration. Verify the core on Windows with synthetic files. Keep production host registration and the import table outside this slice.
- **Integration follow-up.** Wire one overlay session into the A5a host after its bootstrap and binder have settled. Choose the title/profile paths and forward the supported file APIs through the core. Select the first hook set using local A5 evidence and generated-title fixtures. Run a synthetic title with an enforced read-only install and confirm the install stays byte-identical. The follow-up specifies access to paths outside the title namespace and how operations on real Win32 handles preserve the supported sharing semantics.

A3 core success means correct file visibility and persistence, zero writes through the base layer, and bounded per-operation work. The existing A5 runbook continues to require a read-only input directory.

## Approaches

- **Reopenable disk overlay, selected.** The caller supplies a read-only install root and a separate private overlay directory. Writable content and base-file deletions are durable across clean reopen. Only the first writable open that needs the original contents copies data from the base. A fresh overlay directory gives tests and disposable runs the same behavior with a clean state.
- **Per-run scratch overlay.** Lifecycle and reset are simpler, and each run starts from the same install. Saves and whiteouts vanish at the end of the run, and repeat runs can repeat copy-up work. This remains a supported use of the same core with a temporary root.
- **Hooks and overlay in one change.** Tests would exercise the actual imports early, but this shares host and binder integration points with A5a. A core-first slice lets us settle persistence and path semantics in isolation.

## Supported namespace

- Run on Windows 11 with ordinary local NTFS directories. A session takes two explicit roots. Verify roots by filesystem identity and containment, including aliases, before creating state. Reject equality or overlap in either direction, reparse roots and roots whose path traverses a reparse point. Hold the base root read-only. Use private directories and permissions to exclude external mutation of overlay state while the core is running.
- Core operations accept a validated **relative title path** made of Win32 filename components. Support ordinary case-insensitive names, Unicode and spaces. Reject ambiguous or unsupported paths with typed errors before mutation, including rooted, drive-relative and device paths, parent traversal, alternate streams, reserved names, trailing dots or spaces, and reparse points in any traversed component. Allow ordinary case variants of a long name. Reject alternate short-name spellings if a lookup resolves to a different long-name identity. Use one Windows-compatible name identity for resolution, whiteouts, enumeration and locking. Refuse directory case-sensitivity modes or spelling collisions the core cannot represent.
- Check file type and backing before issuing any mutation. Treat a multi-link file in the writable or metadata trees as unsupported. Copy base bytes into a new independent file and do not propagate source ACLs, link state, or reparse metadata into the writable tree. Resolve and use checked entries within the lifetime of the operation. Windows aliases and links are relevant even when strings appear to describe disjoint roots. [Windows names and namespaces](https://learn.microsoft.com/en-us/windows/win32/fileio/naming-a-file) · [Hard links and junctions](https://learn.microsoft.com/en-us/windows/win32/fileio/hard-links-and-junctions)
- The supported environment is an immutable/read-only base and a private overlay owned by this session. The overlay API is a compatibility feature for a trusted title. Windows ACLs on the install still enforce read-only access for native code that reaches the OS outside the hooks.

## On-disk state and lifetime

A versioned root record identifies the base directory by volume and file ID. Opening a new overlay claims an empty root, initializes state, and publishes the record only after initialization. Reopening an existing overlay checks its version and base identity before opening files. Refuse a mismatched base or unexpected root contents. An interrupted initial setup can be retried only if the remaining state is identifiable as this format's unfinished setup.

One overlay belongs to one unchanged base installation across all its sessions. After an in-place title update the caller selects a fresh overlay. Directory identity can detect a different root and cannot detect a patch within that root. Reopen performs no content scan. Automatic patch detection and save migration are follow-up decisions. If the core encounters a backing type or namespace collision when resolving a path, return a typed conflict.

Use separate internal locations for writable content, exact-path whiteouts and staged work. Metadata names live outside the title-visible namespace. Whiteouts and data use the same Windows name identity and directory layout. An exclusive session lock covers the overlay root and stays live while any core file handle remains usable. A second opener gets a typed busy result. On reopen, discard only identifiable unpublished staging objects from the overlay's staging area. Startup cost depends on fixed root metadata and leftover staging work, with no scan of the install or the overlay data tree.

## File and directory operations

Lookup order is **published overlay entry → exact whiteout → base entry**. Treat failed access and unsupported entries as errors. Fall back only on absence. Merge immediate children from the two backing directories, replacing a base name with any visible overlay name and filtering whiteouts with the same name identity. Enumeration order is deterministic in a quiescent directory. It is a directory-local operation, with no recursive walk.

| Operation | Core behavior |
|---|---|
| Read an existing file | Use the selected layer with read-only access. Opening a base file creates no overlay data. |
| Open writable and keep contents | Use existing overlay data or stream the base file to a staged independent copy. Publish within the overlay volume only after copying succeeds. A failed copy leaves the previous path visible. |
| Create new or open-or-create | Check existence in the merged view. Create-new fails on a visible entry. Open-or-create preserves existing contents when present. A whiteout makes the name absent. |
| Replace or truncate | Replace creates an empty writable entry even if absent. Truncate requires a visible regular file. Both use an empty overlay file when the base supplied the prior contents and copy zero base bytes. |
| Append | Preserve existing bytes where applicable and append through a writable overlay handle. |
| Delete a file | If a base file exists, publish its whiteout first. Then remove any overlay file. An existing overlay object wins over the marker until its removal succeeds. If the name exists only in the overlay, remove it directly. A subsequent create can become visible over a retained whiteout. |
| Create or list a directory | Create an absent directory under a visible parent. Materialize overlay parent directories as needed without copying base children. List the immediate merged view. Reject file-to-directory replacement at a whiteouted name in v1. |

Use typed open dispositions and return owned file handles with the required read/write access. Avoid public writable backing paths. Serialize resolution and publication per logical path, including case aliases. Multiple readers can hold one path. A writer or deletion with conflicting live handles receives a typed busy error. Unrelated paths can do I/O concurrently and can share creation of internal parent directories. Listing a directory during mutation may reflect either side of that mutation and never exposes staged contents.

The first version covers regular files and ordinary directories. File or directory rename, directory deletion, Win32 delete-on-close, writable file mapping, and exact Win32 share-mask semantics are follow-up capabilities. The core returns an explicit unsupported error where applicable.

## Recovery and work bounds

Publish staged copies and whiteouts with a same-volume rename after enough validation and I/O to make the new state usable. Never read staged files through the merged namespace. For delete, metadata-first ordering keeps the old overlay file visible if the host stops before removing it, and keeps the base hidden afterward. A denied deletion preserves the visible prior entry. Reopen recovers the visible state after host interruption during copy-up and whiteout publication. Ordinary writes to a previously opened overlay file retain native file and flush semantics. Full crash durability across power loss and multi-file transactions are outside this contract. [Windows rename information](https://learn.microsoft.com/en-us/windows/win32/api/winbase/ns-winbase-file_rename_info)

Stream first copy-up with fixed working storage and copy each original byte at most once for a successful copy-up. Repeated opens of an already materialized file, reopening the session, and replacement/truncation copy zero base bytes. Resolve one path at a time. Bound metadata to the involved path and directory. Report failures as typed errors and release temporary state and path reservations after a failed operation.

## Verification and handoff

- Use Windows synthetic filesystem tests for lookup precedence, dispositions, append, delete/recreate, directory merge, persistence after close/reopen and rejection of an overlay bound to a different base. Compare the base tree's paths and bytes before and after, including files visible only in the base. Exercise both disposable and reused overlay roots.
- Inject a failed copy and isolate host interruption in a child at publication boundaries. Cover a pending copy, a base-file whiteout, and a whiteout already published while overlay data still shadows it. Verify reopen presents an intact old or fully published new entry and that no staging file appears in a listing. Test busy on a second session and lock release after child exit.
- Use synthetic path and alias fixtures for nested/equal roots, case aliases, traversal, special names, a junction or symbolic link in a traversed component, and a writable hard link to a base file. Check that refused access leaves both the base and an off-root sentinel intact. Exercise multiple readers, a conflicting writer/delete, and simultaneous first writes to the same and unrelated files.
- Record source bytes copied and number of copy-ups for a known-size synthetic base file. Initial read, repeated writable opens, reopening and truncation must copy zero bytes. The first content-preserving write copies exactly the base length. Use deterministic counters for this gate. Any wall-clock benchmark records Windows build, file size and storage setup separately.
- Run the repository's documented Windows verification gate for the core. Later KERNELBASE integration adds the generated-title check with a read-only install, default cases and explicit unsupported calls. Keep all fixtures synthetic and review any changed snapshots with the owner.

Put the core and its synthetic tests in an isolated loader module. Coordinate the module registration and any binding feature changes with A5's owner. Internal module split, versioned marker encoding, bounded copy buffer size and fixture mechanics are builder choices. The follow-up owns host bootstrap, product overlay directory selection, API interception and the real-title decision.
