use std::fs;
use std::io::Write;
use std::path::PathBuf;

use axum::Router;
use axum::extract::Path as UrlPath;
use axum::http::StatusCode;
use axum::routing::get;
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::json;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

use super::*;

const TARBALL: &str = "nats-explorer-rust-desktop-0.7.0-linux-x64.tar.gz";
type Files = Vec<(String, Vec<u8>)>;

fn key(seed: u8) -> Ed25519KeyPair {
    Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap()
}

fn sums_of(files: &[(&str, &[u8])]) -> Vec<u8> {
    let line =
        |(name, data): &(&str, &[u8])| format!("{}  {name}\n", hex::encode(Sha256::digest(data)));
    files.iter().map(line).collect::<String>().into()
}

/// A release with its checksums, signed.
fn release(files: &[(&str, &[u8])], sums: Option<Vec<u8>>, signer: &Ed25519KeyPair) -> Files {
    let sums = sums.unwrap_or_else(|| sums_of(files));
    let sig = signer.sign(&sums).as_ref().to_vec();
    let mut all: Files = files
        .iter()
        .map(|(n, d)| (n.to_string(), d.to_vec()))
        .collect();
    all.push(("SHA256SUMS.txt".into(), sums));
    all.push(("SHA256SUMS.txt.sig".into(), sig));
    all
}

/// Plays GitHub; the answer is the address of its newest release.
async fn github(tag: &str, files: Files) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let assets: Vec<_> = files
        .iter()
        .map(|(n, _)| json!({ "name": n, "browser_download_url": format!("{base}/{n}") }))
        .collect();
    let latest = json!({ "tag_name": tag, "assets": assets }).to_string();
    let file = async move |UrlPath(name): UrlPath<String>| {
        let found = files.iter().find(|(n, _)| *n == name);
        found.map(|(_, d)| d.clone()).ok_or(StatusCode::NOT_FOUND)
    };
    let routes = Router::new()
        .route("/latest", get(async move || latest.clone()))
        .route("/{name}", get(file));
    tokio::spawn(async move { axum::serve(listener, routes).await });
    format!("{base}/latest")
}

fn updater(target: Target, latest: &str) -> Arc<Updater> {
    let mut u = Updater::with("0.6.1", Ok(target));
    u.source.latest = latest.into();
    u.source.key = key(1).public_key().as_ref().to_vec();
    Arc::new(u)
}

async fn finish(u: &Arc<Updater>) -> Progress {
    u.start().unwrap();
    for _ in 0..500 {
        let p = u.status().progress;
        if p.state != State::Downloading {
            return p;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the update did not finish");
}

fn tar_gz(name: &str, data: &[u8]) -> Vec<u8> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut tar = tar::Builder::new(gz);
    let mut header = tar::Header::new_gnu();
    header.set_size(data.len() as u64);
    header.set_mode(0o755);
    tar.append_data(&mut header, name, data).unwrap();
    tar.into_inner().unwrap().finish().unwrap()
}

enum Item<'a> {
    File(&'a str, &'a str, u32),
    Link(&'a str, &'a str),
}

fn zip_of(items: &[Item]) -> Vec<u8> {
    let mut zip = ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default();
    for item in items {
        match item {
            Item::File(name, body, mode) => {
                zip.start_file(*name, options.unix_permissions(*mode))
                    .unwrap();
                zip.write_all(body.as_bytes()).unwrap();
            }
            Item::Link(name, to) => zip.add_symlink(*name, *to, options).unwrap(),
        }
    }
    zip.finish().unwrap().into_inner()
}

fn installed(kind: Kind) -> (TempDir, Target) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nats-explorer-rust");
    fs::write(&path, "old").unwrap();
    (dir, Target { kind, path })
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn read(p: impl AsRef<Path>) -> String {
    fs::read_to_string(p).unwrap()
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(p).unwrap().permissions().mode() & 0o111 != 0
}

