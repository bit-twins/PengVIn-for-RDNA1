//! Optional local comparison of two user-owned installations. No title startup,
//! reference hashes, network access, repairs or writes to either root.
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags, Stat};
use sha2::{Digest, Sha256};

const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const FILE_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);
const MAX_DEPTH: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Snapshot {
    dev: u64,
    ino: u64,
    bytes: u64,
    changed: (i64, u64, i64, u64),
}

impl Snapshot {
    fn regular(stat: &Stat) -> io::Result<Self> {
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile || stat.st_size < 0 {
            return Err(io::Error::other("not a regular file"));
        }
        Ok(Self {
            dev: stat.st_dev,
            ino: stat.st_ino,
            bytes: stat.st_size as u64,
            changed: (
                stat.st_mtime,
                stat.st_mtime_nsec,
                stat.st_ctime,
                stat.st_ctime_nsec,
            ),
        })
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Report {
    reference_files: usize,
    installation_files: usize,
    matched: usize,
    missing: usize,
    different: usize,
    extra: usize,
    unverified: usize,
}

impl Report {
    fn status(&self, strict_extras: bool) -> ExitCode {
        if self.missing != 0
            || self.different != 0
            || self.unverified != 0
            || (strict_extras && self.extra != 0)
        {
            ExitCode::from(13)
        } else {
            ExitCode::SUCCESS
        }
    }
}

#[derive(Default)]
struct Inventory {
    files: BTreeMap<PathBuf, Snapshot>,
    problems: BTreeMap<PathBuf, String>,
}

fn scan(root: &OwnedFd) -> Inventory {
    let mut seen = Inventory::default();
    let root_stat = match fs::fstat(root) {
        Ok(s) => s,
        Err(e) => {
            seen.problems.insert(PathBuf::from("."), e.to_string());
            return seen;
        }
    };
    scan_dir(root, Path::new(""), 0, root_stat.st_dev, &mut seen);
    seen
}

fn scan_dir(dirfd: &OwnedFd, relative: &Path, depth: usize, device: u64, out: &mut Inventory) {
    if depth >= MAX_DEPTH {
        out.problems
            .insert(relative.to_owned(), "directory depth exceeds limit".into());
        return;
    }
    let dir = match Dir::read_from(dirfd) {
        Ok(d) => d,
        Err(e) => {
            out.problems.insert(relative.to_owned(), e.to_string());
            return;
        }
    };
    for entry in dir {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                out.problems.insert(relative.to_owned(), e.to_string());
                break;
            }
        };
        let name = std::ffi::OsStr::from_bytes(entry.file_name().to_bytes());
        if name == "." || name == ".." {
            continue;
        }
        let path = relative.join(name);
        let stat = match fs::statat(dirfd, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(s) => s,
            Err(e) => {
                out.problems.insert(path, e.to_string());
                continue;
            }
        };
        if stat.st_dev != device {
            out.problems
                .insert(path, "different filesystem; not followed".into());
            continue;
        }
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile => match Snapshot::regular(&stat) {
                Ok(s) => {
                    out.files.insert(path, s);
                }
                Err(e) => {
                    out.problems.insert(path, e.to_string());
                }
            },
            FileType::Directory => match fs::openat(dirfd, name, DIR_FLAGS, Mode::empty()) {
                Ok(child) => match fs::fstat(&child) {
                    Ok(s) if (s.st_dev, s.st_ino) == (stat.st_dev, stat.st_ino) => {
                        scan_dir(&child, &path, depth + 1, device, out);
                    }
                    _ => {
                        out.problems
                            .insert(path, "directory changed while scanning".into());
                    }
                },
                Err(e) => {
                    out.problems.insert(path, e.to_string());
                }
            },
            _ => {
                out.problems
                    .insert(path, "symlink or non-regular entry; not followed".into());
            }
        }
    }
}

// Resolve every component relative to an already open directory descriptor.
// A path changed into a symlink between scan and read must not escape either root.
fn open_regular(root: &OwnedFd, path: &Path) -> io::Result<OwnedFd> {
    let mut parts = path.components().peekable();
    let mut parent = None;
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            return Err(io::Error::other("invalid relative path"));
        };
        let parent_fd = parent.as_ref().unwrap_or(root);
        if parts.peek().is_none() {
            return Ok(fs::openat(parent_fd, name, FILE_FLAGS, Mode::empty())?);
        }
        let child = fs::openat(parent_fd, name, DIR_FLAGS, Mode::empty())?;
        parent = Some(child);
    }
    Err(io::Error::other("empty relative path"))
}

