mod files;
use axum::{
    Json, Router,
    body::Body,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::get,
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
type ApiError = (StatusCode, &'static str);
fn error(e: io::Error) -> ApiError {
    match e.kind() {
        io::ErrorKind::InvalidInput => (StatusCode::BAD_REQUEST, "invalid path"),
        io::ErrorKind::NotFound => (StatusCode::NOT_FOUND, "not found"),
        io::ErrorKind::PermissionDenied => (StatusCode::FORBIDDEN, "access denied"),
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "file operation failed"),
    }
}
async fn list(
    State(store): State<Arc<Store>>,
    Query(q): Query<FileQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let entries = tokio::task::spawn_blocking(move || store.list(&q.path))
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
    State(store): State<Arc<Store>>,
    Query(q): Query<FileQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let disposition = attachment(&q.path);
    let (file, len) = tokio::task::spawn_blocking(move || store.open(&q.path))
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
async fn local_only(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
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
        Some(a) if a == "--root" => {
            PathBuf::from(args.next().ok_or("--root requires a directory")?)
        }
        _ => return Err("usage: filemint --root DIRECTORY [PORT] (local development only)".into()),
    };
    let port = args
        .next()
        .map(|s| s.to_string_lossy().parse::<u16>())
        .transpose()?
        .unwrap_or(8788);
    if args.next().is_some() {
        return Err("unexpected argument".into());
    }
    let store = Arc::new(Store::new(&root)?);
    let app = Router::new()
        .route("/", get(index))
        .route("/style.css", get(css))
        .route("/app.js", get(js))
        .route("/health", get(|| async { "ok" }))
        .route("/api/files", get(list))
        .route("/api/download", get(download))
        .with_state(store)
        .layer(axum::middleware::from_fn(local_only));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    eprintln!(
        "FileMint development server: http://{}",
        listener.local_addr()?
    );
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
