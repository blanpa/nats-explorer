//! Replaces the running desktop app with the newest release when the user asks
//! for it: fetches the release, checks the signature over its checksums and the
//! checksum of the one file this installation needs, puts the new version where
//! the old one is, and starts it once the old one has shut down.

// Without the desktop app the server only says that it has no updater.
#![cfg_attr(not(feature = "desktop"), allow(dead_code))]

pub mod api;
mod put;
mod release;
mod target;
#[cfg(test)]
mod tests;

use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use parking_lot::Mutex;
use serde::Serialize;
use tokio::task::block_in_place;

use release::Source;
use target::{Kind, Target, detect};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    #[default]
    Idle,
    Downloading,
    /// The new version is in place and runs from the next start on.
    Ready,
    Failed,
}

/// What the UI is told.
#[derive(Debug, Default, Serialize)]
pub struct Status {
    /// False where this copy cannot replace itself; `reason` says why.
    pub supported: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<Kind>,
    #[serde(flatten)]
    pub progress: Progress,
    /// The release file this installation is updated with, for someone who
    /// brings it along: "<version>" stands for the version.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub asset: String,
    /// The version the last update replaced, kept to go back to.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub previous: String,
}

/// Where an update stands.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Progress {
    pub state: State,
    /// The release being installed, or installed.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub version: String,
    /// The bytes of the download; `total` is 0 while unknown.
    #[serde(skip_serializing_if = "is_zero")]
    done: u64,
    #[serde(skip_serializing_if = "is_zero")]
    total: u64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl Progress {
    fn new(state: State, version: &str) -> Self {
        Progress {
            state,
            version: version.into(),
            ..Default::default()
        }
    }
}

#[derive(Default)]
struct Inner {
    progress: Progress,
    /// The version kept next to the installation, or "".
    previous: String,
    relaunch: bool,
}

/// The one update of a running desktop app.
pub struct Updater {
    current: String,
    /// What is replaced, or why this copy cannot update itself.
    target: Result<Target, String>,
    source: Source,
    /// Closes the app once the user asked for the new version.
    restart: OnceLock<Box<dyn Fn() + Send + Sync>>,
    inner: Mutex<Inner>,
}

impl Updater {
    /// Looks at how the running copy was installed. A development build
    /// (`current` is empty), a package the system manages or a place the user
    /// cannot write to gets an updater that only says why it cannot.
    pub fn new(current: &str) -> Arc<Self> {
        let updater = Self::with(current, installation(current));
        if let Ok(t) = &updater.target {
            put::clean_up(t.dir());
        }
        Arc::new(updater)
    }

    fn with(current: &str, target: Result<Target, String>) -> Self {
        let previous = target.as_ref().map(Target::previous_version);
        Updater {
            current: current.into(),
            source: Source::new(current),
            restart: OnceLock::new(),
            inner: Mutex::new(Inner {
                previous: previous.unwrap_or_default(),
                ..Default::default()
            }),
            target,
        }
    }

    pub fn on_restart(&self, f: impl Fn() + Send + Sync + 'static) {
        let _ = self.restart.set(Box::new(f));
    }

    pub fn status(&self) -> Status {
        self.status_of(&self.inner.lock())
    }

    fn status_of(&self, inner: &Inner) -> Status {
        let progress = inner.progress.clone();
        match &self.target {
            Err(reason) => Status {
                reason: reason.clone(),
                progress,
                ..Default::default()
            },
            Ok(t) => Status {
                supported: true,
                kind: Some(t.kind),
                progress,
                asset: t.asset("<version>"),
                previous: inner.previous.clone(),
                ..Default::default()
            },
        }
    }

    /// Fetches and puts in place the newest release in the background; `status`
    /// follows it. While one runs, or once one is in place, it does nothing more.
    pub fn start(self: &Arc<Self>) -> Result<Status, String> {
        let target = self.target.clone()?;
        let mut inner = self.inner.lock();
        if matches!(inner.progress.state, State::Idle | State::Failed) {
            inner.progress = Progress::new(State::Downloading, "");
            let updater = self.clone();
            tokio::spawn(async move {
                let limit = Duration::from_secs(15 * 60);
                let result = tokio::time::timeout(limit, updater.install(&target)).await;
                let gave_up = |_| Err("the download took longer than 15 minutes".into());
                updater.finish(&result.unwrap_or_else(gave_up));
            });
        }
        Ok(self.status_of(&inner))
    }