fn still_same(fd: &OwnedFd, expected: Snapshot) -> io::Result<()> {
    if Snapshot::regular(&fs::fstat(fd)?)? != expected {
        return Err(io::Error::other("file changed while verifying"));
    }
    Ok(())
}

fn content(root: &OwnedFd, path: &Path, expected: Snapshot) -> io::Result<[u8; 32]> {
    let fd = open_regular(root, path)?;
    still_same(&fd, expected)?;
    let mut file = File::from(fd);
    let mut hasher = Sha256::new();
    let read = io::copy(&mut file, &mut hasher)?;
    if read != expected.bytes || Snapshot::regular(&fs::fstat(&file)?)? != expected {
        return Err(io::Error::other("file changed or read was incomplete"));
    }
    // Catch replacements after the open, even if the old descriptor remained readable.
    still_same(&open_regular(root, path)?, expected)?;
    Ok(hasher.finalize().into())
}

fn compare(game: &Path, against: &Path, mut out: impl Write) -> io::Result<Report> {
    let actual = game.canonicalize()?;
    let reference = against.canonicalize()?;
    if actual.starts_with(&reference) || reference.starts_with(&actual) {
        return Err(io::Error::other(
            "use two separate, non-nested installation roots",
        ));
    }
    let a = fs::open(&actual, DIR_FLAGS, Mode::empty())?;
    let r = fs::open(&reference, DIR_FLAGS, Mode::empty())?;
    let (a_stat, r_stat) = (fs::fstat(&a)?, fs::fstat(&r)?);
    if (a_stat.st_dev, a_stat.st_ino) == (r_stat.st_dev, r_stat.st_ino) {
        return Err(io::Error::other("both paths name the same installation"));
    }
    let actual = scan(&a);
    let reference = scan(&r);
    let mut summary = Report {
        reference_files: reference.files.len(),
        installation_files: actual.files.len(),
        ..Report::default()
    };
    writeln!(
        out,
        "Comparing {} reference files; same-size files are read in full from both roots.",
        summary.reference_files
    )?;
    for (side, inv) in [("reference", &reference), ("installation", &actual)] {
        for (path, why) in &inv.problems {
            summary.unverified += 1;
            writeln!(out, "UNVERIFIED {side} {path:?}: {why}")?;
        }
    }
    if reference.files.is_empty() {
        summary.unverified += 1;
        writeln!(out, "UNVERIFIED reference contains no regular files")?;
    }
    for (path, wanted) in &reference.files {
        let Some(found) = actual.files.get(path) else {
            summary.missing += 1;
            writeln!(out, "MISSING {path:?}")?;
            continue;
        };
        if found.bytes != wanted.bytes {
            summary.different += 1;
            writeln!(out, "DIFFERENT size {path:?}")?;
            continue;
        }
        match (content(&r, path, *wanted), content(&a, path, *found)) {
            (Ok(x), Ok(y)) if x == y => summary.matched += 1,
            (Ok(_), Ok(_)) => {
                summary.different += 1;
                writeln!(out, "DIFFERENT contents {path:?}")?;
            }
            (x, y) => {
                summary.unverified += 1;
                if let Err(why) = x {
                    writeln!(out, "UNVERIFIED reference {path:?}: {why}")?;
                }
                if let Err(why) = y {
                    writeln!(out, "UNVERIFIED installation {path:?}: {why}")?;
                }
            }
        }
    }
    for path in actual
        .files
        .keys()
        .filter(|p| !reference.files.contains_key(*p))
    {
        summary.extra += 1;
        writeln!(out, "EXTRA {path:?}")?;
    }
    // Re-scan both namespaces after the content pass. A mutable installation is
    // not a consistent verification result, even if individual reads succeeded.
    for (side, original, fd) in [("reference", &reference, &r), ("installation", &actual, &a)] {
        let after = scan(fd);
        if after.files != original.files || after.problems != original.problems {
            summary.unverified += 1;
            writeln!(
                out,
                "UNVERIFIED {side} changed during comparison; retry with stable roots"
            )?;
        }
    }
    writeln!(
        out,
        "Reference files: {}; installation files: {}; matched: {}; missing: {}; different: {}; extra: {}; unverified: {}",
        summary.reference_files,
        summary.installation_files,
        summary.matched,
        summary.missing,
        summary.different,
        summary.extra,
        summary.unverified
    )?;
    Ok(summary)
}

