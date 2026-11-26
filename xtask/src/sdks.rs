//! Downloads pinned, hash-checked SDK binaries into `target/sdks/`.
//!
//! `xtask/sdk-pins.txt` holds one tab-separated record per SDK:
//! `name  version  url  sha256  archive-path=>dest[;archive-path=>dest...]`.
//! Each SDK lands in `target/sdks/<name>-<version>/` with only the listed members copied
//! to their destinations; nothing is ever committed.

use std::error::Error;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

use crate::sha256;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

const PINS_FILE: &str = "xtask/sdk-pins.txt";
pub(crate) const SDKS_DIR: &str = "target/sdks";
const DOWNLOADS_DIR: &str = ".downloads";
const MARKER: &str = ".complete";
const DOWNLOAD_TIMEOUT_SECS: &str = "900";
const MAX_DOWNLOAD_BYTES: &str = "209715200";
const HASH_BUFFER: usize = 64 * 1024;
const LOCK_POLL: Duration = Duration::from_millis(200);
const LOCK_WAIT: Duration = Duration::from_secs(10 * 60);
const LOCK_STALE_AFTER: Duration = Duration::from_secs(30 * 60);
// Tests build their fixtures from local files; a normal build only ever speaks https.
const ALLOWED_PROTOCOLS: &str = if cfg!(test) { "=https,file" } else { "=https" };

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pin {
    pub name: String,
    pub version: String,
    pub url: String,
    pub sha256: String,
    /// `(path inside the archive, destination relative to the SDK directory)`.
    pub extract: Vec<(String, String)>,
}

impl Pin {
    fn dir_name(&self) -> String {
        format!("{}-{}", self.name, self.version)
    }

    fn label(&self) -> String {
        format!("pin {} {}", self.name, self.version)
    }

    /// Digest of the whole pin record: a changed hash, URL or extract list invalidates a built directory.
    fn fingerprint(&self) -> String {
        let extract: Vec<String> = self
            .extract
            .iter()
            .map(|(member, dest)| format!("{member}=>{dest}"))
            .collect();
        let record = [
            self.name.as_str(),
            self.version.as_str(),
            self.url.as_str(),
            self.sha256.as_str(),
            &extract.join(";"),
        ]
        .join("\t");
        sha256::hex(&sha256::digest(record.as_bytes()))
    }
}

pub fn parse_pins(text: &str) -> std::result::Result<Vec<Pin>, String> {
    let mut pins: Vec<Pin> = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let pin = parse_pin(line).map_err(|reason| format!("line {}: {reason}", index + 1))?;
        if pins.iter().any(|seen| seen.dir_name() == pin.dir_name()) {
            return Err(format!("line {}: duplicate {}", index + 1, pin.label()));
        }
        pins.push(pin);
    }
    Ok(pins)
}

fn parse_pin(line: &str) -> std::result::Result<Pin, String> {
    let fields: Vec<&str> = line.split('\t').collect();
    let [name, version, url, sha256, extract] = fields.as_slice() else {
        return Err(format!(
            "expected 5 tab-separated fields (name, version, url, sha256, extract), found {}",
            fields.len()
        ));
    };
    let name_ok = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if !name_ok {
        return Err(format!(
            "name `{name}` must be lowercase letters, digits and `-`"
        ));
    }
    let version_ok = !version.is_empty()
        && !version.starts_with('.')
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
    if !version_ok {
        return Err(format!(
            "version `{version}` is not usable in a directory name"
        ));
    }
    let scheme_ok = url.starts_with("https://") || (cfg!(test) && url.starts_with("file:///"));
    if !scheme_ok || url.chars().any(char::is_whitespace) {
        return Err(format!("url `{url}` must be https"));
    }
    let hash_ok = sha256.len() == 64
        && sha256
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if !hash_ok {
        return Err(format!("sha256 for {name} must be 64 lowercase hex digits"));
    }
    Ok(Pin {
        name: (*name).to_owned(),
        version: (*version).to_owned(),
        url: (*url).to_owned(),
        sha256: (*sha256).to_owned(),
        extract: parse_extract(extract)?,
    })
}

