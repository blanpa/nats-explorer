//! A NATS server behind a bastion. One SSH session to the bastion opens the
//! way to each server. The NATS client takes no dialer of its own, so every
//! server gets a forwarded port on the loopback interface, which lives as long
//! as the connection.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use russh::client::{self, Handle};
use russh::keys::{
    PrivateKey, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate, decode_secret_key,
};
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SshConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub private_key: String,
    pub passphrase: String,
    /// Pins the bastion's key, as a known_hosts line has it. Empty accepts
    /// what the bastion presents and reports it, so it can be pinned.
    pub host_key: String,
}

const TIMEOUT: Duration = Duration::from_secs(10);

pub struct Tunnel {
    cfg: SshConfig,
    key: Option<Arc<PrivateKey>>,
    pinned: Option<PublicKey>,
    session: tokio::sync::Mutex<Option<Arc<Handle<HostCheck>>>>,
    /// The bastion's key as presented, when none is pinned.
    seen: Arc<Mutex<String>>,
    /// Why the last dial failed: the NATS client only sees the socket close.
    last_error: Mutex<Option<String>>,
    stop: CancellationToken,
}

pub struct HostCheck {
    pinned: Option<PublicKey>,
    seen: Arc<Mutex<String>>,
}

impl client::Handler for HostCheck {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> Result<bool, russh::Error> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            return Ok(false);
        };
        match &self.pinned {
            Some(p) => Ok(p.key_data() == key.key_data()),
            None => {
                *self.seen.lock() = key.to_openssh().unwrap_or_default();
                Ok(true)
            }
        }
    }
}

impl Tunnel {
    pub fn new(mut cfg: SshConfig) -> Result<Arc<Self>, String> {
        cfg.host = cfg.host.trim().to_string();
        cfg.user = cfg.user.trim().to_string();
        if cfg.host.is_empty() || cfg.user.is_empty() {
            return Err("the SSH tunnel needs a host and a user".into());
        }
        if cfg.port == 0 {
            cfg.port = 22;
        }
        let has_key = !cfg.private_key.trim().is_empty();
        if !has_key && cfg.password.is_empty() {
            return Err("the SSH tunnel needs a password or a private key".into());
        }
        let key = has_key
            .then(|| parse_key(&cfg.private_key, &cfg.passphrase))
            .transpose()?
            .map(Arc::new);
        let pinned = (!cfg.host_key.trim().is_empty())
            .then(|| parse_host_key(&cfg.host_key))
            .transpose()?;
        Ok(Arc::new(Tunnel {
            cfg,
            key,
            pinned,
            session: Default::default(),
            seen: Default::default(),
            last_error: Default::default(),
            stop: CancellationToken::new(),
        }))
    }

    /// The SSH session, opened on the first call and again after it broke.
    pub async fn session(&self) -> Result<Arc<Handle<HostCheck>>, String> {
        let mut slot = self.session.lock().await;
        if let Some(s) = slot.as_ref().filter(|s| !s.is_closed()) {
            return Ok(s.clone());
        }
        let addr = format!("{}:{}", self.cfg.host, self.cfg.port);
        let s = tokio::time::timeout(TIMEOUT, self.open())
            .await
            .unwrap_or_else(|_| Err("timeout".into()))
            .map_err(|e| format!("SSH to {addr}: {e}"))?;
        let s = Arc::new(s);
        *slot = Some(s.clone());
        Ok(s)
    }

    async fn open(&self) -> Result<Handle<HostCheck>, String> {
        let config = client::Config {
            // Notices a bastion that went away without a word.
            keepalive_interval: Some(Duration::from_secs(20)),
            ..Default::default()
        };
        let check = HostCheck {
            pinned: self.pinned.clone(),
            seen: self.seen.clone(),
        };
        let mut s = client::connect(
            Arc::new(config),
            (self.cfg.host.as_str(), self.cfg.port),
            check,
        )
        .await
        .map_err(|e| match e {
            russh::Error::UnknownKey => {
                "host key mismatch: the bastion presents another key than the pinned one".into()
            }
            e => e.to_string(),
        })?;
        if let Some(key) = &self.key {
            let hash = match key.algorithm().is_rsa() {
                true => s.best_supported_rsa_hash().await.ok().flatten().flatten(),
                false => None,
            };
            let key = PrivateKeyWithHashAlg::new(key.clone(), hash);
            let r = s.authenticate_publickey(&self.cfg.user, key).await;
            if r.map_err(|e| e.to_string())?.success() {
                return Ok(s);
            }
        }
        if !self.cfg.password.is_empty() {
            let r = s
                .authenticate_password(&self.cfg.user, &self.cfg.password)
                .await;
            if r.map_err(|e| e.to_string())?.success() {
                return Ok(s);
            }
        }
        Err("unable to authenticate: the bastion accepts neither the key nor the password".into())
    }

