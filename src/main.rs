//! musiclib: a web UI over a FLAC reference library.

mod auth;
mod browse;
mod db;
mod edit;
mod fields;
mod journal;
mod layout;
mod moves;
mod problems;
mod scan;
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
    /// The running or last library scan, for the scan page.
    scan: scan::Progress,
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
            scan: scan::Progress::default(),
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
        .route("/history", get(journal::history))
        .route("/history/{id}/undo", post(journal::undo))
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
        eprintln!("error: {:#}", self.0);
        (StatusCode::INTERNAL_SERVER_ERROR, "Internal error").into_response()
    }
}

// ==============================================================================
// Startup
// ==============================================================================

#[tokio::main]
async fn main() -> anyhow::Result<()> {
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
    println!("listening on http://{LISTEN}");
    // TODO: shut down gracefully on SIGTERM, so `docker stop` does not have to
    // wait for SIGKILL (Docker step).
    let state = AppState::new(&secret_key, &admin_password, db, library_dir);
    axum::serve(listener, app(state))
        .await
        .context("serve HTTP")?;
    Ok(())
}

// ==============================================================================
// Test helpers shared by the handler tests
// ==============================================================================

#[cfg(test)]
pub mod test_support {
    use std::path::PathBuf;

    use axum::body::Body;
    use axum::http::Request;
    use axum::response::{IntoResponse, Response};
    use axum_extra::extract::cookie::{Cookie, SignedCookieJar};
    use rusqlite::Connection;
    use tower::ServiceExt;

    use crate::{AppState, app, auth, db};

    pub const SECRET: &str = "0123456789abcdef0123456789abcdef";
    pub const PASSWORD: &str = "hunter2hunter2";

    /// State over an empty in-memory index and the fixture library.
    pub fn state(password: &str) -> AppState {
        let db = db::init(Connection::open_in_memory().expect("in-memory DB opens"))
            .expect("schema applies to an empty DB");
        AppState::new(SECRET, password, db, fixture_library())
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
}
