mod auth;
mod files;
use axum::{
    Json, Router,
    body::Body,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use files::Store;
use serde::Deserialize;
use std::{io, net::SocketAddr, path::PathBuf, sync::Arc};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

#[derive(Deserialize)]
struct FileQuery {
    #[serde(default)]
    path: String,
}
#[derive(Clone)]
struct AppState {
    store: Arc<Store>,
    auth: Arc<auth::Auth>,
}
#[derive(Deserialize)]
struct Login {
    password: String,
}
fn session(headers: &HeaderMap) -> &str {
    headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            v.split(';')
                .find_map(|c| c.trim().strip_prefix("filemint_session="))
        })
        .unwrap_or("")
}
async fn login(State(state): State<AppState>, Json(body): Json<Login>) -> Response {
    match tokio::task::spawn_blocking(move || state.auth.login(&body.password)).await {
        Ok(Ok(token)) => (
            [(
                header::SET_COOKIE,
                format!(
                    "filemint_session={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age=43200"
                ),
            )],
            StatusCode::NO_CONTENT,
        )
            .into_response(),
        Ok(Err(code)) => StatusCode::from_u16(code)
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
            .into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
async fn setup_status(State(state): State<AppState>) -> Json<bool> {
    Json(state.auth.needs_setup())
}
async fn setup(State(state): State<AppState>, Json(body): Json<Login>) -> Response {
    match tokio::task::spawn_blocking(move || state.auth.setup(&body.password)).await {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(code)) => StatusCode::from_u16(code)
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
            .into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
async fn logout(State(state): State<AppState>, headers: HeaderMap) -> impl IntoResponse {
    state.auth.logout(session(&headers));
    (
        [(
            header::SET_COOKIE,
            "filemint_session=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0",
        )],
        StatusCode::NO_CONTENT,
    )
}
async fn mkdir(
    State(state): State<AppState>,
    Json(q): Json<FileQuery>,
) -> Result<StatusCode, ApiError> {
    tokio::task::spawn_blocking(move || state.store.mkdir(&q.path))
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
        .map_err(error)?;
    Ok(StatusCode::CREATED)
}
type ApiError = (StatusCode, &'static str);
fn error(e: io::Error) -> ApiError {
    match e.kind() {
        io::ErrorKind::InvalidInput => (StatusCode::BAD_REQUEST, "invalid path"),
        io::ErrorKind::NotFound => (StatusCode::NOT_FOUND, "not found"),
        io::ErrorKind::AlreadyExists => (StatusCode::CONFLICT, "already exists"),
        io::ErrorKind::PermissionDenied => (StatusCode::FORBIDDEN, "access denied"),
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "file operation failed"),
    }
}
async fn list(
    State(state): State<AppState>,
    Query(q): Query<FileQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let entries = tokio::task::spawn_blocking(move || state.store.list(&q.path))
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
        .map_err(error)?;
    Ok(Json(entries))
}
fn range(value: &str, len: u64) -> Option<(u64, u64)> {
    let (a, b) = value.strip_prefix("bytes=")?.split_once('-')?;
    if len == 0 || b.contains(',') {
        return None;
    }
    if a.is_empty() {
        let count = b.parse::<u64>().ok()?.min(len);
        return (count > 0).then(|| (len - count, len - 1));
    }
    let start = a.parse::<u64>().ok()?;
    let end = if b.is_empty() {
        len - 1
    } else {
        b.parse::<u64>().ok()?.min(len - 1)
    };
    (start <= end && start < len).then_some((start, end))
}
fn attachment(path: &str) -> String {
    let mut encoded = String::new();
    for b in path.rsplit('/').next().unwrap_or("download").bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') {
            encoded.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(encoded, "%{b:02X}");
        }
    }
    format!("attachment; filename*=UTF-8''{encoded}")
}
async fn download(
    State(state): State<AppState>,
    Query(q): Query<FileQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let disposition = attachment(&q.path);
    let (file, len) = tokio::task::spawn_blocking(move || state.store.open(&q.path))
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
        .map_err(error)?;
    let mut file = tokio::fs::File::from_std(file);
    let mut builder = Response::builder()
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_DISPOSITION, disposition)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    let count = if let Some(value) = headers.get(header::RANGE) {
        let Some((start, end)) = value.to_str().ok().and_then(|v| range(v, len)) else {
            return Ok(builder
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{len}"))
                .body(Body::empty())
                .unwrap());
        };
        file.seek(io::SeekFrom::Start(start)).await.map_err(error)?;
        builder = builder
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{len}"));
        end - start + 1
    } else {
        len
    };
    Ok(builder
        .header(header::CONTENT_LENGTH, count)
        .body(Body::from_stream(ReaderStream::new(file.take(count))))
        .unwrap())
}
async fn index() -> Html<&'static str> {
    Html(include_str!("../web/index.html"))
}
async fn css() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        include_str!("../web/style.css"),
    )
}
async fn js() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        include_str!("../web/app.js"),
    )
}
async fn local_only(
    State(state): State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    // Development only: prevent DNS rebinding and cross-origin requests into an unauthenticated local server.
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let local = host
        .parse::<SocketAddr>()
        .map(|a| a.ip().is_loopback())
        .unwrap_or(false);
    if !local
        || req
            .headers()
            .get("sec-fetch-site")
            .is_some_and(|v| v == "cross-site")
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    if req.method() != axum::http::Method::GET && req.method() != axum::http::Method::HEAD {
        let expected = format!("http://{host}");
        if req
            .headers()
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok())
            != Some(expected.as_str())
        {
            return StatusCode::FORBIDDEN.into_response();
        }
    }
    if req.uri().path().starts_with("/api/")
        && !matches!(req.uri().path(), "/api/login" | "/api/setup")
        && !state.auth.valid(session(req.headers()))
    {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut response = next.run(req).await;
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        header::HeaderValue::from_static(
            "default-src 'self'; object-src 'none'; frame-ancestors 'none'; base-uri 'none'",
        ),
    );
    response
}
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let root = match args.next() {
        Some(a) if a == "--version" => {
            println!("FileMint {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some(a) if a == "--init-password" => {
            let path = PathBuf::from(args.next().ok_or("--init-password requires a hash file")?);
            if args.next().is_some() {
                return Err("unexpected argument".into());
            }
            return auth::init(&path);
        }
        Some(a) if a == "--root" => {
            PathBuf::from(args.next().ok_or("--root requires a directory")?)
        }
        _ => {
            return Err("usage: filemint --root DIRECTORY HASH_FILE [PORT] (loopback only)".into());
        }
    };
    let hash_file = PathBuf::from(args.next().ok_or("password hash file required")?);
    let port = args
        .next()
        .map(|s| s.to_string_lossy().parse::<u16>())
        .transpose()?
        .unwrap_or(8788);
    if args.next().is_some() {
        return Err("unexpected argument".into());
    }
    let state = AppState {
        store: Arc::new(Store::new(&root)?),
        auth: Arc::new(auth::Auth::new(&hash_file)?),
    };
    let app = Router::new()
        .route("/", get(index))
        .route("/style.css", get(css))
        .route("/app.js", get(js))
        .route("/health", get(|| async { "ok" }))
        .route("/api/files", get(list))
        .route("/api/download", get(download))
        .route("/api/login", post(login))
        .route("/api/setup", get(setup_status).post(setup))
        .route("/api/logout", post(logout))
        .route("/api/mkdir", post(mkdir))
        .with_state(state.clone())
        .layer(axum::middleware::from_fn_with_state(state, local_only));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    eprintln!("FileMint server: http://{}", listener.local_addr()?);
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn range_cases() {
        assert_eq!(range("bytes=2-4", 10), Some((2, 4)));
        assert_eq!(range("bytes=8-", 10), Some((8, 9)));
        assert_eq!(range("bytes=-3", 10), Some((7, 9)));
        assert_eq!(range("bytes=0-99", 10), Some((0, 9)));
        for v in [
            "bytes=10-",
            "bytes=2-1",
            "bytes=0-1,3-4",
            "bytes=-0",
            "items=0-1",
        ] {
            assert_eq!(range(v, 10), None);
        }
        assert_eq!(range("bytes=0-", 0), None);
    }
    #[test]
    fn download_header_escaped() {
        assert_eq!(
            attachment("dir/a\"\r\n.txt"),
            "attachment; filename*=UTF-8''a%22%0D%0A.txt"
        );
    }
}