    /// Opens a loopback port that leads to `host:port` through the bastion.
    pub async fn forward(self: &Arc<Self>, host: String, port: u16) -> Result<u16, String> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|e| format!("SSH tunnel: {e}"))?;
        let local = listener.local_addr().map_err(|e| e.to_string())?.port();
        let tunnel = self.clone();
        tokio::spawn(self.stop.clone().run_until_cancelled_owned(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let (tunnel, host) = (tunnel.clone(), host.clone());
                let stop = tunnel.stop.clone();
                tokio::spawn(stop.run_until_cancelled_owned(async move {
                    let result = tunnel.carry(socket, &host, port).await;
                    *tunnel.last_error.lock() = result.err();
                }));
            }
        }));
        Ok(local)
    }

    async fn carry(&self, mut socket: TcpStream, host: &str, port: u16) -> Result<(), String> {
        let session = self.session().await?;
        let channel = match session
            .channel_open_direct_tcpip(host, port.into(), "127.0.0.1", 0)
            .await
        {
            Ok(c) => c,
            Err(e) => {
                // The bastion may have dropped the session; the next dial
                // opens a new one.
                *self.session.lock().await = None;
                return Err(format!("through {}: {e}", self.cfg.host));
            }
        };
        let _ = socket.set_nodelay(true);
        let _ = tokio::io::copy_bidirectional(&mut socket, &mut channel.into_stream()).await;
        Ok(())
    }

    pub fn take_error(&self) -> Option<String> {
        self.last_error.lock().take()
    }

    pub fn host_key_seen(&self) -> String {
        self.seen.lock().clone()
    }

    pub fn host(&self) -> &str {
        &self.cfg.host
    }

    /// Ends the session and the forwarded ports.
    pub fn close(&self) {
        self.stop.cancel();
        if let Ok(mut s) = self.session.try_lock() {
            s.take();
        }
    }
}

fn parse_key(pem: &str, passphrase: &str) -> Result<PrivateKey, String> {
    let pass = (!passphrase.is_empty()).then_some(passphrase);
    match decode_secret_key(pem, pass) {
        Ok(k) if k.is_encrypted() => Err("the SSH key needs its passphrase".into()),
        Ok(k) => Ok(k),
        Err(russh::keys::Error::KeyIsEncrypted) => Err("the SSH key needs its passphrase".into()),
        Err(e) => Err(format!("SSH key: {e}")),
    }
}

/// Reads a pinned key, "ssh-ed25519 AAAA…", with or without a host in front.
fn parse_host_key(line: &str) -> Result<PublicKey, String> {
    let fields: Vec<_> = line.split_whitespace().collect();
    let at = fields
        .iter()
        .position(|f| f.starts_with("ssh-") || f.starts_with("ecdsa-"))
        .filter(|i| i + 1 < fields.len())
        .ok_or(r#"SSH host key: expected a line like "ssh-ed25519 AAAA…""#)?;
    PublicKey::from_openssh(&fields[at..].join(" ")).map_err(|e| format!("SSH host key: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ";

    #[test]
    fn host_key_lines() {
        assert!(parse_host_key(KEY).is_ok());
        assert!(parse_host_key(&format!("bastion.example {KEY}")).is_ok());
        assert!(parse_host_key("nonsense").is_err());
        assert!(parse_host_key("ssh-ed25519").is_err());
    }

    #[test]
    fn needs_a_way_in() {
        let base = SshConfig {
            host: "h".into(),
            user: "u".into(),
            ..Default::default()
        };
        assert!(Tunnel::new(base.clone()).is_err());
        assert!(
            Tunnel::new(SshConfig {
                password: "p".into(),
                ..base.clone()
            })
            .is_ok()
        );
        assert!(
            Tunnel::new(SshConfig {
                private_key: "junk".into(),
                ..base
            })
            .is_err()
        );
    }
}
