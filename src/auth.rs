//! Single-admin login with a signed, self-expiring cookie.
//!
//! The cookie holds nothing but its own expiry time, signed with
//! `AppState::cookie_key`. There is no session store: a valid signature plus a
//! future expiry *is* a login. The trade-off is that the server cannot revoke a
//! single cookie; logging out only clears the current browser's copy. Changing
//! ADMIN_PASSWORD changes the key and so revokes every cookie at once.

use std::time::{SystemTime, UNIX_EPOCH};

use askama::Template;
use axum::extract::{Form, Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use axum_extra::extract::cookie::{Cookie, SameSite, SignedCookieJar};
use cookie::time::Duration;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::{AppState, page};

pub const COOKIE: &str = "session";
const LIFETIME: Duration = Duration::days(30);

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is after 1970")
        .as_secs()
}

// ==============================================================================
// Gate for protected routes
// ==============================================================================

/// Lets the request through only with a correctly signed, unexpired cookie.
///
/// A tampered cookie fails the signature check inside `SignedCookieJar::get`
/// and is treated exactly like a missing one.
pub async fn require_login(jar: SignedCookieJar, request: Request, next: Next) -> Response {
    let logged_in = jar
        .get(COOKIE)
        .and_then(|cookie| cookie.value().parse::<u64>().ok())
        .is_some_and(|expires| expires > now());
    if logged_in {
        next.run(request).await
    } else if request.headers().contains_key("hx-request") {
        // fetch() would follow a 303 silently and htmx would swap the login
        // page into a fragment; HX-Redirect makes it load the page instead.
        (StatusCode::UNAUTHORIZED, [("hx-redirect", "/login")]).into_response()
    } else {
        Redirect::to("/login").into_response()
    }
}

// ==============================================================================
// Login and logout
// ==============================================================================

#[derive(Template)]
#[template(path = "login.html")]
struct LoginPage {
    wrong_password: bool,
}

pub async fn login_form() -> Response {
    page(LoginPage {
        wrong_password: false,
    })
}

#[derive(Deserialize)]
pub struct LoginForm {
    password: String,
}

pub async fn login(
    State(state): State<AppState>,
    jar: SignedCookieJar,
    Form(form): Form<LoginForm>,
) -> Response {
    // Compare digests rather than the strings themselves, so the time the
    // comparison takes says nothing about how much of the password was right.
    if Sha256::digest(&form.password) != Sha256::digest(&state.admin_password) {
        // TODO: throttle failed logins if the app is ever reachable beyond the LAN.
        tracing::warn!("failed login");
        let page = page(LoginPage {
            wrong_password: true,
        });
        return (StatusCode::UNAUTHORIZED, page).into_response();
    }

    let expires = now() + LIFETIME.whole_seconds().unsigned_abs();
    // No `Secure` flag: the app itself serves plain HTTP on the LAN.
    let cookie = Cookie::build((COOKIE, expires.to_string()))
        .path("/")
        .http_only(true)
        .same_site(SameSite::Strict)
        .max_age(LIFETIME);
    tracing::info!("login");
    (jar.add(cookie), Redirect::to("/")).into_response()
}

pub async fn logout(jar: SignedCookieJar) -> Response {
    let jar = jar.remove(Cookie::build(COOKIE).path("/"));
    (jar, Redirect::to("/login")).into_response()
}

