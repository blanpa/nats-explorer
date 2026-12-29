//! How this copy was installed, which decides the file of the release it is
//! replaced with and how.

use std::path::{Path, PathBuf};

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// The AppImage file it was started from ($APPIMAGE).
    AppImage,
    /// The binary unpacked from the Linux .tar.gz.
    Tarball,
    /// The .exe, installed or unpacked from the portable zip: the same binary.
    Windows,
    /// The whole .app bundle.
    MacOs,
}

/// What an update replaces.
#[derive(Debug, Clone)]
pub struct Target {
    pub kind: Kind,
    /// The file, or on macOS the .app bundle, that is replaced.
    pub path: PathBuf,
}

impl Target {
    /// The release file's name around the version. The versioned name is used,
    /// so a release's checksums cannot be passed off as another version's.
    fn asset_parts(&self) -> (&'static str, &'static str) {
        let suffix = match self.kind {
            Kind::AppImage => "-linux-x64.AppImage",
            Kind::Tarball => "-linux-x64.tar.gz",
            Kind::Windows => "-windows-x64.zip",
            Kind::MacOs => "-macos-universal.zip",
        };
        ("nats-explorer-rust-desktop-", suffix)
    }

    /// The name of the release file for a version.
    pub fn asset(&self, version: &str) -> String {
        let (prefix, suffix) = self.asset_parts();
        format!("{prefix}{version}{suffix}")
    }

    /// The version in the name of this installation's release file. The names
    /// without one, which a release carries for the download links, do not match.
    pub fn version_of<'a>(&self, name: &'a str) -> Option<&'a str> {
        let (prefix, suffix) = self.asset_parts();
        let v = name.strip_prefix(prefix)?.strip_suffix(suffix)?;
        (is_version(v) && !v.contains(['/', '\\', ' '])).then_some(v)
    }

    /// The file inside the archive.
    pub fn member(&self) -> &'static str {
        match self.kind {
            Kind::Windows => "nats-explorer-rust.exe",
            _ => "nats-explorer-rust",
        }
    }

    /// The directory the installation is in.
    pub fn dir(&self) -> &Path {
        self.path.parent().unwrap_or(Path::new("."))
    }

    /// Where the version an update replaced is kept, to go back to: next to the
    /// installation, hidden by a dot where a dot hides a file.
    pub fn previous(&self) -> PathBuf {
        let name = self
            .path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        self.dir().join(match self.kind {
            Kind::Windows => format!("{name}.previous"),
            _ => format!(".{name}.previous"),
        })
    }

    /// The file that says which version `previous` is.
    pub fn previous_note(&self) -> PathBuf {
        let mut p = self.previous().into_os_string();
        p.push(".version");
        p.into()
    }

    /// The version kept to go back to, or "".
    pub fn previous_version(&self) -> String {
        if self.previous().symlink_metadata().is_err() {
            return String::new();
        }
        let noted = std::fs::read_to_string(self.previous_note()).unwrap_or_default();
        Some(noted.trim())
            .filter(|v| is_version(v))
            .unwrap_or("")
            .into()
    }
}

fn is_version(v: &str) -> bool {
    v.starts_with(|c: char| c.is_ascii_digit())
}

