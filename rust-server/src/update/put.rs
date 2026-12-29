//! Puts a verified download in place of the installation. Every new file is
//! written next to the one it replaces and renamed over it, so an update that
//! fails halfway leaves the old version as it was.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use tempfile::{NamedTempFile, TempDir};
use zip::ZipArchive;

use super::release::MAX_ASSET;
use super::target::{Kind, Target};

/// What the names of unfinished files start with.
pub const STALE: &str = ".nats-explorer-update-";

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

/// Replaces the installation and keeps what it replaces as the previous version.
pub fn put(t: &Target, download: &Path) -> io::Result<()> {
    let file = File::open(download)?;
    match t.kind {
        Kind::AppImage => replace_file(t, file),
        Kind::Tarball => {
            let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
            for entry in archive.entries()? {
                let entry = entry?;
                let path = entry.path()?;
                let found = path.strip_prefix(".").unwrap_or(&path) == Path::new(t.member());
                if found && entry.header().entry_type().is_file() {
                    return replace_file(t, entry);
                }
            }
            Err(invalid(format!("{} is not in the package", t.member())))
        }
        Kind::Windows => {
            let mut archive = ZipArchive::new(file)?;
            let entry = archive.by_name(t.member())?;
            replace_running(t, entry)
        }
        Kind::MacOs => replace_bundle(t, file),
    }
}

/// Writes a new executable file next to `path`.
fn write_beside(path: &Path, r: impl Read) -> io::Result<NamedTempFile> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut f = tempfile::Builder::new().prefix(STALE).tempfile_in(dir)?;
    io::copy(&mut r.take(MAX_ASSET), &mut f)?;
    set_mode(f.path(), 0o755)?;
    Ok(f)
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_: &Path, _: u32) -> io::Result<()> {
    Ok(())
}

/// On Linux the running process keeps the old file open and is not disturbed.
/// The old file stays as the previous version through a second name for it, so
/// the file itself is never missing; a file system without hard links gets a
/// copy.
fn replace_file(t: &Target, r: impl Read) -> io::Result<()> {
    let new = write_beside(&t.path, r)?;
    let old = t.previous();
    let _ = fs::remove_file(&old);
    if fs::hard_link(&t.path, &old).is_err()
        && let Ok(kept) = File::open(&t.path).and_then(|f| write_beside(&old, f))
    {
        let _ = kept.persist(&old);
    }
    new.persist(&t.path)?;
    Ok(())
}

/// Windows does not let a running .exe be overwritten but does let it be
/// renamed: the old one steps aside as the previous version.
fn replace_running(t: &Target, r: impl Read) -> io::Result<()> {
    let new = write_beside(&t.path, r)?;
    let old = t.previous();
    let _ = fs::remove_file(&old);
    fs::rename(&t.path, &old)?;
    if let Err(e) = new.persist(&t.path) {
        fs::rename(&old, &t.path)?;
        return Err(e.error);
    }
    Ok(())
}

/// Unpacks the .app next to the installed one and swaps the two, so nothing is
/// pulled away from under the running app.
fn replace_bundle(t: &Target, zip: File) -> io::Result<()> {
    let stage = tempfile::Builder::new().prefix(STALE).tempdir_in(t.dir())?;
    let app = unzip_bundle(zip, &stage)?;
    let old = t.previous();
    remove(&old)?;
    fs::rename(&t.path, &old)?;
    if let Err(e) = fs::rename(app, &t.path) {
        fs::rename(&old, &t.path)?;
        return Err(e);
    }
    Ok(())
}

/// Removes a file or a directory, if there is one.
fn remove(path: &Path) -> io::Result<()> {
    match path.symlink_metadata() {
        Err(_) => Ok(()),
        Ok(m) if m.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
    }
}

/// Removes what an interrupted update left next to the installation. The
/// previous version stays: it is what going back needs.
pub fn clean_up(dir: &Path) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with(STALE) {
            let _ = remove(&entry.path());
        }
    }
}