fn parse_extract(spec: &str) -> std::result::Result<Vec<(String, String)>, String> {
    if spec.is_empty() {
        return Err("extract list is empty".to_owned());
    }
    let mut seen: Vec<String> = Vec::new();
    spec.split(';')
        .map(|entry| {
            let (member, dest) = entry
                .split_once("=>")
                .ok_or_else(|| format!("extract entry `{entry}` is not <archive path>=><dest>"))?;
            check_relative(member, "archive path")?;
            if member.starts_with('-') || member.contains(['*', '?', '[', ']']) {
                return Err(format!(
                    "archive path `{member}` may not be an option or a pattern"
                ));
            }
            check_relative(dest, "destination")?;
            // Windows paths are case-insensitive, so `A.dll` and `a.dll` collide.
            let folded = dest.to_ascii_lowercase();
            if seen.contains(&folded) {
                return Err(format!("destination `{dest}` is listed more than once"));
            }
            seen.push(folded);
            Ok((member.to_owned(), dest.to_owned()))
        })
        .collect()
}

fn check_relative(path: &str, what: &str) -> std::result::Result<(), String> {
    let escapes = path.is_empty()
        || path.contains(['\\', ':'])
        || path.split('/').any(|part| part.is_empty() || part == "..");
    if escapes {
        return Err(format!("{what} `{path}` must be a plain relative path"));
    }
    Ok(())
}

pub fn load_pins(path: &Path) -> Result<Vec<Pin>> {
    let text = fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
    parse_pins(text.trim_start_matches('\u{feff}'))
        .map_err(|reason| format!("{}: {reason}", path.display()).into())
}

/// Fetches every pin in `xtask/sdk-pins.txt` into `target/sdks/`, returning each SDK directory.
pub fn fetch_all(root: &Path) -> Result<Vec<PathBuf>> {
    let pins = load_pins(&root.join(PINS_FILE))?;
    fetch_pins(&pins, &root.join(SDKS_DIR))
}

pub fn fetch_pins(pins: &[Pin], sdks_dir: &Path) -> Result<Vec<PathBuf>> {
    pins.iter().map(|pin| fetch_pin(pin, sdks_dir)).collect()
}

fn fetch_pin(pin: &Pin, sdks_dir: &Path) -> Result<PathBuf> {
    let dest = sdks_dir.join(pin.dir_name());
    if is_complete(pin, &dest) {
        return Ok(dest);
    }
    let _lock = PinLock::acquire(pin, sdks_dir)?;
    // Another process may have finished the job while this one waited for the lock.
    if is_complete(pin, &dest) {
        return Ok(dest);
    }
    let archive = archive_path(sdks_dir, pin);
    if let Some(parent) = archive.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("{}: {}: {error}", pin.label(), parent.display()))?;
    }
    ensure_archive(pin, &archive)?;
    extract(pin, &archive, sdks_dir, &dest)?;
    Ok(dest)
}

fn archive_path(sdks_dir: &Path, pin: &Pin) -> PathBuf {
    sdks_dir
        .join(DOWNLOADS_DIR)
        .join(format!("{}.archive", pin.dir_name()))
}

/// Holds `target/sdks/.lock-<name>-<version>` so two xtask runs never build the same
/// directory at once. The lock file is removed on drop.
struct PinLock(PathBuf);

impl PinLock {
    fn acquire(pin: &Pin, sdks_dir: &Path) -> Result<Self> {
        fs::create_dir_all(sdks_dir)
            .map_err(|error| format!("{}: {}: {error}", pin.label(), sdks_dir.display()))?;
        let path = sdks_dir.join(format!(".lock-{}", pin.dir_name()));
        let deadline = Instant::now() + LOCK_WAIT;
        loop {
            let created = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path);
            match created {
                Ok(mut file) => {
                    let _ = writeln!(file, "{}", std::process::id());
                    return Ok(Self(path));
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    if lock_is_stale(&path) {
                        eprintln!(
                            "fetch-sdks: {}: removing stale lock {}",
                            pin.label(),
                            path.display()
                        );
                        let _ = fs::remove_file(&path);
                    } else if Instant::now() >= deadline {
                        return Err(format!(
                            "{}: timed out after {} s waiting for {}; delete it if no fetch-sdks is running",
                            pin.label(),
                            LOCK_WAIT.as_secs(),
                            path.display()
                        )
                        .into());
                    } else {
                        std::thread::sleep(LOCK_POLL);
                    }
                }
                Err(error) => {
                    return Err(format!("{}: {}: {error}", pin.label(), path.display()).into());
                }
            }
        }
    }
}