// ==============================================================================
// Tests
// ==============================================================================

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, header};
    use http_body_util::BodyExt;

    use super::*;
    use crate::test_support::{PASSWORD, cookie_pair, forged_cookie, login_cookie, send, state};

    fn get(uri: &str, cookie: Option<&str>) -> Request<Body> {
        let mut request = Request::get(uri);
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        request.body(Body::empty()).expect("request is well-formed")
    }

    fn post_login(password: &str) -> Request<Body> {
        Request::post("/login")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(format!("password={password}")))
            .expect("request is well-formed")
    }

    /// The full `Set-Cookie` header of a response.
    fn set_cookie(response: &Response) -> &str {
        response.headers()[header::SET_COOKIE]
            .to_str()
            .expect("header is ASCII")
    }

    fn redirects_to(response: &Response, target: &str) -> bool {
        response.status() == StatusCode::SEE_OTHER && response.headers()[header::LOCATION] == target
    }

    #[tokio::test]
    async fn no_cookie_redirects_to_login() {
        let state = state(PASSWORD);
        assert!(redirects_to(&send(&state, get("/", None)).await, "/login"));
    }

    #[tokio::test]
    async fn htmx_requests_get_hx_redirect() {
        let state = state(PASSWORD);
        let request = Request::get("/")
            .header("hx-request", "true")
            .body(Body::empty())
            .expect("request is well-formed");
        let response = send(&state, request).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(response.headers()["hx-redirect"], "/login");
    }

    #[tokio::test]
    async fn wrong_password_shows_the_form_again() {
        let state = state(PASSWORD);
        let response = send(&state, post_login("nope")).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(!response.headers().contains_key(header::SET_COOKIE));
        let body = response
            .into_body()
            .collect()
            .await
            .expect("body is in memory")
            .to_bytes();
        assert!(String::from_utf8_lossy(&body).contains("Wrong password"));
    }

    #[tokio::test]
    async fn right_password_logs_in_for_30_days() {
        let state = state(PASSWORD);
        let response = send(&state, post_login(PASSWORD)).await;
        assert!(redirects_to(&response, "/"));
        let header = set_cookie(&response);
        for attribute in ["HttpOnly", "SameSite=Strict", "Path=/", "Max-Age=2592000"] {
            assert!(
                header.contains(attribute),
                "{attribute} missing from {header}"
            );
        }

        let cookie = cookie_pair(&response);
        assert_eq!(
            send(&state, get("/", Some(&cookie))).await.status(),
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn tampered_cookie_is_rejected() {
        let state = state(PASSWORD);
        // Appending a digit pushes the expiry far into the future, but breaks
        // the signature.
        let cookie = format!("{}9", login_cookie(&state));
        assert!(redirects_to(
            &send(&state, get("/", Some(&cookie))).await,
            "/login"
        ));
    }

    #[tokio::test]
    async fn expired_cookie_is_rejected() {
        let state = state(PASSWORD);
        let fresh = login_cookie(&state);
        assert_eq!(
            send(&state, get("/", Some(&fresh))).await.status(),
            StatusCode::OK
        );
        let expired = forged_cookie(&state, now() - 1);
        assert!(redirects_to(
            &send(&state, get("/", Some(&expired))).await,
            "/login"
        ));
    }

    #[tokio::test]
    async fn password_change_revokes_cookies() {
        let cookie = login_cookie(&state(PASSWORD));
        let new = state("a new password");
        assert!(redirects_to(
            &send(&new, get("/", Some(&cookie))).await,
            "/login"
        ));
    }

    #[tokio::test]
    async fn logout_clears_the_cookie() {
        // The jar only emits a removal for a cookie the request carried.
        let state = state(PASSWORD);
        let request = Request::post("/logout")
            .header(header::COOKIE, login_cookie(&state))
            .body(Body::empty())
            .expect("request is well-formed");
        let response = send(&state, request).await;
        assert!(redirects_to(&response, "/login"));
        assert!(set_cookie(&response).contains("Max-Age=0"));
    }

    #[tokio::test]
    async fn static_files_need_no_login() {
        // A missing file answers 404, not a redirect: /static is outside the gate.
        let state = state(PASSWORD);
        let response = send(&state, get("/static/missing.css", None)).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn browser_pages_need_a_login() {
        let state = state(PASSWORD);
        for uri in ["/artist?name=x", "/albums/1", "/albums/1/cover"] {
            assert!(
                redirects_to(&send(&state, get(uri, None)).await, "/login"),
                "{uri}"
            );
        }
    }
}
