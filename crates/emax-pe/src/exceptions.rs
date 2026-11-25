//! The exception directory: an array of 12-byte `RUNTIME_FUNCTION` entries.
//!
//! Deliberately stricter than the Windows loader: the directory must lie inside file-backed section bytes and its size
//! must be a whole number of 12-byte entries. Entry contents (ranges, unwind info) are not interpreted.

use crate::error::PeError;
use crate::headers::DirectoryIndex;
use crate::image::PeImage;

const RUNTIME_FUNCTION_LEN: u32 = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExceptionSummary {
    pub functions: u32,
}

impl PeImage<'_> {
    /// Counts `RUNTIME_FUNCTION` entries. The table must lie inside the image and its size must be a whole number of
    /// entries; the entries themselves are not interpreted.
    pub fn exception_summary(&self) -> Result<ExceptionSummary, PeError> {
        let Some(directory) = self.data_directory(DirectoryIndex::Exception) else {
            return Ok(ExceptionSummary::default());
        };
        let (offset, _) =
            self.range_at_rva(directory.rva, directory.size, "exception directory")?;
        if directory.size % RUNTIME_FUNCTION_LEN != 0 {
            return Err(PeError::Malformed {
                what: "exception directory size",
                offset,
            });
        }
        Ok(ExceptionSummary {
            functions: directory.size / RUNTIME_FUNCTION_LEN,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::ExceptionSummary;
    use crate::test_builder::{full_directory_fixture, image_with_data};
    use crate::{DirectoryIndex, PeError, PeImage};

    #[test]
    fn exception_directory_counts_runtime_functions() {
        let bytes = full_directory_fixture();
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert_eq!(
            image.exception_summary().expect("exceptions parse"),
            ExceptionSummary { functions: 2 }
        );
    }

    #[test]
    fn exception_directory_size_not_a_multiple_of_12_is_malformed() {
        let bytes = image_with_data(&[0u8; 0x40], &[(DirectoryIndex::Exception, 0, 25)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert!(matches!(
            image.exception_summary(),
            Err(PeError::Malformed {
                what: "exception directory size",
                ..
            })
        ));
    }

    #[test]
    fn exception_directory_past_the_section_is_err() {
        let bytes = image_with_data(&[0u8; 0x40], &[(DirectoryIndex::Exception, 0, 0x60)]);
        let image = PeImage::parse(&bytes).expect("fixture parses");

        assert!(matches!(
            image.exception_summary(),
            Err(PeError::RvaOutOfBounds { .. })
        ));
    }
}
