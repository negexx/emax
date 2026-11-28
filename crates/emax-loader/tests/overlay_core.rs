//! Acceptance tests for the overlay core over a synthetic read-only install.
//!
//! The fixture is a unique tree under the system temp directory. `icacls` denies this account write and delete access
//! to the base tree, the workload runs through the public overlay API only, and every base path and byte is compared
//! before and after. Immediate reparse guards as direct children of `data` and `base` trip any reopen that would
//! enumerate either tree.

use std::env;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use emax_loader::overlay::{
    DirectoryEntry, EntryKind, Overlay, OverlayError, OverlayFile, OverlayPath, WriteAccess,
    WriteDisposition,
};

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

#[test]
fn overlay_core_preserves_read_only_install_across_reopen() {
    let tree = TempTree::new("read-only-install");
    let base = tree.dir("base");
    let overlay_dir = tree.dir("overlay");
    let outside = tree.dir("outside");
    let sentinel: &[u8] = b"off-root sentinel";
    tree.file("outside/sentinel.txt", sentinel);

    let read_bytes: &[u8] = b"read-only base bytes";
    tree.file("base/read.bin", read_bytes);
    let copy_payload = rows(96 * 1024);
    tree.file("base/copy-up.bin", &copy_payload);
    tree.file("base/append.bin", b"head");
    tree.file("base/truncate.bin", &rows(4096));
    tree.file("base/replace.bin", &rows(2048));
    tree.file("base/delete-recreate.bin", b"delete me");
    tree.file("base/base-only.bin", b"base only");
    tree.file("base/dir/child.bin", b"base child");
    tree.file("base/dir/second.bin", b"base second");
    tree.file("base/plain/kept.bin", b"plain kept");

    // The guard is created before the deny ACE so the ACL cannot refuse it. It is removed after the ACL is restored,
    // so the pristine baseline (without the guard) is the final comparison.
    let base_before = manifest(&base);
    let outside_before = manifest(&outside);
    let base_guard = base.join("scan-guard");
    create_junction(&outside, &base_guard);

    let Some(mut acl) = ReadOnlyAcl::enforce(&base) else {
        note(
            "skipping overlay_core_preserves_read_only_install_across_reopen: icacls or whoami is unavailable",
        );
        return;
    };
    assert!(
        denies_writes(&base.join("dir").join("child.bin")),
        "the inheritable deny ACE must make every existing base file read-only"
    );

    let overlay = open(&base, &overlay_dir);

    assert_eq!(
        file_bytes(&overlay, "read.bin"),
        read_bytes,
        "an initial read returns the base bytes"
    );

    let mut copied = writable(
        &overlay,
        "copy-up.bin",
        WriteDisposition::OpenExisting,
        WriteAccess::ReadWrite,
    );
    assert_eq!(
        read_all(&mut copied),
        copy_payload,
        "the first content-preserving open starts with the complete base contents"
    );
    write(&mut copied, b" copy");
    drop(copied);
    let mut copied_bytes = copy_payload.clone();
    copied_bytes.extend_from_slice(b" copy");
    assert_eq!(file_bytes(&overlay, "copy-up.bin"), copied_bytes);

    let mut appended = writable(
        &overlay,
        "append.bin",
        WriteDisposition::OpenExisting,
        WriteAccess::Append,
    );
    write(&mut appended, b"tail");
    drop(appended);
    assert_eq!(file_bytes(&overlay, "append.bin"), b"headtail");

    let mut created = writable(
        &overlay,
        "new.bin",
        WriteDisposition::CreateNew,
        WriteAccess::ReadWrite,
    );
    write(&mut created, b"new file");
    drop(created);
    assert_eq!(file_bytes(&overlay, "new.bin"), b"new file");

    let mut open_or_created = writable(
        &overlay,
        "base-only.bin",
        WriteDisposition::OpenOrCreate,
        WriteAccess::ReadWrite,
    );
    assert_eq!(
        read_all(&mut open_or_created),
        b"base only",
        "open-or-create preserves a base-only file"
    );
    write(&mut open_or_created, b" plus");
    drop(open_or_created);
    assert_eq!(file_bytes(&overlay, "base-only.bin"), b"base only plus");

    let mut replaced = writable(
        &overlay,
        "replace.bin",
        WriteDisposition::Replace,
        WriteAccess::ReadWrite,
    );
    assert!(
        read_all(&mut replaced).is_empty(),
        "replace starts empty over a base file"
    );
    write(&mut replaced, b"replacement");
    drop(replaced);
    assert_eq!(file_bytes(&overlay, "replace.bin"), b"replacement");

    let mut truncated = writable(
        &overlay,
        "truncate.bin",
        WriteDisposition::Truncate,
        WriteAccess::ReadWrite,
    );
    assert!(
        read_all(&mut truncated).is_empty(),
        "truncate starts empty over a base file"
    );
    write(&mut truncated, b"truncated");
    drop(truncated);
    assert_eq!(file_bytes(&overlay, "truncate.bin"), b"truncated");

    delete(&overlay, "delete-recreate.bin");
    assert_absent(&overlay, "delete-recreate.bin");
    let mut recreated = writable(
        &overlay,
        "delete-recreate.bin",
        WriteDisposition::CreateNew,
        WriteAccess::ReadWrite,
    );
    write(&mut recreated, b"recreated");
    drop(recreated);
    assert_eq!(file_bytes(&overlay, "delete-recreate.bin"), b"recreated");

    create_dir(&overlay, "dir/created");
    create_dir(&overlay, "dir/created/deep");
    assert_eq!(
        kind(&overlay, "dir", "created"),
        EntryKind::Directory,
        "the created directory is merged into the base directory listing"
    );
    assert_eq!(
        kind(&overlay, "dir/created", "deep"),
        EntryKind::Directory,
        "a nested creation is visible under its created parent"
    );
    let dir_names = names(&entries(&overlay, "dir"));
    for name in ["child.bin", "second.bin", "created"] {
        assert!(
            dir_names.iter().any(|candidate| candidate == name),
            "the merged directory listing shows {name:?}"
        );
    }

    drop(overlay);

    // Immediate scan guards: a reparse point as a direct child of `data` (and of `base`, created before the ACL) means
    // a reopen that enumerated either tree would meet it. The guards stay in place across both reopens.
    let data_guard = overlay_dir.join("data").join("scan-guard");
    create_junction(&outside, &data_guard);

    let overlay = open(&base, &overlay_dir);
    assert_outside_unchanged(&outside, &outside_before, sentinel, "first reopen");
    assert_scan_guards(&data_guard, &base_guard);

    assert_eq!(
        file_bytes(&overlay, "copy-up.bin"),
        copied_bytes,
        "the published copy-up survives a reopen"
    );
    assert_eq!(file_bytes(&overlay, "append.bin"), b"headtail");
    assert_eq!(file_bytes(&overlay, "new.bin"), b"new file");
    assert_eq!(file_bytes(&overlay, "base-only.bin"), b"base only plus");
    assert_eq!(file_bytes(&overlay, "replace.bin"), b"replacement");
    assert_eq!(file_bytes(&overlay, "truncate.bin"), b"truncated");
    assert_eq!(file_bytes(&overlay, "delete-recreate.bin"), b"recreated");
    assert_eq!(
        kind(&overlay, "dir", "created"),
        EntryKind::Directory,
        "the created directories survive a reopen"
    );

    let mut repeated = writable(
        &overlay,
        "copy-up.bin",
        WriteDisposition::OpenExisting,
        WriteAccess::ReadWrite,
    );
    assert_eq!(
        read_all(&mut repeated),
        copied_bytes,
        "a repeated writable open reads the published copy, not a fresh base copy"
    );
    write(&mut repeated, b" again");
    drop(repeated);
    let mut repeated_bytes = copied_bytes.clone();
    repeated_bytes.extend_from_slice(b" again");
    assert_eq!(file_bytes(&overlay, "copy-up.bin"), repeated_bytes);

    let mut truncated_again = writable(
        &overlay,
        "copy-up.bin",
        WriteDisposition::Truncate,
        WriteAccess::ReadWrite,
    );
    assert!(
        read_all(&mut truncated_again).is_empty(),
        "truncating the published copy starts empty"
    );
    drop(truncated_again);
    assert!(
        file_bytes(&overlay, "copy-up.bin").is_empty(),
        "the truncation is visible through the public read path"
    );

    delete(&overlay, "dir/child.bin");
    assert_absent(&overlay, "dir/child.bin");
    let dir_names = names(&entries(&overlay, "dir"));
    assert!(
        !dir_names.iter().any(|name| name == "child.bin"),
        "a deleted base file leaves the merged listing"
    );
    drop(overlay);

    let overlay = open(&base, &overlay_dir);
    assert_outside_unchanged(&outside, &outside_before, sentinel, "second reopen");
    assert_scan_guards(&data_guard, &base_guard);
    assert!(
        file_bytes(&overlay, "copy-up.bin").is_empty(),
        "the truncation survives a reopen"
    );
    assert_absent(&overlay, "dir/child.bin");
    assert_eq!(
        file_bytes(&overlay, "delete-recreate.bin"),
        b"recreated",
        "the recreation over a retained marker survives a reopen"
    );
    drop(overlay);

    // Before cleanup the guards and the off-root tree are still intact, and the base is still OS-enforced read-only.
    assert_outside_unchanged(&outside, &outside_before, sentinel, "before cleanup");
    assert_scan_guards(&data_guard, &base_guard);
    assert!(
        denies_writes(&base.join("read.bin")),
        "the base is still OS-enforced read-only before the ACL is restored"
    );

    if let Err(error) = acl.restore() {
        panic!("restoring the fixture ACL before the final manifest failed: {error}");
    }
    remove_scan_guard(&data_guard, "data");
    remove_scan_guard(&base_guard, "base");

    // With both guards removed the merged root lists the workload again.
    let overlay = open(&base, &overlay_dir);
    let root_names = names(&entries(&overlay, ""));
    for name in [
        "read.bin",
        "copy-up.bin",
        "new.bin",
        "base-only.bin",
        "dir",
        "plain",
    ] {
        assert!(
            root_names.iter().any(|candidate| candidate == name),
            "the merged root listing shows {name:?}"
        );
    }
    drop(overlay);

    assert_eq!(
        manifest(&base),
        base_before,
        "every base path and byte is identical after the workload"
    );
}