/// Exchanges the installation and the previous version: three renames, which
/// every platform allows on a running .exe or bundle. When the second fails the
/// first is undone; a failed third leaves the installation in place and the
/// other version under a name the next start cleans up.
pub fn swap_previous(t: &Target) -> io::Result<()> {
    let old = t.previous();
    let aside = t.dir().join(format!("{STALE}swap"));
    remove(&aside)?;
    fs::rename(&t.path, &aside)?;
    if let Err(e) = fs::rename(&old, &t.path) {
        fs::rename(&aside, &t.path)?;
        return Err(e);
    }
    fs::rename(&aside, &old)
}

/// Writes the .app directory of a zip below `dir` and returns its path. Every
/// name has to stay below `dir`, links included.
fn unzip_bundle(zip: File, dir: &TempDir) -> io::Result<PathBuf> {
    let mut archive = ZipArchive::new(zip)?;
    let mut app: Option<PathBuf> = None;
    for i in 0..archive.len() {
        let mut f = archive.by_index(i)?;
        let outside = || invalid(format!("{:?} points outside of the package", f.name()));
        let name = f.enclosed_name().ok_or_else(outside)?;
        let Some(top) = name
            .components()
            .next()
            .map(|c| PathBuf::from(c.as_os_str()))
        else {
            continue;
        };
        if top.extension().is_none_or(|e| e != "app") {
            continue;
        }
        if app.get_or_insert_with(|| top.clone()) != &top {
            continue;
        }
        let to = dir.path().join(&name);
        if f.is_dir() {
            fs::create_dir_all(&to)?;
            continue;
        }
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        if f.is_symlink() {
            let mut link = String::new();
            f.by_ref().take(4096).read_to_string(&mut link)?;
            if !stays_inside(&name, Path::new(&link)) {
                return Err(invalid(format!(
                    "the app bundle links outside of itself: {} -> {link}",
                    name.display()
                )));
            }
            symlink(&link, &to)?;
        } else {
            let mode = f.unix_mode().unwrap_or(0o644) & 0o777 | 0o644;
            io::copy(&mut f.take(MAX_ASSET), &mut File::create(&to)?)?;
            set_mode(&to, mode)?;
        }
    }
    let app = app.ok_or_else(|| invalid("the package has no app bundle"))?;
    Ok(dir.path().join(app))
}

/// Whether a link at `name` leads to something below the same top directory.
fn stays_inside(name: &Path, link: &Path) -> bool {
    use std::path::Component;
    let mut depth = name.components().count() as i32 - 1;
    for part in link.components() {
        match part {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => depth -= 1,
            Component::RootDir | Component::Prefix(_) => return false,
        }
        if depth < 1 {
            return false;
        }
    }
    true
}

#[cfg(unix)]
fn symlink(link: &str, at: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(link, at)
}

#[cfg(not(unix))]
fn symlink(_: &str, _: &Path) -> io::Result<()> {
    Err(invalid("a link in a package for this system"))
}

/// Keeps "Installed apps" in step with the replaced .exe. A portable copy,
/// which has no uninstaller next to it, is not listed there.
#[cfg(windows)]
pub fn set_display_version(t: &Target, version: &str) {
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE};
    const UNINSTALL: &str =
        r"Software\Microsoft\Windows\CurrentVersion\Uninstall\NATS Explorer Rust";
    if !t.dir().join("uninstall.exe").exists() {
        return;
    }
    let listed = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(UNINSTALL, KEY_QUERY_VALUE | KEY_SET_VALUE);
    let Ok(listed) = listed else { return };
    let at: String = listed.get_value("InstallLocation").unwrap_or_default();
    let at = Path::new(at.trim_matches('"'));
    if at.as_os_str().eq_ignore_ascii_case(t.dir().as_os_str()) {
        let _ = listed.set_value("DisplayVersion", &version);
    }
}

#[cfg(not(windows))]
pub fn set_display_version(_: &Target, _: &str) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_out_of_the_bundle() {
        let at = Path::new("N.app/Contents/l");
        for (link, ok) in [
            ("MacOS", true),
            ("../Contents/MacOS", true),
            ("/etc", false),
            ("../../elsewhere", false),
            ("../..", false),
            ("../../../x/N.app", false),
        ] {
            assert_eq!(stays_inside(at, Path::new(link)), ok, "{link}");
        }
    }
}
