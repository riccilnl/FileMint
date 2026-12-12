mod auth;
mod files;
mod roots;
use axum::{
    Json, Router,
    body::Body,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use http_body_util::BodyExt;
use roots::Roots;
use serde::Deserialize;
use std::{io, net::SocketAddr, path::PathBuf, sync::Arc};
use tokio::io::AsyncWriteExt;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

#[derive(Deserialize)]
struct FileQuery {
    #[serde(default)]
    path: String,
    #[serde(default)]
    root: String,
    #[serde(default)]
    preview: bool,
}
#[derive(Clone)]
struct AppState {
    roots: Arc<Roots>,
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
    let store = state.roots.get(&q.root, true).map_err(error)?;
    tokio::task::spawn_blocking(move || store.mkdir(&q.path))
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
        .map_err(error)?;
    Ok(StatusCode::CREATED)
}
async fn roots(State(state): State<AppState>) -> Json<Vec<roots::RootInfo>> {
    Json(state.roots.list())
}
#[derive(Deserialize)]
struct Batch {
    #[serde(default)]
    root: String,
    operation: String,
    items: Vec<BatchItem>,
}
#[derive(Deserialize)]
struct BatchItem {
    path: String,
    #[serde(default)]
    target: String,
}
#[derive(serde::Serialize)]
struct BatchResult {
    path: String,
    status: u16,
    message: &'static str,
}
async fn batch(
    State(state): State<AppState>,
    Json(q): Json<Batch>,
) -> Result<Json<Vec<BatchResult>>, ApiError> {
    if q.items.is_empty()
        || q.items.len() > 100
        || !matches!(q.operation.as_str(), "delete" | "move" | "copy")
    {
        return Err((StatusCode::BAD_REQUEST, "invalid batch"));
    }
    let store = state.roots.get(&q.root, true).map_err(error)?;
    let result = tokio::task::spawn_blocking(move || {
        q.items
            .into_iter()
            .map(|item| {
                let r = match q.operation.as_str() {
                    "delete" => store.remove(&item.path),
                    "move" => store.move_to(&item.path, &item.target),
                    "copy" => store.copy_to(&item.path, &item.target),
                    _ => unreachable!(),
                };
                let (status, message) = match r {
                    Ok(()) => (StatusCode::OK, "ok"),
                    Err(e) => error(e),
                };
                BatchResult {
                    path: item.path,
                    status: status.as_u16(),
                    message,
                }
            })
            .collect()
    })
    .await
    .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?;
    Ok(Json(result))
}
async fn upload(
    State(state): State<AppState>,
    Query(q): Query<FileQuery>,
    mut body: Body,
) -> Result<StatusCode, ApiError> {
    let store = state.roots.get(&q.root, true).map_err(error)?;
    let (stage, name) = tokio::task::spawn_blocking(move || store.upload_stage(&q.path))
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
        .map_err(error)?;
    let mut file = tokio::fs::File::from_std(stage.writer().map_err(error)?);
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| (StatusCode::BAD_REQUEST, "upload interrupted"))?;
        if let Ok(data) = frame.into_data() {
            file.write_all(&data).await.map_err(error)?;
        }
    }
    file.flush().await.map_err(error)?;
    drop(file);
    tokio::task::spawn_blocking(move || stage.publish(&name))
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
        .map_err(error)?;
    Ok(StatusCode::CREATED)
}
#[derive(Deserialize)]
struct SearchQuery {
    #[serde(default)]
    root: String,
    #[serde(default)]
    path: String,
    q: String,
}
async fn search(
    State(state): State<AppState>,
    Query(q): Query<SearchQuery>,
) -> Result<Json<Vec<files::SearchHit>>, ApiError> {
    let store = state.roots.get(&q.root, false).map_err(error)?;
    Ok(Json(
        tokio::task::spawn_blocking(move || store.search(&q.path, &q.q))
            .await
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
            .map_err(error)?,
    ))
}
type ApiError = (StatusCode, &'static str);
fn error(e: io::Error) -> ApiError {
    if matches!(e.raw_os_error(), Some(libc::ELOOP) | Some(libc::ENOTDIR)) {
        return (StatusCode::FORBIDDEN, "invalid directory");
    }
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
    let store = state.roots.get(&q.root, false).map_err(error)?;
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
fn preview_mime(path: &str) -> Option<&'static str> {
    Some(
        match path.rsplit('.').next()?.to_ascii_lowercase().as_str() {
            "jpg" | "jpeg" => "image/jpeg",
            "png" => "image/png",
            "gif" => "image/gif",
            "webp" => "image/webp",
            "avif" => "image/avif",
            "mp4" | "m4v" => "video/mp4",
            "webm" => "video/webm",
            "mp3" => "audio/mpeg",
            "wav" => "audio/wav",
            "ogg" => "audio/ogg",
            "flac" => "audio/flac",
            "pdf" => "application/pdf",
            "txt" | "md" | "json" | "log" | "csv" | "toml" | "yaml" | "yml" | "rs" | "go"
            | "py" | "js" | "ts" | "css" | "html" | "xml" | "sh" | "ini" => {
                "text/plain; charset=utf-8"
            }
            _ => return None,
        },
    )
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
    let mime = if q.preview {
        preview_mime(&q.path)
    } else {
        None
    };
    if q.preview && mime.is_none() {
        return Err((StatusCode::UNSUPPORTED_MEDIA_TYPE, "preview unavailable"));
    }
    let disposition = if q.preview {
        "inline".into()
    } else {
        attachment(&q.path)
    };
    let store = state.roots.get(&q.root, false).map_err(error)?;
    let (file, len) = tokio::task::spawn_blocking(move || store.open(&q.path))
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
        .map_err(error)?;
    let mut file = tokio::fs::File::from_std(file);
    let mut builder = Response::builder()
        .header(
            header::CONTENT_TYPE,
            mime.unwrap_or("application/octet-stream"),
        )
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
            "default-src 'self'; object-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'",
        ),
    );
    response
}
fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/style.css", get(css))
        .route("/app.js", get(js))
        .route("/health", get(|| async { "ok" }))
        .route("/api/files", get(list))
        .route("/api/roots", get(roots))
        .route("/api/batch", post(batch))
        .route("/api/upload", post(upload))
        .route("/api/search", get(search))
        .route("/api/download", get(download))
        .route("/api/login", post(login))
        .route("/api/setup", get(setup_status).post(setup))
        .route("/api/logout", post(logout))
        .route("/api/mkdir", post(mkdir))
        .with_state(state.clone())
        .layer(axum::middleware::from_fn_with_state(state, local_only))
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
        roots: Arc::new(Roots::load(&root, &hash_file.with_file_name("roots.json"))?),
        auth: Arc::new(auth::Auth::new(&hash_file)?),
    };
    let app = router(state);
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

