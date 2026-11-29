//! Matara's check of a Skill archive, the same rules and caps as on upload (its
//! `domain/skill_archive.rs`): the runner checks every archive again before it unpacks it,
//! then unpacks it with the same counting of what it reads.

use std::{
    cell::Cell,
    collections::BTreeMap,
    fs,
    io::{self, Read},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    rc::Rc,
};
use tar::EntryType;

pub const SKILL_MAIN: &str = "SKILL.md";
pub const SKILL_PATH_MAX: usize = 512;
pub const SKILL_ARCHIVE_MAX_BYTES: u64 = 32 * 1024 * 1024;
pub const SKILL_ENTRIES_MAX: usize = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldCode {
    InvalidFormat,
    OutOfRange,
    Required,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub code: FieldCode,
    pub detail: String,
}

impl Refusal {
    fn format(detail: impl Into<String>) -> Refusal {
        Refusal {
            code: FieldCode::InvalidFormat,
            detail: detail.into(),
        }
    }

    fn range(detail: impl Into<String>) -> Refusal {
        Refusal {
            code: FieldCode::OutOfRange,
            detail: detail.into(),
        }
    }

    fn entry(path: &str, why: &str) -> Refusal {
        Refusal::format(format!("the archive entry {path:?} {why}"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    pub entries: usize,
    pub unpacked_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Dir,
    File,
    Symlink,
    HardLink,
}

struct Counted<R> {
    inner: R,
    read: Rc<Cell<u64>>,
    cap: u64,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let room = self.cap + 1 - self.read.get();
        if room == 0 {
            return Err(io::Error::other("over the cap"));
        }
        let want = buf.len().min(usize::try_from(room).unwrap_or(usize::MAX));
        let n = self.inner.read(&mut buf[..want])?;
        self.read.set(self.read.get() + n as u64);
        if self.read.get() > self.cap {
            return Err(io::Error::other("over the cap"));
        }
        Ok(n)
    }
}

fn segments(raw: &str) -> Result<Vec<&str>, &'static str> {
    if raw.chars().any(|c| c.is_control() || c == '\\') {
        return Err("has control characters or backslashes in its path");
    }
    let mut out: Vec<&str> = Vec::new();
    for seg in raw.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if out.pop().is_none() {
                    return Err("leads outside the Skill's folder");
                }
            }
            s => out.push(s),
        }
    }
    Ok(out)
}

fn entry_path(raw: &str) -> Result<String, &'static str> {
    if raw.starts_with('/') {
        return Err("has an absolute path");
    }
    let path = segments(raw)?.join("/");
    if path.chars().count() > SKILL_PATH_MAX {
        return Err("has a path longer than 512 characters");
    }
    Ok(path)
}

fn symlink_target(link: &str, target: &str) -> Result<(), &'static str> {
    if target.is_empty() {
        return Err("is a symlink with no target");
    }
    if target.starts_with('/') {
        return Err("is a symlink with an absolute target");
    }
    let parent = link.rsplit_once('/').map_or("", |(p, _)| p);
    segments(&format!("{parent}/{target}"))
        .map(|_| ())
        .map_err(|_| "is a symlink that points outside the Skill's folder")
}

fn hard_link_target(target: &str) -> Result<String, &'static str> {
    if target.starts_with('/') {
        return Err("is a hard link with an absolute target");
    }
    segments(target)
        .map(|s| s.join("/"))
        .map_err(|_| "is a hard link that points outside the Skill's folder")
}

fn text(bytes: &[u8]) -> Result<&str, Refusal> {
    std::str::from_utf8(bytes).map_err(|_| Refusal::format("an archive entry's path is not UTF-8"))
}

fn kind_of(t: EntryType, path: &str) -> Result<Option<Kind>, Refusal> {
    Ok(Some(match t {
        EntryType::Regular => Kind::File,
        EntryType::Directory => Kind::Dir,
        EntryType::Symlink => Kind::Symlink,
        EntryType::Link => Kind::HardLink,
        EntryType::XGlobalHeader => return Ok(None),
        EntryType::Char | EntryType::Block => {
            return Err(Refusal::entry(path, "is a device file"));
        }
        EntryType::Fifo => return Err(Refusal::entry(path, "is a FIFO")),
        _ => {
            return Err(Refusal::entry(
                path,
                "has an entry type a Skill cannot hold",
            ));
        }
    }))
}