    async fn install(&self, target: &Target) -> Result<String, String> {
        let release = self.source.latest().await?;
        let version = release.version();
        if !newer(version, &self.current) {
            return Err(format!("{} is the newest release", self.current));
        }
        self.inner.lock().progress.version = version.into();
        let sums = self.source.verified_sums(&release).await?;
        let (name, tag) = (target.asset(version), &release.tag);
        let want = sums
            .get(&name)
            .ok_or_else(|| format!("the checksums of release {tag} do not list {name}"))?;
        let url = release
            .url(&name)
            .ok_or_else(|| format!("release {tag} has no {name}"))?;
        let progress = |done, total| {
            let mut inner = self.inner.lock();
            (inner.progress.done, inner.progress.total) = (done, total);
        };
        let file = self.source.download(url, want, progress).await?;
        block_in_place(|| self.place(target, file.path(), version))?;
        Ok(version.into())
    }

    fn finish(&self, result: &Result<String, String>) {
        let mut inner = self.inner.lock();
        match result {
            Err(e) => {
                crate::log!("update: {e}");
                let version = std::mem::take(&mut inner.progress.version);
                inner.progress = Progress {
                    error: e.clone(),
                    ..Progress::new(State::Failed, &version)
                };
            }
            Ok(version) => {
                crate::log!(
                    "update: {version} is in place of {} and runs from the next start",
                    self.current
                );
                inner.progress = Progress::new(State::Ready, version);
                if let Ok(t) = &self.target {
                    inner.previous = t.previous_version();
                }
            }
        }
    }

    /// Puts in place a release the user brought along, for a machine without
    /// internet: this installation's package, with SHA256SUMS.txt and
    /// SHA256SUMS.txt.sig of the same release. The checks are the download's.
    pub fn install_file(&self, package: &Path, sums: &[u8], sig: &[u8]) -> Result<Status, String> {
        let target = self.target.clone()?;
        {
            let mut inner = self.inner.lock();
            match inner.progress.state {
                State::Downloading => return Err("an update is already on its way".into()),
                State::Ready => {
                    let version = &inner.progress.version;
                    return Err(format!("{version} is already in place: restart first"));
                }
                State::Idle | State::Failed => {
                    inner.progress = Progress::new(State::Downloading, "");
                }
            }
        }
        let result = self.place_file(&target, package, sums, sig);
        self.finish(&result);
        result.map(|_| self.status())
    }

    fn place_file(
        &self,
        target: &Target,
        package: &Path,
        sums: &[u8],
        sig: &[u8],
    ) -> Result<String, String> {
        let listed = self.source.verify(sums, sig, "these checksums")?;
        let sum = release::file_sum(package).map_err(|e| e.to_string())?;
        // Recognised by its checksum, so a copy that was renamed on the way is fine.
        let version = listed
            .iter()
            .filter(|(_, s)| **s == sum)
            .find_map(|(name, _)| target.version_of(name));
        let version = version.ok_or_else(|| {
            format!(
                "the package is not {} of the release these checksums belong to",
                target.asset("<version>")
            )
        })?;
        if !newer(version, &self.current) {
            return Err(format!(
                "{version} is not newer than {}, which runs here",
                self.current
            ));
        }
        self.place(target, package, version)?;
        Ok(version.into())
    }

    /// Puts a verified package in place of this installation, which is the
    /// running version: an update waiting for its restart takes no other.
    fn place(&self, target: &Target, file: &Path, version: &str) -> Result<(), String> {
        put::put(target, file).map_err(|e| format!("putting {version} in place: {e}"))?;
        note_previous(target, &self.current);
        put::set_display_version(target, version);
        Ok(())
    }

