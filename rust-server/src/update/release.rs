//! The newest release on GitHub, and the checks that make its files ours.

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::Path;

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use futures_util::StreamExt;
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

/// GitHub's answer to "which release is the newest", the same one the status
/// bar's hint asks.
pub const LATEST: &str = "https://api.github.com/repos/blanpa/nats-explorer/releases/latest";
const SUMS: &str = "SHA256SUMS.txt";
const SIGNATURE: &str = "SHA256SUMS.txt.sig";
/// Bounds a download; the largest desktop package is around 30 MB.
pub const MAX_ASSET: u64 = 512 << 20;

/// The release job signs SHA256SUMS.txt with the private half of this key. The
/// checksums alone come from the same place as the files they describe: whoever
/// could replace one could replace both. The server in Go carries the same key.
const RELEASE_KEY: &str = include_str!("release-key.pem");

/// What comes before the 32 bytes of an Ed25519 key in a PEM file.
const ED25519_DER: [u8; 12] = [0x30, 0x2a, 0x30, 5, 6, 3, 0x2b, 0x65, 0x70, 3, 0x21, 0];

pub fn release_key() -> Vec<u8> {
    let body: String = RELEASE_KEY
        .lines()
        .filter(|l| !l.starts_with("-----"))
        .collect();
    let der = BASE64_STANDARD.decode(body).unwrap_or_default();
    let key = der.strip_prefix(&ED25519_DER[..]).filter(|k| k.len() == 32);
    key.expect("release-key.pem is an Ed25519 key").to_vec()
}

/// The part of GitHub's release that an update needs.
#[derive(Deserialize)]
pub struct Release {
    #[serde(rename = "tag_name", default)]
    pub tag: String,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    #[serde(rename = "browser_download_url")]
    url: String,
}

impl Release {
    pub fn version(&self) -> &str {
        self.tag.strip_prefix('v').unwrap_or(&self.tag)
    }

    pub fn url(&self, name: &str) -> Option<&str> {
        let asset = self.assets.iter().find(|a| a.name == name)?;
        Some(&asset.url)
    }
}

/// Fetches from GitHub.
pub struct Source {
    http: reqwest::Client,
    pub latest: String,
    pub key: Vec<u8>,
}

impl Source {
    pub fn new(current: &str) -> Self {
        crate::install_crypto();
        let http = reqwest::Client::builder()
            .user_agent(format!("nats-explorer/{current}"))
            // The tests serve their releases without TLS.
            .https_only(!cfg!(test))
            .build()
            .expect("HTTP client");
        Source {
            http,
            latest: LATEST.into(),
            key: release_key(),
        }
    }

    pub async fn latest(&self) -> Result<Release, String> {
        let data = self.get(&self.latest, 4 << 20).await;
        let data = data.map_err(|e| format!("asking for the newest release: {e}"))?;
        let release: Release = serde_json::from_slice(&data)
            .map_err(|e| format!("reading the newest release: {e}"))?;
        if release.tag.is_empty() {
            return Err("the newest release has no tag".into());
        }
        Ok(release)
    }

    /// The checksums of a release, only when the release key signed them.
    pub async fn verified_sums(&self, r: &Release) -> Result<HashMap<String, String>, String> {
        let (Some(sums), Some(sig)) = (r.url(SUMS), r.url(SIGNATURE)) else {
            return Err(format!(
                "release {} is not signed: install it by hand",
                r.tag
            ));
        };
        let sums = self.get(sums, 1 << 20).await;
        let sums = sums.map_err(|e| format!("downloading {SUMS}: {e}"))?;
        let sig = self.get(sig, 1 << 10).await;
        let sig = sig.map_err(|e| format!("downloading {SIGNATURE}: {e}"))?;
        self.verify(&sums, &sig, &format!("the checksums of release {}", r.tag))
    }

    /// The checksums, only when the release key signed them.
    pub fn verify(
        &self,
        sums: &[u8],
        sig: &[u8],
        what: &str,
    ) -> Result<HashMap<String, String>, String> {
        UnparsedPublicKey::new(&ED25519, &self.key)
            .verify(sums, sig)
            .map_err(|_| format!("{what} do not carry the release key's signature"))?;
        Ok(parse_sums(&String::from_utf8_lossy(sums)))
    }

