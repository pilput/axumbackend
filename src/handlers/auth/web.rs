//! Browser sessions (`/api/auth/web/*`, axum-only).
//!
//! The refresh token travels only in an `HttpOnly` cookie, so page scripts
//! never see it. The JSON endpoints (`/api/auth/login`, `/refresh`, `/logout`)
//! stay for native clients and never read this cookie; these endpoints never
//! return a refresh token in a body. Keep it that way: a route that takes the
//! cookie and answers with the token would hand it to any injected script.
//!
//! Every route sits behind `middleware::require_web_origin` (CSRF).

use super::{login_error, refresh_error};
use crate::config::{FrontendConfig, JwtConfig};
use crate::dto::auth::{LoginRequest, OAuthExchangeRequest};
use crate::http::client_ip::RequestClient;
use crate::http::error::AppError;
use crate::http::extract::VBind;
use crate::http::response::ApiResponse;
use crate::infra::database::DbPool;
use crate::models::auth::WebSessionResponse;
use crate::services::{
    self,
    auth::{AuthError, AuthTokenResponse},
};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, HeaderValue, header},
    response::{IntoResponse, Response},
};

/// `__Host-` makes browsers insist on `Secure`, `Path=/` and no `Domain`, so
/// other pilput.net subdomains can neither read nor overwrite the cookie.
const SECURE_COOKIE: &str = "__Host-refresh_token";
/// Plain-http local development only: `__Host-` requires `Secure`.
const INSECURE_COOKIE: &str = "refresh_token";

/// Secure unless the frontend is explicitly served over plain http.
fn use_secure_cookie() -> bool {
    FrontendConfig::try_get().is_none_or(|cfg| !cfg.url.starts_with("http://"))
}

fn refresh_cookie(token: &str, max_age_secs: u64, secure: bool) -> String {
    let (name, secure_flag) = if secure {
        (SECURE_COOKIE, "; Secure")
    } else {
        (INSECURE_COOKIE, "")
    };
    format!(
        "{name}={token}; Path=/; Max-Age={max_age_secs}; HttpOnly; SameSite=Strict{secure_flag}"
    )
}

fn read_refresh_cookie(headers: &HeaderMap, secure: bool) -> Option<String> {
    let name = if secure {
        SECURE_COOKIE
    } else {
        INSECURE_COOKIE
    };
    super::oauth::cookie_value(headers, name).filter(|token| !token.is_empty())
}