/// A unique temporary tree removed recursively when it is dropped, without following reparse points.
struct TempTree {
    root: PathBuf,
}

impl TempTree {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let name = format!(
            "emax-overlay-core-{label}-{}-{nanos}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let root = env::temp_dir().join(name);
        if let Err(error) = fs::create_dir_all(&root) {
            panic!("creating the fixture tree failed: {error}");
        }
        Self { root }
    }

    fn join(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    fn dir(&self, relative: &str) -> PathBuf {
        let path = self.join(relative);
        if let Err(error) = fs::create_dir_all(&path) {
            panic!(
                "creating the fixture directory {} failed: {error}",
                path.display()
            );
        }
        path
    }

    fn file(&self, relative: &str, bytes: &[u8]) -> PathBuf {
        let path = self.join(relative);
        if let Some(parent) = path.parent() {
            if let Err(error) = fs::create_dir_all(parent) {
                panic!(
                    "creating the fixture parent {} failed: {error}",
                    parent.display()
                );
            }
        }
        if let Err(error) = fs::write(&path, bytes) {
            panic!(
                "writing the fixture file {} failed: {error}",
                path.display()
            );
        }
        path
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        remove_tree(&self.root);
    }
}

fn remove_tree(path: &Path) {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    let reparse = metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0;
    if metadata.is_dir() && !reparse {
        if let Ok(children) = fs::read_dir(path) {
            for child in children.flatten() {
                remove_tree(&child.path());
            }
        }
        let _ = fs::remove_dir(path);
    } else if metadata.is_dir() {
        let _ = fs::remove_dir(path);
    } else {
        let _ = fs::remove_file(path);
    }
}

/// An OS-enforced read-only base: a deny ACE for this account that inherits over the whole tree.
///
/// The ACE is set on the base directory only. The `(OI)(CI)` inheritance applies it to every existing and future
/// descendant, and `denies_writes` proves that before the workload runs; adding `/T` makes `icacls` rewrite the root
/// after the deny is in place and report an access-denied failure on the way down. Because the deny ACE is explicit
/// only on the root, the restore removes it there only; `/T` would traverse the scan-guard junction.
///
/// The rights are named specifically rather than as the basic `(W,D)`: a basic write right also denies `SYNCHRONIZE`,
/// which makes even the read-attribute and directory handles the overlay opens fail. Denying write data, append data,
/// extended attributes, write attributes, delete and delete-child stops every mutation while leaving reads intact.
struct ReadOnlyAcl {
    path: PathBuf,
    account: String,
    active: bool,
}

impl ReadOnlyAcl {
    fn enforce(path: &Path) -> Option<Self> {
        let account = current_account()?;
        let spec = format!("{account}:(OI)(CI)(WD,AD,WEA,WA,DE,DC)");
        let output = match Command::new("icacls")
            .arg(path)
            .args(["/deny", &spec, "/Q"])
            .output()
        {
            Ok(output) => output,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                note(&format!("icacls is unavailable: {error}"));
                return None;
            }
            Err(error) => panic!("running icacls failed: {error}"),
        };
        assert!(
            output.status.success(),
            "icacls /deny failed with {}: {}",
            output.status,
            command_text(&output)
        );
        Some(Self {
            path: path.to_path_buf(),
            account,
            active: true,
        })
    }

