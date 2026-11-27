//! Downloads pinned, hash-checked SDK binaries into `target/sdks/`.
//!
//! `xtask/sdk-pins.txt` holds one tab-separated record per SDK:
//! `name  version  url  sha256  archive-path=>dest[;archive-path=>dest...]`.
//! Each SDK lands in `target/sdks/<name>-<version>/` with only the listed members copied
//! to their destinations; nothing is ever committed. A pin of a single raw file names the
//! download itself as `@download`, and several records with one name and version share
//! the one directory (one record per file).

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
    /// `(path inside the archive, destination relative to the SDK directory)`. The member
    /// `@download` names the downloaded file itself, which is not an archive.
    pub extract: Vec<(String, String)>,
}

/// Extract member standing for the download itself, for URLs that serve a single raw file.
const DOWNLOAD_TOKEN: &str = "@download";

impl Pin {
    fn dir_name(&self) -> String {
        format!("{}-{}", self.name, self.version)
    }

    fn label(&self) -> String {
        format!("pin {} {}", self.name, self.version)
    }

    /// True when the pin is the download itself rather than an archive to unpack.
    fn downloads_raw_file(&self) -> bool {
        self.extract.len() == 1 && self.extract[0].0 == DOWNLOAD_TOKEN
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
        let shares_a_directory = |seen: &&Pin| seen.dir_name() == pin.dir_name();
        for seen in pins.iter().filter(shares_a_directory) {
            // One directory is either one archive or one record per raw file; mixing the two
            // would leave two downloads competing for one cache file.
            if !seen.downloads_raw_file() || !pin.downloads_raw_file() {
                return Err(format!(
                    "line {}: {} shares a directory with an archive record; only `{DOWNLOAD_TOKEN}` records may share a name and version",
                    index + 1,
                    pin.label()
                ));
            }
            if let Some((_, dest)) = pin.extract.iter().find(|(_, dest)| {
                let folded = dest.to_ascii_lowercase();
                seen.extract
                    .iter()
                    .any(|(_, other)| other.to_ascii_lowercase() == folded)
            }) {
                return Err(format!(
                    "line {}: destination `{dest}` of {} is listed more than once",
                    index + 1,
                    pin.label()
                ));
            }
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
            if member == DOWNLOAD_TOKEN {
                if spec.contains(';') {
                    return Err(format!(
                        "`{DOWNLOAD_TOKEN}` is the download itself and cannot be combined with archive members"
                    ));
                }
            } else {
                if member.contains(DOWNLOAD_TOKEN) {
                    return Err(format!(
                        "archive path `{member}` may not contain `{DOWNLOAD_TOKEN}`"
                    ));
                }
                check_relative(member, "archive path")?;
                if member.starts_with('-') || member.contains(['*', '?', '[', ']']) {
                    return Err(format!(
                        "archive path `{member}` may not be an option or a pattern"
                    ));
                }
            }
            if dest.contains(DOWNLOAD_TOKEN) {
                return Err(format!(
                    "destination `{dest}` may not contain `{DOWNLOAD_TOKEN}`"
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

/// Records that share a name and version build one directory together, so a raw-file
/// download and its siblings land as one SDK; every other pin is a group of one.
pub fn fetch_pins(pins: &[Pin], sdks_dir: &Path) -> Result<Vec<PathBuf>> {
    let mut groups: Vec<Vec<&Pin>> = Vec::new();
    for pin in pins {
        match groups
            .iter_mut()
            .find(|group| group[0].dir_name() == pin.dir_name())
        {
            Some(group) => group.push(pin),
            None => groups.push(vec![pin]),
        }
    }
    groups
        .iter()
        .map(|group| fetch_group(group, sdks_dir))
        .collect()
}

/// One record's digest for a single-record group, the joined digests otherwise, so any
/// changed record rebuilds the shared directory.
fn group_fingerprint(group: &[&Pin]) -> String {
    match group {
        [pin] => pin.fingerprint(),
        _ => {
            let records: Vec<String> = group.iter().map(|pin| pin.fingerprint()).collect();
            sha256::hex(&sha256::digest(records.join("\n").as_bytes()))
        }
    }
}

/// Part of a cache or staging path, so records that share a directory get distinct names.
/// The pinned digest is always 64 hex digits (`parse_pin` enforces it) and is stable when
/// an unrelated field of the record changes; a record built by hand may still be shorter,
/// so it is cut by `chars()` and zero-padded rather than sliced.
fn short_tag(pin: &Pin) -> String {
    let mut tag: String = pin.sha256.chars().take(16).collect();
    tag.extend(std::iter::repeat_n('0', 16 - tag.len()));
    tag
}

fn fetch_group(group: &[&Pin], sdks_dir: &Path) -> Result<PathBuf> {
    let Some(&first) = group.first() else {
        return Err("a pin group is never empty".into());
    };
    let dest = sdks_dir.join(first.dir_name());
    if is_complete(group, &dest) {
        return Ok(dest);
    }
    let _lock = PinLock::acquire(first, sdks_dir)?;
    // Another process may have finished the job while this one waited for the lock.
    if is_complete(group, &dest) {
        return Ok(dest);
    }
    for pin in group {
        let archive = archive_path(sdks_dir, group, pin);
        if let Some(parent) = archive.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("{}: {}: {error}", pin.label(), parent.display()))?;
        }
        ensure_archive(pin, &archive)?;
    }
    extract(group, sdks_dir, &dest)?;
    Ok(dest)
}

/// The cached download for one record. A group of one keeps the documented
/// `<name>-<version>.archive` name; records sharing a directory add their digest, so one
/// record's download never stands in for another's.
fn archive_path(sdks_dir: &Path, group: &[&Pin], pin: &Pin) -> PathBuf {
    let name = if group.len() == 1 {
        pin.dir_name()
    } else {
        format!("{}-{}", pin.dir_name(), short_tag(pin))
    };
    sdks_dir.join(DOWNLOADS_DIR).join(format!("{name}.archive"))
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

/// Complete means the marker holds the group's fingerprint and every destination exists.
fn is_complete(group: &[&Pin], dest: &Path) -> bool {
    let fingerprint = group_fingerprint(group);
    let marker_matches =
        fs::read_to_string(dest.join(MARKER)).is_ok_and(|marker| marker.trim() == fingerprint);
    marker_matches
        && group
            .iter()
            .flat_map(|pin| pin.extract.iter())
            .all(|(_, rel)| dest.join(rel).is_file())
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

fn extract(group: &[&Pin], sdks_dir: &Path, dest: &Path) -> Result<()> {
    let Some(&first) = group.first() else {
        return Err("a pin group is never empty".into());
    };
    let staging = sdks_dir.join(format!(".staging-{}", first.dir_name()));
    let partial = sdks_dir.join(format!("{}.partial", first.dir_name()));
    let built = build_directory(group, sdks_dir, &staging, &partial).and_then(|()| {
        if dest.exists() {
            fs::remove_dir_all(dest)
                .map_err(|error| format!("{}: {}: {error}", first.label(), dest.display()))?;
        }
        fs::rename(&partial, dest)
            .map_err(|error| format!("{}: {}: {error}", first.label(), dest.display()).into())
    });
    let _ = fs::remove_dir_all(&staging);
    let _ = fs::remove_dir_all(&partial);
    built
}

fn build_directory(group: &[&Pin], sdks_dir: &Path, staging: &Path, partial: &Path) -> Result<()> {
    let Some(&first) = group.first() else {
        return Err("a pin group is never empty".into());
    };
    for dir in [staging, partial] {
        let _ = fs::remove_dir_all(dir);
        fs::create_dir_all(dir)
            .map_err(|error| format!("{}: {}: {error}", first.label(), dir.display()))?;
    }
    for pin in group {
        let archive = archive_path(sdks_dir, group, pin);
        if pin.downloads_raw_file() {
            copy_raw_download(pin, &archive, partial)?;
        } else {
            unpack_members(pin, &archive, staging, partial)?;
        }
    }
    let marker = partial.join(MARKER);
    fs::write(&marker, format!("{}\n", group_fingerprint(group)))
        .map_err(|error| format!("{}: {}: {error}", first.label(), marker.display()))?;
    Ok(())
}

/// A raw-file pin's download is already the member: copy it straight to its destination.
fn copy_raw_download(pin: &Pin, from: &Path, partial: &Path) -> Result<()> {
    let [(_, rel)] = pin.extract.as_slice() else {
        return Err(format!(
            "{}: a `{DOWNLOAD_TOKEN}` record lists exactly one destination",
            pin.label()
        )
        .into());
    };
    let to = partial.join(rel);
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("{}: {}: {error}", pin.label(), parent.display()))?;
    }
    fs::copy(from, &to).map_err(|error| {
        format!(
            "{}: copying {} to {}: {error}",
            pin.label(),
            from.display(),
            to.display()
        )
    })?;
    Ok(())
}

fn unpack_members(pin: &Pin, archive: &Path, staging: &Path, partial: &Path) -> Result<()> {
    // Every record of a group unpacks into its own staging tree, so members of two
    // archives that share a path cannot overwrite each other.
    let staging = staging.join(short_tag(pin));
    fs::create_dir_all(&staging)
        .map_err(|error| format!("{}: {}: {error}", pin.label(), staging.display()))?;
    let mut command = Command::new(system_tool("tar.exe"));
    command.arg("-xf").arg(archive).arg("-C").arg(&staging);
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
        let cached = archive_path(&sdks, &[&fx.pin], &fx.pin);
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

    /// A pin for one raw file: no archive to unpack, the download is the member.
    fn raw_pin(name: &str, version: &str, source: &Path, dest: &str) -> Pin {
        let bytes = fs::read(source).expect("read the raw file");
        Pin {
            name: name.to_owned(),
            version: version.to_owned(),
            url: file_url(source),
            sha256: sha256::hex(&sha256::digest(&bytes)),
            extract: vec![("@download".to_owned(), dest.to_owned())],
        }
    }

    #[test]
    fn the_download_token_extracts_the_raw_file() {
        let dir = TempDir::new("sdks-download-token");
        let raw = dir.join("gfx10_asm_sop.s");
        let text = "s_add_u32 s0, s1, s2 // GFX10: encoding: [0x00,0x00,0x00,0x00]\n";
        fs::write(&raw, text).expect("write the raw file");
        let pin = raw_pin("mc", "1", &raw, "mc/gfx10_asm_sop.s");
        let flat = raw_pin("mc", "2", &raw, "x.txt");
        let sdks = dir.join("sdks");
        fetch_pins(&[flat, pin], &sdks).expect("a raw file is copied, not unpacked");
        assert_eq!(
            fs::read_to_string(sdks.join("mc-2").join("x.txt")).expect("a flat destination"),
            text
        );
        let landed = sdks.join("mc-1").join("mc").join("gfx10_asm_sop.s");
        assert_eq!(
            fs::read_to_string(&landed).expect("the raw file lands at its destination"),
            text
        );
        assert!(
            !sdks.join("mc-1").join("gfx10_asm_sop.s").exists(),
            "the raw file is not also copied under its archive name"
        );
    }

    #[test]
    fn raw_pins_sharing_a_directory_land_together() {
        let dir = TempDir::new("sdks-shared-directory");
        let mut pins = Vec::new();
        for name in ["a.s", "b.s"] {
            let raw = dir.join(name);
            fs::write(
                &raw,
                format!("{name} // GFX10: encoding: [0x00,0x00,0x00,0x00]\n"),
            )
            .expect("write the raw file");
            pins.push(raw_pin("mc", "7", &raw, &format!("mc/{name}")));
        }
        let sdks = dir.join("sdks");
        let dirs = fetch_pins(&pins, &sdks).expect("both records build one directory");
        assert_eq!(dirs, vec![sdks.join("mc-7")]);
        for name in ["a.s", "b.s"] {
            assert!(
                sdks.join("mc-7").join("mc").join(name).is_file(),
                "{name} is missing"
            );
        }
        fs::remove_file(dir.join("a.s")).expect("remove the source so a download would fail");
        fetch_pins(&pins, &sdks).expect("a second fetch needs no network");
    }

    #[test]
    fn repairing_a_shared_directory_uses_the_cached_downloads() {
        let dir = TempDir::new("sdks-shared-repair");
        let mut pins = Vec::new();
        for name in ["a.s", "b.s"] {
            let raw = dir.join(name);
            fs::write(&raw, format!("{name}\n")).expect("write the raw file");
            pins.push(raw_pin("mc", "9", &raw, &format!("mc/{name}")));
        }
        let sdks = dir.join("sdks");
        fetch_pins(&pins, &sdks).expect("first fetch");
        fs::remove_dir_all(sdks.join("mc-9").join("mc")).expect("lose a file");
        for pin in &pins {
            fs::remove_file(pin.url.trim_start_matches("file:///")).expect("remove the source");
        }
        fetch_pins(&pins, &sdks).expect("a repair reuses the cached downloads");
        assert!(sdks.join("mc-9").join("mc").join("a.s").is_file());
        assert!(sdks.join("mc-9").join("mc").join("b.s").is_file());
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
        let cached = fs::read(archive_path(&sdks, &[&fx.pin], &fx.pin)).expect("cached archive");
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
    fn the_download_token_is_rejected_inside_paths() {
        let hash = good_hash();
        for spec in ["a/@download=>x", "@download/a=>x", "inner/@download=>x"] {
            let mut fields = good_fields(&hash);
            fields[4] = spec;
            let error = parse_pins(&pin_line(fields)).expect_err("@download is not a path member");
            assert!(error.contains("@download"), "{error}");
        }
        let mut fields = good_fields(&hash);
        fields[4] = "inner/a.txt=>@download";
        let error = parse_pins(&pin_line(fields)).expect_err("@download is not a destination");
        assert!(error.contains("@download"), "{error}");
    }

    #[test]
    fn the_download_token_cannot_be_combined_with_archive_members() {
        let hash = good_hash();
        let mut fields = good_fields(&hash);
        fields[4] = "@download=>a.txt;inner/b.txt=>b.txt";
        let error = parse_pins(&pin_line(fields)).expect_err("a raw file has no archive members");
        assert!(error.contains("@download"), "{error}");
    }

    #[test]
    fn pins_parse_rejects_a_destination_listed_by_two_records_of_one_sdk() {
        let hash = good_hash();
        let first = pin_line([
            "mc",
            "tag",
            "https://example.com/a.s",
            &hash,
            "@download=>mc/x.s",
        ]);
        let second = pin_line([
            "mc",
            "tag",
            "https://example.com/b.s",
            &hash,
            "@download=>MC/X.S",
        ]);
        let error =
            parse_pins(&format!("{first}\n{second}\n")).expect_err("both records write x.s");
        assert!(error.contains("line 2"), "{error}");
        assert!(error.contains("x.s") || error.contains("X.S"), "{error}");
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
            ("amd-isa", &["rdna2.xml"][..]),
        ] {
            let got = destinations(name);
            for dest in required {
                assert!(got.iter().any(|g| g == dest), "{name} must extract {dest}");
            }
        }
    }

    #[test]
    fn committed_llvm_mc_pins_share_one_directory_of_gfx10_sources() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let pins = load_pins(&root.join("xtask").join("sdk-pins.txt")).expect("committed pins");
        let mc: Vec<&Pin> = pins
            .iter()
            .filter(|pin| pin.name == "llvm-mc-amdgpu")
            .collect();
        assert!(!mc.is_empty(), "the LLVM MC tests must be pinned");
        let version = &mc[0].version;
        assert!(
            version.starts_with("llvmorg-"),
            "the version label is the LLVM release tag: {version}"
        );
        for pin in &mc {
            assert_eq!(&pin.version, version, "every record shares one tag");
            assert!(
                pin.downloads_raw_file(),
                "{} is one raw file, pinned with @download",
                pin.url
            );
            let (_, dest) = &pin.extract[0];
            assert!(
                dest.starts_with("mc/") && dest.ends_with(".s"),
                "destination `{dest}` must be mc/<file>.s"
            );
            assert!(
                pin.url.ends_with(dest.trim_start_matches("mc/")),
                "{} and `{dest}` must name the same file",
                pin.url
            );
        }
    }

    #[test]
    fn committed_amd_isa_pin_is_the_unversioned_gpuopen_archive() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let pins = load_pins(&root.join("xtask").join("sdk-pins.txt")).expect("committed pins");
        let pin = pins
            .iter()
            .find(|pin| pin.name == "amd-isa")
            .expect("the AMD ISA XML is pinned");
        assert_eq!(pin.version, "2026-08");
        assert_eq!(
            pin.url, "https://gpuopen.com/download/machine-readable-isa/latest/",
            "the download URL is unversioned and the SHA-256 is the trust anchor"
        );
        assert_eq!(pin.sha256.len(), 64);
        assert!(
            !pin.downloads_raw_file(),
            "the RDNA2 XML is a member of AMD's zip"
        );
    }
}
