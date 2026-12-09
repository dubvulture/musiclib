//! musiclib: a web UI over a FLAC reference library.

mod auth;
mod browse;
mod cleanup;
mod covers;
mod db;
mod edit;
mod fields;
mod journal;
mod layout;
mod mirror;
mod moves;
mod nav;
mod problems;
mod scan;
mod sync;
mod targets;
mod write;

use std::path::PathBuf;

use anyhow::{Context, bail};
use askama::Template;
use axum::extract::FromRef;
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Router, middleware};
use axum_extra::extract::cookie::Key;
use sha2::{Digest, Sha512};
use tower_http::services::ServeDir;

const LISTEN: &str = "0.0.0.0:8080";

// ==============================================================================
// Shared state
// ==============================================================================

#[derive(Clone)]
pub struct AppState {
    /// The single admin's password, from `ADMIN_PASSWORD`.
    admin_password: String,
    /// Signs the login cookie.
    cookie_key: Key,
    db: db::Db,
    /// Root of the FLAC library; index paths are relative to it.
    library_dir: PathBuf,
    /// The folder holding one folder per mirror target, from `MIRRORS_DIR`.
    mirrors_dir: PathBuf,
    /// The running or last library scan, for the scan page.
    scan: scan::Progress,
    /// The running or last mirror sync, for the sync page.
    sync: sync::Progress,
    /// How many files a sync encodes at once, from `WORKERS`.
    workers: usize,
    /// Whether the index has problems, for the sidebar.
    problems_seen: nav::ProblemsSeen,
    /// Whether a mirror needs a sync, for the sidebar.
    mirrors_seen: nav::MirrorsSeen,
    /// How many syncs have ended: a mirror's status may change with each.
    syncs_finished: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl AppState {
    pub fn new(secret_key: &str, admin_password: &str, db: db::Db, library_dir: PathBuf) -> Self {
        // The key covers the password too, so changing ADMIN_PASSWORD
        // invalidates every login cookie already issued: "log out everywhere"
        // without a session store. The NUL separator keeps ("ab", "c") and
        // ("a", "bc") apart, and SHA-512 gives the 64 bytes `Key` needs.
        let digest = Sha512::new()
            .chain_update(secret_key)
            .chain_update([0])
            .chain_update(admin_password)
            .finalize();
        Self {
            admin_password: admin_password.to_owned(),
            cookie_key: Key::from(&digest),
            db,
            library_dir,
            mirrors_dir: PathBuf::from("/mirrors"),
            scan: scan::Progress::default(),
            sync: sync::Progress::default(),
            // One core left for the app and the NAS.
            workers: std::thread::available_parallelism()
                .map_or(1, |cores| cores.get().saturating_sub(1).max(1)),
            problems_seen: nav::ProblemsSeen::default(),
            mirrors_seen: nav::MirrorsSeen::default(),
            syncs_finished: Default::default(),
        }
    }
}

// Lets `SignedCookieJar` find the key in the state.
impl FromRef<AppState> for Key {
    fn from_ref(state: &AppState) -> Key {
        state.cookie_key.clone()
    }
}

// ==============================================================================
// Routes
// ==============================================================================

pub fn app(state: AppState) -> Router {
    // Everything except login, logout and static files needs a valid login.
    let protected = Router::new()
        .route("/", get(browse::home))
        .route("/artist", get(browse::artist))
        .route("/albums/{id}", get(browse::album))
        .route("/albums/{id}/cover", get(browse::cover))
        .route("/scan", get(scan::status).post(scan::rescan))
        .route("/problems", get(problems::view))
        .route("/edit", get(edit::form))
        .route("/edit/preview", post(edit::preview))
        .route("/edit/write", post(edit::write))
        .route("/moves", get(moves::preview))
        .route("/moves/run", post(moves::run))
        .route("/covers", get(covers::preview))
        .route("/covers/run", post(covers::run))
        .route("/covers/image", get(covers::image))
        .route("/cleanup", get(cleanup::view))
        .route("/cleanup/preview", post(cleanup::preview))
        .route("/cleanup/run", post(cleanup::run))
        .route("/history", get(journal::history))
        .route("/history/{id}/undo", post(journal::undo))
        .route("/targets", get(targets::view))
        .route("/targets/new", post(targets::create))
        .route("/targets/save", post(targets::update))
        .route("/targets/sync", get(sync::preview).post(sync::start))
        .route("/sync", get(sync::status))
        .route("/nav/problems", get(nav::problems))
        .route("/nav/mirrors", get(nav::mirrors))
        .route("/nav/scan", get(nav::scan))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_login,
        ));

    Router::new()
        .merge(protected)
        .route("/login", get(auth::login_form).post(auth::login))
        .route("/logout", post(auth::logout))
        .nest_service("/static", ServeDir::new("static"))
        .with_state(state)
}