#[cfg(test)]
mod http_tests {
    use super::*;
    use axum::http::{Method, Request};
    use tower::ServiceExt;
    async fn call(
        app: &Router,
        method: Method,
        path: &str,
        body: Body,
        session: Option<&str>,
        origin: &str,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "127.0.0.1:8788")
            .header("origin", origin)
            .header("content-type", "application/json");
        if let Some(session) = session {
            req = req.header("cookie", session);
        }
        let res = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
        let (parts, body) = res.into_parts();
        (
            parts.status,
            parts.headers,
            body.collect().await.unwrap().to_bytes().to_vec(),
        )
    }
    #[tokio::test]
    async fn authenticated_file_api() {
        let base = std::env::temp_dir().join(format!("filemint-api-test-{}", std::process::id()));
        std::fs::create_dir(&base).unwrap();
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _guard = Cleanup(base.clone());
        let root = base.join("files");
        std::fs::create_dir(&root).unwrap();
        let auth = Arc::new(auth::Auth::new(&base.join("test.hash")).unwrap());
        let state = AppState {
            roots: Arc::new(Roots::load(&root, &base.join("roots.json")).unwrap()),
            auth,
        };
        let app = router(state);
        let origin = "http://127.0.0.1:8788";
        let empty = || Body::empty();
        assert_eq!(
            call(&app, Method::GET, "/api/files", empty(), None, origin)
                .await
                .0,
            401
        );
        let mut bytes = [0u8; 24];
        getrandom::fill(&mut bytes).unwrap();
        let value = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let body = || Body::from(serde_json::json!({"password":value}).to_string());
        assert_eq!(
            call(
                &app,
                Method::POST,
                "/api/setup",
                body(),
                None,
                "http://wrong.example"
            )
            .await
            .0,
            403
        );
        assert_eq!(
            call(&app, Method::POST, "/api/setup", body(), None, origin)
                .await
                .0,
            204
        );
        assert_eq!(
            call(&app, Method::POST, "/api/setup", body(), None, origin)
                .await
                .0,
            409
        );
        let (status, headers, _) =
            call(&app, Method::POST, "/api/login", body(), None, origin).await;
        assert_eq!(status, 204);
        let cookie = headers["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        let s = Some(cookie);
        assert_eq!(
            call(
                &app,
                Method::POST,
                "/api/mkdir",
                Body::from(r#"{"path":"docs"}"#),
                s,
                origin
            )
            .await
            .0,
            201
        );
        assert_eq!(
            call(
                &app,
                Method::POST,
                "/api/upload?path=docs%2Fa.txt",
                Body::from("abcdef"),
                s,
                origin
            )
            .await
            .0,
            201
        );
        assert_eq!(
            call(
                &app,
                Method::POST,
                "/api/upload?path=docs%2Fa.txt",
                Body::from("overwrite"),
                s,
                origin
            )
            .await
            .0,
            409
        );
        assert_eq!(
            call(
                &app,
                Method::GET,
                "/api/download?path=docs%2Fa.txt",
                empty(),
                s,
                origin
            )
            .await
            .2,
            b"abcdef"
        );
        let (_, headers, data) = call(
            &app,
            Method::GET,
            "/api/download?path=docs%2Fa.txt&preview=true",
            empty(),
            s,
            origin,
        )
        .await;
        assert_eq!(headers["content-type"], "text/plain; charset=utf-8");
        assert_eq!(data, b"abcdef");
        let r=call(&app,Method::POST,"/api/batch",Body::from(r#"{"operation":"copy","items":[{"path":"docs","target":"clone"},{"path":"docs","target":"clone"}]}"#),s,origin).await;
        assert_eq!(r.0, 200);
        let json: serde_json::Value = serde_json::from_slice(&r.2).unwrap();
        assert_eq!(json[0]["status"], 200);
        assert_eq!(json[1]["status"], 409);
        assert_eq!(std::fs::read(root.join("clone/a.txt")).unwrap(), b"abcdef");
        assert_eq!(
            call(&app, Method::GET, "/api/search?q=a.txt", empty(), s, origin)
                .await
                .0,
            200
        );
        assert_eq!(
            call(
                &app,
                Method::POST,
                "/api/mkdir",
                Body::from(r#"{"path":"../escape"}"#),
                s,
                origin
            )
            .await
            .0,
            400
        );
        assert_eq!(
            call(
                &app,
                Method::POST,
                "/api/logout",
                Body::from("{}"),
                s,
                origin
            )
            .await
            .0,
            204
        );
        assert_eq!(
            call(&app, Method::GET, "/api/files", empty(), s, origin)
                .await
                .0,
            401
        );
    }
}