impl Drop for PinLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn lock_is_stale(path: &Path) -> bool {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age > LOCK_STALE_AFTER)
}

/// Complete means the marker holds the pin's fingerprint and every destination file exists.
fn is_complete(pin: &Pin, dest: &Path) -> bool {
    let fingerprint = pin.fingerprint();
    let marker_matches =
        fs::read_to_string(dest.join(MARKER)).is_ok_and(|marker| marker.trim() == fingerprint);
    marker_matches && pin.extract.iter().all(|(_, rel)| dest.join(rel).is_file())
}

/// Streams the file through SHA-256, returning the hex digest and the byte count.
fn hash_file(path: &Path) -> io::Result<(String, u64)> {
    let mut reader = io::BufReader::with_capacity(HASH_BUFFER, fs::File::open(path)?);
    let mut hasher = sha256::Sha256::new();
    let mut buffer = vec![0u8; HASH_BUFFER];
    let mut total = 0u64;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        total += read as u64;
    }
    Ok((sha256::hex(&hasher.finalize()), total))
}

/// Leaves a verified archive at `archive`: a cached one whose hash matches is reused,
/// anything else is downloaded again.
fn ensure_archive(pin: &Pin, archive: &Path) -> Result<()> {
    if archive.exists() {
        if hash_file(archive).is_ok_and(|(actual, _)| actual == pin.sha256) {
            return Ok(());
        }
        eprintln!(
            "fetch-sdks: {}: cached {} is corrupted or partial, fetching again",
            pin.label(),
            archive.display()
        );
        fs::remove_file(archive)
            .map_err(|error| format!("{}: {}: {error}", pin.label(), archive.display()))?;
    }
    let part = archive.with_extension("archive.part");
    let _ = fs::remove_file(&part);
    println!("fetch-sdks: downloading {}", pin.label());
    if let Err(error) = download(pin, &part) {
        let _ = fs::remove_file(&part);
        return Err(error);
    }
    verify(pin, &part, archive)?;
    fs::rename(&part, archive)
        .map_err(|error| format!("{}: {}: {error}", pin.label(), archive.display()).into())
}

/// A download that fails the pin is kept as `<name>-<version>.rejected` for inspection.
fn verify(pin: &Pin, part: &Path, archive: &Path) -> Result<()> {
    let (actual, size) =
        hash_file(part).map_err(|error| format!("{}: {}: {error}", pin.label(), part.display()))?;
    if actual == pin.sha256 {
        return Ok(());
    }
    let rejected = archive.with_extension("rejected");
    let _ = fs::remove_file(&rejected);
    let kept = match fs::rename(part, &rejected) {
        Ok(()) => format!("kept as {}", rejected.display()),
        Err(_) => {
            let _ = fs::remove_file(part);
            "could not be kept".to_owned()
        }
    };
    Err(format!(
        "{}: sha256 of the download from {} does not match the pin (download truncated, proxy, or upstream changed): pinned {}, got {actual}, {size} bytes, {kept}",
        pin.label(),
        pin.url,
        pin.sha256
    )
    .into())
}

fn download(pin: &Pin, to: &Path) -> Result<()> {
    let mut command = Command::new(system_tool("curl.exe"));
    command
        .arg("-q")
        .arg("--globoff")
        .args(["-fL", "--silent", "--show-error"])
        .args(["--proto", ALLOWED_PROTOCOLS, "--proto-redir", "=https"])
        .args(["--max-filesize", MAX_DOWNLOAD_BYTES, "--retry", "3"])
        .args([
            "--connect-timeout",
            "30",
            "--max-time",
            DOWNLOAD_TIMEOUT_SECS,
        ])
        .arg("-o")
        .arg(to)
        .arg(&pin.url);
    run_tool(command, pin, "curl.exe")
}

fn extract(pin: &Pin, archive: &Path, sdks_dir: &Path, dest: &Path) -> Result<()> {
    let staging = sdks_dir.join(format!(".staging-{}", pin.dir_name()));
    let partial = sdks_dir.join(format!("{}.partial", pin.dir_name()));
    let built = build_directory(pin, archive, &staging, &partial).and_then(|()| {
        if dest.exists() {
            fs::remove_dir_all(dest)
                .map_err(|error| format!("{}: {}: {error}", pin.label(), dest.display()))?;
        }
        fs::rename(&partial, dest)
            .map_err(|error| format!("{}: {}: {error}", pin.label(), dest.display()).into())
    });
    let _ = fs::remove_dir_all(&staging);
    let _ = fs::remove_dir_all(&partial);
    built
}