/// Renders a template into an HTML response.
fn page(template: impl Template) -> Response {
    match template.render() {
        Ok(html) => Html(html).into_response(),
        Err(err) => AppError::from(err).into_response(),
    }
}

/// A message page, with an Undo button when it reports a write.
#[derive(Template)]
#[template(path = "notice.html")]
struct Notice {
    title: &'static str,
    lines: Vec<String>,
    /// A batch to offer to undo.
    undo: Option<i64>,
    /// (href, text) of each link under the message.
    links: Vec<(String, String)>,
}

/// A message with a link home, answered with `status`.
fn notice(status: StatusCode, title: &'static str, lines: Vec<String>) -> Response {
    let links = vec![("/".to_owned(), "Artists".to_owned())];
    let notice = Notice {
        title,
        lines,
        undo: None,
        links,
    };
    (status, page(notice)).into_response()
}

/// `n` and `noun`, plural unless `n` is 1: "1 file", "2 files".
fn count(n: usize, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}

/// Any handler failure: logged with its full context, answered with a 500.
pub struct AppError(anyhow::Error);

impl<E: Into<anyhow::Error>> From<E> for AppError {
    fn from(err: E) -> Self {
        Self(err.into())
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        tracing::error!("{:#}", self.0);
        (StatusCode::INTERNAL_SERVER_ERROR, "Internal error").into_response()
    }
}

// ==============================================================================
// Startup
// ==============================================================================

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Logs go to stderr, where Docker collects them. RUST_LOG picks what is
    // logged, as in `RUST_LOG=debug`; by default, the app's own events at
    // info and above. Colour only on a terminal, so `docker logs` stays plain.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "musiclib=info".into()),
        )
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stderr()))
        .with_writer(std::io::stderr)
        .init();

    let admin_password =
        std::env::var("ADMIN_PASSWORD").context("read ADMIN_PASSWORD from the environment")?;
    let secret_key = std::env::var("SECRET_KEY").context("read SECRET_KEY from the environment")?;
    if admin_password.is_empty() {
        bail!("ADMIN_PASSWORD is empty");
    }
    if secret_key.len() < 32 {
        bail!("SECRET_KEY must be at least 32 characters, e.g. from `openssl rand -hex 32`");
    }

    // The defaults are the container's volume mounts.
    let env_path = |name, default: &str| {
        PathBuf::from(std::env::var(name).unwrap_or_else(|_| default.to_owned()))
    };
    let library_dir = env_path("LIBRARY_DIR", "/library");
    let data_dir = env_path("DATA_DIR", "/data");
    if !library_dir.is_dir() {
        bail!("LIBRARY_DIR {} is not a directory", library_dir.display());
    }
    let db = db::open(&data_dir.join("index.db"))?;

    let listener = tokio::net::TcpListener::bind(LISTEN)
        .await
        .with_context(|| format!("bind {LISTEN}"))?;
    // On SIGTERM, which `docker stop` sends, stop taking requests and finish
    // the ones under way, so no write is cut short. A running scan finishes
    // too, unless the process is killed first, which is also safe: a scan
    // commits only at its end.
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("listen for SIGTERM")?;
    let stop = async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    };
    let mut state = AppState::new(&secret_key, &admin_password, db, library_dir);
    // Optional: without it, the mirrors page says the folder cannot be listed.
    state.mirrors_dir = env_path("MIRRORS_DIR", "/mirrors");
    if let Ok(workers) = std::env::var("WORKERS") {
        state.workers = (workers.parse::<usize>().ok())
            .filter(|&workers| workers > 0)
            .with_context(|| format!("WORKERS {workers:?} is not a positive number"))?;
    }
    tracing::info!(
        library = %state.library_dir.display(),
        mirrors = %state.mirrors_dir.display(),
        data = %data_dir.display(),
        workers = state.workers,
        "listening on http://{LISTEN}",
    );
    axum::serve(listener, app(state))
        .with_graceful_shutdown(stop)
        .await
        .context("serve HTTP")?;
    tracing::info!("stopped");
    Ok(())
}

// ==============================================================================
// Test helpers shared by the handler tests
// ==============================================================================

#[cfg(test)]
pub mod test_support {
    use std::path::{Path, PathBuf};

    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use axum::response::{IntoResponse, Response};
    use axum_extra::extract::cookie::{Cookie, SignedCookieJar};
    use http_body_util::BodyExt;
    use rusqlite::Connection;
    use tower::ServiceExt;

    use crate::{AppState, app, auth, db};

    pub const SECRET: &str = "0123456789abcdef0123456789abcdef";
    pub const PASSWORD: &str = "hunter2hunter2";

