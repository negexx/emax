# Fuzzing the pure parsers

`cargo-fuzz` needs nightly Rust and a sanitizer runtime that the stable main
workspace never picks up, so this directory is its own workspace.

## Windows prerequisites

The fuzz targets link the MSVC sanitizer runtime. A normal shell does not have
the Visual C++ include and library paths, and `cargo fuzz` fails with missing
`stddef.h`/`libcmt` style errors. Run the commands from an **x64 Native Tools
Command Prompt for VS**, or initialise the environment first. The batch file
lives under the installed Visual Studio year and edition: Visual Studio 2022
is under `%ProgramFiles%`, while Build Tools installs under
`%ProgramFiles(x86)%`; a Visual Studio 18 or Build Tools install has no
`...\2022\Community\...` directory.

```pwsh
# The Start Menu shortcut does this for you. From PowerShell, call the batch file
# once per shell, substituting the installed year and edition (for example
# 2022\Community under %ProgramFiles%, or 2022\BuildTools under
# %ProgramFiles(x86)%):
cmd /c '"%ProgramFiles%\Microsoft Visual Studio\2022\Community\VC\Auxiliary\Build\vcvars64.bat" && set' | ForEach-Object {
    if ($_ -match '^([^=]+)=(.*)$') { Set-Item -Path "Env:$($matches[1])" -Value $matches[2] }
}
```

Then generate the synthetic corpus and run a target:

```pwsh
cargo run --manifest-path fuzz/Cargo.toml --bin seeds -- fuzz/corpus
cargo +nightly fuzz run pe_parse fuzz/corpus/pe_parse -- -max_total_time=60
cargo +nightly fuzz run zlib_inflate fuzz/corpus/zlib_inflate -- -max_total_time=60
```

The corpus and any crash artifacts are written under `fuzz/corpus` and
`fuzz/artifacts`, both ignored by git. Never point the targets at game files:
the seeds are synthetic and the parsers must stay runnable without a title.