fn build_directory(pin: &Pin, archive: &Path, staging: &Path, partial: &Path) -> Result<()> {
    for dir in [staging, partial] {
        let _ = fs::remove_dir_all(dir);
        fs::create_dir_all(dir)
            .map_err(|error| format!("{}: {}: {error}", pin.label(), dir.display()))?;
    }
    let mut command = Command::new(system_tool("tar.exe"));
    command.arg("-xf").arg(archive).arg("-C").arg(staging);
    command.args(pin.extract.iter().map(|(member, _)| member));
    run_tool(command, pin, "tar.exe")?;
    for (member, rel) in &pin.extract {
        let from = staging.join(member);
        let to = partial.join(rel);
        let is_file = fs::symlink_metadata(&from).is_ok_and(|meta| meta.file_type().is_file());
        if !is_file {
            return Err(format!(
                "{}: archive member `{member}` was not extracted as a regular file",
                pin.label()
            )
            .into());
        }
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("{}: {}: {error}", pin.label(), parent.display()))?;
        }
        fs::copy(&from, &to).map_err(|error| {
            format!(
                "{}: copying {} to {}: {error}",
                pin.label(),
                from.display(),
                to.display()
            )
        })?;
    }
    let marker = partial.join(MARKER);
    fs::write(&marker, format!("{}\n", pin.fingerprint()))
        .map_err(|error| format!("{}: {}: {error}", pin.label(), marker.display()))?;
    Ok(())
}

fn run_tool(mut command: Command, pin: &Pin, tool: &str) -> Result<()> {
    let output = command
        .output()
        .map_err(|error| format!("{}: could not run {tool}: {error}", pin.label()))?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "{}: {tool} exited with {}: {}",
        pin.label(),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )
    .into())
}

