use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// A fresh directory under the OS temp dir, removed when dropped.
pub struct ScratchDir(PathBuf);

impl ScratchDir {
    pub fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let path = std::env::temp_dir().join(format!(
            "emax-launcher-{name}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create scratch dir");
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn write(&self, relative: &str, bytes: &[u8]) -> PathBuf {
        let path = self.0.join(relative);
        fs::create_dir_all(path.parent().expect("fixture has a parent"))
            .expect("create fixture dir");
        fs::write(&path, bytes).expect("write fixture");
        path
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A minimal PE32+ image: one `.text` section at RVA 0x1000 and an export data
/// directory set to `export_rva`/`export_size`, so the export accessor can fail
/// while the headers and sections still parse.
pub fn pe32plus_with_export_dir(export_rva: u32, export_size: u32) -> Vec<u8> {
    const OPT: usize = 0x58;
    const SECTION: usize = OPT + 240;
    let mut bytes = vec![0u8; 0x400];
    put(&mut bytes, 0, b"MZ");
    put(&mut bytes, 0x3c, &0x40u32.to_le_bytes());
    put(&mut bytes, 0x40, b"PE\0\0");
    put(&mut bytes, 0x44, &0x8664u16.to_le_bytes());
    put(&mut bytes, 0x46, &1u16.to_le_bytes());
    put(&mut bytes, 0x54, &240u16.to_le_bytes());
    put(&mut bytes, 0x56, &0x0022u16.to_le_bytes());
    put(&mut bytes, OPT, &0x020bu16.to_le_bytes());
    put(&mut bytes, OPT + 16, &0x1000u32.to_le_bytes());
    put(&mut bytes, OPT + 20, &0x1000u32.to_le_bytes());
    put(&mut bytes, OPT + 24, &0x1_4000_0000u64.to_le_bytes());
    put(&mut bytes, OPT + 32, &0x1000u32.to_le_bytes());
    put(&mut bytes, OPT + 36, &0x200u32.to_le_bytes());
    put(&mut bytes, OPT + 56, &0x2000u32.to_le_bytes());
    put(&mut bytes, OPT + 60, &0x200u32.to_le_bytes());
    put(&mut bytes, OPT + 68, &3u16.to_le_bytes());
    put(&mut bytes, OPT + 108, &16u32.to_le_bytes());
    put(&mut bytes, OPT + 112, &export_rva.to_le_bytes());
    put(&mut bytes, OPT + 116, &export_size.to_le_bytes());
    put(&mut bytes, SECTION, b".text\0\0\0");
    put(&mut bytes, SECTION + 8, &0x200u32.to_le_bytes());
    put(&mut bytes, SECTION + 12, &0x1000u32.to_le_bytes());
    put(&mut bytes, SECTION + 16, &0x200u32.to_le_bytes());
    put(&mut bytes, SECTION + 20, &0x200u32.to_le_bytes());
    put(&mut bytes, SECTION + 36, &0x6000_0020u32.to_le_bytes());
    bytes
}

fn put(bytes: &mut [u8], offset: usize, value: &[u8]) {
    bytes[offset..offset + value.len()].copy_from_slice(value);
}
