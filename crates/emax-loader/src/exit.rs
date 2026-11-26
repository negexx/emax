//! Process exit codes: the ones the host reserves for itself, and the test title's own "TLS broken" code.
//!
//! A title that runs returns its own code; anything the host fails at exits with one of these, far from the small
//! numbers a test title uses.

/// Exit codes the host reserves for its own failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum ExitCode {
    /// Parsing, mapping, relocating, binding or protecting the image failed.
    LoaderFailed = 0xE0A0_0001,
    /// The title called an import with no rule; the trap event names it.
    UnresolvedImport = 0xE0A0_0002,
    /// The host's own command line is wrong.
    BadArguments = 0xE0A0_0003,
}

/// The test title's own code for "the worker thread did not see the TLS template" (`test-titles/basic`). The title
/// owns this number; it is documented here because the run tests assert on it.
pub const TITLE_TLS_BROKEN: u32 = 0x46;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_codes_are_the_documented_values() {
        assert_eq!(ExitCode::LoaderFailed as u32, 0xE0A0_0001);
        assert_eq!(ExitCode::UnresolvedImport as u32, 0xE0A0_0002);
        assert_eq!(ExitCode::BadArguments as u32, 0xE0A0_0003);
        assert_eq!(TITLE_TLS_BROKEN, 0x46);
        assert!(
            TITLE_TLS_BROKEN < ExitCode::LoaderFailed as u32,
            "a title's own code never collides with a host failure"
        );
    }
}
