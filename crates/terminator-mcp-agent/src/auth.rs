//! Bearer-token authentication shared by the HTTP and SSE transports.
//!
//! When no token is configured the transports keep their existing
//! unauthenticated behaviour (local use). When a token is configured every
//! request must carry a matching `Authorization: Bearer <token>` header;
//! anything else is rejected with 401 before it can reach MCP tools.

use axum::{
    body::Body,
    extract::State,
    http::{Request, StatusCode},
    middleware::Next,
    response::IntoResponse,
    Json, Router,
};

/// Constant-time byte comparison so token checks do not leak how many
/// leading bytes matched through response timing.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Decide whether a request may proceed.
///
/// - No configured token: allowed (existing unauthenticated local default).
/// - Configured token: only an exact `Bearer <token>` header is allowed.
///   A configured empty token never matches (fail closed).
pub fn bearer_token_valid(configured: Option<&str>, authorization: Option<&str>) -> bool {
    let Some(expected) = configured else {
        return true;
    };
    if expected.is_empty() {
        return false;
    }
    let Some(provided) = authorization.and_then(|value| value.strip_prefix("Bearer ")) else {
        return false;
    };
    constant_time_eq(expected.as_bytes(), provided.as_bytes())
}

/// Axum middleware enforcing [`bearer_token_valid`] for a configured token.
pub async fn auth_middleware(
    State(auth_token): State<Option<String>>,
    req: Request<Body>,
    next: Next,
) -> impl IntoResponse {
    let authorization = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());

    if bearer_token_valid(auth_token.as_deref(), authorization) {
        return next.run(req).await;
    }

    tracing::debug!("Authentication failed - invalid or missing Bearer token");
    let body = serde_json::json!({
        "error": {
            "code": -32001,
            "message": "Unauthorized - invalid or missing Bearer token"
        }
    });
    (StatusCode::UNAUTHORIZED, Json(body)).into_response()
}

/// Wrap a router so every route requires the configured Bearer token.
/// With no token configured the router behaves exactly as before.
pub fn with_auth(router: Router, auth_token: Option<String>) -> Router {
    router.layer(axum::middleware::from_fn_with_state(
        auth_token,
        auth_middleware,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::{get, post};

    #[test]
    fn no_configured_token_allows_requests() {
        assert!(bearer_token_valid(None, None));
        assert!(bearer_token_valid(None, Some("Bearer anything")));
    }

    #[test]
    fn configured_token_requires_exact_bearer_match() {
        assert!(bearer_token_valid(Some("secret"), Some("Bearer secret")));
        assert!(!bearer_token_valid(Some("secret"), None));
        assert!(!bearer_token_valid(Some("secret"), Some("Bearer wrong")));
        assert!(!bearer_token_valid(Some("secret"), Some("secret")));
        assert!(!bearer_token_valid(Some("secret"), Some("Bearer secret ")));
        assert!(!bearer_token_valid(Some(""), Some("Bearer ")));
    }

    async fn spawn_protected(auth_token: Option<String>) -> String {
        let app = with_auth(
            Router::new()
                .route("/sse", get(|| async { "sse" }))
                .route("/message", post(|| async { "message" })),
            auth_token,
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        addr.to_string()
    }

    /// Minimal HTTP/1.1 request returning the response status code.
    async fn request_status(addr: &str, method: &str, path: &str, token: Option<&str>) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let auth = token
            .map(|token| format!("Authorization: Bearer {token}\r\n"))
            .unwrap_or_default();
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{auth}Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or(0)
    }

    #[tokio::test]
    async fn sse_routes_reject_missing_and_wrong_tokens() {
        let addr = spawn_protected(Some("secret".to_string())).await;
        assert_eq!(request_status(&addr, "GET", "/sse", None).await, 401);
        assert_eq!(request_status(&addr, "POST", "/message", None).await, 401);
        assert_eq!(
            request_status(&addr, "GET", "/sse", Some("wrong")).await,
            401
        );
    }

    #[tokio::test]
    async fn sse_routes_accept_correct_token() {
        let addr = spawn_protected(Some("secret".to_string())).await;
        assert_eq!(
            request_status(&addr, "GET", "/sse", Some("secret")).await,
            200
        );
        assert_eq!(
            request_status(&addr, "POST", "/message", Some("secret")).await,
            200
        );
    }

    #[tokio::test]
    async fn no_token_configured_preserves_unauthenticated_access() {
        let addr = spawn_protected(None).await;
        assert_eq!(request_status(&addr, "GET", "/sse", None).await, 200);
    }
}