    /// Removes this fixture's deny ACE and reports whether the restore succeeded.
    ///
    /// A successful restore marks the guard inactive, so the later drop is a no-op. A failed restore leaves it active
    /// and the drop retries it as a best effort.
    fn restore(&mut self) -> Result<(), String> {
        if !self.active {
            return Ok(());
        }
        match Command::new("icacls")
            .arg(&self.path)
            .args(["/remove:d", &self.account, "/Q"])
            .output()
        {
            Ok(output) if output.status.success() => {
                self.active = false;
                Ok(())
            }
            Ok(output) => Err(format!(
                "icacls /remove:d failed with {}: {}",
                output.status,
                command_text(&output)
            )),
            Err(error) => Err(format!("running icacls /remove:d failed: {error}")),
        }
    }
}

impl Drop for ReadOnlyAcl {
    fn drop(&mut self) {
        if self.active {
            if let Err(message) = self.restore() {
                note(&message);
            }
        }
    }
}

fn current_account() -> Option<String> {
    let output = match Command::new("whoami").output() {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => panic!("running whoami failed: {error}"),
    };
    if !output.status.success() {
        return None;
    }
    let account = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if account.is_empty() {
        None
    } else {
        Some(account)
    }
}

fn command_text(output: &std::process::Output) -> String {
    format!(
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&output.stdout).trim(),
        String::from_utf8_lossy(&output.stderr).trim()
    )
}

