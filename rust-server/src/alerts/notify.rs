//! Where an alert goes besides the log: a webhook (plain JSON, or the shape
//! Slack or Teams wants) and email.

use std::time::Duration;

use lettre::message::Mailbox;
use lettre::message::header::ContentType;
use lettre::transport::smtp::authentication::Credentials;
use lettre::transport::smtp::client::{Tls, TlsParameters};
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;

use super::{Event, State};

const NO_MAIL: &str =
    "email is not configured: set SMTP_HOST, SMTP_FROM and, where needed, SMTP_USER and SMTP_PASS";

/// The one line every channel starts with.
fn headline(ev: &Event) -> String {
    let state = match ev.state {
        State::Stale => "silent",
        s => s.as_str(),
    };
    format!("[{}] {}: {} {state}", ev.severity, ev.rule_name, ev.subject)
}

pub fn webhook_body(format: &str, ev: &Event) -> Value {
    let head = headline(ev);
    match format {
        "slack" => {
            let mut text = format!("*{head}*");
            if !ev.preview.is_empty() {
                text += &format!("\n```{}```", ev.preview);
            }
            json!({ "text": text })
        }
        // The Workflows webhook of Teams takes an Adaptive Card.
        "teams" => {
            let mut blocks =
                vec![json!({"type":"TextBlock","text":head,"weight":"Bolder","wrap":true})];
            if !ev.preview.is_empty() {
                blocks.push(json!({"type":"TextBlock","text":ev.preview,"fontType":"Monospace","wrap":true}));
            }
            json!({
                "type": "message",
                "attachments": [{
                    "contentType": "application/vnd.microsoft.card.adaptive",
                    "content": {"type":"AdaptiveCard","version":"1.4","body":blocks},
                }],
            })
        }
        _ => json!({
            "rule": ev.rule_name, "ruleId": ev.rule_id, "connId": ev.conn_id, "subject": ev.subject,
            "state": ev.state, "severity": ev.severity, "preview": ev.preview, "time": ev.time,
        }),
    }
}

pub async fn post(url: &str, body: &Value) -> Result<(), String> {
    let res = crate::connection::HTTP.post(url).json(body).send().await;
    let status = res.map_err(|e| e.without_url().to_string())?.status();
    if status.is_success() {
        Ok(())
    } else {
        Err(format!("status {}", status.as_u16()))
    }
}

fn mail_body(ev: &Event) -> String {
    let at = time::OffsetDateTime::from_unix_timestamp(ev.time / 1000).ok();
    let at = at.and_then(|t| t.format(&Rfc3339).ok()).unwrap_or_default();
    let mut body = format!(
        "{}\n\nRule: {}\nSubject: {}\nConnection: {}\nState: {}\nSeverity: {}\nTime: {at}\n",
        headline(ev),
        ev.rule_name,
        ev.subject,
        ev.conn_id,
        ev.state.as_str(),
        ev.severity,
    );
    if !ev.preview.is_empty() {
        body += &format!("\n{}\n", ev.preview);
    }
    body
}

pub fn recipients(list: &str) -> impl Iterator<Item = &str> {
    list.split([',', ';', ' ']).filter(|a| !a.is_empty())
}

/// The mail server; without a host no email is sent.
#[derive(Debug, Clone, Default)]
pub struct Smtp {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub pass: String,
    pub from: String,
}

impl Smtp {
    /// Port 465 speaks TLS from the first byte; elsewhere STARTTLS is used
    /// when offered. A password only travels encrypted or to this machine.
    fn transport(&self) -> Result<AsyncSmtpTransport<Tokio1Executor>, String> {
        let port = if self.port == 0 { 587 } else { self.port };
        let tls = TlsParameters::new(self.host.clone()).map_err(|e| e.to_string())?;
        let local = matches!(self.host.as_str(), "localhost" | "127.0.0.1" | "::1");
        let tls = if port == 465 {
            Tls::Wrapper(tls)
        } else if self.user.is_empty() || local {
            Tls::Opportunistic(tls)
        } else {
            Tls::Required(tls)
        };
        let mut t = AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&self.host)
            .port(port)
            .tls(tls)
            .timeout(Some(Duration::from_secs(30)));
        if !self.user.is_empty() {
            t = t.credentials(Credentials::new(self.user.clone(), self.pass.clone()));
        }
        Ok(t.build())
    }

    pub async fn send(&self, to: &str, ev: &Event) -> Result<(), String> {
        if self.host.is_empty() {
            return Err(NO_MAIL.into());
        }
        let address = |a: &str| a.parse::<Mailbox>().map_err(|e| format!("{a}: {e}"));
        let mut msg = Message::builder()
            .from(address(&self.from)?)
            .subject(headline(ev).replace(['\r', '\n'], " "))
            .header(ContentType::TEXT_PLAIN);
        for a in recipients(to) {
            msg = msg.to(address(a)?);
        }
        let msg = msg.body(mail_body(ev)).map_err(|e| e.to_string())?;
        let sent = self.transport()?.send(msg).await;
        sent.map(drop).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn event() -> Event {
        Event {
            time: 1_700_000_000_000,
            rule_id: "r1".into(),
            rule_name: "Hot".into(),
            conn_id: "c1".into(),
            subject: "plant.temp".into(),
            state: State::Stale,
            severity: "critical".into(),
            preview: "99".into(),
            ..Default::default()
        }
    }

    #[test]
    fn bodies() {
        let ev = event();
        assert_eq!(
            webhook_body("slack", &ev)["text"],
            "*[critical] Hot: plant.temp silent*\n```99```"
        );
        let teams = webhook_body("teams", &ev);
        assert_eq!(teams["attachments"][0]["content"]["body"][1]["text"], "99");
        let plain = webhook_body("", &ev);
        assert_eq!(
            (&plain["rule"], &plain["state"]),
            (&json!("Hot"), &json!("stale"))
        );
        assert!(mail_body(&ev).contains("Time: 2023-11-14T22:13:20Z\n\n99\n"));
        assert_eq!(recipients("a@b, c@d;e@f").count(), 3);
    }

    #[tokio::test]
    async fn sends_an_email() {
        crate::install_crypto();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            stream.write_all(b"220 test\r\n").await.unwrap();
            let (mut seen, mut in_data) = (String::new(), false);
            loop {
                let mut line = String::new();
                if stream.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return seen;
                }
                seen += &line;
                let reply = match line.trim_end() {
                    "." if in_data => {
                        in_data = false;
                        "250 ok\r\n"
                    }
                    _ if in_data => continue,
                    "DATA" => {
                        in_data = true;
                        "354 go\r\n"
                    }
                    "QUIT" => "221 bye\r\n",
                    _ => "250 ok\r\n",
                };
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        let smtp = Smtp {
            host: "127.0.0.1".into(),
            port,
            from: "ne@plant.example".into(),
            ..Default::default()
        };
        smtp.send("a@plant.example, b@plant.example", &event())
            .await
            .unwrap();
        let seen = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
        assert!(seen.contains("RCPT TO:<b@plant.example>"), "{seen}");
        assert!(
            seen.contains("Subject: [critical] Hot: plant.temp silent"),
            "{seen}"
        );
        assert_eq!(
            Smtp::default().send("a@b", &event()).await.unwrap_err(),
            NO_MAIL
        );
    }
}