#[cfg(test)]
pub fn inspect(compressed: impl Read) -> Result<Summary, Refusal> {
    inspect_capped(compressed, SKILL_ARCHIVE_MAX_BYTES)
}

pub fn inspect_capped(compressed: impl Read, cap: u64) -> Result<Summary, Refusal> {
    let read = Rc::new(Cell::new(0));
    let over = {
        let read = read.clone();
        move || read.get() > cap
    };
    let broken = |e: io::Error| {
        if over() {
            Refusal::range(format!("the archive unpacks to more than {cap} bytes"))
        } else {
            Refusal::format(format!("not a valid tar.gz archive: {e}"))
        }
    };
    let mut archive = tar::Archive::new(Counted {
        inner: flate2::read::GzDecoder::new(compressed),
        read: read.clone(),
        cap,
    });
    let mut kinds: BTreeMap<String, Kind> = BTreeMap::new();
    let mut walks: Vec<(String, String)> = Vec::new();
    for entry in archive.entries().map_err(broken)? {
        let mut entry = entry.map_err(broken)?;
        let raw = text(&entry.path_bytes())?.to_owned();
        let Some(kind) = kind_of(entry.header().entry_type(), &raw)? else {
            io::copy(&mut entry, &mut io::sink()).map_err(broken)?;
            continue;
        };
        let path = entry_path(&raw).map_err(|why| Refusal::entry(&raw, why))?;
        if path.is_empty() {
            if kind != Kind::Dir {
                return Err(Refusal::entry(
                    &raw,
                    "is the Skill's folder itself but not a directory",
                ));
            }
            io::copy(&mut entry, &mut io::sink()).map_err(broken)?;
            continue;
        }
        let link = match entry.link_name_bytes() {
            Some(l) => Some(text(&l)?.to_owned()),
            None => None,
        };
        match kind {
            Kind::Symlink => {
                let target = link.as_deref().unwrap_or("");
                symlink_target(&path, target).map_err(|why| Refusal::entry(&raw, why))?;
                let parent = path.rsplit_once('/').map_or("", |(p, _)| p);
                walks.push((raw.clone(), format!("{parent}/{target}")));
            }
            Kind::HardLink => {
                let target = hard_link_target(link.as_deref().unwrap_or(""))
                    .map_err(|why| Refusal::entry(&raw, why))?;
                if kinds.get(&target) != Some(&Kind::File) {
                    return Err(Refusal::entry(
                        &raw,
                        "is a hard link to something that is not an earlier regular file of the Skill",
                    ));
                }
                walks.push((raw.clone(), link.clone().unwrap_or_default()));
            }
            Kind::Dir | Kind::File => {}
        }
        walks.push((raw.clone(), raw.clone()));
        match kinds.get(&path) {
            Some(Kind::Dir) if kind == Kind::Dir => {}
            Some(_) => return Err(Refusal::entry(&raw, "is listed twice")),
            None => {
                kinds.insert(path, kind);
            }
        }
        if kinds.len() > SKILL_ENTRIES_MAX {
            return Err(Refusal::range(format!(
                "the archive holds more than {SKILL_ENTRIES_MAX} entries"
            )));
        }
        io::copy(&mut entry, &mut io::sink()).map_err(broken)?;
    }
    io::copy(&mut archive.into_inner(), &mut io::sink()).map_err(broken)?;
    for (entry, path) in &walks {
        walk(&kinds, entry, path)?;
    }
    if kinds.get(SKILL_MAIN) != Some(&Kind::File) {
        return Err(Refusal {
            code: FieldCode::Required,
            detail: format!("the archive needs a regular file {SKILL_MAIN} at its top"),
        });
    }
    Ok(Summary {
        entries: kinds.len(),
        unpacked_bytes: read.get(),
    })
}