fn note(message: &str) {
    let _ = writeln!(std::io::stderr(), "{message}");
}

fn denies_writes(path: &Path) -> bool {
    match fs::OpenOptions::new().write(true).open(path) {
        Ok(_) => false,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => true,
        Err(_) => false,
    }
}

fn create_junction(target: &Path, link: &Path) {
    let output = match mklink(target, link) {
        Ok(output) => output,
        Err(error) => panic!("running mklink failed: {error}"),
    };
    assert!(
        output.status.success(),
        "mklink /J {} {} failed: {}",
        link.display(),
        target.display(),
        command_text(&output)
    );
}

fn mklink(target: &Path, link: &Path) -> std::io::Result<std::process::Output> {
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent)?;
    }
    Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
}

fn assert_outside_unchanged(
    outside: &Path,
    baseline: &[(String, Option<Vec<u8>>)],
    sentinel: &[u8],
    when: &str,
) {
    assert_eq!(
        manifest(outside),
        baseline,
        "{when}: the off-root tree is unchanged"
    );
    assert_eq!(
        fs::read(outside.join("sentinel.txt")).ok(),
        Some(sentinel.to_vec()),
        "{when}: the off-root sentinel bytes are unchanged"
    );
}

fn assert_scan_guards(data_guard: &Path, base_guard: &Path) {
    assert_reparse_guard(data_guard, "data");
    assert_reparse_guard(base_guard, "base");
}

fn assert_reparse_guard(guard: &Path, area: &str) {
    match fs::symlink_metadata(guard) {
        Ok(metadata) => assert!(
            metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0,
            "the {area} scan guard is still a reparse point"
        ),
        Err(error) => panic!(
            "the {area} scan guard {} disappeared: {error}",
            guard.display()
        ),
    }
}