/// Works out how this copy was installed, from where its executable is and
/// what the environment says. The error says why the app cannot replace
/// itself, which the UI shows.
pub fn detect(
    os: &str,
    arch: &str,
    exe: &str,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Target, String> {
    if arch != "x86_64" && os != "macos" {
        return Err(format!(
            "there is no desktop build for {os}/{arch} to update to"
        ));
    }
    let set = |name: &str| env(name).filter(|v| !v.is_empty());
    let target = |kind, path: &str| {
        Ok(Target {
            kind,
            path: path.into(),
        })
    };
    match os {
        "linux" => {
            // The AppImage runtime names the file it was started from; the
            // executable itself is inside a mount that goes when it exits.
            if let Some(image) = set("APPIMAGE") {
                return target(Kind::AppImage, &image);
            }
            if exe.starts_with("/usr/bin/") {
                return Err(
                    "installed from the .deb package: the package manager updates it".into(),
                );
            }
            if set("FLATPAK_ID").is_some() {
                return Err("installed as a Flatpak: the software centre updates it".into());
            }
            target(Kind::Tarball, exe)
        }
        "windows" => {
            // An MSIX package is unpacked below WindowsApps, which only the
            // system writes to.
            if exe.to_lowercase().contains(r"\windowsapps\") {
                return Err("installed from the Microsoft Store: the Store updates it".into());
            }
            target(Kind::Windows, exe)
        }
        "macos" => {
            let bundle = Path::new(exe)
                .ancestors()
                .skip(1)
                .find(|p| p.extension().is_some_and(|e| e == "app"))
                .ok_or("not started from an app bundle")?;
            // Gatekeeper runs an app that was never moved out of Downloads
            // from a read-only copy; replacing that copy changes nothing.
            if exe.contains("/AppTranslocation/") {
                return Err("macOS runs this copy from a read-only place: move NATS Explorer to Applications and start it from there".into());
            }
            target(Kind::MacOs, &bundle.to_string_lossy())
        }
        _ => Err(format!("there is no desktop build for {os} to update to")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_the_installation() {
        let run = |os, arch, exe, var: (&str, &str)| {
            detect(os, arch, exe, |k| (k == var.0).then(|| var.1.to_string()))
        };
        let none = ("", "");
        for (os, arch, exe, var, kind, path, asset) in [
            (
                "linux",
                "x86_64",
                "/tmp/.mount_natsXY/usr/bin/nats-explorer-rust",
                ("APPIMAGE", "/home/u/nats.AppImage"),
                Kind::AppImage,
                "/home/u/nats.AppImage",
                "nats-explorer-rust-desktop-0.7.0-linux-x64.AppImage",
            ),
            (
                "linux",
                "x86_64",
                "/home/u/bin/nats-explorer-rust",
                none,
                Kind::Tarball,
                "/home/u/bin/nats-explorer-rust",
                "nats-explorer-rust-desktop-0.7.0-linux-x64.tar.gz",
            ),
            (
                "windows",
                "x86_64",
                r"C:\Users\u\AppData\Local\NATS Explorer Rust\nats-explorer-rust.exe",
                none,
                Kind::Windows,
                r"C:\Users\u\AppData\Local\NATS Explorer Rust\nats-explorer-rust.exe",
                "nats-explorer-rust-desktop-0.7.0-windows-x64.zip",
            ),
            (
                "macos",
                "aarch64",
                "/Applications/NATS Explorer Rust.app/Contents/MacOS/nats-explorer-rust",
                none,
                Kind::MacOs,
                "/Applications/NATS Explorer Rust.app",
                "nats-explorer-rust-desktop-0.7.0-macos-universal.zip",
            ),
        ] {
            let t = run(os, arch, exe, var).unwrap();
            assert_eq!((t.kind, t.path.to_str().unwrap()), (kind, path));
            assert_eq!(t.asset("0.7.0"), asset);
            assert_eq!(t.version_of(asset), Some("0.7.0"));
            assert_eq!(t.version_of(&asset.replace("-0.7.0", "")), None);
        }
        for (os, arch, exe, var, why) in [
            (
                "linux",
                "x86_64",
                "/usr/bin/nats-explorer-rust",
                none,
                "package manager",
            ),
            (
                "linux",
                "x86_64",
                "/app/bin/nats-explorer-rust",
                ("FLATPAK_ID", "x"),
                "Flatpak",
            ),
            (
                "windows",
                "x86_64",
                r"C:\Program Files\WindowsApps\x\nats-explorer-rust.exe",
                none,
                "Microsoft Store",
            ),
            (
                "linux",
                "aarch64",
                "/home/u/nats-explorer-rust",
                none,
                "no desktop build",
            ),
            (
                "macos",
                "aarch64",
                "/private/var/x/AppTranslocation/A/d/N.app/Contents/MacOS/n",
                none,
                "Applications",
            ),
            (
                "macos",
                "x86_64",
                "/usr/local/bin/nats-explorer-rust",
                none,
                "app bundle",
            ),
        ] {
            let err = run(os, arch, exe, var).unwrap_err();
            assert!(err.contains(why), "{exe}: {err}");
        }
    }
}
