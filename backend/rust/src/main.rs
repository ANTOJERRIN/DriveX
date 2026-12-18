mod calendar;
mod db;
mod notifications;
mod payments;

use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{env, time::Duration};
use tower_http::services::ServeDir;

#[derive(Clone)]
struct App {
    pool: PgPool,
    worker: Option<PgPool>,
    client: Client,
    origin: String,
    auth: Url,
}

type Failure = (StatusCode, String);
type Result<T> = std::result::Result<T, Failure>;

fn failure(status: StatusCode, message: &str) -> Failure {
    (status, message.into())
}

fn error((status, message): Failure, field: &'static str) -> Response {
    let mut body = json!({field: message});
    if status == StatusCode::FORBIDDEN
        && field == "message"
        && body["message"] == "This operation is not permitted or conflicts with existing data."
    {
        body["code"] = json!("42501");
    }
    (status, axum::Json(body)).into_response()
}

fn parse(body: &[u8]) -> Result<Value> {
    if body.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(body).map_err(|_| failure(StatusCode::BAD_REQUEST, "Invalid JSON."))
}

fn headers_for_browser(app: &App, headers: &HeaderMap) -> Result<()> {
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok());
    let mime = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok());
    if origin != Some(app.origin.as_str())
        || !mime.is_some_and(|value| {
            value
                .split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .eq_ignore_ascii_case("application/json")
        })
    {
        return Err(failure(
            StatusCode::FORBIDDEN,
            "Request origin or content type rejected.",
        ));
    }
    Ok(())
}

#[tokio::main]
async fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    dotenvy::dotenv().ok();
    let site = Url::parse(&env::var("APP_ORIGIN")?)?;
    let mut auth = Url::parse(&env::var("NEON_AUTH_URL")?)?;
    if site.scheme() != "https"
        || site.as_str() != format!("{}/", site.origin().ascii_serialization())
        || auth.scheme() != "https"
        || !auth
            .host_str()
            .is_some_and(|host| host.ends_with(".neon.tech"))
        || !auth.username().is_empty()
        || auth.password().is_some()
        || auth.query().is_some()
        || auth.fragment().is_some()
    {
        return Err("Set HTTPS APP_ORIGIN and a Neon Auth base URL.".into());
    }
    if !auth.path().ends_with('/') {
        auth.set_path(&format!("{}/", auth.path()));
    }
    let app = App {
        pool: db::pool("DATABASE_URL", 5)?,
        worker: if env::var("NEON_SERVICE_DATABASE_URL").is_ok_and(|value| !value.is_empty()) {
            Some(db::pool("NEON_SERVICE_DATABASE_URL", 2)?)
        } else {
            None
        },
        client: Client::builder()
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()?,
        origin: site.origin().ascii_serialization(),
        auth,
    };
    let router = Router::new()
        .route("/healthz", get(health))
        .route("/api/auth/{*operation}", any(auth_route))
        .route("/api/drivex", post(rpc))
        .route("/api/create-order", post(payments::create_order))
        .route("/api/razorpay-webhook", post(payments::webhook))
        .route("/api/notification-worker", post(notifications::run))
        .route("/api/bookings/{id}/calendar", get(calendar::download))
        .route(
            "/api/{*path}",
            any(|| async { error(failure(StatusCode::NOT_FOUND, "Not found."), "message") }),
        )
        .route(
            "/config.mjs",
            get(|| async {
                (
                    [
                        (header::CONTENT_TYPE, "text/javascript"),
                        (header::CACHE_CONTROL, "no-store"),
                    ],
                    "export const config = { provider: 'neon' };\n",
                )
            }),
        )
        .fallback_service(ServeDir::new("dist"))
        .layer(DefaultBodyLimit::max(65_536))
        .layer(middleware::from_fn(security_headers))
        .with_state(app);
    let port = env::var("PORT").unwrap_or_else(|_| "3000".into());
    axum::serve(
        tokio::net::TcpListener::bind(format!("0.0.0.0:{port}")).await?,
        router,
    )
    .with_graceful_shutdown(shutdown())
    .await?;
    Ok(())
}

async fn shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! { _ = terminate.recv() => {}, _ = tokio::signal::ctrl_c() => {} }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

