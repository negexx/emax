---
paths:
  - "**/tests/**"
  - "**/snapshots/**"
  - "**/benches/**"
  - ".config/nextest.toml"
---

# Tests — nextest + insta

- The runner is `cargo nextest run`; each test gets its own process, so loader and GPU tests may crash or lose the device without killing the run. Doctests still need `cargo test --doc`.
- Set per-test timeouts in `.config/nextest.toml` (`slow-timeout`); GPU and replay tests go in a nextest test group with `max-threads = 1` so they don't fight over the adapter.
- Use `insta` for output that is large but stable: IR dumps, DXIL disassembly, `report.json`, import tables. Snapshot files live next to the test under `snapshots/` and are reviewed like code. Use redactions (`insta` `redactions` / `with_settings!`) for paths, timestamps and adapter names.
- Never accept snapshots in an agent session; leave them pending for the user (`cargo insta review`).
- Tests that need game files are `#[ignore]` with a reason string and read `EMAX_GAME_DIR`; they never run on hosted CI and never write snapshots containing game data.
- Ignored tests that need the generated test title (`cargo xtask gen-test-title`) have `test_title` in their name or module path; hosted CI selects them with `--run-ignored only -E 'test(/test_title/)'`. Game-data tests (`EMAX_GAME_DIR`) use a `game_data_` name prefix and never contain `test_title` anywhere in their path. Never use `--run-ignored all` in a hosted workflow.
- GPU tests choose the adapter from `EMAX_TEST_ADAPTER` (`warp` default, `hw`); assert on results, not timing.
- Perf numbers belong in replay benchmarks on the reference machine, not in unit tests.
- Test names describe behaviour: `opened_heap_rejects_tile_mapping`, not `test_heap_2`.
