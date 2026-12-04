//! musiclib: a web UI over a FLAC reference library.

mod auth;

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
}

impl AppState {
    pub fn new(secret_key: &str, admin_password: &str) -> Self {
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
    let protected =
        Router::new()
            .route("/", get(home))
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

#[derive(Template)]
#[template(path = "home.html")]
struct HomePage;

async fn home() -> Response {
    page(HomePage)
}

/// Renders a template into an HTML response.
fn page(template: impl Template) -> Response {
    match template.render() {
        Ok(html) => Html(html).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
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

    let listener = tokio::net::TcpListener::bind(LISTEN)
        .await
        .with_context(|| format!("bind {LISTEN}"))?;
    println!("listening on http://{LISTEN}");
    // TODO: shut down gracefully on SIGTERM, so `docker stop` does not have to
    // wait for SIGKILL (Docker step).
    axum::serve(listener, app(AppState::new(&secret_key, &admin_password)))
        .await
        .context("serve HTTP")?;
    Ok(())
}