/// `curl.exe` and `tar.exe` ship in System32; resolving them there avoids a look-alike
/// earlier on `PATH` (Git for Windows ships a GNU tar that cannot read zip files).
pub(crate) fn system_tool(name: &str) -> PathBuf {
    std::env::var_os("SystemRoot")
        .map(|root| Path::new(&root).join("System32").join(name))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sha256;
    use crate::testdir::TempDir;
    use std::fs;
    use std::process::Command;

    fn good_hash() -> String {
        "0123456789abcdef".repeat(4)
    }

    fn file_url(path: &Path) -> String {
        let text = path
            .to_string_lossy()
            .replace('\\', "/")
            .replace(' ', "%20");
        format!("file:///{text}")
    }

    struct Fixture {
        pin: Pin,
        archive: PathBuf,
    }

    /// Builds a small tar archive with two members and a pin that points at it.
    fn fixture(dir: &Path) -> Fixture {
        let source = dir.join("source");
        fs::create_dir_all(source.join("inner")).expect("create fixture tree");
        fs::write(source.join("inner").join("a.txt"), "alpha\n").expect("write a.txt");
        fs::write(source.join("inner").join("b.txt"), "bravo\n").expect("write b.txt");
        fs::write(source.join("inner").join("unused.txt"), "unused\n").expect("write unused");
        let archive = dir.join("fixture.tar");
        let status = Command::new(super::system_tool("tar.exe"))
            .arg("-cf")
            .arg(&archive)
            .arg("-C")
            .arg(&source)
            .arg("inner")
            .status()
            .expect("run tar.exe");
        assert!(status.success(), "tar.exe could not build the fixture");
        let bytes = fs::read(&archive).expect("read fixture archive");
        Fixture {
            pin: Pin {
                name: "fx".to_owned(),
                version: "1.0".to_owned(),
                url: file_url(&archive),
                sha256: sha256::hex(&sha256::digest(&bytes)),
                extract: vec![
                    ("inner/a.txt".to_owned(), "bin/x64/a.txt".to_owned()),
                    ("inner/b.txt".to_owned(), "b.txt".to_owned()),
                ],
            },
            archive,
        }
    }

    fn pin_line(fields: [&str; 5]) -> String {
        fields.join("\t")
    }

    fn good_fields(hash: &str) -> [&str; 5] {
        [
            "fx",
            "1.0",
            "https://example.com/fx.zip",
            hash,
            "inner/a.txt=>bin/a.txt",
        ]
    }

    #[test]
    fn fetch_verifies_hash_before_extracting() {
        let dir = TempDir::new("sdks-bad-hash");
        let mut fx = fixture(&dir);
        fx.pin.sha256 = good_hash();
        let sdks = dir.join("sdks");
        let error = fetch_pins(&[fx.pin], &sdks).expect_err("hash mismatch must fail");
        let message = error.to_string();
        assert!(message.contains("fx"), "error names the pin: {message}");
        assert!(
            message.contains("sha256"),
            "error names the cause: {message}"
        );
        assert!(
            !sdks.join("fx-1.0").exists(),
            "nothing may be extracted after a hash mismatch"
        );
        assert!(
            !sdks.join("fx-1.0.partial").exists() && !sdks.join(".staging-fx-1.0").exists(),
            "no half-built directories are left behind"
        );
    }

    #[test]
    fn fetch_extracts_into_the_layout() {
        let dir = TempDir::new("sdks-extract");
        let fx = fixture(&dir);
        let sdks = dir.join("sdks");
        let dirs = fetch_pins(std::slice::from_ref(&fx.pin), &sdks).expect("fetch");
        assert_eq!(dirs, vec![sdks.join("fx-1.0")]);
        assert_eq!(
            fs::read_to_string(sdks.join("fx-1.0").join("bin/x64/a.txt")).expect("a.txt"),
            "alpha\n"
        );
        assert_eq!(
            fs::read_to_string(sdks.join("fx-1.0").join("b.txt")).expect("b.txt"),
            "bravo\n"
        );
        assert!(
            !sdks.join("fx-1.0").join("inner").exists(),
            "only the listed members are copied"
        );
        let marker = fs::read_to_string(sdks.join("fx-1.0").join(".complete")).expect("marker");
        assert_eq!(marker.trim(), fx.pin.fingerprint());
    }

    #[test]
    fn fetch_is_noop_when_present_and_matching() {
        let dir = TempDir::new("sdks-noop");
        let fx = fixture(&dir);
        let sdks = dir.join("sdks");
        fetch_pins(std::slice::from_ref(&fx.pin), &sdks).expect("first fetch");
        let sentinel = sdks.join("fx-1.0").join("sentinel.txt");
        fs::write(&sentinel, "left alone").expect("write sentinel");
        fs::remove_file(&fx.archive).expect("remove the source so a download would fail");
        fetch_pins(&[fx.pin], &sdks).expect("second fetch needs no network");
        assert!(sentinel.exists(), "a complete directory is not rebuilt");
    }

    #[test]
    fn fetch_refetches_corrupted_archive() {
        let dir = TempDir::new("sdks-corrupt");
        let fx = fixture(&dir);
        let sdks = dir.join("sdks");
        fetch_pins(std::slice::from_ref(&fx.pin), &sdks).expect("first fetch");
        let cached = archive_path(&sdks, &fx.pin);
        fs::write(&cached, b"truncated").expect("corrupt the cached archive");
        fs::remove_dir_all(sdks.join("fx-1.0")).expect("remove the extracted directory");
        fetch_pins(&[fx.pin], &sdks).expect("corrupted archive is fetched again");
        assert_eq!(
            fs::read_to_string(sdks.join("fx-1.0").join("b.txt")).expect("b.txt"),
            "bravo\n"
        );
    }

    #[test]
    fn fetch_repairs_a_missing_extracted_file() {
        let dir = TempDir::new("sdks-repair");
        let fx = fixture(&dir);
        let sdks = dir.join("sdks");
        fetch_pins(std::slice::from_ref(&fx.pin), &sdks).expect("first fetch");
        fs::remove_file(sdks.join("fx-1.0").join("b.txt")).expect("delete an extracted file");
        fetch_pins(&[fx.pin], &sdks).expect("repair");
        assert!(sdks.join("fx-1.0").join("b.txt").is_file());
    }

    #[test]
    fn fetch_fails_when_archive_lacks_a_listed_member() {
        let dir = TempDir::new("sdks-missing-member");
        let mut fx = fixture(&dir);
        fx.pin
            .extract
            .push(("inner/absent.txt".to_owned(), "absent.txt".to_owned()));
        let sdks = dir.join("sdks");
        let error = fetch_pins(&[fx.pin], &sdks).expect_err("missing member must fail");
        assert!(error.to_string().contains("fx"), "{error}");
        assert!(!sdks.join("fx-1.0").exists());
    }

    fn lock_path(sdks: &Path) -> PathBuf {
        sdks.join(".lock-fx-1.0")
    }

    #[test]
    fn fetch_survives_two_concurrent_callers() {
        let dir = TempDir::new("sdks-concurrent");
        let fx = fixture(&dir);
        let sdks = dir.join("sdks");
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let pin = fx.pin.clone();
                let sdks = sdks.clone();
                std::thread::spawn(move || {
                    fetch_pins(&[pin], &sdks).map_err(|error| error.to_string())
                })
            })
            .collect();
        for handle in handles {
            handle
                .join()
                .expect("fetch thread did not panic")
                .expect("both callers succeed");
        }
        let cached = fs::read(archive_path(&sdks, &fx.pin)).expect("cached archive");
        assert_eq!(sha256::hex(&sha256::digest(&cached)), fx.pin.sha256);
        assert_eq!(
            fs::read_to_string(sdks.join("fx-1.0").join("b.txt")).expect("b.txt"),
            "bravo\n"
        );
        assert!(!lock_path(&sdks).exists(), "the lock is released");
    }

    #[test]
    fn fetch_waits_for_a_fresh_lock_held_by_another_process() {
        let dir = TempDir::new("sdks-lock-wait");
        let fx = fixture(&dir);
        let sdks = dir.join("sdks");
        fs::create_dir_all(&sdks).expect("create sdks dir");
        fs::write(lock_path(&sdks), "someone else").expect("take the lock");
        let release = lock_path(&sdks);
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(700));
            fs::remove_file(release).expect("release the lock");
        });
        let started = std::time::Instant::now();
        fetch_pins(&[fx.pin], &sdks).expect("fetch after the lock is released");
        let waited = started.elapsed();
        releaser.join().expect("releaser thread");
        assert!(
            waited >= std::time::Duration::from_millis(600),
            "fetch must wait while another holder owns the lock, took {waited:?}"
        );
    }

    #[test]
    fn fetch_removes_a_stale_lock() {
        let dir = TempDir::new("sdks-lock-stale");
        let fx = fixture(&dir);
        let sdks = dir.join("sdks");
        fs::create_dir_all(&sdks).expect("create sdks dir");
        let lock = fs::File::create(lock_path(&sdks)).expect("create the old lock");
        lock.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(31 * 60))
            .expect("age the lock");
        drop(lock);
        let started = std::time::Instant::now();
        fetch_pins(&[fx.pin], &sdks).expect("a stale lock does not block");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert!(
            !lock_path(&sdks).exists(),
            "stale lock is replaced then released"
        );
    }

    #[test]
    fn fetch_releases_the_lock_after_a_failure() {
        let dir = TempDir::new("sdks-lock-failure");
        let mut fx = fixture(&dir);
        fx.pin.sha256 = good_hash();
        let sdks = dir.join("sdks");
        fetch_pins(&[fx.pin], &sdks).expect_err("hash mismatch");
        assert!(!lock_path(&sdks).exists());
    }

    #[test]
    fn fetch_keeps_a_rejected_download_and_reports_it() {
        let dir = TempDir::new("sdks-rejected");
        let mut fx = fixture(&dir);
        let real = fx.pin.sha256.clone();
        fx.pin.sha256 = good_hash();
        let size = fs::metadata(&fx.archive).expect("fixture size").len();
        let sdks = dir.join("sdks");
        let message = fetch_pins(&[fx.pin], &sdks)
            .expect_err("hash mismatch")
            .to_string();
        assert!(
            message.contains(
                "does not match the pin (download truncated, proxy, or upstream changed)"
            ),
            "{message}"
        );
        assert!(message.contains(&real), "error shows the digest: {message}");
        assert!(
            message.contains(&format!("{size} bytes")),
            "error shows the size: {message}"
        );
        let rejected = sdks.join(".downloads").join("fx-1.0.rejected");
        assert_eq!(
            fs::metadata(rejected).expect("rejected file kept").len(),
            size
        );
        assert!(!sdks.join(".downloads").join("fx-1.0.archive").exists());
    }

    #[test]
    fn fetch_rebuilds_when_the_extract_spec_changes() {
        let dir = TempDir::new("sdks-spec-change");
        let fx = fixture(&dir);
        let sdks = dir.join("sdks");
        fetch_pins(std::slice::from_ref(&fx.pin), &sdks).expect("first fetch");
        let mut narrowed = fx.pin.clone();
        narrowed.extract.truncate(1);
        fetch_pins(&[narrowed], &sdks).expect("second fetch with a narrower spec");
        assert!(sdks.join("fx-1.0").join("bin/x64/a.txt").is_file());
        assert!(
            !sdks.join("fx-1.0").join("b.txt").exists(),
            "a changed spec rebuilds the directory without the dropped member"
        );
    }

    #[test]
    fn fingerprint_changes_with_every_field_of_the_pin() {
        let dir = TempDir::new("sdks-fingerprint");
        let base = fixture(&dir).pin;
        let mut variants = Vec::new();
        for edit in 0..5 {
            let mut pin = base.clone();
            match edit {
                0 => pin.name.push('x'),
                1 => pin.version.push('1'),
                2 => pin.url.push('x'),
                3 => pin.sha256 = good_hash(),
                _ => pin.extract[0].1.push('x'),
            }
            variants.push(pin.fingerprint());
        }
        variants.push(base.fingerprint());
        variants.sort();
        variants.dedup();
        assert_eq!(variants.len(), 6);
        assert_eq!(base.fingerprint().len(), 64);
    }

    #[test]
    fn fetch_cleans_up_stale_staging_and_partial_directories() {
        let dir = TempDir::new("sdks-stale-dirs");
        let fx = fixture(&dir);
        let sdks = dir.join("sdks");
        for stale in [".staging-fx-1.0", "fx-1.0.partial"] {
            fs::create_dir_all(sdks.join(stale)).expect("create stale dir");
            fs::write(sdks.join(stale).join("junk.txt"), "left by a crash").expect("junk");
        }
        fetch_pins(&[fx.pin], &sdks).expect("fetch");
        assert!(!sdks.join(".staging-fx-1.0").exists());
        assert!(!sdks.join("fx-1.0.partial").exists());
        assert!(!sdks.join("fx-1.0").join("junk.txt").exists());
        assert!(sdks.join("fx-1.0").join("b.txt").is_file());
    }

    #[test]
    fn fetch_rejects_a_symlink_member() {
        let dir = TempDir::new("sdks-symlink");
        let source = dir.join("source");
        fs::create_dir_all(source.join("inner")).expect("create tree");
        fs::write(source.join("inner").join("real.txt"), "real\n").expect("write real.txt");
        if std::os::windows::fs::symlink_file("real.txt", source.join("inner").join("link.txt"))
            .is_err()
        {
            eprintln!("skipped: this account cannot create symlinks");
            return;
        }
        let archive = dir.join("links.tar");
        let status = Command::new(super::system_tool("tar.exe"))
            .arg("-cf")
            .arg(&archive)
            .arg("-C")
            .arg(&source)
            .arg("inner")
            .status()
            .expect("run tar.exe");
        assert!(status.success());
        let bytes = fs::read(&archive).expect("read archive");
        let pin = Pin {
            name: "fx".to_owned(),
            version: "1.0".to_owned(),
            url: file_url(&archive),
            sha256: sha256::hex(&sha256::digest(&bytes)),
            extract: vec![("inner/link.txt".to_owned(), "link.txt".to_owned())],
        };
        let sdks = dir.join("sdks");
        let error = fetch_pins(&[pin], &sdks).expect_err("a symlink member is not a file");
        assert!(error.to_string().contains("fx"), "{error}");
        assert!(!sdks.join("fx-1.0").exists());
    }

    #[test]
    fn pins_parse_rejects_duplicate_destinations() {
        let hash = good_hash();
        for spec in [
            "inner/a.txt=>x.txt;inner/b.txt=>x.txt",
            "inner/a.txt=>x.txt;inner/b.txt=>X.TXT",
        ] {
            let mut fields = good_fields(&hash);
            fields[4] = spec;
            let error = parse_pins(&pin_line(fields)).expect_err("duplicate destination");
            assert!(
                error.contains("x.txt") || error.contains("X.TXT"),
                "{error}"
            );
        }
    }

    #[test]
    fn pins_parse_accepts_comments_blank_lines_and_multiple_members() {
        let hash = good_hash();
        let text = format!(
            "# licence: example\n\n{}\n",
            pin_line([
                "fx",
                "1.0",
                "https://example.com/fx.zip",
                &hash,
                "inner/a.txt=>bin/a.txt;inner/b.txt=>b.txt",
            ])
        );
        let pins = parse_pins(&text).expect("valid pins");
        assert_eq!(pins.len(), 1);
        assert_eq!(pins[0].name, "fx");
        assert_eq!(
            pins[0].extract,
            vec![
                ("inner/a.txt".to_owned(), "bin/a.txt".to_owned()),
                ("inner/b.txt".to_owned(), "b.txt".to_owned()),
            ]
        );
    }

    #[test]
    fn pins_parse_rejects_malformed_lines() {
        let hash = good_hash();
        let mut bad: Vec<(&str, String)> = vec![
            (
                "too few fields",
                "fx\t1.0\thttps://example.com/x\n".to_owned(),
            ),
            (
                "too many fields",
                format!("{}\textra\n", pin_line(good_fields(&hash))),
            ),
        ];
        let mut with = |label: &'static str, index: usize, value: &str| {
            let mut fields = good_fields(&hash);
            fields[index] = value;
            bad.push((label, format!("{}\n", pin_line(fields))));
        };
        with("empty name", 0, "");
        with("uppercase name", 0, "Fx");
        with("path in version", 1, "../1.0");
        with("plain http", 2, "http://example.com/fx.zip");
        with("ftp", 2, "ftp://example.com/fx.zip");
        with("short hash", 3, "abc123");
        with("uppercase hash", 3, &hash.to_uppercase());
        with("empty extract", 4, "");
        with("no arrow", 4, "inner/a.txt");
        with("empty destination", 4, "inner/a.txt=>");
        with("parent in destination", 4, "inner/a.txt=>../a.txt");
        with("absolute destination", 4, "inner/a.txt=>/a.txt");
        with("drive destination", 4, "inner/a.txt=>C:/a.txt");
        with("parent in member", 4, "../a.txt=>a.txt");
        with("wildcard in member", 4, "inner/*.txt=>a.txt");
        with("option-like member", 4, "-T=>a.txt");
        for (label, text) in bad {
            assert!(parse_pins(&text).is_err(), "{label} must be rejected");
        }
    }

    #[test]
    fn pins_parse_names_the_offending_line() {
        let hash = good_hash();
        let text = format!(
            "# header
{}
broken line
",
            pin_line(good_fields(&hash))
        );
        let error = parse_pins(&text).expect_err("second record is malformed");
        assert!(error.contains("line 3"), "{error}");
    }

    #[test]
    fn load_pins_names_the_file_on_error() {
        let dir = TempDir::new("sdks-load");
        let path = dir.join("sdk-pins.txt");
        fs::write(&path, "broken\n").expect("write pins");
        let error = load_pins(&path).expect_err("malformed");
        assert!(error.to_string().contains("sdk-pins.txt"), "{error}");
        let missing = load_pins(&dir.join("absent.txt")).expect_err("missing file");
        assert!(missing.to_string().contains("absent.txt"), "{missing}");
    }

    #[test]
    fn committed_pins_parse_and_cover_the_layout_contract() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let pins = load_pins(&root.join("xtask").join("sdk-pins.txt")).expect("committed pins");
        let destinations = |name: &str| -> Vec<String> {
            pins.iter()
                .filter(|pin| pin.name == name)
                .flat_map(|pin| pin.extract.iter().map(|(_, dest)| dest.clone()))
                .collect()
        };
        for (name, required) in [
            (
                "agility",
                &["bin/x64/D3D12Core.dll", "bin/x64/d3d12SDKLayers.dll"][..],
            ),
            ("dxc", &["bin/x64/dxcompiler.dll", "bin/x64/dxil.dll"][..]),
            (
                "ags",
                &[
                    "amd_ags_x64.dll",
                    "amd_ags.h",
                    "hlsl/ags_shader_intrinsics_dx12.hlsl",
                ][..],
            ),
        ] {
            let got = destinations(name);
            for dest in required {
                assert!(got.iter().any(|g| g == dest), "{name} must extract {dest}");
            }
        }
    }
}