fn walk(kinds: &BTreeMap<String, Kind>, entry: &str, path: &str) -> Result<(), Refusal> {
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let mut at: Vec<&str> = Vec::new();
    for (i, seg) in segs.iter().enumerate() {
        match *seg {
            "." => continue,
            ".." => {
                if at.pop().is_none() {
                    return Err(Refusal::entry(entry, "leads outside the Skill's folder"));
                }
                continue;
            }
            s => at.push(s),
        }
        if i + 1 == segs.len() {
            break;
        }
        let here = at.join("/");
        match kinds.get(&here) {
            Some(Kind::Symlink) => {
                return Err(Refusal::entry(
                    entry,
                    &format!("goes through the symlink {here:?}"),
                ));
            }
            Some(Kind::File | Kind::HardLink) => {
                return Err(Refusal::entry(
                    entry,
                    &format!("goes through {here:?}, which is a file"),
                ));
            }
            Some(Kind::Dir) | None => {}
        }
    }
    Ok(())
}

/// Unpacks an archive into `dest`, which must not exist yet, after checking it with
/// `inspect_capped`. File modes are kept without the setuid, setgid and sticky bits, and what
/// is read is counted against the cap again.
pub fn unpack(compressed: &[u8], dest: &Path) -> Result<Summary, Refusal> {
    unpack_capped(compressed, dest, SKILL_ARCHIVE_MAX_BYTES)
}