    async fn send(&self, url: &str) -> Result<reqwest::Response, String> {
        let res = self.http.get(url).send().await.map_err(reason)?;
        if res.status() != reqwest::StatusCode::OK {
            return Err(format!("{url} answered {}", res.status()));
        }
        Ok(res)
    }

    /// A small file, of at most `limit` bytes.
    async fn get(&self, url: &str, limit: usize) -> Result<Vec<u8>, String> {
        let mut body = self.send(url).await?.bytes_stream();
        let mut out = Vec::new();
        while let Some(chunk) = body.next().await {
            out.extend_from_slice(&chunk.map_err(reason)?);
            if out.len() > limit {
                return Err(format!("{url} is larger than {limit} bytes"));
            }
        }
        Ok(out)
    }

    /// Downloads a release file whose SHA-256 is the one the signed checksums
    /// name.
    pub async fn download(
        &self,
        url: &str,
        want: &str,
        progress: impl Fn(u64, u64),
    ) -> Result<NamedTempFile, String> {
        let res = self.send(url).await?;
        let total = res.content_length().unwrap_or(0);
        let file = tempfile::Builder::new()
            .prefix("nats-explorer-update-")
            .tempfile();
        let mut file = file.map_err(|e| e.to_string())?;
        let mut hash = Sha256::new();
        let (mut done, mut told) = (0, 0);
        let mut body = res.bytes_stream();
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(reason)?;
            done += chunk.len() as u64;
            if done > MAX_ASSET {
                return Err(format!("{url} is larger than {} MB", MAX_ASSET >> 20));
            }
            hash.update(&chunk);
            file.write_all(&chunk).map_err(|e| e.to_string())?;
            if done - told > 256 << 10 || done == total {
                told = done;
                progress(done, total);
            }
        }
        let got = hex::encode(hash.finalize());
        if got != want {
            return Err(format!(
                "the download's checksum is {got}, the release lists {want}"
            ));
        }
        Ok(file)
    }
}

/// An error with what caused it: reqwest's own text stops at "error sending request".
fn reason(e: reqwest::Error) -> String {
    use std::error::Error;
    let mut text = e.to_string();
    let mut cause = e.source();
    while let Some(c) = cause {
        text = format!("{text}: {c}");
        cause = c.source();
    }
    text
}

/// The SHA-256 of a file, as sha256sum writes it.
pub fn file_sum(path: &Path) -> io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut buf = vec![0; 1 << 16];
    let mut hash = Sha256::new();
    loop {
        match io::Read::read(&mut file, &mut buf)? {
            0 => return Ok(hex::encode(hash.finalize())),
            n => hash.update(&buf[..n]),
        }
    }
}

/// Reads sha256sum's output: "<hex>  <name>", or "<hex> *<name>" for a file
/// read in binary mode.
fn parse_sums(text: &str) -> HashMap<String, String> {
    let line = |l: &str| {
        let mut fields = l.split_whitespace();
        let (sum, name) = (fields.next()?, fields.next()?);
        let ok = sum.len() == 64 && fields.next().is_none();
        let name = name.strip_prefix('*').unwrap_or(name);
        ok.then(|| (name.to_string(), sum.to_lowercase()))
    };
    text.lines().filter_map(line).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_is_the_one_of_the_server_in_go() {
        assert_eq!(release_key().len(), 32);
        let go = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../go-server/internal/update/release-key.pem");
        // The Docker build has only this directory.
        if let Ok(go) = std::fs::read_to_string(go) {
            assert_eq!(go, RELEASE_KEY);
        }
    }

    #[test]
    fn sums() {
        let (a, b) = ("a".repeat(64), "B".repeat(64));
        let got = parse_sums(&format!("{a}  one.tar.gz\n{b} *two.zip\nnot a line\n"));
        assert_eq!(got["one.tar.gz"], a);
        assert_eq!(got["two.zip"], b.to_lowercase());
        assert_eq!(got.len(), 2);
    }
}