pub fn run(game: &Path, against: &Path, strict_extras: bool) -> io::Result<ExitCode> {
    Ok(compare(game, against, io::stdout().lock())?.status(strict_extras))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs as stdfs;
    use std::os::unix::fs::symlink;

    fn roots() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("linux");
        let r = dir.path().join("reference");
        stdfs::create_dir(&a).unwrap();
        stdfs::create_dir(&r).unwrap();
        (dir, a, r)
    }

    #[test]
    fn same_size_different_bytes_and_nested_same_basename_are_detected() {
        let (_dir, a, r) = roots();
        for root in [&a, &r] {
            stdfs::create_dir(root.join("nested")).unwrap();
            stdfs::write(root.join("sample.bin"), b"same").unwrap();
            stdfs::write(root.join("nested/sample.bin"), b"AAAA").unwrap();
        }
        stdfs::write(a.join("nested/sample.bin"), b"BBBB").unwrap();
        let mut text = Vec::new();
        let result = compare(&a, &r, &mut text).unwrap();
        assert_eq!(result.matched, 1);
        assert_eq!(result.different, 1);
        assert!(
            String::from_utf8(text)
                .unwrap()
                .contains("DIFFERENT contents \"nested/sample.bin\"")
        );
        assert_eq!(result.status(false), ExitCode::from(13));
    }

    #[test]
    fn missing_extra_and_size_differences_are_distinct() {
        let (_dir, a, r) = roots();
        stdfs::write(r.join("missing"), b"zero").unwrap();
        stdfs::write(r.join("changed"), b"a").unwrap();
        stdfs::write(a.join("changed"), b"bb").unwrap();
        stdfs::write(a.join("extra"), b"other").unwrap();
        let result = compare(&a, &r, io::sink()).unwrap();
        assert_eq!((result.missing, result.different, result.extra), (1, 1, 1));
        assert_eq!(result.status(false), ExitCode::from(13));
    }

    #[test]
    fn extras_are_reported_but_optional_for_success() {
        let (_dir, a, r) = roots();
        for root in [&a, &r] {
            stdfs::write(root.join("good"), b"same").unwrap();
        }
        stdfs::write(a.join("extra"), b"mod").unwrap();
        let result = compare(&a, &r, io::sink()).unwrap();
        assert_eq!((result.matched, result.extra), (1, 1));
        assert_eq!(result.status(false), ExitCode::SUCCESS);
        assert_eq!(result.status(true), ExitCode::from(13));
    }

    #[test]
    fn symlink_escape_is_not_opened_and_is_unverified() {
        let (dir, a, r) = roots();
        let outside = dir.path().join("outside");
        stdfs::create_dir(&outside).unwrap();
        stdfs::write(outside.join("secret"), b"not read").unwrap();
        stdfs::create_dir(r.join("escape")).unwrap();
        stdfs::write(r.join("escape/secret"), b"not read").unwrap();
        symlink(&outside, a.join("escape")).unwrap();
        let result = compare(&a, &r, io::sink()).unwrap();
        assert_eq!(result.matched, 0);
        assert_eq!(result.unverified, 1);
        assert_eq!(result.missing, 1);
        assert_eq!(result.status(false), ExitCode::from(13));
    }

    #[test]
    fn replacements_after_scan_cannot_pass_and_symlink_swap_cannot_escape() {
        let (dir, a, _) = roots();
        stdfs::write(a.join("sample"), b"AAAA").unwrap();
        let fd = fs::open(&a, DIR_FLAGS, Mode::empty()).unwrap();
        let old = scan(&fd).files[Path::new("sample")];
        stdfs::rename(a.join("sample"), a.join("old")).unwrap();
        stdfs::write(a.join("sample"), b"AAAA").unwrap();
        assert!(content(&fd, Path::new("sample"), old).is_err());
        stdfs::remove_file(a.join("sample")).unwrap();
        let outside = dir.path().join("other");
        stdfs::write(&outside, b"AAAA").unwrap();
        symlink(outside, a.join("sample")).unwrap();
        assert!(content(&fd, Path::new("sample"), old).is_err());
    }

    #[test]
    fn roots_must_be_distinct_and_reference_nonempty() {
        let (_dir, a, r) = roots();
        assert!(compare(&a, &a, io::sink()).is_err());
        stdfs::create_dir(a.join("child")).unwrap();
        assert!(compare(&a, &a.join("child"), io::sink()).is_err());
        let result = compare(&a, &r, io::sink()).unwrap();
        assert!(result.unverified > 0);
        assert_eq!(result.status(false), ExitCode::from(13));
    }
}