fn with_cookie(mut response: Response, cookie: &str) -> Response {
    let headers = response.headers_mut();
    if let Ok(mut value) = HeaderValue::from_str(cookie) {
        value.set_sensitive(true);
        headers.append(header::SET_COOKIE, value);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn clear_cookie(response: Response, secure: bool) -> Response {
    with_cookie(response, &refresh_cookie("", 0, secure))
}

/// Moves the refresh token into the cookie; the body keeps the rest. The
/// cookie slides with the session. It can outlive the absolute session cap,
/// which the server enforces on refresh.
fn session_response(
    message: &'static str,
    tokens: AuthTokenResponse,
    max_age_secs: u64,
    secure: bool,
) -> Response {
    let cookie = refresh_cookie(&tokens.refresh_token, max_age_secs, secure);
    let body = WebSessionResponse {
        access_token: tokens.access_token,
        user: tokens.user,
    };
    with_cookie(
        Json(ApiResponse::success_with_message(message, body)).into_response(),
        &cookie,
    )
}

fn start_session(message: &'static str, tokens: AuthTokenResponse) -> Response {
    let max_age = JwtConfig::get().refresh_token_expiry.as_secs();
    session_response(message, tokens, max_age, use_secure_cookie())
}

/// `POST /api/auth/web/login`
pub async fn login(
    State(pool): State<DbPool>,
    RequestClient(client): RequestClient,
    VBind(req): VBind<LoginRequest>,
) -> Result<Response, AppError> {
    let tokens = services::auth::login(&pool, &req.identifier, &req.password, client)
        .await
        .map_err(login_error)?;
    Ok(start_session("Login successful", tokens))
}

/// `POST /api/auth/web/refresh`: takes no body. A dead session also clears the
/// cookie; any other failure (e.g. the database) keeps it for a retry.
pub async fn refresh(
    State(pool): State<DbPool>,
    RequestClient(client): RequestClient,
    headers: HeaderMap,
) -> Response {
    let secure = use_secure_cookie();
    let Some(token) = read_refresh_cookie(&headers, secure) else {
        return refresh_error(AuthError::InvalidToken).into_response();
    };
    match services::auth::refresh_token(&pool, &token, client).await {
        Ok(tokens) => start_session("Token refreshed successfully", tokens),
        Err(err) => {
            let dead = matches!(err, AuthError::InvalidToken | AuthError::TokenExpired);
            let response = refresh_error(err).into_response();
            if dead {
                clear_cookie(response, secure)
            } else {
                response
            }
        }
    }
}

/// `POST /api/auth/web/logout`: the cookie is the credential, so logging out
/// works after the access token has expired. Always clears the cookie.
pub async fn logout(
    State(pool): State<DbPool>,
    RequestClient(client): RequestClient,
    headers: HeaderMap,
) -> Response {
    let secure = use_secure_cookie();
    if let Some(token) = read_refresh_cookie(&headers, secure)
        && let Err(err) = services::auth::logout_by_refresh_token(&pool, &token, client).await
    {
        tracing::error!(?err, "web logout: failed to revoke the session");
    }
    clear_cookie(
        Json(ApiResponse::<()>::message("Logout successful")).into_response(),
        secure,
    )
}

/// `POST /api/auth/web/oauth/exchange`: the only way to redeem a GitHub login
/// code. Those codes land in a frontend URL, which an injected script can
/// read, so they must never be exchangeable for a refresh token in a body.
pub async fn exchange_oauth_code(
    VBind(req): VBind<OAuthExchangeRequest>,
) -> Result<Response, AppError> {
    let tokens = services::auth::exchange_oauth_code(&req.code)
        .await
        .map_err(|err| match err {
            AuthError::InvalidToken => {
                AppError::Unauthorized("Invalid or expired OAuth code".to_string())
            }
            other => super::internal_auth_error("Failed to exchange OAuth code", other),
        })?;
    Ok(start_session("OAuth code exchanged successfully", tokens))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::auth::UserBrief;

    #[test]
    fn secure_cookie_is_host_only_httponly_and_strict() {
        assert_eq!(
            refresh_cookie("pl_abc", 60, true),
            "__Host-refresh_token=pl_abc; Path=/; Max-Age=60; HttpOnly; SameSite=Strict; Secure"
        );
        assert_eq!(
            refresh_cookie("pl_abc", 60, false),
            "refresh_token=pl_abc; Path=/; Max-Age=60; HttpOnly; SameSite=Strict"
        );
    }

    #[test]
    fn reads_the_cookie_from_any_cookie_header() {
        let mut headers = HeaderMap::new();
        // HTTP/2 clients may split cookies over several headers.
        headers.append(header::COOKIE, HeaderValue::from_static("a=1; b=2"));
        headers.append(
            header::COOKIE,
            HeaderValue::from_static("refresh_token=legacy; __Host-refresh_token=pl_abc"),
        );
        assert_eq!(
            read_refresh_cookie(&headers, true).as_deref(),
            Some("pl_abc")
        );
        assert_eq!(read_refresh_cookie(&HeaderMap::new(), true), None);

        let mut empty = HeaderMap::new();
        empty.insert(
            header::COOKIE,
            HeaderValue::from_static("__Host-refresh_token="),
        );
        assert_eq!(read_refresh_cookie(&empty, true), None);
    }

    #[tokio::test]
    async fn refresh_token_is_in_the_cookie_and_never_in_the_body() {
        let response = session_response(
            "Login successful",
            AuthTokenResponse {
                access_token: "access-123".into(),
                refresh_token: "pl_secret".into(),
                user: UserBrief {
                    id: uuid::Uuid::nil(),
                    email: "user@example.com".into(),
                    username: None,
                },
            },
            60,
            true,
        );
        assert!(
            response.headers()[header::SET_COOKIE]
                .to_str()
                .unwrap()
                .starts_with("__Host-refresh_token=pl_secret;")
        );
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");

        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(!text.contains("pl_secret"), "{text}");
        assert!(!text.contains("refresh_token"), "{text}");
        assert!(text.contains("access-123"), "{text}");
    }
}
