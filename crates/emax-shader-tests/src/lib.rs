//! Test-only shader oracle, `dxil.dll` validation and the WARP differential harness.
//!
//! Nothing here ships. No workspace crate depends on this crate, and the DXC-backed oracle
//! lives behind the `shader-oracle` feature (ADR 0005). The `validate` module holds the
//! `dxil.dll` validator; task 10 fills in the independent oracle and the differential harness.
#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(feature = "shader-oracle")]
pub mod validate;

#[cfg(all(test, feature = "shader-oracle"))]
mod tests {
    /// ADR 0005: this crate is test-only, so it must never publish and the oracle feature must
    /// stay out of every feature list, `default` included.
    #[test]
    fn the_crate_never_publishes_and_the_oracle_feature_is_opt_in() {
        let Ok(manifest) =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))
        else {
            panic!("read this crate's manifest");
        };
        assert!(
            manifest
                .lines()
                .any(|line| line.trim() == "publish = false"),
            "crates/emax-shader-tests must set `publish = false`"
        );
        assert!(
            manifest.contains("shader-oracle = ["),
            "the shader-oracle feature must be declared"
        );
        assert!(
            !manifest.contains("\"shader-oracle\""),
            "the shader-oracle feature must not be listed in any feature list (default included)"
        );
    }
}