fn remove_scan_guard(guard: &Path, area: &str) {
    if let Err(error) = fs::remove_dir(guard) {
        panic!(
            "removing the {area} scan guard {} failed: {error}",
            guard.display()
        );
    }
}

fn manifest(root: &Path) -> Vec<(String, Option<Vec<u8>>)> {
    let mut entries = Vec::new();
    collect(root, root, &mut entries);
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    entries
}

fn collect(root: &Path, directory: &Path, entries: &mut Vec<(String, Option<Vec<u8>>)>) {
    let Ok(children) = fs::read_dir(directory) else {
        return;
    };
    for child in children.flatten() {
        let path = child.path();
        let attributes = fs::symlink_metadata(&path)
            .map(|metadata| metadata.file_attributes())
            .unwrap_or(0);
        let relative = path.strip_prefix(root).unwrap_or(path.as_path());
        let name = relative.to_string_lossy().replace('/', "\\");
        if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            entries.push((name, None));
        } else if path.is_dir() {
            entries.push((name, None));
            collect(root, &path, entries);
        } else {
            entries.push((name, fs::read(&path).ok()));
        }
    }
}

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

fn writable(
    overlay: &Overlay,
    input: &str,
    disposition: WriteDisposition,
    access: WriteAccess,
) -> OverlayFile {
    match overlay.open_write(&parse(input), disposition, access) {
        Ok(file) => file,
        Err(error) => panic!("a writable open of {input:?} with {disposition:?} failed: {error}"),
    }
}

fn read_all(file: &mut OverlayFile) -> Vec<u8> {
    if let Err(error) = file.seek(SeekFrom::Start(0)) {
        panic!("seeking an overlay handle to its start failed: {error}");
    }
    let mut bytes = Vec::new();
    if let Err(error) = file.read_to_end(&mut bytes) {
        panic!("reading an overlay handle failed: {error}");
    }
    bytes
}

fn write(file: &mut OverlayFile, bytes: &[u8]) {
    if let Err(error) = file.write_all(bytes) {
        panic!("writing an overlay handle failed: {error}");
    }
    if let Err(error) = file.flush() {
        panic!("flushing an overlay handle failed: {error}");
    }
}

fn file_bytes(overlay: &Overlay, input: &str) -> Vec<u8> {
    let mut file = match overlay.open_read(&parse(input)) {
        Ok(file) => file,
        Err(error) => panic!("{input:?} should be readable: {error}"),
    };
    read_all(&mut file)
}

fn assert_absent(overlay: &Overlay, input: &str) {
    match overlay.open_read(&parse(input)) {
        Err(OverlayError::NotFound { .. }) => {}
        Ok(_) => panic!("{input:?} must be absent from the merged view"),
        Err(error) => panic!("{input:?} must be absent, got {error}"),
    }
}

fn delete(overlay: &Overlay, input: &str) {
    if let Err(error) = overlay.delete_file(&parse(input)) {
        panic!("deleting {input:?} failed: {error}");
    }
}

fn create_dir(overlay: &Overlay, input: &str) {
    if let Err(error) = overlay.create_dir(&parse(input)) {
        panic!("creating {input:?} failed: {error}");
    }
}

fn entries(overlay: &Overlay, input: &str) -> Vec<DirectoryEntry> {
    let path = if input.is_empty() {
        OverlayPath::root()
    } else {
        parse(input)
    };
    match overlay.list_dir(&path) {
        Ok(entries) => entries,
        Err(error) => panic!("listing {input:?} failed: {error}"),
    }
}

fn names(entries: &[DirectoryEntry]) -> Vec<String> {
    entries.iter().map(|entry| entry.name.clone()).collect()
}

fn kind(overlay: &Overlay, directory: &str, name: &str) -> EntryKind {
    match entries(overlay, directory)
        .into_iter()
        .find(|entry| entry.name == name)
    {
        Some(entry) => entry.kind,
        None => panic!("{name:?} is not listed in {directory:?}"),
    }
}

fn rows(count: usize) -> Vec<u8> {
    (0..count).map(|index| (index % 251) as u8).collect()
}