#[test]
fn versions() {
    for (a, b, want) in [
        ("1.10.0", "1.9.2", true),
        ("v0.6.0", "0.5.0", true),
        ("0.5.0", "0.5.0", false),
        ("0.5.0", "0.5.1", false),
        ("0.6", "0.5.9", true),
        ("0.7.0", "0.0.0-main.abc1234", true),
    ] {
        assert_eq!(newer(a, b), want, "{a} {b}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tarball_and_restart() {
    let package = tar_gz("nats-explorer-rust", b"new");
    let other = "nats-explorer-rust-desktop-0.7.0-windows-x64.zip";
    let files = release(&[(TARBALL, &package), (other, b"x")], None, &key(1));
    let (dir, target) = installed(Kind::Tarball);
    let u = updater(target.clone(), &github("v0.7.0", files).await);
    assert!(u.rollback().is_err());

    let p = finish(&u).await;
    assert_eq!((p.state, p.version.as_str()), (State::Ready, "0.7.0"));
    assert_eq!(read(&target.path), "new");
    #[cfg(unix)]
    assert!(is_executable(&target.path));
    assert_eq!(read(target.previous()), "old");
    assert_eq!(u.status().previous, "0.6.1");
    assert_eq!(
        names(dir.path()),
        [
            ".nats-explorer-rust.previous",
            ".nats-explorer-rust.previous.version",
            "nats-explorer-rust"
        ]
    );

    let (tx, rx) = tokio::sync::oneshot::channel();
    let tx = Mutex::new(Some(tx));
    u.on_restart(move || {
        if let Some(tx) = tx.lock().take() {
            let _ = tx.send(());
        }
    });
    u.request_restart().unwrap();
    assert!(u.relaunching());
    tokio::time::timeout(Duration::from_secs(2), rx)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn appimage_and_windows() {
    let exe = zip_of(&[Item::File("nats-explorer-rust.exe", "new", 0o755)]);
    for (kind, name, package) in [
        (
            Kind::AppImage,
            "nats-explorer-rust-desktop-0.7.0-linux-x64.AppImage",
            b"new".to_vec(),
        ),
        (
            Kind::Windows,
            "nats-explorer-rust-desktop-0.7.0-windows-x64.zip",
            exe,
        ),
    ] {
        let files = release(&[(name, &package)], None, &key(1));
        let (_dir, target) = installed(kind);
        let p = finish(&updater(target.clone(), &github("v0.7.0", files).await)).await;
        assert_eq!(p.state, State::Ready, "{}", p.error);
        assert_eq!(read(&target.path), "new");
        assert_eq!(read(target.previous()), "old");
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn mac_bundle() {
    let package = zip_of(&[
        Item::File("N.app/Contents/Info.plist", "plist", 0o644),
        Item::File("N.app/Contents/MacOS/nats", "new", 0o755),
        Item::Link("N.app/Contents/Current", "MacOS"),
    ]);
    let name = "nats-explorer-rust-desktop-0.7.0-macos-universal.zip";
    let files = release(&[(name, &package)], None, &key(1));
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("Mine.app");
    fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
    fs::write(app.join("Contents/MacOS/nats"), "old").unwrap();
    let target = Target {
        kind: Kind::MacOs,
        path: app.clone(),
    };
    let p = finish(&updater(target.clone(), &github("v0.7.0", files).await)).await;
    assert_eq!(p.state, State::Ready, "{}", p.error);
    assert_eq!(read(app.join("Contents/MacOS/nats")), "new");
    assert!(is_executable(&app.join("Contents/MacOS/nats")));
    let link = fs::read_link(app.join("Contents/Current")).unwrap();
    assert_eq!(link, PathBuf::from("MacOS"));
    assert_eq!(read(target.previous().join("Contents/MacOS/nats")), "old");
    assert_eq!(
        names(dir.path()),
        [
            ".Mine.app.previous",
            ".Mine.app.previous.version",
            "Mine.app"
        ]
    );
}

/// What is refused leaves the installed version alone.
#[tokio::test(flavor = "multi_thread")]
async fn refused_downloads() {
    let good = tar_gz("nats-explorer-rust", b"new");
    let wrong = format!("{}  {TARBALL}\n", "0".repeat(64)).into_bytes();
    let older = "nats-explorer-rust-desktop-0.6.0-linux-x64.tar.gz";
    let escape = zip_of(&[Item::Link("N.app/Contents/l", "/etc")]);
    let mac = "nats-explorer-rust-desktop-0.7.0-macos-universal.zip";
    let unsigned = vec![(TARBALL.to_string(), good.clone())];
    for (tag, kind, files, why) in [
        (
            "v0.7.0",
            Kind::Tarball,
            release(&[(TARBALL, &good)], None, &key(2)),
            "signature",
        ),
        ("v0.7.0", Kind::Tarball, unsigned, "not signed"),
        (
            "v0.7.0",
            Kind::Tarball,
            release(&[(TARBALL, &good)], Some(wrong), &key(1)),
            "checksum",
        ),
        (
            "v0.7.0",
            Kind::Tarball,
            release(&[(TARBALL, &good)], Some(Vec::new()), &key(1)),
            "do not list",
        ),
        (
            "v0.7.0",
            Kind::Tarball,
            release(&[(older, &good)], None, &key(1)),
            "do not list",
        ),
        (
            "v0.6.1",
            Kind::Tarball,
            release(&[(TARBALL, &good)], None, &key(1)),
            "newest release",
        ),
        (
            "v0.7.0",
            Kind::MacOs,
            release(&[(mac, &escape)], None, &key(1)),
            "links outside",
        ),
    ] {
        let (dir, target) = installed(kind);
        let u = updater(target.clone(), &github(tag, files).await);
        let p = finish(&u).await;
        assert_eq!(p.state, State::Failed);
        assert!(p.error.contains(why), "{why}: {}", p.error);
        assert_eq!(read(&target.path), "old");
        assert_eq!(names(dir.path()), ["nats-explorer-rust"]);
        assert!(u.request_restart().is_err());
    }
}

/// A release brought along without internet, renamed on the way.
#[tokio::test(flavor = "multi_thread")]
async fn from_files() {
    let package = tar_gz("nats-explorer-rust", b"new");
    let windows: &[u8] = b"the Windows package";
    let sums = sums_of(&[
        (TARBALL, &package),
        ("nats-explorer-rust-desktop-linux-x64.tar.gz", &package),
        ("nats-explorer-rust-desktop-0.7.0-windows-x64.zip", windows),
    ]);
    let unversioned = sums_of(&[("nats-explorer-rust-desktop-linux-x64.tar.gz", &package)]);
    // The app in Go is another one, however alike the names are.
    let go = sums_of(&[("nats-explorer-desktop-0.7.0-linux-x64.tar.gz", &package)]);
    let same = sums_of(&[(
        "nats-explorer-rust-desktop-0.6.1-linux-x64.tar.gz",
        &package,
    )]);
    let sign = |k: u8, sums: &[u8]| key(k).sign(sums).as_ref().to_vec();
    for (package, sums, sig, why) in [
        (&package[..], &sums, sign(1, &sums), ""),
        (&package, &sums, sign(2, &sums), "signature"),
        (&package, &sums, Vec::new(), "signature"),
        (windows, &sums, sign(1, &sums), "<version>-linux-x64.tar.gz"),
        (b"something else", &sums, sign(1, &sums), "is not"),
        (&package, &unversioned, sign(1, &unversioned), "is not"),
        (&package, &go, sign(1, &go), "is not"),
        (&package, &same, sign(1, &same), "not newer"),
    ] {
        let (dir, target) = installed(Kind::Tarball);
        let file = dir.path().join("Download (1).tar.gz");
        fs::write(&file, package).unwrap();
        let u = updater(target.clone(), "");
        let result = u.install_file(&file, sums, &sig);
        let progress = u.status().progress;
        if why.is_empty() {
            result.unwrap();
            assert_eq!(progress.version, "0.7.0");
            assert_eq!(read(&target.path), "new");
            let again = u.install_file(&file, sums, &sig).unwrap_err();
            assert!(again.contains("restart first"), "{again}");
            // Taken back before the restart: nothing is left to restart for.
            let s = u.rollback().unwrap();
            assert_eq!((s.progress.state, &*s.previous), (State::Idle, "0.7.0"));
            assert_eq!(read(&target.path), "old");
            assert!(u.request_restart().is_err());
        } else {
            let err = result.unwrap_err();
            assert!(err.contains(why), "{why}: {err}");
            assert_eq!(progress.state, State::Failed);
            assert_eq!(read(&target.path), "old");
        }
    }
}

#[test]
fn back_and_forward_again() {
    for kind in [Kind::Tarball, Kind::Windows, Kind::MacOs] {
        let (dir, target) = installed(kind);
        if kind == Kind::MacOs {
            fs::remove_file(&target.path).unwrap();
            for (at, v) in [(&target.path, "old"), (&target.previous(), "before")] {
                fs::create_dir(at).unwrap();
                fs::write(at.join("v"), v).unwrap();
            }
        } else {
            fs::write(target.previous(), "before").unwrap();
        }
        fs::write(target.previous_note(), "0.6.0\n").unwrap();
        let in_place = || match kind {
            Kind::MacOs => read(target.path.join("v")),
            _ => read(&target.path),
        };
        let u = updater(target.clone(), "");
        let s = u.rollback().unwrap();
        assert_eq!((s.progress.state, &*s.previous), (State::Ready, "0.6.1"));
        assert_eq!((&*s.progress.version, &*in_place()), ("0.6.0", "before"));
        let s = u.rollback().unwrap();
        assert_eq!((s.progress.state, &*s.previous), (State::Idle, "0.6.0"));
        assert_eq!(in_place(), "old");
        assert_eq!(names(dir.path()).len(), 3);
    }
}

#[test]
fn a_development_build_says_why() {
    let u = Updater::new("");
    let s = u.status();
    assert!(!s.supported && s.reason.contains("development build"));
    assert!(u.start().is_err());
    assert!(u.install_file(Path::new("x"), b"", b"").is_err());
}

/// The desktop app's mode of the server, over HTTP.
mod over_http {
    use axum::body::Body;
    use axum::http::Request;
    use serde_json::Value;
    use tower::ServiceExt;

    use super::*;
    use crate::config::{Config, HistoryDb};
    use crate::history::persistence::SETTINGS_KEY;
    use crate::server::{App, router};
    use crate::settings::{Settings, secret_store};

    async fn app(dir: &Path, saved: Option<Value>, desktop: bool) -> Arc<App> {
        let settings = Settings::open(dir, secret_store(dir, false)).unwrap();
        if let Some(saved) = saved {
            settings.set(SETTINGS_KEY, saved).unwrap();
        }
        App::new(Config {
            settings: Some(Arc::new(settings)),
            history: HistoryDb {
                path: dir.join("history.db").to_string_lossy().into(),
                on: desktop,
                ..Default::default()
            },
            updater: desktop.then(|| Updater::new("")),
            ..Default::default()
        })
        .await
        .unwrap()
    }

    async fn ask(app: &Arc<App>, req: Request<Body>) -> (u16, Value) {
        let Ok(res) = router(app.clone()).oneshot(req).await;
        let status = res.status().as_u16();
        let body = axum::body::to_bytes(res.into_body(), 1 << 20).await;
        (status, serde_json::from_slice(&body.unwrap()).unwrap())
    }

    fn post(path: &str, origin: &str, files: &[(&str, &str)]) -> Request<Body> {
        let part = |(name, data): &(&str, &str)| {
            format!(
                "--b\r\nContent-Disposition: form-data; name=\"files\"; filename=\"{name}\"\r\n\r\n{data}\r\n"
            )
        };
        let body = files.iter().map(part).collect::<String>() + "--b--\r\n";
        let req = Request::post(path)
            .header("host", "127.0.0.1:5000")
            .header("content-type", "multipart/form-data; boundary=b");
        let req = match origin {
            "" => req,
            o => req.header("origin", o),
        };
        req.body(body.into()).unwrap()
    }

    fn get(path: &str, host: &str) -> Request<Body> {
        let req = Request::get(path).header("host", host);
        req.body(Body::empty()).unwrap()
    }

    /// Nor to read along, by pointing a name of its own at the loopback address.
    #[tokio::test(flavor = "multi_thread")]
    async fn only_on_loopback() {
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path(), None, true).await;
        for (host, want) in [
            ("127.0.0.1:5000", 200),
            ("localhost:5000", 200),
            ("evil.example:5000", 403),
            ("127.0.0.1.evil.example:5000", 403),
        ] {
            let (status, _) = ask(&app, get("/api/settings", host)).await;
            assert_eq!(status, want, "{host}");
        }
        let mut other_port = get("/api/settings", "127.0.0.1:5000");
        let origin = "http://127.0.0.1:8080".parse().unwrap();
        other_port.headers_mut().insert("origin", origin);
        assert_eq!(ask(&app, other_port).await.0, 403);
    }

    const OWN: &str = "http://127.0.0.1:5000";
    const ALL: [(&str, &str); 3] = [
        ("a (1).tar.gz", "p"),
        ("SHA256SUMS (1).txt", "s"),
        ("SHA256SUMS.txt (1).sig", "s"),
    ];

    /// A page of another origin does not get to replace the app.
    #[tokio::test(flavor = "multi_thread")]
    async fn only_from_the_app() {
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path(), None, true).await;
        for (path, own) in [
            ("", 409),
            ("/rollback", 409),
            ("/restart", 409),
            ("/file", 422),
        ] {
            let path = format!("/api/update{path}");
            for (origin, want) in [
                ("https://evil.example", 403),
                ("null", 403),
                (OWN, own),
                ("", own),
            ] {
                let (status, body) = ask(&app, post(&path, origin, &ALL)).await;
                assert_eq!(status, want, "{path} from {origin:?}: {body}");
            }
        }
        for (left_out, why) in [
            (0, "the package"),
            (1, "SHA256SUMS.txt of"),
            (2, "SHA256SUMS.txt.sig"),
        ] {
            let mut files = ALL.to_vec();
            files.remove(left_out);
            let (status, body) = ask(&app, post("/api/update/file", OWN, &files)).await;
            assert_eq!(status, 400);
            assert!(body["error"].as_str().unwrap().contains(why), "{body}");
        }
        let two = [ALL[0], ("b.zip", "p"), ALL[1], ALL[2]];
        let (_, body) = ask(&app, post("/api/update/file", OWN, &two)).await;
        assert!(body["error"].as_str().unwrap().contains("one package"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_server_offers_none() {
        let dir = tempfile::tempdir().unwrap();
        let app = app(dir.path(), None, false).await;
        assert_eq!(ask(&app, post("/api/update", OWN, &[])).await.0, 404);
        let get = get("/api/update", "nats.example");
        let (status, body) = ask(&app, get).await;
        assert_eq!((status, &body["supported"]), (200, &json!(false)));
    }

    /// The desktop app records until someone switches it off.
    #[tokio::test(flavor = "multi_thread")]
    async fn history_on_by_default() {
        for (saved, want) in [
            (None, true),
            (Some(json!({ "enabled": false, "retention": "1h" })), false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let app = app(dir.path(), saved, true).await;
            let get = get("/api/history/persistence", "localhost:5000");
            let (_, body) = ask(&app, get).await;
            assert_eq!(body["enabled"], want, "{body}");
            assert_eq!(body["managed"], false);
        }
    }
}
