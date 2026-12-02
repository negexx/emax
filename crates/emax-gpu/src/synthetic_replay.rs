//! Bounded decoding of synthetic replay wire fixtures.
//!
//! The v1 fixture is a fixed 16-byte record: `EMXR`, version 1, width and height in `1..=256`,
//! the `R8G8B8A8_UNORM` format tag, the full-target-clear opcode and four RGBA8 bytes. The
//! reader consumes at most 17 bytes, so a larger file is rejected as trailing input without
//! its size driving any allocation.

use std::error::Error;
use std::fmt;
use std::io::Read;
use std::path::Path;

const MAGIC: [u8; 4] = *b"EMXR";
const VERSION: u16 = 1;
const WIRE_LEN: usize = 16;
const READ_CAP: usize = WIRE_LEN + 1;
const MAX_DIMENSION: u16 = 256;
const FORMAT_R8G8B8A8_UNORM: u8 = 1;
const OPCODE_CLEAR: u8 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReplayFrame {
    width: u16,
    height: u16,
    rgba: [u8; 4],
}

#[derive(Debug)]
pub enum ReplayError {
    Length,
    Magic,
    Version(u16),
    Dimensions { width: u16, height: u16 },
    Format(u8),
    Opcode(u8),
    Io(std::io::Error),
}

impl fmt::Display for ReplayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReplayError::Length => f.write_str("a replay fixture must be exactly 16 bytes"),
            ReplayError::Magic => f.write_str("a replay fixture must start with EMXR"),
            ReplayError::Version(version) => {
                write!(f, "unsupported replay fixture version {version}")
            }
            ReplayError::Dimensions { width, height } => {
                write!(f, "replay dimensions {width}x{height} are outside 1..=256")
            }
            ReplayError::Format(format) => {
                write!(f, "unsupported replay target format {format}")
            }
            ReplayError::Opcode(opcode) => write!(f, "unknown replay opcode {opcode}"),
            ReplayError::Io(_) => f.write_str("reading the replay fixture failed"),
        }
    }
}

impl Error for ReplayError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            ReplayError::Io(error) => Some(error),
            ReplayError::Length
            | ReplayError::Magic
            | ReplayError::Version(_)
            | ReplayError::Dimensions { .. }
            | ReplayError::Format(_)
            | ReplayError::Opcode(_) => None,
        }
    }
}

fn decode(bytes: &[u8]) -> Result<ReplayFrame, ReplayError> {
    if bytes.len() != WIRE_LEN {
        return Err(ReplayError::Length);
    }
    if !bytes.starts_with(&MAGIC) {
        return Err(ReplayError::Magic);
    }
    let version = u16::from_le_bytes([bytes[4], bytes[5]]);
    if version != VERSION {
        return Err(ReplayError::Version(version));
    }
    let width = u16::from_le_bytes([bytes[6], bytes[7]]);
    let height = u16::from_le_bytes([bytes[8], bytes[9]]);
    if !(1..=MAX_DIMENSION).contains(&width) || !(1..=MAX_DIMENSION).contains(&height) {
        return Err(ReplayError::Dimensions { width, height });
    }
    if bytes[10] != FORMAT_R8G8B8A8_UNORM {
        return Err(ReplayError::Format(bytes[10]));
    }
    if bytes[11] != OPCODE_CLEAR {
        return Err(ReplayError::Opcode(bytes[11]));
    }
    Ok(ReplayFrame {
        width,
        height,
        rgba: [bytes[12], bytes[13], bytes[14], bytes[15]],
    })
}

