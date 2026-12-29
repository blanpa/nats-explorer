//! The browser's part: the files of client/dist, from a directory or from
//! inside the binary.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use tower::ServiceExt;
use tower_http::services::ServeDir;

use crate::server::App;

#[cfg(feature = "embed-ui")]
static EMBEDDED: include_dir::Dir = include_dir::include_dir!("$CARGO_MANIFEST_DIR/../client/dist");

pub enum Ui {
    Dir(PathBuf),
    #[cfg(feature = "embed-ui")]
    Embedded,
    #[cfg(not(feature = "embed-ui"))]
    None,
}

impl Ui {
    /// PUBLIC_PATH, else the built-in copy, else public/ next to the binary,
    /// else client/dist of the checkout the binary was built in.
    pub fn find(public_path: Option<&Path>) -> Ui {
        if let Some(p) = public_path {
            if p.is_dir() {
                crate::log!("Serving static files from {}", p.display());
                return Ui::Dir(p.into());
            }
            crate::log!("PUBLIC_PATH {} is not a directory, ignored", p.display());
        }
        #[cfg(feature = "embed-ui")]
        {
            crate::log!("Serving the built-in UI");
            Ui::Embedded
        }
        #[cfg(not(feature = "embed-ui"))]
        {
            let exe = std::env::current_exe().unwrap_or_default();
            let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("../client/dist");
            for dir in [exe.with_file_name("public"), checkout] {
                if dir.is_dir() {
                    crate::log!("Serving static files from {}", dir.display());
                    return Ui::Dir(dir);
                }
            }
            // Else a browser gets a bare 404 and nobody knows why.
            crate::log!("No UI found: set PUBLIC_PATH to the UI files. Only the API is served.");
            Ui::None
        }
    }

    fn index(&self) -> Option<String> {
        match self {
            // Read every time: the directory may be rebuilt while we run.
            Ui::Dir(d) => std::fs::read_to_string(d.join("index.html")).ok(),
            #[cfg(feature = "embed-ui")]
            Ui::Embedded => EMBEDDED
                .get_file("index.html")?
                .contents_utf8()
                .map(Into::into),
            #[cfg(not(feature = "embed-ui"))]
            Ui::None => None,
        }
    }

    async fn file(&self, req: Request) -> Option<Response> {
        match self {
            Ui::Dir(d) => {
                let files = ServeDir::new(d).append_index_html_on_directories(false);
                let Ok(res) = files.oneshot(req).await;
                (res.status() != StatusCode::NOT_FOUND).then(|| res.map(Body::new))
            }
            #[cfg(feature = "embed-ui")]
            Ui::Embedded => {
                let path = req.uri().path().trim_start_matches('/');
                let file = EMBEDDED.get_file(path)?;
                let kind = mime_guess::from_path(path).first_or_octet_stream();
                Some(([(header::CONTENT_TYPE, kind.to_string())], file.contents()).into_response())
            }
            #[cfg(not(feature = "embed-ui"))]
            Ui::None => None,
        }
    }
}

/// A file of the UI, or its index: the UI has routes of its own.
pub async fn serve(State(app): State<Arc<App>>, req: Request) -> Response {
    if !matches!(*req.method(), Method::GET | Method::HEAD) {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    if !matches!(req.uri().path(), "/" | "/index.html")
        && let Some(res) = app.ui.file(req).await
    {
        return res;
    }
    let Some(index) = app.ui.index() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let headers = [
        (header::CONTENT_TYPE, "text/html; charset=utf-8"),
        (header::CACHE_CONTROL, "no-cache"),
    ];
    (headers, with_base(&index, &app.cfg.base_path)).into_response()
}

/// Sets the address the UI resolves everything against, so one build works
/// under any prefix.
fn with_base(index: &str, base: &str) -> String {
    let tag = format!("<base href=\"{base}/\"");
    if let Some(start) = index.find("<base ")
        && let Some(len) = index[start..].find('>')
    {
        return format!("{}{tag}{}", &index[..start], &index[start + len..]);
    }
    index.replacen("<head>", &format!("<head>\n    {tag} />"), 1)
}

#[cfg(test)]
mod tests {
    use super::with_base;

    #[test]
    fn base_address() {
        assert_eq!(
            with_base(r#"<head><base href="/" /></head>"#, "/n"),
            r#"<head><base href="/n/"></head>"#
        );
        assert_eq!(
            with_base("<head></head>", ""),
            "<head>\n    <base href=\"/\" /></head>"
        );
        assert_eq!(with_base("plain", ""), "plain");
    }
}