    /// Puts the previous version back, for a release that does not work out,
    /// and keeps the one it replaces in turn: a second rollback goes forward
    /// again. Like an update, it runs from the next start. Done while an update
    /// waits for its restart, it takes the update back and nothing is left to
    /// restart for.
    pub fn rollback(&self) -> Result<Status, String> {
        let target = self.target.as_ref().map_err(Clone::clone)?;
        let mut inner = self.inner.lock();
        if inner.progress.state == State::Downloading {
            return Err("an update is on its way".into());
        }
        let back = inner.previous.clone();
        if back.is_empty() {
            return Err("no previous version is kept here".into());
        }
        let in_place = match inner.progress.state {
            State::Ready => inner.progress.version.clone(),
            _ => self.current.clone(),
        };
        put::swap_previous(target).map_err(|e| format!("going back to {back}: {e}"))?;
        note_previous(target, &in_place);
        put::set_display_version(target, &back);
        inner.previous = target.previous_version();
        crate::log!("update: {back} is in place of {in_place} and runs from the next start");
        inner.progress = if back == self.current {
            Progress::default()
        } else {
            Progress::new(State::Ready, &back)
        };
        Ok(self.status_of(&inner))
    }

    /// The user's go-ahead once the new version is in place. The app closes a
    /// moment later, so the answer still reaches the UI.
    pub fn request_restart(self: &Arc<Self>) -> Result<(), String> {
        let mut inner = self.inner.lock();
        if inner.progress.state != State::Ready {
            return Err("no update is waiting for a restart".into());
        }
        if self.restart.get().is_none() {
            return Err("this app cannot restart itself".into());
        }
        inner.relaunch = true;
        let updater = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            if let Some(restart) = updater.restart.get() {
                restart();
            }
        });
        Ok(())
    }

    /// Whether the app closes to start another version, which is when it notes
    /// what it had open.
    pub fn relaunching(&self) -> bool {
        self.inner.lock().relaunch
    }

    /// Starts the new version. The desktop app calls it after the server let go
    /// of the history database, so the new process finds everything free.
    pub fn relaunch(&self) -> std::io::Result<()> {
        let Ok(target) = &self.target else {
            return Ok(());
        };
        let mut cmd = match target.kind {
            Kind::MacOs => {
                // -n: a new instance, even while this one is on its way out.
                let mut open = std::process::Command::new("open");
                open.arg("-n").arg(&target.path);
                open
            }
            _ => std::process::Command::new(&target.path),
        };
        // A process group of its own: it does not go down with a terminal the
        // old version was started from.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        cmd.spawn().map(drop)
    }
}

fn installation(current: &str) -> Result<Target, String> {
    if current.is_empty() || current == "dev" {
        return Err("a development build is not replaced by a release".into());
    }
    let exe = std::env::current_exe().and_then(|p| p.canonicalize());
    let exe = exe.map_err(|e| format!("where this copy runs from is unknown: {e}"))?;
    let exe = exe.to_string_lossy();
    // Windows spells a canonical path \\?\C:\...
    let exe = exe.strip_prefix(r"\\?\").unwrap_or(&exe);
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    let target = detect(os, arch, exe, |name| std::env::var(name).ok())?;
    // Whether new files can be put there, by putting one there.
    if tempfile::tempfile_in(target.dir()).is_err() {
        return Err(format!(
            "{} cannot be written to by this user",
            target.dir().display()
        ));
    }
    Ok(target)
}

/// Writes down which version is kept as the previous one.
fn note_previous(target: &Target, version: &str) {
    if target.previous().symlink_metadata().is_ok()
        && let Err(e) = std::fs::write(target.previous_note(), format!("{version}\n"))
    {
        crate::log!("update: the previous version cannot be noted: {e}");
    }
}

/// Compares versions the way the UI does (lib/updateCheck.ts): 1.10.0 is newer
/// than 1.9.2.
fn newer(candidate: &str, current: &str) -> bool {
    let (a, b) = (parts(candidate), parts(current));
    let at = |v: &[u64], i: usize| v.get(i).copied().unwrap_or(0);
    (0..a.len().max(b.len()))
        .map(|i| at(&a, i).cmp(&at(&b, i)))
        .find(|o| o.is_ne())
        .is_some_and(|o| o.is_gt())
}

/// Splits at dots and dashes and reads the leading digits of each part, as
/// parseInt does; a part without any counts as 0.
fn parts(v: &str) -> Vec<u64> {
    let number = |p: &str| {
        let end = p.find(|c: char| !c.is_ascii_digit()).unwrap_or(p.len());
        p[..end].parse().unwrap_or(0)
    };
    v.trim_start_matches('v')
        .split(['.', '-'])
        .map(number)
        .collect()
}
