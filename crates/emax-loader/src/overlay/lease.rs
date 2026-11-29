//! Logical path leases: shared readers and one exclusive writer per validated title path.
//!
//! Leases are keyed by [`OverlayPath::identity`], the same case-insensitive name identity resolution, whiteouts and
//! enumeration use, so case aliases of one file contend for one key. Unrelated keys never interact. A lease is a
//! drop guard: releasing the final holder for a key removes its entry.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::overlay::error::OverlayError;
use crate::overlay::path::OverlayPath;
use crate::overlay::store::Session;

/// The live lease counts for every logical path with an active holder.
#[derive(Default)]
pub(crate) struct LeaseTable {
    entries: Mutex<HashMap<String, LeaseState>>,
}

#[derive(Default)]
struct LeaseState {
    readers: usize,
    writer: bool,
}

/// One shared or exclusive interest in a logical path, released when it is dropped.
pub(crate) struct Lease {
    table: Arc<LeaseTable>,
    key: String,
    exclusive: bool,
}

impl LeaseTable {
    /// A lease table shared by one session and every handle opened from it.
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Takes a shared lease on `path` unless an exclusive holder exists.
    pub(crate) fn try_read(table: &Arc<Self>, path: &OverlayPath) -> Result<Lease, OverlayError> {
        let key = path.identity().to_owned();
        let mut entries = table.lock();
        match entries.get_mut(&key) {
            Some(state) if state.writer => Err(busy(path)),
            Some(state) => {
                state.readers += 1;
                Ok(Lease::new(table, key, false))
            }
            None => {
                entries.insert(
                    key.clone(),
                    LeaseState {
                        readers: 1,
                        writer: false,
                    },
                );
                Ok(Lease::new(table, key, false))
            }
        }
    }