pub fn unpack_capped(compressed: &[u8], dest: &Path, cap: u64) -> Result<Summary, Refusal> {
    let summary = inspect_capped(compressed, cap)?;
    let read = Rc::new(Cell::new(0));
    let broken = |e: io::Error| {
        if read.get() > cap {
            Refusal::range(format!("the archive unpacks to more than {cap} bytes"))
        } else {
            Refusal::format(format!("not a valid tar.gz archive: {e}"))
        }
    };
    let disk = |at: &Path| {
        let at = at.to_owned();
        move |e: io::Error| Refusal::format(format!("cannot unpack to {}: {e}", at.display()))
    };
    fs::create_dir(dest).map_err(disk(dest))?;
    let mut archive = tar::Archive::new(Counted {
        inner: flate2::read::GzDecoder::new(compressed),
        read: read.clone(),
        cap,
    });
    let mut dirs: Vec<(PathBuf, u32)> = Vec::new();
    for entry in archive.entries().map_err(broken)? {
        let mut entry = entry.map_err(broken)?;
        let raw = text(&entry.path_bytes())?.to_owned();
        let Some(kind) = kind_of(entry.header().entry_type(), &raw)? else {
            continue;
        };
        let path = entry_path(&raw).map_err(|why| Refusal::entry(&raw, why))?;
        if path.is_empty() {
            continue;
        }
        let mode = entry.header().mode().unwrap_or(0o644) & 0o777;
        let at = dest.join(&path);
        if let Some(parent) = at.parent() {
            fs::create_dir_all(parent).map_err(disk(parent))?;
        }
        let link = match entry.link_name_bytes() {
            Some(l) => Some(text(&l)?.to_owned()),
            None => None,
        };
        match kind {
            Kind::Dir => {
                fs::create_dir_all(&at).map_err(disk(&at))?;
                dirs.push((at, mode));
            }
            Kind::File => {
                let mut f = fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&at)
                    .map_err(disk(&at))?;
                io::copy(&mut entry, &mut f).map_err(broken)?;
                fs::set_permissions(&at, fs::Permissions::from_mode(mode)).map_err(disk(&at))?;
            }
            Kind::Symlink => {
                std::os::unix::fs::symlink(link.unwrap_or_default(), &at).map_err(disk(&at))?;
            }
            Kind::HardLink => {
                let target = hard_link_target(link.as_deref().unwrap_or(""))
                    .map_err(|why| Refusal::entry(&raw, why))?;
                fs::hard_link(dest.join(target), &at).map_err(disk(&at))?;
            }
        }
    }
    for (dir, mode) in dirs.into_iter().rev() {
        fs::set_permissions(&dir, fs::Permissions::from_mode(mode | 0o700)).map_err(disk(&dir))?;
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};
    use std::io::Write;

    enum E<'a> {
        File(&'a str, &'a [u8], u32),
        Dir(&'a str),
        Sym(&'a str, &'a str),
        Hard(&'a str, &'a str),
        Typed(&'a str, EntryType),
    }

    fn raw_header(path: &str, t: EntryType, size: u64, mode: u32, link: &str) -> tar::Header {
        let mut h = tar::Header::new_gnu();
        let g = h.as_gnu_mut().unwrap();
        g.name[..path.len()].copy_from_slice(path.as_bytes());
        g.linkname[..link.len()].copy_from_slice(link.as_bytes());
        h.set_entry_type(t);
        h.set_size(size);
        h.set_mode(mode);
        h.set_cksum();
        h
    }

    fn tar_of(entries: &[E<'_>]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for e in entries {
            let (h, data): (tar::Header, &[u8]) = match e {
                E::File(p, d, m) => (raw_header(p, EntryType::Regular, d.len() as u64, *m, ""), d),
                E::Dir(p) => (raw_header(p, EntryType::Directory, 0, 0o755, ""), b""),
                E::Sym(p, t) => (raw_header(p, EntryType::Symlink, 0, 0o777, t), b""),
                E::Hard(p, t) => (raw_header(p, EntryType::Link, 0, 0o644, t), b""),
                E::Typed(p, t) => (raw_header(p, *t, 0, 0o644, ""), b""),
            };
            b.append(&h, data).unwrap();
        }
        b.into_inner().unwrap()
    }

    fn gz(bytes: &[u8]) -> Vec<u8> {
        let mut e = GzEncoder::new(Vec::new(), Compression::default());
        e.write_all(bytes).unwrap();
        e.finish().unwrap()
    }

    fn check(entries: &[E<'_>]) -> Result<Summary, Refusal> {
        inspect(gz(&tar_of(entries)).as_slice())
    }

    fn refused(entries: &[E<'_>], code: FieldCode, says: &str) {
        let r = check(entries).unwrap_err();
        assert_eq!(r.code, code, "{}", r.detail);
        assert!(r.detail.contains(says), "{:?} lacks {says:?}", r.detail);
    }

    const MAIN: E<'static> = E::File("SKILL.md", b"# Skill\n", 0o644);

    #[test]
    fn accepts_a_skill_folder_with_inner_links() {
        let s = check(&[
            E::Dir("./"),
            E::File("./SKILL.md", b"# Skill\n", 0o644),
            E::Dir("./scripts/"),
            E::File("./scripts/run.sh", b"echo hi\n", 0o755),
            E::Sym("./scripts/go", "run.sh"),
            E::Sym("./top", "scripts/../SKILL.md"),
            E::Hard("./scripts/again.sh", "./scripts/run.sh"),
            E::File("docs/a/../b.md", b"b", 0o644),
        ])
        .unwrap();
        assert_eq!(s.entries, 7);
        assert!(s.unpacked_bytes > 0);
    }

    #[test]
    fn refuses_what_is_not_a_tar_gz() {
        refused(&[], FieldCode::Required, "SKILL.md");
        let r = inspect(&b"not gzip at all"[..]).unwrap_err();
        assert_eq!(r.code, FieldCode::InvalidFormat);
        assert!(r.detail.contains("not a valid tar.gz"));
        let whole = gz(&tar_of(&[MAIN]));
        assert!(inspect(&whole[..whole.len() / 2]).is_err());
        let r = inspect(gz(b"plain text, not a tar").as_slice()).unwrap_err();
        assert_eq!(r.code, FieldCode::InvalidFormat);
    }

    #[test]
    fn refuses_a_missing_or_nested_skill_md() {
        refused(
            &[E::File("skill/SKILL.md", b"x", 0o644)],
            FieldCode::Required,
            "at its top",
        );
        refused(&[E::Dir("SKILL.md")], FieldCode::Required, "at its top");
        refused(
            &[
                E::Sym("SKILL.md", "other.md"),
                E::File("other.md", b"x", 0o644),
            ],
            FieldCode::Required,
            "at its top",
        );
    }

    #[test]
    fn refuses_paths_that_escape() {
        refused(
            &[MAIN, E::File("/etc/passwd", b"x", 0o644)],
            FieldCode::InvalidFormat,
            "absolute path",
        );
        refused(
            &[MAIN, E::File("../evil", b"x", 0o644)],
            FieldCode::InvalidFormat,
            "outside",
        );
        refused(
            &[MAIN, E::File("a/../../evil", b"x", 0o644)],
            FieldCode::InvalidFormat,
            "outside",
        );
        refused(
            &[MAIN, E::File("a\\b", b"x", 0o644)],
            FieldCode::InvalidFormat,
            "backslashes",
        );
    }

    #[test]
    fn refuses_symlinks_that_escape() {
        refused(
            &[MAIN, E::Sym("out", "/etc")],
            FieldCode::InvalidFormat,
            "absolute target",
        );
        refused(
            &[MAIN, E::Sym("out", "..")],
            FieldCode::InvalidFormat,
            "outside",
        );
        refused(
            &[MAIN, E::Sym("a/b/out", "../../../x")],
            FieldCode::InvalidFormat,
            "outside",
        );
        refused(
            &[MAIN, E::Sym("out", "")],
            FieldCode::InvalidFormat,
            "no target",
        );
    }

    #[test]
    fn refuses_hard_links_that_escape() {
        refused(
            &[MAIN, E::Hard("h", "/etc/passwd")],
            FieldCode::InvalidFormat,
            "absolute target",
        );
        refused(
            &[MAIN, E::Hard("h", "../x")],
            FieldCode::InvalidFormat,
            "outside",
        );
        refused(
            &[
                MAIN,
                E::Hard("h", "later.md"),
                E::File("later.md", b"x", 0o644),
            ],
            FieldCode::InvalidFormat,
            "earlier regular file",
        );
    }

    #[test]
    fn refuses_paths_through_a_symlink() {
        refused(
            &[MAIN, E::Sym("d", "."), E::File("d/x", b"x", 0o644)],
            FieldCode::InvalidFormat,
            "goes through the symlink \"d\"",
        );
        refused(
            &[MAIN, E::File("d/x", b"x", 0o644), E::Sym("d", "e")],
            FieldCode::InvalidFormat,
            "goes through the symlink",
        );
        refused(
            &[
                MAIN,
                E::Dir("a"),
                E::Sym("a/up", ".."),
                E::Sym("b", "a/up/x"),
            ],
            FieldCode::InvalidFormat,
            "goes through the symlink \"a/up\"",
        );
        refused(
            &[
                MAIN,
                E::Dir("a"),
                E::Sym("a/up", ".."),
                E::Sym("b", "a/up/../x"),
            ],
            FieldCode::InvalidFormat,
            "goes through the symlink \"a/up\"",
        );
        refused(
            &[MAIN, E::Sym("d", "."), E::File("d/../x", b"x", 0o644)],
            FieldCode::InvalidFormat,
            "goes through the symlink \"d\"",
        );
        refused(
            &[
                MAIN,
                E::File("x", b"x", 0o644),
                E::Sym("d", "."),
                E::Hard("h", "d/x"),
            ],
            FieldCode::InvalidFormat,
            "earlier regular file",
        );
        refused(
            &[MAIN, E::File("f", b"x", 0o644), E::File("f/x", b"x", 0o644)],
            FieldCode::InvalidFormat,
            "which is a file",
        );
    }

    #[test]
    fn refuses_devices_and_fifos() {
        refused(
            &[MAIN, E::Typed("tty", EntryType::Char)],
            FieldCode::InvalidFormat,
            "device file",
        );
        refused(
            &[MAIN, E::Typed("disk", EntryType::Block)],
            FieldCode::InvalidFormat,
            "device file",
        );
        refused(
            &[MAIN, E::Typed("pipe", EntryType::Fifo)],
            FieldCode::InvalidFormat,
            "FIFO",
        );
        refused(
            &[MAIN, E::Typed("odd", EntryType::Continuous)],
            FieldCode::InvalidFormat,
            "entry type",
        );
    }

    #[test]
    fn refuses_duplicates() {
        refused(
            &[MAIN, E::File("SKILL.md", b"again", 0o644)],
            FieldCode::InvalidFormat,
            "listed twice",
        );
        assert!(check(&[E::Dir("a"), E::Dir("a/"), MAIN]).is_ok());
    }

    #[test]
    fn refuses_more_than_the_cap_counting_bytes_read() {
        let big = vec![0u8; 64 * 1024];
        let archive = gz(&tar_of(&[MAIN, E::File("big", &big, 0o644)]));
        assert!(archive.len() < 1024);
        let r = inspect_capped(archive.as_slice(), 32 * 1024).unwrap_err();
        assert_eq!(r.code, FieldCode::OutOfRange);
        assert!(inspect_capped(archive.as_slice(), 128 * 1024).is_ok());
        let mut lying = raw_header("small", EntryType::Regular, 1, 0o644, "");
        lying.set_size(1);
        let mut t = tar_of(&[MAIN]);
        t.truncate(t.len() - 1024);
        t.extend_from_slice(lying.as_bytes());
        t.extend_from_slice(&[b'x'; 512]);
        t.extend(std::iter::repeat_n(0u8, 64 * 1024));
        let r = inspect_capped(gz(&t).as_slice(), 32 * 1024).unwrap_err();
        assert_eq!(r.code, FieldCode::OutOfRange, "{}", r.detail);
    }

    #[test]
    fn refuses_too_many_entries() {
        let names: Vec<String> = (0..SKILL_ENTRIES_MAX).map(|i| format!("f{i}")).collect();
        let mut entries = vec![MAIN];
        entries.extend(names.iter().map(|n| E::File(n, b"", 0o644)));
        refused(&entries, FieldCode::OutOfRange, "entries");
    }

    fn scratch() -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "matarunner-archive-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn unpacks_modes_and_links_without_setuid() {
        let at = scratch().join("skill");
        let archive = gz(&tar_of(&[
            E::Dir("./"),
            E::File("./SKILL.md", b"# Skill\n", 0o644),
            E::Dir("./scripts/"),
            E::File("./scripts/run.sh", b"#!/bin/sh\necho hi\n", 0o4755),
            E::Sym("./scripts/go", "run.sh"),
            E::Hard("./scripts/again.sh", "./scripts/run.sh"),
            E::File("docs/a/../b.md", b"b", 0o600),
        ]));
        let s = unpack(&archive, &at).unwrap();
        assert_eq!(s.entries, 6);
        let mode = |p: &str| {
            fs::symlink_metadata(at.join(p))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        };
        assert_eq!(
            fs::read_to_string(at.join("SKILL.md")).unwrap(),
            "# Skill\n"
        );
        assert_eq!(mode("scripts/run.sh"), 0o755);
        assert_eq!(mode("docs/b.md"), 0o600);
        assert_eq!(
            fs::read_link(at.join("scripts/go")).unwrap(),
            PathBuf::from("run.sh")
        );
        assert_eq!(
            fs::read_to_string(at.join("scripts/go")).unwrap(),
            "#!/bin/sh\necho hi\n"
        );
        assert_eq!(
            fs::read_to_string(at.join("scripts/again.sh")).unwrap(),
            "#!/bin/sh\necho hi\n"
        );
        let out = std::process::Command::new(at.join("scripts/run.sh"))
            .output()
            .unwrap();
        assert_eq!(out.stdout, b"hi\n");
    }

    #[test]
    fn unpacks_nothing_from_an_archive_it_refuses() {
        let at = scratch().join("skill");
        let archive = gz(&tar_of(&[MAIN, E::File("../evil", b"x", 0o644)]));
        let r = unpack(&archive, &at).unwrap_err();
        assert!(r.detail.contains("outside"), "{}", r.detail);
        assert!(!at.exists());
        let big = vec![0u8; 64 * 1024];
        let archive = gz(&tar_of(&[MAIN, E::File("big", &big, 0o644)]));
        let r = unpack_capped(&archive, &at, 32 * 1024).unwrap_err();
        assert_eq!(r.code, FieldCode::OutOfRange);
        assert!(!at.exists());
    }
}
