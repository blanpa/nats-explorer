//! What is running, and where its source is.

use std::path::Path;

pub const VERSION: &str = match option_env!("NE_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};
const COMMIT: Option<&str> = option_env!("NE_COMMIT");
const SOURCE: &str = "https://github.com/blanpa/nats-explorer";

pub fn commit() -> &'static str {
    COMMIT.unwrap_or("")
}

/// The version this was built as, or "" for a build that was given none.
pub fn release() -> &'static str {
    option_env!("NE_VERSION").unwrap_or("")
}

/// The AGPL's offer of source. A modified build points SOURCE_URL at its own
/// repository; on GitHub the link names the commit or release that runs.
pub fn source_url(configured: &str) -> String {
    source_of(configured, commit(), release())
}

fn source_of(configured: &str, commit: &str, release: &str) -> String {
    let base = match configured.trim().trim_end_matches('/') {
        "" => SOURCE,
        s => s,
    };
    match (base.contains("github.com/"), commit, release) {
        (true, "", r) if !r.is_empty() && r != "dev" => {
            format!("{base}/releases/tag/v{}", r.trim_start_matches('v'))
        }
        (true, c, _) if !c.is_empty() => format!("{base}/tree/{c}"),
        _ => base.into(),
    }
}

/// What runs this server when it is a container: that is updated through its
/// image. None for a binary started by hand.
pub fn deployment() -> Option<&'static str> {
    if std::env::var_os("KUBERNETES_SERVICE_HOST").is_some_and(|v| !v.is_empty()) {
        Some("kubernetes")
    } else if Path::new("/.dockerenv").exists() {
        Some("docker")
    } else if Path::new("/run/.containerenv").exists() {
        Some("container")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_links() {
        assert_eq!(source_of("", "", ""), SOURCE);
        assert_eq!(source_of("", "", "dev"), SOURCE);
        assert_eq!(source_of("", "abc", "1.2.3"), format!("{SOURCE}/tree/abc"));
        assert_eq!(
            source_of("", "", "v1.2.3"),
            format!("{SOURCE}/releases/tag/v1.2.3")
        );
        assert_eq!(
            source_of("https://git.example/x/", "abc", ""),
            "https://git.example/x"
        );
    }
}