    /// Takes the exclusive lease on `path` unless any reader or writer holds it.
    pub(crate) fn try_write(table: &Arc<Self>, path: &OverlayPath) -> Result<Lease, OverlayError> {
        let key = path.identity().to_owned();
        let mut entries = table.lock();
        if entries.contains_key(&key) {
            return Err(busy(path));
        }
        entries.insert(
            key.clone(),
            LeaseState {
                readers: 0,
                writer: true,
            },
        );
        Ok(Lease::new(table, key, true))
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, LeaseState>> {
        match self.entries.lock() {
            Ok(guard) => guard,
            // A panic while holding the map cannot leave it structurally invalid: every mutation is one insert or
            // counter update. Recovering the guard keeps one key per name identity.
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn release(&self, key: &str, exclusive: bool) {
        let mut entries = self.lock();
        if let Some(state) = entries.get_mut(key) {
            if exclusive {
                state.writer = false;
            } else {
                state.readers = state.readers.saturating_sub(1);
            }
        }
        let unused = entries
            .get(key)
            .is_some_and(|state| state.readers == 0 && !state.writer);
        if unused {
            entries.remove(key);
        }
    }
}

impl Lease {
    fn new(table: &Arc<LeaseTable>, key: String, exclusive: bool) -> Self {
        Self {
            table: Arc::clone(table),
            key,
            exclusive,
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.table.release(&self.key, self.exclusive);
    }
}

impl Session {
    /// Takes a shared lease on a title path through the session's table.
    pub(crate) fn try_read_lease(&self, path: &OverlayPath) -> Result<Lease, OverlayError> {
        LeaseTable::try_read(self.leases(), path)
    }

    /// Takes the exclusive lease on a title path through the session's table.
    #[allow(dead_code)] // Consumed by the writable-open and deletion tasks.
    pub(crate) fn try_write_lease(&self, path: &OverlayPath) -> Result<Lease, OverlayError> {
        LeaseTable::try_write(self.leases(), path)
    }
}

fn busy(path: &OverlayPath) -> OverlayError {
    OverlayError::Busy {
        path: path.as_relative_path().to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::path::Path;

    use crate::overlay::OverlayFile;
    use crate::overlay::error::OverlayError;
    use crate::overlay::path::OverlayPath;
    use crate::overlay::store::Overlay;
    use crate::overlay::test_support::TempTree;

    fn parse(input: &str) -> OverlayPath {
        match OverlayPath::parse(Path::new(input)) {
            Ok(path) => path,
            Err(error) => panic!("{input:?} should be a valid title path: {error}"),
        }
    }

    fn open(base: &Path, overlay: &Path) -> Overlay {
        match Overlay::open(base, overlay) {
            Ok(overlay) => overlay,
            Err(error) => panic!(
                "opening overlay {} over base {} failed: {error}",
                overlay.display(),
                base.display()
            ),
        }
    }

    fn read_file(file: &mut OverlayFile) -> Vec<u8> {
        let mut bytes = Vec::new();
        if let Err(error) = file.read_to_end(&mut bytes) {
            panic!("reading an opened file failed: {error}");
        }
        bytes
    }

    #[test]
    fn case_aliases_share_one_path_lease() {
        let tree = TempTree::new("lease-aliases");
        let base = tree.dir("base");
        tree.file("base/Data/File.bin", b"alias contents");
        tree.file("base/other.bin", b"other contents");
        let overlay_dir = tree.dir("overlay");
        let overlay = open(&base, &overlay_dir);
        let session = overlay.session();

        let first = match session.try_read_lease(&parse(r"Data\File.bin")) {
            Ok(lease) => lease,
            Err(error) => panic!("a shared reader is free: {error}"),
        };
        let second = match session.try_read_lease(&parse(r"data\file.BIN")) {
            Ok(lease) => lease,
            Err(error) => panic!("a second shared reader is free: {error}"),
        };
        match session.try_write_lease(&parse(r"DATA\FILE.bin")) {
            Err(OverlayError::Busy { path }) => assert_eq!(
                path,
                Path::new(r"DATA\FILE.bin"),
                "the busy result names the requested spelling"
            ),
            Ok(_) => panic!("an exclusive lease must conflict with live readers"),
            Err(error) => panic!("an exclusive lease must report busy, got {error}"),
        }

        let unrelated = match session.try_write_lease(&parse("other.bin")) {
            Ok(lease) => lease,
            Err(error) => panic!("an unrelated path is free: {error}"),
        };
        match session.try_read_lease(&parse("OTHER.BIN")) {
            Err(OverlayError::Busy { .. }) => {}
            Ok(_) => panic!("an exclusive lease must conflict with a reader"),
            Err(error) => panic!("a conflicting reader must report busy, got {error}"),
        }
        drop(unrelated);

        let mut alias = match overlay.open_read(&parse("Data/File.bin")) {
            Ok(file) => file,
            Err(error) => panic!("a base file opens through the overlay: {error}"),
        };
        let second_alias = match overlay.open_read(&parse("data/file.bin")) {
            Ok(file) => file,
            Err(error) => panic!("a case alias shares the path: {error}"),
        };
        assert_eq!(read_file(&mut alias), b"alias contents");
        match session.try_write_lease(&parse("DATA/FILE.BIN")) {
            Err(OverlayError::Busy { .. }) => {}
            Ok(_) => panic!("a live file handle must conflict with a writer"),
            Err(error) => panic!("a live file handle must report busy, got {error}"),
        }

        drop(alias);
        drop(second_alias);
        match session.try_write_lease(&parse("data/file.bin")) {
            Err(OverlayError::Busy { .. }) => {}
            Ok(_) => panic!("a live shared reader must still conflict with a writer"),
            Err(error) => panic!("a live shared reader must report busy, got {error}"),
        }
        drop(first);
        match session.try_write_lease(&parse("data/file.bin")) {
            Err(OverlayError::Busy { .. }) => {}
            Ok(_) => panic!("the last shared reader must still conflict with a writer"),
            Err(error) => panic!("the last shared reader must report busy, got {error}"),
        }
        drop(second);
        match session.try_write_lease(&parse("data/file.bin")) {
            Ok(lease) => drop(lease),
            Err(error) => panic!("the final release frees the path lease: {error}"),
        }
    }

    #[test]
    fn file_handle_keeps_session_busy_after_overlay_drop() {
        let tree = TempTree::new("lease-lifetime");
        let base = tree.dir("base");
        tree.file("base/handle.bin", b"live handle bytes");
        let overlay_dir = tree.dir("overlay");
        let overlay = open(&base, &overlay_dir);
        let mut file = match overlay.open_read(&parse("handle.bin")) {
            Ok(file) => file,
            Err(error) => panic!("a base file opens for reading: {error}"),
        };
        match overlay.session().try_write_lease(&parse("HANDLE.bin")) {
            Err(OverlayError::Busy { .. }) => {}
            Ok(_) => panic!("a live read handle must block a writer"),
            Err(error) => panic!("a live read handle must report busy, got {error}"),
        }

        drop(overlay);
        match Overlay::open(&base, &overlay_dir) {
            Err(OverlayError::Busy { path }) => assert!(
                path.ends_with(".lock"),
                "the session busy result names its lock, got {}",
                path.display()
            ),
            Ok(_) => panic!("a live file handle must keep the session lock"),
            Err(error) => panic!("a live file handle must keep the session busy, got {error}"),
        }

        assert_eq!(
            read_file(&mut file),
            b"live handle bytes",
            "the handle stays usable after the overlay drops"
        );
        drop(file);

        let reopened = open(&base, &overlay_dir);
        match reopened.session().try_write_lease(&parse("handle.bin")) {
            Ok(lease) => drop(lease),
            Err(error) => panic!("the path lease is released with the final handle: {error}"),
        }
    }

    #[test]
    fn supplementary_case_pairs_have_distinct_listings_and_leases() {
        let tree = TempTree::new("lease-supplementary");
        let base = tree.dir("base");
        let lower = "\u{10428}.bin";
        let upper = "\u{10400}.bin";
        tree.file(&format!("base/{lower}"), b"lower");
        tree.file(&format!("base/{upper}"), b"upper");
        let overlay_dir = tree.dir("overlay");
        let overlay = open(&base, &overlay_dir);

        let names: Vec<String> = match overlay.list_dir(&OverlayPath::root()) {
            Ok(entries) => entries.into_iter().map(|entry| entry.name).collect(),
            Err(error) => panic!("listing the merged root failed: {error}"),
        };
        assert!(
            names.contains(&lower.to_owned()),
            "the lowercase supplementary name is listed: {names:?}"
        );
        assert!(
            names.contains(&upper.to_owned()),
            "the uppercase supplementary name is listed: {names:?}"
        );

        let session = overlay.session();
        let lower_lease = match session.try_read_lease(&parse(lower)) {
            Ok(lease) => lease,
            Err(error) => panic!("the lowercase supplementary name gets a lease: {error}"),
        };
        let upper_lease = match session.try_read_lease(&parse(upper)) {
            Ok(lease) => lease,
            Err(error) => panic!("the uppercase supplementary name gets a lease: {error}"),
        };
        drop(lower_lease);
        let lower_write = match session.try_write_lease(&parse(lower)) {
            Err(OverlayError::Busy { .. }) => {
                panic!("the two supplementary names share one lease key")
            }
            Ok(lease) => lease,
            Err(error) => panic!("the lowercase writer should be independent: {error}"),
        };
        drop(upper_lease);
        let upper_write = match session.try_write_lease(&parse(upper)) {
            Err(OverlayError::Busy { .. }) => {
                panic!("the two supplementary names share one lease key")
            }
            Ok(lease) => lease,
            Err(error) => panic!("the uppercase writer should be independent: {error}"),
        };
        drop((lower_write, upper_write));
    }
}
