//! Every `EMAX_*` switch is listed in [`SWITCHES`] with an owner and an expiry.

use std::env::{self, VarError};
use std::error::Error;
use std::fmt;

pub const TEST_ADAPTER: &str = "EMAX_TEST_ADAPTER";
pub const GAME_DIR: &str = "EMAX_GAME_DIR";
pub const PROBE_ORCHESTRATED: &str = "EMAX_PROBE_ORCHESTRATED";
pub const BOOT: &str = "EMAX_BOOT";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Switch {
    pub name: &'static str,
    pub owner: &'static str,
    pub expires: &'static str,
    pub purpose: &'static str,
}

pub const SWITCHES: &[Switch] = &[
    Switch {
        name: TEST_ADAPTER,
        owner: "tests",
        expires: "phase 1 gate review",
        purpose: "D3D12 adapter for GPU tests: warp (default) or hw",
    },
    Switch {
        name: GAME_DIR,
        owner: "tests",
        expires: "phase 1 gate review",
        purpose: "game folder for tests that need title files; unset skips them",
    },
    Switch {
        name: PROBE_ORCHESTRATED,
        owner: "xtask probe",
        expires: "phase 1 gate review",
        purpose: "set by `cargo xtask probe` on probe children: suppresses the duplicate destructive warning and lets xtask's own gates stand in for the example's confirmation flags",
    },
    Switch {
        name: BOOT,
        owner: "emax-launcher",
        expires: "D6 review",
        purpose: "path to the private emax-boot.json the launcher hands emax-host; the host scrubs it before title code",
    },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestAdapter {
    Warp,
    Hardware,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchError {
    InvalidValue { switch: &'static str, value: String },
}

impl fmt::Display for SwitchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SwitchError::InvalidValue { switch, value } => {
                write!(f, "invalid value {value:?} for {switch}")?;
                if *switch == TEST_ADAPTER {
                    write!(f, " (expected warp or hw)")?;
                }
                Ok(())
            }
        }
    }
}

impl Error for SwitchError {}

impl TestAdapter {
    pub fn parse(value: Option<&str>) -> Result<TestAdapter, SwitchError> {
        match value {
            None => Ok(TestAdapter::Warp),
            Some(raw) => match raw.trim() {
                v if v.eq_ignore_ascii_case("warp") => Ok(TestAdapter::Warp),
                v if v.eq_ignore_ascii_case("hw") => Ok(TestAdapter::Hardware),
                _ => Err(SwitchError::InvalidValue {
                    switch: TEST_ADAPTER,
                    value: raw.to_owned(),
                }),
            },
        }
    }

    pub fn from_env() -> Result<TestAdapter, SwitchError> {
        match env::var(TEST_ADAPTER) {
            Ok(value) => Self::parse(Some(&value)),
            Err(VarError::NotPresent) => Self::parse(None),
            Err(VarError::NotUnicode(value)) => Err(SwitchError::InvalidValue {
                switch: TEST_ADAPTER,
                value: value.to_string_lossy().into_owned(),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_names_are_unique_and_prefixed() {
        let mut names: Vec<&str> = SWITCHES.iter().map(|s| s.name).collect();
        assert!(names.iter().all(|n| n.starts_with("EMAX_")));
        names.sort_unstable();
        let total = names.len();
        names.dedup();
        assert_eq!(names.len(), total);
    }

    #[test]
    fn registry_lists_test_switches() {
        for name in [TEST_ADAPTER, GAME_DIR] {
            let entry = SWITCHES
                .iter()
                .find(|s| s.name == name)
                .unwrap_or_else(|| panic!("{name} missing from registry"));
            assert!(!entry.owner.is_empty(), "{name} has no owner");
            assert!(!entry.expires.is_empty(), "{name} has no expiry");
            assert!(!entry.purpose.is_empty(), "{name} has no purpose");
        }
    }

    #[test]
    fn the_bootstrap_switch_is_registered_with_its_d6_expiry() {
        let entry = SWITCHES
            .iter()
            .find(|switch| switch.name == BOOT)
            .expect("EMAX_BOOT is in the registry");
        assert_eq!(entry.owner, "emax-launcher");
        assert_eq!(entry.expires, "D6 review");
        assert!(!entry.purpose.is_empty());
    }

    #[test]
    fn adapter_defaults_to_warp() {
        assert_eq!(TestAdapter::parse(None), Ok(TestAdapter::Warp));
    }

    #[test]
    fn adapter_parses_hw_and_warp_case_insensitively() {
        assert_eq!(TestAdapter::parse(Some("hw")), Ok(TestAdapter::Hardware));
        assert_eq!(TestAdapter::parse(Some("HW")), Ok(TestAdapter::Hardware));
        assert_eq!(TestAdapter::parse(Some("warp")), Ok(TestAdapter::Warp));
        assert_eq!(TestAdapter::parse(Some("WARP")), Ok(TestAdapter::Warp));
    }

    #[test]
    fn adapter_rejects_unknown_value() {
        assert_eq!(
            TestAdapter::parse(Some("nvidia")),
            Err(SwitchError::InvalidValue {
                switch: "EMAX_TEST_ADAPTER",
                value: "nvidia".to_owned(),
            })
        );
    }

    #[test]
    fn adapter_rejects_empty_value() {
        assert_eq!(
            TestAdapter::parse(Some("")),
            Err(SwitchError::InvalidValue {
                switch: "EMAX_TEST_ADAPTER",
                value: String::new(),
            })
        );
    }

    #[test]
    fn adapter_trims_surrounding_whitespace() {
        assert_eq!(TestAdapter::parse(Some(" hw ")), Ok(TestAdapter::Hardware));
    }

    #[test]
    fn rejected_value_keeps_original_text() {
        assert_eq!(
            TestAdapter::parse(Some(" nvidia ")),
            Err(SwitchError::InvalidValue {
                switch: "EMAX_TEST_ADAPTER",
                value: " nvidia ".to_owned(),
            })
        );
    }

    #[test]
    fn error_display_names_switch_and_expected_values() {
        let err = TestAdapter::parse(Some("nvidia")).unwrap_err();
        assert_eq!(
            err.to_string(),
            r#"invalid value "nvidia" for EMAX_TEST_ADAPTER (expected warp or hw)"#
        );
    }
}