fn read_frame(mut reader: impl Read) -> Result<ReplayFrame, ReplayError> {
    let mut bytes = [0u8; READ_CAP];
    let mut filled = 0;
    while filled < READ_CAP {
        match reader.read(&mut bytes[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(ReplayError::Io(error)),
        }
    }
    if filled == READ_CAP {
        return Err(ReplayError::Length);
    }
    decode(&bytes[..filled])
}

fn load_frame(path: &Path) -> Result<ReplayFrame, ReplayError> {
    let file = std::fs::File::open(path).map_err(ReplayError::Io)?;
    read_frame(file)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use std::cell::Cell;
    use std::io::{self, Cursor, Read};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    const VALID: [u8; 16] = [
        b'E', b'M', b'X', b'R', // magic
        1, 0, // version 1
        3, 0, // width 3
        2, 0, // height 2
        1, // R8G8B8A8_UNORM
        1, // full-target clear
        0x11, 0x51, 0xC1, 0x80, // RGBA
    ];

    fn frame() -> ReplayFrame {
        ReplayFrame {
            width: 3,
            height: 2,
            rgba: [0x11, 0x51, 0xC1, 0x80],
        }
    }

    fn with_u16(bytes: &mut [u8; 16], offset: usize, value: u16) {
        bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn with_dimensions(width: u16, height: u16) -> [u8; 16] {
        let mut bytes = VALID;
        with_u16(&mut bytes, 6, width);
        with_u16(&mut bytes, 8, height);
        bytes
    }

    #[test]
    fn replay_wire_decodes_the_exact_fields() {
        assert_eq!(decode(&VALID).expect("a valid fixture"), frame());
    }

    #[test]
    fn replay_wire_read_frame_accepts_one_exact_record() {
        assert_eq!(
            read_frame(Cursor::new(VALID)).expect("a valid fixture"),
            frame()
        );
    }

    #[test]
    fn replay_wire_rejects_every_truncated_prefix() {
        for len in 0..VALID.len() {
            let prefix = &VALID[..len];
            assert!(
                matches!(decode(prefix), Err(ReplayError::Length)),
                "decode accepted a {len}-byte prefix"
            );
            assert!(
                matches!(read_frame(Cursor::new(prefix)), Err(ReplayError::Length)),
                "read_frame accepted a {len}-byte prefix"
            );
        }
    }

    #[test]
    fn replay_wire_rejects_a_trailing_byte() {
        let mut bytes = VALID.to_vec();
        bytes.push(0);
        assert!(matches!(decode(&bytes), Err(ReplayError::Length)));
        assert!(matches!(
            read_frame(Cursor::new(bytes)),
            Err(ReplayError::Length)
        ));
    }

    /// Serves at most `chunk` bytes per call and counts what it served.
    struct CountingReader<'a> {
        bytes: &'a [u8],
        position: usize,
        served: &'a Cell<usize>,
        chunk: usize,
    }

    impl Read for CountingReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let len = (self.bytes.len() - self.position)
                .min(buf.len())
                .min(self.chunk);
            buf[..len].copy_from_slice(&self.bytes[self.position..self.position + len]);
            self.position += len;
            self.served.set(self.served.get() + len);
            Ok(len)
        }
    }

    #[test]
    fn replay_wire_oversized_input_stops_at_the_read_cap() {
        let mut huge = VALID.to_vec();
        huge.resize(1 << 20, 0xAA);
        let served = Cell::new(0);
        let reader = CountingReader {
            bytes: &huge,
            position: 0,
            served: &served,
            chunk: 4,
        };
        assert!(matches!(read_frame(reader), Err(ReplayError::Length)));
        assert_eq!(
            served.get(),
            17,
            "the reader consumed more than the wire cap"
        );
        assert!(matches!(decode(&huge), Err(ReplayError::Length)));
    }

    #[test]
    fn replay_wire_wrong_magic_is_distinguishable() {
        for index in 0..MAGIC.len() {
            let mut bytes = VALID;
            bytes[index] = b'?';
            assert!(
                matches!(decode(&bytes), Err(ReplayError::Magic)),
                "magic byte {index} was not checked"
            );
        }
    }

    #[test]
    fn replay_wire_unsupported_version_reports_its_value() {
        for version in [0u16, 2, u16::MAX] {
            let mut bytes = VALID;
            with_u16(&mut bytes, 4, version);
            assert!(
                matches!(decode(&bytes), Err(ReplayError::Version(reported)) if reported == version),
                "version {version} was not rejected"
            );
        }
    }

    #[test]
    fn replay_wire_width_must_be_within_one_to_256() {
        for width in [0u16, 257, u16::MAX] {
            let bytes = with_dimensions(width, 2);
            assert!(
                matches!(
                    decode(&bytes),
                    Err(ReplayError::Dimensions {
                        width: reported,
                        height: 2,
                    }) if reported == width
                ),
                "width {width} was accepted"
            );
        }
        for width in [1u16, 256] {
            let decoded = decode(&with_dimensions(width, 2)).expect("an in-range width");
            assert_eq!(decoded.width, width);
        }
    }

    #[test]
    fn replay_wire_height_must_be_within_one_to_256() {
        for height in [0u16, 257, u16::MAX] {
            let bytes = with_dimensions(3, height);
            assert!(
                matches!(
                    decode(&bytes),
                    Err(ReplayError::Dimensions {
                        width: 3,
                        height: reported,
                    }) if reported == height
                ),
                "height {height} was accepted"
            );
        }
        for height in [1u16, 256] {
            let decoded = decode(&with_dimensions(3, height)).expect("an in-range height");
            assert_eq!(decoded.height, height);
        }
    }

    #[test]
    fn replay_wire_unsupported_format_reports_its_value() {
        for format in [0u8, 2, u8::MAX] {
            let mut bytes = VALID;
            bytes[10] = format;
            assert!(
                matches!(decode(&bytes), Err(ReplayError::Format(reported)) if reported == format),
                "format {format} was not rejected"
            );
        }
    }

    #[test]
    fn replay_wire_unknown_opcode_reports_its_value() {
        for opcode in [0u8, 2, u8::MAX] {
            let mut bytes = VALID;
            bytes[11] = opcode;
            assert!(
                matches!(decode(&bytes), Err(ReplayError::Opcode(reported)) if reported == opcode),
                "opcode {opcode} was not rejected"
            );
        }
    }

    #[test]
    fn replay_wire_reports_the_first_fault_in_contract_order() {
        let mut trailing = VALID.to_vec();
        trailing.push(0);
        trailing[0] = b'?';
        assert!(matches!(decode(&trailing), Err(ReplayError::Length)));

        let mut bytes = VALID;
        bytes[0] = b'?';
        with_u16(&mut bytes, 4, 9);
        assert!(matches!(decode(&bytes), Err(ReplayError::Magic)));

        let mut bytes = VALID;
        with_u16(&mut bytes, 4, 9);
        with_u16(&mut bytes, 6, 0);
        assert!(matches!(decode(&bytes), Err(ReplayError::Version(9))));

        let mut bytes = with_dimensions(0, 0);
        bytes[10] = 9;
        bytes[11] = 9;
        assert!(matches!(
            decode(&bytes),
            Err(ReplayError::Dimensions {
                width: 0,
                height: 0
            })
        ));

        let mut bytes = VALID;
        bytes[10] = 9;
        bytes[11] = 9;
        assert!(matches!(decode(&bytes), Err(ReplayError::Format(9))));

        let mut bytes = VALID;
        bytes[11] = 9;
        assert!(matches!(decode(&bytes), Err(ReplayError::Opcode(9))));
    }

    #[test]
    fn replay_wire_display_names_each_failure() {
        for (error, needle) in [
            (ReplayError::Length, "16"),
            (ReplayError::Magic, "EMXR"),
            (ReplayError::Version(2), "2"),
            (
                ReplayError::Dimensions {
                    width: 0,
                    height: 257,
                },
                "0x257",
            ),
            (ReplayError::Format(3), "3"),
            (ReplayError::Opcode(4), "4"),
        ] {
            let text = error.to_string();
            assert!(text.contains(needle), "{text} does not mention {needle}");
            assert!(error.source().is_none(), "{error:?} exposes a source");
        }

        let io = ReplayError::Io(io::Error::other("boom"));
        assert!(io.source().is_some());
        assert!(!io.to_string().contains("boom"));
    }

    static NEXT_SCRATCH: AtomicUsize = AtomicUsize::new(0);

    /// A uniquely named scratch directory removed when dropped.
    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new() -> Self {
            let id = NEXT_SCRATCH.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("emax-synthetic-replay-{}-{id}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("create the scratch directory");
            Self(dir)
        }

        fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, bytes).expect("write the scratch fixture");
            path
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn replay_wire_loads_a_fixture_from_disk() {
        let scratch = ScratchDir::new();
        let path = scratch.write("frame.emxr", &VALID);
        assert_eq!(load_frame(&path).expect("load a valid fixture"), frame());
    }

    #[test]
    fn replay_wire_rejects_an_oversized_file_from_disk() {
        let scratch = ScratchDir::new();
        let mut huge = VALID.to_vec();
        huge.resize(1 << 20, 0xAA);
        let path = scratch.write("huge.emxr", &huge);
        assert!(matches!(load_frame(&path), Err(ReplayError::Length)));
    }

    #[test]
    fn replay_wire_missing_file_is_an_io_error() {
        let scratch = ScratchDir::new();
        let error = load_frame(&scratch.0.join("absent.emxr")).expect_err("a missing file");
        assert!(matches!(error, ReplayError::Io(_)), "{error:?}");
        let source = error.source().expect("the I/O error as the source");
        let io = source
            .downcast_ref::<io::Error>()
            .expect("an io::Error source");
        assert_eq!(io.kind(), io::ErrorKind::NotFound);
    }

    struct FailingReader;

    impl Read for FailingReader {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("fixture read failed"))
        }
    }

    #[test]
    fn replay_wire_reader_errors_are_typed() {
        let error = read_frame(FailingReader).expect_err("a failing reader");
        assert!(matches!(error, ReplayError::Io(_)), "{error:?}");
        assert_eq!(
            error
                .source()
                .expect("the I/O error as the source")
                .to_string(),
            "fixture read failed"
        );
    }
}