    /// State over an empty in-memory index and the fixture library.
    pub fn state(password: &str) -> AppState {
        AppState::new(SECRET, password, empty_index(), fixture_library())
    }

    /// A tiny library tree with a few `folder.jpg` files, checked into git.
    fn fixture_library() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/fixtures/library")
    }

    pub async fn send(state: &AppState, request: Request<Body>) -> Response {
        app(state.clone())
            .oneshot(request)
            .await
            .expect("router is infallible")
    }

    /// The `name=value` part of a response's `Set-Cookie` header, as a browser
    /// sends it back.
    pub fn cookie_pair(response: &Response) -> String {
        let header = response.headers()[axum::http::header::SET_COOKIE]
            .to_str()
            .expect("header is ASCII");
        header
            .split(';')
            .next()
            .expect("split yields one item")
            .to_owned()
    }

    /// A login cookie signed with `state`'s key but carrying any expiry.
    pub fn forged_cookie(state: &AppState, expires: u64) -> String {
        let jar = SignedCookieJar::new(state.cookie_key.clone())
            .add(Cookie::new(auth::COOKIE, expires.to_string()));
        cookie_pair(&jar.into_response())
    }

    /// A login cookie valid for a minute.
    pub fn login_cookie(state: &AppState) -> String {
        forged_cookie(state, auth::now() + 60)
    }

    /// A fresh, empty folder under target/, as tests write nowhere else.
    pub fn scratch(module: &str, test: &str) -> PathBuf {
        let folder = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target/tmp")
            .join(module)
            .join(test);
        if folder.exists() {
            std::fs::remove_dir_all(&folder).expect("old test folder is removable");
        }
        std::fs::create_dir_all(&folder).expect("target/ is writable");
        folder
    }

    pub fn empty_index() -> db::Db {
        db::init(Connection::open_in_memory().expect("in-memory DB opens"))
            .expect("schema applies to an empty DB")
    }

    /// Copies the tree at `from` to `to`.
    pub fn copy_tree(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).expect("target/ is writable");
        for entry in std::fs::read_dir(from).expect("test data is readable") {
            let entry = entry.expect("entry is readable");
            let target = to.join(entry.file_name());
            if entry.file_type().expect("type is readable").is_dir() {
                copy_tree(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), target).expect("file copies");
            }
        }
    }

    /// Every file under `folder` but NAS litter, as sorted relative paths.
    pub fn tree(folder: &Path) -> Vec<String> {
        fn walk(root: &Path, folder: &Path, files: &mut Vec<String>) {
            for entry in std::fs::read_dir(folder).expect("folder is readable") {
                let entry = entry.expect("entry is readable");
                if crate::scan::is_litter(&entry.file_name()) {
                    continue;
                }
                if entry.file_type().expect("type is readable").is_dir() {
                    walk(root, &entry.path(), files);
                } else {
                    let path = entry.path();
                    let relative = path.strip_prefix(root).expect("under the root");
                    files.push(relative.to_string_lossy().into_owned());
                }
            }
        }
        let mut files = Vec::new();
        walk(folder, folder, &mut files);
        files.sort();
        files
    }

    /// Sends a logged-in request with a form body; returns the status and body.
    pub async fn request(
        state: &AppState,
        method: &str,
        uri: &str,
        form: &str,
    ) -> (StatusCode, String) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::COOKIE, login_cookie(state))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(form.to_owned()))
            .expect("request is well-formed");
        let response = send(state, request).await;
        let status = response.status();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("body is in memory");
        (
            status,
            String::from_utf8_lossy(&body.to_bytes()).into_owned(),
        )
    }

    /// Percent-encodes a form or query value.
    pub fn encode(text: &str) -> String {
        (text.bytes())
            .map(|byte| match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    (byte as char).to_string()
                }
                _ => format!("%{byte:02X}"),
            })
            .collect()
    }

    /// The run form a preview page holds, as a form body: its `file` inputs,
    /// with the page's character references decoded and the values encoded.
    pub fn run_form(page: &str) -> String {
        let mut fields = Vec::new();
        for part in page.split(r#"name="file" value=""#).skip(1) {
            let html = &part[..part.find('"').expect("value is quoted")];
            let mut value = String::new();
            let mut rest = html;
            while let Some(at) = rest.find("&#") {
                value.push_str(&rest[..at]);
                let end = rest[at..].find(';').expect("reference ends") + at;
                let code = rest[at + 2..end].parse().expect("decimal reference");
                value.push(char::from_u32(code).expect("valid character"));
                rest = &rest[end + 1..];
            }
            value.push_str(rest);
            fields.push(format!("file={}", encode(&value)));
        }
        fields.join("&")
    }
}
