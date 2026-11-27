# emax

emax is a from-scratch Xbox Series to Windows PC compatibility layer, written in Rust. It runs a title's native x64 code on the PC: a custom PE loader binds its imports, the console libraries are reimplemented or passed through to Windows, RDNA2 shaders are recompiled to DXIL, and D3D12 draws the frames.

Target: GTA VI (Xbox Series 1.0.2.1) at a steady 30 fps on Windows with an AMD RDNA2+ GPU. The design is in `.claude/docs/architecture.md` and the audit `Xbox Series → PC compatibility layers architecture audit.md`.

emax ships no game data, keys or decryption code. It only reads files the user supplies, and it never writes to the game folder.

## Licence

GPL-3.0-or-later. See [LICENSE](LICENSE).

## Credits

Parts of the shader compiler are ported or adapted from [VIctory](https://github.com/fxceless/victory-fork) (GPL-3.0-or-later), pinned at commit `4c60466140f4`. Each ported file carries a header naming the upstream path and what changed.

The RDNA2 decoder tables are generated from [AMD's machine-readable ISA XML](https://gpuopen.com/download/machine-readable-isa/latest/) (`2026-08`), with the source archive's SHA-256 in `xtask/sdk-pins.txt`. The decoder's encoding tests compare against [LLVM's AMDGPU MC tests](https://github.com/llvm/llvm-project/tree/main/llvm/test/MC/AMDGPU) at `llvmorg-23.1.6`, pinned the same way.

## Commands

| Task | Command |
|------|---------|
| One-time tools | `cargo install cargo-nextest cargo-insta --locked` |
| Fetch deps | `cargo fetch` |
| Typecheck | `cargo check --workspace --all-targets` |
| Test | `cargo nextest run --workspace` |
| Doctests | `cargo test --doc --workspace` |
| Snapshot review | `cargo insta review` |
| Lint | `cargo clippy --workspace --all-targets -- -D warnings` |
| Format check | `cargo fmt --all -- --check` |
| No-game-data policy | `cargo xtask policy` |
| Build | `cargo build --workspace --release` |
| Run a title | `cargo run -p emax-launcher --release -- <title-dir>` (launcher CLI shape is decided in phase 1) |
| Inspect a title | `cargo run -p emax-launcher -- inspect <title-dir>` |

GPU tests run on WARP by default. Set `EMAX_TEST_ADAPTER=hw` to run them on the real card. Tests that need game files are skipped unless `EMAX_GAME_DIR` is set.
