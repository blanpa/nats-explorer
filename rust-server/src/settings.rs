//! The UI state of an installation with a directory of its own (STORAGE_DIR):
//! settings.json, readable only by the owner. Entries mirror the browser's
//! `ne.*` keys. Credentials of saved connections are split off into the OS
//! keyring, or a file of their own where there is none.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const CONNECTIONS_KEY: &str = "ne.connections.v2";
const SECRET_FIELDS: [&str; 12] = [
    "token",
    "pass",
    "nkeySeed",
    "creds",
    "tlsKey",
    "sysToken",
    "sysPass",
    "sysNkeySeed",
    "sysCreds",
    "sshPassword",
    "sshKey",
    "sshPassphrase",
];

pub trait SecretStore: Send + Sync {
    fn get(&self, key: &str) -> Result<Option<String>, String>;
    fn set(&self, key: &str, value: &str) -> Result<(), String>;
    fn delete(&self, key: &str) -> Result<(), String>;
    /// Reported to the UI: "keyring" or "file".
    fn name(&self) -> &'static str;
}

struct Keyring;

/// Runs a keyring call on a thread of its own: the Linux backend blocks on an
/// async runtime, which must not happen inside ours.
fn keyring<T: Send>(
    key: &str,
    f: impl FnOnce(keyring::Entry) -> keyring::Result<T> + Send,
) -> Result<Option<T>, String> {
    let call = || keyring::Entry::new("nats-explorer", key).and_then(f);
    let result = std::thread::scope(|s| s.spawn(call).join());
    match result.map_err(|_| "the keyring backend failed")? {
        Ok(v) => Ok(Some(v)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

impl SecretStore for Keyring {
    fn get(&self, key: &str) -> Result<Option<String>, String> {
        keyring(key, |e| e.get_password())
    }
    fn set(&self, key: &str, value: &str) -> Result<(), String> {
        keyring(key, |e| e.set_password(value)).map(drop)
    }
    fn delete(&self, key: &str) -> Result<(), String> {
        keyring(key, |e| e.delete_credential()).map(drop)
    }
    fn name(&self) -> &'static str {
        "keyring"
    }
}

/// The fallback: secrets.json, mode 0600.
struct FileSecrets {
    path: PathBuf,
    lock: Mutex<()>,
}

impl FileSecrets {
    fn load(&self) -> Result<BTreeMap<String, String>, String> {
        match std::fs::read(&self.path) {
            Ok(data) if data.is_empty() => Ok(BTreeMap::new()),
            Ok(data) => serde_json::from_slice(&data).map_err(|e| e.to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(e.to_string()),
        }
    }

    fn change(&self, f: impl FnOnce(&mut BTreeMap<String, String>) -> bool) -> Result<(), String> {
        let _guard = self.lock.lock();
        let mut all = self.load()?;
        if !f(&mut all) {
            return Ok(());
        }
        let data = serde_json::to_vec_pretty(&all).map_err(|e| e.to_string())?;
        write_private(&self.path, &data).map_err(|e| e.to_string())
    }
}

impl SecretStore for FileSecrets {
    fn get(&self, key: &str) -> Result<Option<String>, String> {
        let _guard = self.lock.lock();
        Ok(self.load()?.remove(key))
    }
    fn set(&self, key: &str, value: &str) -> Result<(), String> {
        self.change(|all| {
            all.insert(key.into(), value.into());
            true
        })
    }
    fn delete(&self, key: &str) -> Result<(), String> {
        self.change(|all| all.remove(key).is_some())
    }
    fn name(&self) -> &'static str {
        "file"
    }
}

/// The OS keyring when it is allowed and works, checked with a probe entry;
/// secrets.json otherwise, which is what a container gets.
pub fn secret_store(dir: &Path, allow_keyring: bool) -> Box<dyn SecretStore> {
    if allow_keyring && Keyring.set("probe", "ok").is_ok() {
        let works = Keyring
            .get("probe")
            .is_ok_and(|v| v.as_deref() == Some("ok"));
        let _ = Keyring.delete("probe");
        if works {
            return Box::new(Keyring);
        }
    }
    Box::new(FileSecrets {
        path: dir.join("secrets.json"),
        lock: Mutex::new(()),
    })
}

/// Writes a file only the owner may read, all of it or nothing.
fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
    open.open(&tmp)?.write_all(data)?;
    std::fs::rename(&tmp, path)
}

#[derive(Serialize, Deserialize)]
#[serde(default)]
struct Document {
    version: u32,
    entries: BTreeMap<String, Value>,
}

impl Default for Document {
    fn default() -> Self {
        Document {
            version: 1,
            entries: BTreeMap::new(),
        }
    }
}

pub struct Settings {
    dir: PathBuf,
    path: PathBuf,
    doc: Mutex<Document>,
    secrets: Box<dyn SecretStore>,
}

fn valid_key(key: &str) -> bool {
    key.strip_prefix("ne.").is_some_and(|rest| {
        (1..=64).contains(&rest.len())
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    })
}

impl Settings {
    pub fn open(dir: &Path, secrets: Box<dyn SecretStore>) -> Result<Self, String> {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
            .create(dir)
            .map_err(|e| format!("settings dir: {e}"))?;
        let path = dir.join("settings.json");
        let doc = match std::fs::read(&path) {
            Ok(data) if data.is_empty() => Document::default(),
            Ok(data) => {
                serde_json::from_slice(&data).map_err(|e| format!("{}: {e}", path.display()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Document::default(),
            Err(e) => return Err(e.to_string()),
        };
        Ok(Settings {
            dir: dir.to_path_buf(),
            path,
            doc: Mutex::new(doc),
            secrets,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn secrets_name(&self) -> &'static str {
        self.secrets.name()
    }

    /// Every entry, with the credentials merged back into the connections.
    pub fn all(&self) -> Result<BTreeMap<String, Value>, String> {
        let mut out = self.doc.lock().entries.clone();
        if let Some(raw) = out.get_mut(CONNECTIONS_KEY) {
            let mut conns = connections(raw)?;
            for c in &mut conns {
                let Some(data) = id_of(c)
                    .map(|id| self.secrets.get(&secret_key(id)))
                    .transpose()?
                else {
                    continue;
                };
                // An unreadable secret leaves the connection without credentials.
                if let Some(Value::Object(m)) = data.and_then(|d| serde_json::from_str(&d).ok()) {
                    c.extend(m);
                }
            }
            *raw = Value::from_iter(conns);
        }
        Ok(out)
    }

    /// One entry as it is in the file, without credentials.
    pub fn get(&self, key: &str) -> Option<Value> {
        self.doc.lock().entries.get(key).cloned()
    }

    pub fn set(&self, key: &str, mut value: Value) -> Result<(), String> {
        if !valid_key(key) {
            return Err(format!("invalid settings key {key:?}"));
        }
        let mut doc = self.doc.lock();
        if key == CONNECTIONS_KEY {
            value = self.split_secrets(&value, doc.entries.get(key))?;
        }
        doc.entries.insert(key.into(), value);
        self.save(&doc)
    }

    pub fn delete(&self, key: &str) -> Result<(), String> {
        let mut doc = self.doc.lock();
        if key == CONNECTIONS_KEY {
            for id in ids(doc.entries.get(key)) {
                self.secrets.delete(&secret_key(&id))?;
            }
        }
        doc.entries.remove(key);
        self.save(&doc)
    }

    fn save(&self, doc: &Document) -> Result<(), String> {
        let mut data = serde_json::to_vec_pretty(doc).map_err(|e| e.to_string())?;
        data.push(b'\n');
        write_private(&self.path, &data).map_err(|e| e.to_string())
    }

    /// Moves the credentials into the secret store and answers the
    /// connections without them. Those of connections that are gone go too.
    fn split_secrets(&self, value: &Value, old: Option<&Value>) -> Result<Value, String> {
        let mut conns = connections(value)?;
        for c in &mut conns {
            let Some(id) = id_of(c).map(secret_key) else {
                continue;
            };
            let mut secrets = Map::new();
            for f in SECRET_FIELDS {
                match c.remove(f) {
                    Some(v) if v != "" => secrets.insert(f.into(), v),
                    _ => None,
                };
            }
            if secrets.is_empty() {
                self.secrets.delete(&id)?;
            } else {
                let data = Value::Object(secrets).to_string();
                self.secrets
                    .set(&id, &data)
                    .map_err(|e| format!("storing credentials: {e}"))?;
            }
        }
        for id in ids(old) {
            if !conns.iter().any(|c| id_of(c) == Some(&id)) {
                self.secrets.delete(&secret_key(&id))?;
            }
        }
        Ok(Value::from_iter(conns))
    }
}

fn secret_key(id: &str) -> String {
    format!("conn:{id}")
}

fn connections(raw: &Value) -> Result<Vec<Map<String, Value>>, String> {
    Option::deserialize(raw)
        .map(Option::unwrap_or_default)
        .map_err(|e| format!("connections must be a JSON array of objects: {e}"))
}

fn id_of(c: &Map<String, Value>) -> Option<&str> {
    c.get("id")?.as_str().filter(|id| !id.is_empty())
}

fn ids(raw: Option<&Value>) -> Vec<String> {
    let conns = raw.and_then(|r| connections(r).ok()).unwrap_or_default();
    conns
        .iter()
        .filter_map(|c| id_of(c).map(str::to_string))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn open(dir: &Path) -> Settings {
        Settings::open(dir, secret_store(dir, false)).unwrap()
    }

    #[test]
    fn round_trip_and_secret_split() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path());
        s.set(
            CONNECTIONS_KEY,
            json!([
                {"id":"a","name":"A","authMethod":"token","token":"t0p","tlsCert":"CERT","tlsKey":"KEY"},
                {"id":"b","name":"B","pass":""}
            ]),
        )
        .unwrap();
        s.set("ne.theme", json!("dark")).unwrap();

        let file = std::fs::read_to_string(dir.path().join("settings.json")).unwrap();
        assert!(
            !file.contains("t0p") && !file.contains("KEY"),
            "leaks: {file}"
        );
        assert!(file.contains("CERT"), "the certificate is no secret");
        assert!(s.secrets.get("conn:a").unwrap().is_some());
        assert!(
            s.secrets.get("conn:b").unwrap().is_none(),
            "empty credentials"
        );

        // Read back after a fresh open.
        let s = open(dir.path());
        let all = s.all().unwrap();
        let a = &all[CONNECTIONS_KEY][0];
        assert_eq!(
            [&a["token"], &a["tlsKey"], &a["tlsCert"], &a["name"]],
            ["t0p", "KEY", "CERT", "A"]
        );
        assert_eq!(all["ne.theme"], "dark");

        s.set(CONNECTIONS_KEY, json!([{"id":"b","name":"B"}]))
            .unwrap();
        assert!(s.secrets.get("conn:a").unwrap().is_none(), "stale secret");
    }

    #[test]
    fn rejects_bad_input() {
        let dir = tempfile::tempdir().unwrap();
        let s = open(dir.path());
        assert!(s.set("evil/../key", json!(1)).is_err());
        assert!(s.set("ne.", json!(1)).is_err());
        assert!(s.set(CONNECTIONS_KEY, json!({"not": "an array"})).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let s = secret_store(dir.path(), false);
        assert_eq!(s.name(), "file");
        s.set("conn:x", "v").unwrap();
        assert_eq!(s.get("conn:x").unwrap().as_deref(), Some("v"));
        let mode = std::fs::metadata(dir.path().join("secrets.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        s.delete("conn:x").unwrap();
        assert_eq!(s.get("conn:x").unwrap(), None);
    }
}