async fn security_headers(request: Request, next: Next) -> Response {
    let private = request.uri().path().starts_with("/api/") || request.uri().path() == "/healthz";
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert("content-security-policy", HeaderValue::from_static("default-src 'self'; script-src 'self' https://checkout.razorpay.com; connect-src 'self' https://api.razorpay.com https://lumberjack.razorpay.com; style-src 'self' 'unsafe-inline' https://fonts.googleapis.com; font-src 'self' https://fonts.gstatic.com data:; img-src 'self' data: https:; frame-src https://www.youtube-nocookie.com https://www.youtube.com https://api.razorpay.com https://checkout.razorpay.com; object-src 'none'; base-uri 'none'; frame-ancestors 'none'"));
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static(if private {
            "no-store"
        } else {
            "no-cache"
        }));
    response
}

async fn health(State(app): State<App>) -> impl IntoResponse {
    let ready = sqlx::query_scalar::<_, bool>(
        "select to_regprocedure('public.drivex(text,jsonb)') is not null",
    )
    .fetch_one(&app.pool)
    .await
    .unwrap_or(false);
    (
        if ready {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        axum::Json(json!({"ready": ready})),
    )
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct User {
    id: String,
    email: String,
    email_verified: bool,
    name: Option<String>,
}

fn session_user(value: Value) -> Option<User> {
    if value["session"].is_null() {
        return None;
    }
    let user: User = serde_json::from_value(value["user"].clone()).ok()?;
    (user.email_verified && !user.id.is_empty() && !user.email.is_empty()).then_some(user)
}

async fn auth_upstream(
    app: &App,
    headers: &HeaderMap,
    action: &str,
    method: Method,
    body: Option<Value>,
) -> Result<reqwest::Response> {
    let failed = || {
        failure(
            StatusCode::SERVICE_UNAVAILABLE,
            "Sign-in service is unavailable.",
        )
    };
    let mut request = app
        .client
        .request(method, app.auth.join(action).map_err(|_| failed())?)
        .header(header::ORIGIN, &app.origin)
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(cookie) = headers.get(header::COOKIE) {
        request = request.header(header::COOKIE, cookie);
    }
    if let Some(body) = body {
        request = request.json(&body);
    }
    request.send().await.map_err(|_| failed())
}

fn copy_cookies(from: &HeaderMap, to: &mut HeaderMap) {
    for cookie in from.get_all(header::SET_COOKIE) {
        if let Ok(cookie) = cookie.to_str() {
            let mut parts = cookie.split(';').map(str::trim);
            let Some(name) = parts.next() else {
                continue;
            };
            let mut scoped = name.to_owned();
            for part in parts {
                let name = part.split('=').next().unwrap_or_default();
                if !name.eq_ignore_ascii_case("domain") && !name.eq_ignore_ascii_case("path") {
                    scoped.push_str("; ");
                    scoped.push_str(part);
                }
            }
            scoped.push_str("; Path=/");
            if let Ok(value) = HeaderValue::from_str(&scoped) {
                to.append(header::SET_COOKIE, value);
            }
        }
    }
}

async fn authenticate(app: &App, headers: &HeaderMap, cookies: &mut HeaderMap) -> Result<User> {
    if !headers.contains_key(header::COOKIE) {
        return Err(failure(
            StatusCode::UNAUTHORIZED,
            "Sign in with a verified email first.",
        ));
    }
    let session = auth_upstream(app, headers, "get-session", Method::GET, None).await?;
    copy_cookies(session.headers(), cookies);
    if session.status() == StatusCode::UNAUTHORIZED {
        return Err(failure(
            StatusCode::UNAUTHORIZED,
            "Sign in with a verified email first.",
        ));
    }
    if !session.status().is_success() {
        return Err(failure(
            StatusCode::SERVICE_UNAVAILABLE,
            "Sign-in service is unavailable.",
        ));
    }
    let value = session.json::<Value>().await.map_err(|_| {
        failure(
            StatusCode::SERVICE_UNAVAILABLE,
            "Sign-in service is unavailable.",
        )
    })?;
    session_user(value).ok_or_else(|| {
        failure(
            StatusCode::UNAUTHORIZED,
            "Sign in with a verified email first.",
        )
    })
}

async fn auth_route(
    State(app): State<App>,
    Path(action): Path<String>,
    method: Method,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let mut cookies = HeaderMap::new();
    let result = async {
        if method == Method::POST {
            headers_for_browser(&app, &headers)?;
        }
        let keys: &[&str] = match (method.clone(), action.as_str()) {
            (Method::GET, "get-session") | (Method::POST, "sign-out") => &[],
            (Method::POST, "sign-in/email") => &["email", "password"],
            (Method::POST, "sign-up/email") => &["email", "password", "name"],
            (Method::POST, "request-password-reset") => &["email"],
            (Method::POST, "reset-password") => &["newPassword", "token"],
            _ => return Err(failure(StatusCode::NOT_FOUND, "Unknown auth operation.")),
        };
        let body = if method == Method::POST {
            let input = parse(&bytes)?;
            let mut data = serde_json::Map::new();
            for &key in keys {
                if let Some(value) = input[key].as_str() {
                    data.insert(key.into(), json!(value));
                }
            }
            match action.as_str() {
                "sign-up/email" => {
                    data.insert("callbackURL".into(), json!(format!("{}/", app.origin)));
                }
                "request-password-reset" => {
                    data.insert("redirectTo".into(), json!(format!("{}/", app.origin)));
                }
                _ => {}
            }
            Some(Value::Object(data))
        } else {
            None
        };
        let response = auth_upstream(&app, &headers, &action, method, body).await?;
        let status = response.status();
        copy_cookies(response.headers(), &mut cookies);
        let body = response.json::<Value>().await.unwrap_or(Value::Null);
        if !status.is_success() {
            return Err(failure(
                status,
                if status.is_server_error() {
                    "Sign-in service is unavailable."
                } else {
                    body["message"]
                        .as_str()
                        .unwrap_or("Authentication request failed.")
                },
            ));
        }
        Ok((
            status,
            axum::Json(if action == "get-session" {
                json!({"signedIn": session_user(body).is_some()})
            } else {
                json!({})
            }),
        ))
    }
    .await;
    let mut response = result
        .map(IntoResponse::into_response)
        .unwrap_or_else(|fail| error(fail, "message"));
    response.headers_mut().extend(cookies);
    response
}

async fn rpc(State(app): State<App>, headers: HeaderMap, bytes: Bytes) -> Response {
    let mut cookies = HeaderMap::new();
    let result = async {
        headers_for_browser(&app, &headers)?;
        let input = parse(&bytes)?;
        let user = authenticate(&app, &headers, &mut cookies).await?;
        let (Some(action), Some(payload)) =
            (input["action"].as_str(), input["payload"].as_object())
        else {
            return Err(failure(StatusCode::BAD_REQUEST, "Invalid DriveX request."));
        };
        db::dispatch(&app.pool, &user, action, Value::Object(payload.clone()))
            .await
            .map(axum::Json)
    }
    .await;
    let mut response = result
        .map(IntoResponse::into_response)
        .unwrap_or_else(|fail| error(fail, "message"));
    response.headers_mut().extend(cookies);
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_cookies_are_scoped_to_the_application() {
        let mut upstream = HeaderMap::new();
        upstream.append(
            header::SET_COOKIE,
            HeaderValue::from_static("first=value; DOMAIN=neon.tech; Path=/auth; Secure; HttpOnly"),
        );
        upstream.append(
            header::SET_COOKIE,
            HeaderValue::from_static("second=; Max-Age=0; Path=/auth"),
        );
        let mut browser = HeaderMap::new();
        copy_cookies(&upstream, &mut browser);
        assert_eq!(
            browser
                .get_all(header::SET_COOKIE)
                .iter()
                .collect::<Vec<_>>(),
            [
                "first=value; Secure; HttpOnly; Path=/",
                "second=; Max-Age=0; Path=/"
            ]
        );
    }

    #[test]
    fn session_requires_verified_email_and_provider_identity() {
        assert!(session_user(json!({"session":{}, "user":{"id":"123", "email":"learner@example.test","emailVerified":true}})).is_some());
        assert!(session_user(json!({"session":{}, "user":{"id":"123", "email":"learner@example.test","emailVerified":false}})).is_none());
    }
}
