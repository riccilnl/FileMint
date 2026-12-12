mod auth;
mod dav;
mod files;
mod meta;
mod roots;
mod transfers;
mod update;
mod uploads;
use axum::{
    Extension, Json, Router,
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
    meta: Arc<meta::Meta>,
    uploads: Arc<uploads::Uploads>,
    transfers: Arc<transfers::Transfers>,
    origin: Option<String>,
    proxy_peer: Option<std::net::IpAddr>,
    lan: Option<LanBind>,
    update: Arc<update::Updater>,
    shutdown: tokio::sync::watch::Sender<bool>,
    upgrading: Arc<std::sync::atomic::AtomicBool>,
    dav: Arc<dav::Dav>,
}
#[derive(Deserialize)]
struct Login {
    #[serde(default = "admin_name")]
    username: String,
    password: String,
}
fn admin_name() -> String {
    "admin".into()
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
async fn login(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Login>,
) -> Response {
    let secure = state.origin.as_ref().is_some_and(|o| {
        headers.get(header::HOST).and_then(|h| h.to_str().ok()) == o.strip_prefix("https://")
    });
    match tokio::task::spawn_blocking(move || {
        if body.username == "admin" {
            state.auth.login(&body.password)
        } else {
            let stored = state
                .meta
                .credentials(&body.username)
                .map_err(|_| 500u16)?
                .ok_or(401u16)?;
            state
                .auth
                .login_named(&body.username, &body.password, &stored)
        }
    })
    .await
    {
        Ok(Ok(token)) => (
            [(
                header::SET_COOKIE,
                format!(
                    "filemint_session={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age=43200{}",
                    if secure { "; Secure" } else { "" }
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
    Extension(who): Extension<meta::Identity>,
    State(state): State<AppState>,
    Json(q): Json<FileQuery>,
) -> Result<StatusCode, ApiError> {
    let store = access(&state, &who, &q.root, true)?;
    tokio::task::spawn_blocking(move || store.mkdir(&q.path))
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
        .map_err(error)?;
    Ok(StatusCode::CREATED)
}
fn access(
    state: &AppState,
    who: &meta::Identity,
    root: &str,
    write: bool,
) -> Result<Arc<files::Store>, ApiError> {
    state.roots.get_for(who, root, write).map_err(error)
}
fn admin(who: &meta::Identity) -> Result<(), ApiError> {
    if who.is_admin() {
        Ok(())
    } else {
        Err((StatusCode::FORBIDDEN, "administrator required"))
    }
}
async fn roots(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
) -> Json<Vec<roots::RootInfo>> {
    Json(
        state
            .roots
            .list()
            .into_iter()
            .filter(|r| who.permits(&state.roots, &r.id, false))
            .map(|mut r| {
                r.read_only |= !who.permits(&state.roots, &r.id, true);
                r
            })
            .collect(),
    )
}
async fn whoami(Extension(who): Extension<meta::Identity>) -> Json<serde_json::Value> {
    Json(serde_json::json!({"name":who.name,"admin":who.is_admin()}))
}
async fn root_configs(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
) -> Result<Json<Vec<roots::RootConfig>>, ApiError> {
    admin(&who)?;
    Ok(Json(state.roots.configs()))
}
async fn root_save(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
    Json(q): Json<roots::RootConfig>,
) -> Result<StatusCode, ApiError> {
    admin(&who)?;
    state.roots.upsert(q).map_err(error)?;
    Ok(StatusCode::NO_CONTENT)
}
#[derive(Deserialize)]
struct Id {
    id: String,
}
async fn root_delete(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
    Json(q): Json<Id>,
) -> Result<StatusCode, ApiError> {
    admin(&who)?;
    if state
        .transfers
        .pending()
        .map_err(error)?
        .iter()
        .any(|r| r.root == q.id || r.target_root == q.id)
    {
        return Err((StatusCode::CONFLICT, "pending move recovery"));
    }
    if q.id == "local" {
        return Err((StatusCode::FORBIDDEN, "default root cannot be removed"));
    }
    state.meta.revoke_root(&q.id).map_err(error)?;
    state.roots.remove(&q.id).map_err(error)?;
    Ok(StatusCode::NO_CONTENT)
}
async fn users(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
) -> Result<Json<Vec<meta::UserInfo>>, ApiError> {
    admin(&who)?;
    Ok(Json(state.meta.users().map_err(error)?))
}
async fn user_save(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
    Json(q): Json<meta::UserInput>,
) -> Result<StatusCode, ApiError> {
    admin(&who)?;
    let name = q.name.clone();
    tokio::task::spawn_blocking(move || {
        state.meta.upsert_user(q, &state.roots)?;
        state.auth.revoke_user(&name);
        Ok::<_, io::Error>(())
    })
    .await
    .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
    .map_err(error)?;
    Ok(StatusCode::NO_CONTENT)
}
async fn user_delete(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
    Json(q): Json<Id>,
) -> Result<StatusCode, ApiError> {
    admin(&who)?;
    state.meta.delete_user(&q.id).map_err(error)?;
    state.auth.revoke_user(&q.id);
    Ok(StatusCode::NO_CONTENT)
}
async fn favorites(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
) -> Result<Json<Vec<meta::Location>>, ApiError> {
    Ok(Json(
        state
            .meta
            .favorites(&who.name)
            .map_err(error)?
            .into_iter()
            .filter(|l| who.permits(&state.roots, &l.root, false))
            .collect(),
    ))
}
#[derive(Deserialize)]
struct FavoriteInput {
    #[serde(flatten)]
    location: meta::Location,
    on: bool,
}
async fn favorite(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
    Json(q): Json<FavoriteInput>,
) -> Result<StatusCode, ApiError> {
    let store = access(&state, &who, &q.location.root, false)?;
    if q.on {
        let path = q.location.path.clone();
        tokio::task::spawn_blocking(move || store.list(&path))
            .await
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
            .map_err(error)?;
    }
    state
        .meta
        .favorite(&who.name, &q.location, q.on)
        .map_err(error)?;
    Ok(StatusCode::NO_CONTENT)
}
async fn text_read(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
    Query(q): Query<FileQuery>,
) -> Result<Json<files::TextDocument>, ApiError> {
    let store = access(&state, &who, &q.root, false)?;
    Ok(Json(
        tokio::task::spawn_blocking(move || store.read_text(&q.path))
            .await
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
            .map_err(error)?,
    ))
}
#[derive(Deserialize)]
struct TextSave {
    root: String,
    path: String,
    revision: String,
    text: String,
}
async fn text_save(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
    Json(q): Json<TextSave>,
) -> Result<StatusCode, ApiError> {
    let store = access(&state, &who, &q.root, true)?;
    tokio::task::spawn_blocking(move || store.save_text(&q.path, &q.revision, &q.text))
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
        .map_err(error)?;
    Ok(StatusCode::NO_CONTENT)
}
#[derive(Deserialize)]
struct Batch {
    #[serde(default)]
    root: String,
    operation: String,
    #[serde(default)]
    target_root: Option<String>,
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
    Extension(who): Extension<meta::Identity>,
    State(state): State<AppState>,
    Json(q): Json<Batch>,
) -> Result<Json<Vec<BatchResult>>, ApiError> {
    if q.items.is_empty()
        || q.items.len() > 100
        || !matches!(q.operation.as_str(), "delete" | "move" | "copy")
    {
        return Err((StatusCode::BAD_REQUEST, "invalid batch"));
    }
    let store = access(&state, &who, &q.root, q.operation != "copy")?;
    let target = if q.operation == "delete" {
        store.clone()
    } else {
        access(
            &state,
            &who,
            q.target_root.as_deref().unwrap_or(&q.root),
            true,
        )?
    };
    let result = tokio::task::spawn_blocking(move || {
        q.items
            .into_iter()
            .map(|item| {
                let r = match q.operation.as_str() {
                    "delete" => store.remove(&item.path),
                    "move" => state.transfers.execute(
                        &state.roots,
                        &who,
                        &q.root,
                        &item.path,
                        q.target_root.as_deref().unwrap_or(&q.root),
                        &item.target,
                    ),
                    "copy" => store.copy_between(&item.path, &target, &item.target),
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
    Extension(who): Extension<meta::Identity>,
    State(state): State<AppState>,
    Query(q): Query<FileQuery>,
    mut body: Body,
) -> Result<StatusCode, ApiError> {
    let store = access(&state, &who, &q.root, true)?;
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
    Extension(who): Extension<meta::Identity>,
    State(state): State<AppState>,
    Query(q): Query<SearchQuery>,
) -> Result<Json<Vec<files::SearchHit>>, ApiError> {
    let store = access(&state, &who, &q.root, false)?;
    Ok(Json(
        tokio::task::spawn_blocking(move || store.search(&q.path, &q.q))
            .await
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
            .map_err(error)?,
    ))
}
#[derive(Deserialize)]
struct ArchiveInput {
    root: String,
    paths: Vec<String>,
    target: String,
}
async fn archive(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
    Json(q): Json<ArchiveInput>,
) -> Result<StatusCode, ApiError> {
    let store = access(&state, &who, &q.root, true)?;
    tokio::task::spawn_blocking(move || store.archive(&q.paths, &q.target))
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
        .map_err(error)?;
    Ok(StatusCode::CREATED)
}
#[derive(Deserialize)]
struct ExtractInput {
    root: String,
    path: String,
    target: String,
}
async fn extract_zip(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
    Json(q): Json<ExtractInput>,
) -> Result<StatusCode, ApiError> {
    let store = access(&state, &who, &q.root, true)?;
    tokio::task::spawn_blocking(move || store.extract(&q.path, &q.target))
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
        .map_err(error)?;
    Ok(StatusCode::CREATED)
}
async fn resume_start(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
    Json(q): Json<uploads::Start>,
) -> Result<Json<uploads::Progress>, ApiError> {
    Ok(Json(
        tokio::task::spawn_blocking(move || state.uploads.start(&who, &state.roots, q))
            .await
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
            .map_err(error)?,
    ))
}
async fn resume_status(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<Json<uploads::Progress>, ApiError> {
    Ok(Json(
        tokio::task::spawn_blocking(move || state.uploads.status(&who, &state.roots, &id))
            .await
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
            .map_err(error)?,
    ))
}
#[derive(Deserialize)]
struct Offset {
    offset: u64,
}
async fn resume_append(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Query(q): Query<Offset>,
    data: axum::body::Bytes,
) -> Result<Json<uploads::Progress>, ApiError> {
    Ok(Json(
        tokio::task::spawn_blocking(move || {
            state
                .uploads
                .append(&who, &state.roots, &id, q.offset, &data)
        })
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
        .map_err(error)?,
    ))
}
async fn resume_cancel(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<StatusCode, ApiError> {
    tokio::task::spawn_blocking(move || state.uploads.cancel(&who, &state.roots, &id))
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
        .map_err(error)?;
    Ok(StatusCode::NO_CONTENT)
}
async fn update_status(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
) -> Result<Json<update::Status>, ApiError> {
    admin(&who)?;
    Ok(Json(state.update.status()))
}
async fn update_stage(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
) -> Result<Json<update::Manifest>, ApiError> {
    admin(&who)?;
    Ok(Json(
        tokio::task::spawn_blocking(move || state.update.stage_online())
            .await
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
            .map_err(error)?,
    ))
}
async fn update_apply(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
) -> Result<StatusCode, ApiError> {
    admin(&who)?;
    let updater = state.update.clone();
    tokio::task::spawn_blocking(move || updater.request_apply())
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
        .map_err(error)?;
    state
        .upgrading
        .store(true, std::sync::atomic::Ordering::Release);
    let shutdown = state.shutdown.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let _ = shutdown.send(true);
    });
    Ok(StatusCode::ACCEPTED)
}
async fn pending_moves(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
) -> Result<Json<Vec<transfers::Recovery>>, ApiError> {
    admin(&who)?;
    Ok(Json(state.transfers.pending().map_err(error)?))
}
async fn recover_moves(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
) -> Result<Json<Vec<transfers::Recovery>>, ApiError> {
    admin(&who)?;
    Ok(Json(
        tokio::task::spawn_blocking(move || state.transfers.recover(&state.roots))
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
        io::ErrorKind::InvalidData => (StatusCode::UNPROCESSABLE_ENTITY, "invalid data"),
        io::ErrorKind::InvalidInput => (StatusCode::BAD_REQUEST, "invalid path"),
        io::ErrorKind::NotFound => (StatusCode::NOT_FOUND, "not found"),
        io::ErrorKind::AlreadyExists => (StatusCode::CONFLICT, "already exists"),
        io::ErrorKind::PermissionDenied => (StatusCode::FORBIDDEN, "access denied"),
        _ => (StatusCode::INTERNAL_SERVER_ERROR, "file operation failed"),
    }
}
async fn list(
    Extension(who): Extension<meta::Identity>,
    State(state): State<AppState>,
    Query(q): Query<FileQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let store = access(&state, &who, &q.root, false)?;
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
    Extension(who): Extension<meta::Identity>,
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
    let store = access(&state, &who, &q.root, false)?;
    let (file, len) = tokio::task::spawn_blocking(move || store.open(&q.path))
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
        .map_err(error)?;
    stream_file(file, len, mime, disposition, headers).await
}
async fn stream_file(
    file: std::fs::File,
    len: u64,
    mime: Option<&'static str>,
    disposition: String,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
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
#[derive(Deserialize)]
struct ShareInput {
    #[serde(flatten)]
    location: meta::Location,
    seconds: u64,
}
fn file_identity(file: &std::fs::File) -> io::Result<String> {
    use std::os::unix::fs::MetadataExt;
    let m = file.metadata()?;
    Ok(format!(
        "{}:{}:{}:{}:{}",
        m.dev(),
        m.ino(),
        m.len(),
        m.mtime(),
        m.mtime_nsec()
    ))
}
async fn shares(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
) -> Result<Json<Vec<meta::ShareInfo>>, ApiError> {
    Ok(Json(state.meta.shares(&who.name).map_err(error)?))
}
async fn share_create(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
    Json(q): Json<ShareInput>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let store = access(&state, &who, &q.location.root, false)?;
    let root = state
        .roots
        .configs()
        .into_iter()
        .find(|r| r.id == q.location.root)
        .ok_or((StatusCode::NOT_FOUND, "root not found"))?;
    let path = q.location.path.clone();
    let (file, _) = tokio::task::spawn_blocking(move || store.open(&path))
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
        .map_err(error)?;
    let (key, expires) = state
        .meta
        .share(
            &who.name,
            &q.location,
            &root.path,
            &file_identity(&file).map_err(error)?,
            q.seconds,
        )
        .map_err(error)?;
    Ok(Json(
        serde_json::json!({"url":format!("/s/{key}"),"expires":expires}),
    ))
}
async fn share_revoke(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
    Json(q): Json<Id>,
) -> Result<StatusCode, ApiError> {
    state.meta.revoke_share(&who.name, &q.id).map_err(error)?;
    Ok(StatusCode::NO_CONTENT)
}
async fn shared_file(
    State(state): State<AppState>,
    axum::extract::Path(key): axum::extract::Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let missing = (StatusCode::NOT_FOUND, "share unavailable");
    let share = state
        .meta
        .resolve_share(&key)
        .map_err(error)?
        .ok_or(missing)?;
    let who = state
        .meta
        .identity(&share.owner)
        .map_err(error)?
        .ok_or(missing)?;
    if !state
        .roots
        .configs()
        .iter()
        .any(|r| r.id == share.root && r.path == share.root_path)
    {
        return Err(missing);
    }
    let store = access(&state, &who, &share.root, false).map_err(|_| missing)?;
    let name = attachment(&share.path);
    let path = share.path.clone();
    let (file, len) = tokio::task::spawn_blocking(move || store.open(&path))
        .await
        .map_err(|_| missing)?
        .map_err(|_| missing)?;
    if file_identity(&file).map_err(|_| missing)? != share.file_id {
        return Err(missing);
    }
    stream_file(file, len, None, name, headers).await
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
#[derive(Clone, Copy)]
struct LanBind {
    address: std::net::Ipv4Addr,
    prefix: u32,
    port: u16,
}
impl LanBind {
    fn parse(value: &str, port: u16) -> Result<Self, io::Error> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected private IPv4 address/prefix",
            )
        };
        let (addr, prefix) = value.trim().split_once('/').ok_or_else(invalid)?;
        let address: std::net::Ipv4Addr = addr.parse().map_err(|_| invalid())?;
        let prefix: u32 = prefix.parse().map_err(|_| invalid())?;
        if !address.is_private() || !(16..=32).contains(&prefix) {
            return Err(invalid());
        }
        Ok(Self {
            address,
            prefix,
            port,
        })
    }
    fn allows(self, host: &str, peer: Option<std::net::IpAddr>) -> bool {
        let Some(std::net::IpAddr::V4(peer)) = peer else {
            return false;
        };
        let expected = SocketAddr::from((self.address, self.port));
        let mask = u32::MAX << (32 - self.prefix);
        host.parse::<SocketAddr>().ok() == Some(expected)
            && (u32::from(peer) & mask) == (u32::from(self.address) & mask)
    }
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
    let secure = state
        .origin
        .as_ref()
        .is_some_and(|o| o.strip_prefix("https://") == Some(host));
    let peer = req
        .extensions()
        .get::<axum::extract::ConnectInfo<SocketAddr>>()
        .map(|v| v.0.ip());
    let lan = state.lan.is_some_and(|cfg| cfg.allows(host, peer));
    if secure
        && state
            .proxy_peer
            .is_some_and(|expected| peer != Some(expected))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    if local && peer.is_some_and(|ip| !ip.is_loopback()) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if (state.update.is_trial() || state.upgrading.load(std::sync::atomic::Ordering::Acquire))
        && !matches!(req.uri().path(), "/health" | "/version")
    {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if (!local && !secure && !lan)
        || req
            .headers()
            .get("sec-fetch-site")
            .is_some_and(|v| v == "cross-site")
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    if req.method() != axum::http::Method::GET && req.method() != axum::http::Method::HEAD {
        let expected = format!("{}://{host}", if secure { "https" } else { "http" });
        if secure && req.uri().path() == "/api/setup" {
            return StatusCode::FORBIDDEN.into_response();
        }
        let is_dav = req.uri().path().starts_with("/dav/");
        if is_dav && !req.headers().contains_key(header::ORIGIN) {
            // Native DAV clients do not send Origin; browser cross-site requests are denied above.
        } else if req
            .headers()
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok())
            != Some(expected.as_str())
        {
            return StatusCode::FORBIDDEN.into_response();
        }
    }
    let mut req = req;
    if req.uri().path().starts_with("/api/")
        && !matches!(req.uri().path(), "/api/login" | "/api/setup")
    {
        let Some(name) = state.auth.principal(session(req.headers())) else {
            return StatusCode::UNAUTHORIZED.into_response();
        };
        let Ok(Some(identity)) = state.meta.identity(&name) else {
            return StatusCode::UNAUTHORIZED.into_response();
        };
        req.extensions_mut().insert(identity);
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
mod value_parser {
    pub struct Origin(pub String);
    impl std::str::FromStr for Origin {
        type Err = std::io::Error;
        fn from_str(s: &str) -> Result<Self, Self::Err> {
            let u: sup::Uri = s.parse().map_err(|_| std::io::ErrorKind::InvalidInput)?;
            if u.scheme_str() != Some("https")
                || u.authority().is_none()
                || u.path_and_query().is_some_and(|p| p.as_str() != "/")
                || s.ends_with('/')
                || u.authority().is_some_and(|a| a.as_str().contains('@'))
            {
                return Err(std::io::ErrorKind::InvalidInput.into());
            }
            Ok(Self(s.to_owned()))
        }
    }
    mod sup {
        pub use axum::http::Uri;
    }
}
fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/style.css", get(css))
        .route("/app.js", get(js))
        .route("/health", get(|| async { "ok" }))
        .route("/version", get(|| async { env!("CARGO_PKG_VERSION") }))
        .route("/api/update", get(update_status))
        .route("/api/update/stage", post(update_stage))
        .route("/api/update/apply", post(update_apply))
        .route("/api/files", get(list))
        .route("/api/roots", get(roots))
        .route("/api/me", get(whoami))
        .route("/api/settings/roots", get(root_configs).post(root_save))
        .route("/api/settings/roots/delete", post(root_delete))
        .route("/api/settings/users", get(users).post(user_save))
        .route("/api/settings/users/delete", post(user_delete))
        .route("/api/favorites", get(favorites).post(favorite))
        .route("/api/text", get(text_read).post(text_save))
        .route("/api/archive", post(archive))
        .route("/api/extract", post(extract_zip))
        .route("/api/shares", get(shares).post(share_create))
        .route("/api/shares/revoke", post(share_revoke))
        .route("/s/{key}", get(shared_file))
        .route("/dav/{root}", axum::routing::any(dav::handle))
        .route("/dav/{root}/", axum::routing::any(dav::handle))
        .route("/dav/{root}/{*path}", axum::routing::any(dav::handle))
        .route("/api/batch", post(batch))
        .route(
            "/api/settings/recovery",
            get(pending_moves).post(recover_moves),
        )
        .route("/api/upload", post(upload))
        .route("/api/uploads", post(resume_start))
        .route(
            "/api/uploads/{id}",
            get(resume_status)
                .patch(resume_append)
                .delete(resume_cancel)
                .layer(axum::extract::DefaultBodyLimit::max(8 * 1024 * 1024)),
        )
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
        Some(a)
            if matches!(
                a.to_str(),
                Some("--upgrade-pre" | "--upgrade-health" | "--upgrade-rollback")
            ) =>
        {
            let mode = a.to_string_lossy();
            let base = PathBuf::from(args.next().ok_or("base directory required")?);
            let config = PathBuf::from(args.next().ok_or("config directory required")?);
            let helper = update::Updater::new(base, config);
            match mode.as_ref() {
                "--upgrade-pre" => helper.pre()?,
                "--upgrade-rollback" => helper.rollback()?,
                _ => {
                    let port = args
                        .next()
                        .ok_or("port required")?
                        .to_string_lossy()
                        .parse::<u16>()?;
                    helper.health(port)?;
                }
            }
            if args.next().is_some() {
                return Err("unexpected argument".into());
            }
            return Ok(());
        }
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
    let origin = match std::fs::read_to_string(hash_file.with_file_name("origin.txt")) {
        Ok(s) => {
            let value = s.trim();
            let uri: value_parser::Origin = value.parse()?;
            Some(uri.0)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    let config = hash_file
        .parent()
        .ok_or("config directory required")?
        .to_owned();
    let base = std::env::current_exe()?
        .parent()
        .ok_or("executable directory required")?
        .to_owned();
    let proxy = match std::fs::read_to_string(config.join("proxy-bind.txt")) {
        Ok(v) => {
            let addr = v.trim().parse::<std::net::IpAddr>()?;
            if addr.is_unspecified() || addr.is_loopback() {
                return Err("invalid proxy bind address".into());
            }
            Some(addr)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    let proxy_peer = match std::fs::read_to_string(config.join("proxy-peer.txt")) {
        Ok(v) => Some(v.trim().parse::<std::net::IpAddr>()?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    if proxy.is_some() && (origin.is_none() || proxy_peer.is_none()) {
        return Err("proxy requires exact HTTPS origin and peer".into());
    }
    let lan = match std::fs::read_to_string(config.join("lan-bind.txt")) {
        Ok(v) => Some(LanBind::parse(&v, port)?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    if proxy.is_some() && lan.is_some() {
        return Err("configure either direct LAN or HTTPS proxy listener".into());
    }
    let (shutdown, _) = tokio::sync::watch::channel(false);
    let upgrading = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let state = AppState {
        origin,
        proxy_peer,
        lan,
        update: Arc::new(update::Updater::new(base, config)),
        shutdown: shutdown.clone(),
        upgrading: upgrading.clone(),
        dav: Arc::new(dav::Dav::new()),
        roots: Arc::new(Roots::load(&root, &hash_file.with_file_name("roots.json"))?),
        auth: Arc::new(auth::Auth::new(&hash_file)?),
        meta: Arc::new(meta::Meta::open(&hash_file.with_file_name("filemint.db"))?),
        uploads: Arc::new(uploads::Uploads::open(
            &hash_file.with_file_name("filemint.db"),
        )?),
        transfers: Arc::new(transfers::Transfers::open(
            &hash_file.with_file_name("filemint.db"),
        )?),
    };
    let pending = state.transfers.recover(&state.roots)?;
    if !pending.is_empty() {
        eprintln!("{} interrupted moves need operator recovery", pending.len());
    }
    let app = router(state);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    let extra = if let Some(ip) = proxy.or(lan.map(|cfg| std::net::IpAddr::V4(cfg.address))) {
        Some(tokio::net::TcpListener::bind((ip, port)).await?)
    } else {
        None
    };
    eprintln!("FileMint server: http://{}", listener.local_addr()?);
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let stop = shutdown.clone();
    tokio::spawn(async move {
        tokio::select! {_=tokio::signal::ctrl_c()=>{},_=sigterm.recv()=>{}}
        let _ = stop.send(true);
    });
    let serve = |listener: tokio::net::TcpListener,
                 app: Router,
                 mut rx: tokio::sync::watch::Receiver<bool>| async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            if !*rx.borrow() {
                let _ = rx.wait_for(|v| *v).await;
            }
        })
        .await
    };
    if let Some(extra) = extra {
        tokio::try_join!(
            serve(listener, app.clone(), shutdown.subscribe()),
            serve(extra, app, shutdown.subscribe())
        )?;
    } else {
        serve(listener, app, shutdown.subscribe()).await?;
    }
    if upgrading.load(std::sync::atomic::Ordering::Acquire) {
        return Err("verified update requested".into());
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn direct_lan_scope() {
        let lan = LanBind::parse("10.123.45.3/24", 8788).unwrap();
        let peer = |ip: &str| Some(ip.parse().unwrap());
        assert!(lan.allows("10.123.45.3:8788", peer("10.123.45.50")));
        assert!(!lan.allows("10.123.45.3:8788", peer("10.123.46.50")));
        assert!(!lan.allows("evil.example:8788", peer("10.123.45.50")));
        assert!(!lan.allows("10.123.45.3:8788", None));
        assert!(LanBind::parse("0.0.0.0/24", 8788).is_err());
        assert!(LanBind::parse("10.123.45.3/0", 8788).is_err());
    }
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
            meta: Arc::new(meta::Meta::open(&base.join("meta.db")).unwrap()),
            uploads: Arc::new(uploads::Uploads::open(&base.join("meta.db")).unwrap()),
            transfers: Arc::new(transfers::Transfers::open(&base.join("meta.db")).unwrap()),
            origin: None,
            proxy_peer: None,
            lan: None,
            update: Arc::new(update::Updater::new(base.clone(), base.clone())),
            shutdown: tokio::sync::watch::channel(false).0,
            upgrading: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            dav: Arc::new(dav::Dav::new()),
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

        // Real temporary-filesystem integration for newly added capabilities.
        let json_body = |v: serde_json::Value| Body::from(v.to_string());
        let doc = call(
            &app,
            Method::GET,
            "/api/text?path=docs%2Fa.txt",
            empty(),
            s,
            origin,
        )
        .await;
        assert_eq!(doc.0, 200);
        let doc: serde_json::Value = serde_json::from_slice(&doc.2).unwrap();
        let changed = serde_json::json!({"root":"local","path":"docs/a.txt","revision":doc["revision"],"text":"edited"});
        assert_eq!(
            call(
                &app,
                Method::POST,
                "/api/text",
                json_body(changed.clone()),
                s,
                origin
            )
            .await
            .0,
            204
        );
        assert_eq!(
            call(
                &app,
                Method::POST,
                "/api/text",
                json_body(changed),
                s,
                origin
            )
            .await
            .0,
            409
        );
        assert_eq!(std::fs::read(root.join("docs/a.txt")).unwrap(), b"edited");
        assert_eq!(
            call(
                &app,
                Method::POST,
                "/api/archive",
                json_body(
                    serde_json::json!({"root":"local","paths":["docs"],"target":"archive.zip"})
                ),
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
                "/api/extract",
                json_body(
                    serde_json::json!({"root":"local","path":"archive.zip","target":"unzipped"})
                ),
                s,
                origin
            )
            .await
            .0,
            201
        );
        assert_eq!(
            std::fs::read(root.join("unzipped/docs/a.txt")).unwrap(),
            b"edited"
        );
        assert_eq!(
            call(
                &app,
                Method::POST,
                "/api/favorites",
                json_body(serde_json::json!({"root":"local","path":"docs","on":true})),
                s,
                origin
            )
            .await
            .0,
            204
        );
        let fav = call(&app, Method::GET, "/api/favorites", empty(), s, origin).await;
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&fav.2).unwrap()[0]["path"],
            "docs"
        );
        let share = call(
            &app,
            Method::POST,
            "/api/shares",
            json_body(serde_json::json!({"root":"local","path":"docs/a.txt","seconds":3600})),
            s,
            origin,
        )
        .await;
        assert_eq!(share.0, 200);
        let share: serde_json::Value = serde_json::from_slice(&share.2).unwrap();
        let url = share["url"].as_str().unwrap();
        assert_eq!(
            call(&app, Method::GET, url, empty(), None, origin).await.2,
            b"edited"
        );
        let shares = call(&app, Method::GET, "/api/shares", empty(), s, origin).await;
        let shares: serde_json::Value = serde_json::from_slice(&shares.2).unwrap();
        assert_eq!(
            call(
                &app,
                Method::POST,
                "/api/shares/revoke",
                json_body(serde_json::json!({"id":shares[0]["id"]})),
                s,
                origin
            )
            .await
            .0,
            204
        );
        assert_eq!(
            call(&app, Method::GET, url, empty(), None, origin).await.0,
            404
        );
        let req =
            serde_json::json!({"root":"local","path":"resumed.bin","total":6,"tag":"fixture"});
        let started = call(
            &app,
            Method::POST,
            "/api/uploads",
            json_body(req.clone()),
            s,
            origin,
        )
        .await;
        assert_eq!(started.0, 200);
        let started: serde_json::Value = serde_json::from_slice(&started.2).unwrap();
        let id = started["id"].as_str().unwrap();
        let url = format!("/api/uploads/{id}");
        assert_eq!(
            call(
                &app,
                Method::PATCH,
                &format!("{url}?offset=0"),
                Body::from("abc"),
                s,
                origin
            )
            .await
            .0,
            200
        );
        assert!(!root.join("resumed.bin").exists());
        let resumed = call(
            &app,
            Method::POST,
            "/api/uploads",
            json_body(req),
            s,
            origin,
        )
        .await;
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&resumed.2).unwrap()["offset"],
            3
        );
        assert_eq!(
            call(
                &app,
                Method::PATCH,
                &format!("{url}?offset=0"),
                Body::from("bad"),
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
                Method::PATCH,
                &format!("{url}?offset=3"),
                Body::from("def"),
                s,
                origin
            )
            .await
            .0,
            200
        );
        assert_eq!(std::fs::read(root.join("resumed.bin")).unwrap(), b"abcdef");
        assert_eq!(
            call(&app, Method::DELETE, &url, empty(), s, origin).await.0,
            204
        );
        assert_eq!(std::fs::read(root.join("resumed.bin")).unwrap(), b"abcdef");
        let extra = base.join("extra");
        std::fs::create_dir(&extra).unwrap();
        assert_eq!(
            call(
                &app,
                Method::POST,
                "/api/settings/roots",
                json_body(
                    serde_json::json!({"id":"extra","label":"Extra","path":extra,"read_only":false})
                ),
                s,
                origin
            )
            .await
            .0,
            204
        );
        let copied=call(&app,Method::POST,"/api/batch",json_body(serde_json::json!({"root":"local","target_root":"extra","operation":"copy","items":[{"path":"docs/a.txt","target":"b.txt"}]})),s,origin).await;
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&copied.2).unwrap()[0]["status"],
            200
        );
        assert_eq!(std::fs::read(extra.join("b.txt")).unwrap(), b"edited");
        let moved=call(&app,Method::POST,"/api/batch",json_body(serde_json::json!({"root":"extra","target_root":"local","operation":"move","items":[{"path":"b.txt","target":"moved.txt"}]})),s,origin).await;
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&moved.2).unwrap()[0]["status"],
            200
        );
        assert_eq!(std::fs::read(root.join("moved.txt")).unwrap(), b"edited");
        assert!(!extra.join("b.txt").exists());
        let account = serde_json::json!({"name":"reader","password":value,"grants":[{"root":"local","read_only":true}]});
        assert_eq!(
            call(
                &app,
                Method::POST,
                "/api/settings/users",
                json_body(account),
                s,
                origin
            )
            .await
            .0,
            204
        );
        tokio::time::sleep(std::time::Duration::from_millis(1050)).await;
        let (code, read_headers, _) = call(
            &app,
            Method::POST,
            "/api/login",
            json_body(serde_json::json!({"username":"reader","password":value})),
            None,
            origin,
        )
        .await;
        assert_eq!(code, 204);
        let read_cookie = read_headers["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        assert_eq!(
            call(
                &app,
                Method::GET,
                "/api/files",
                empty(),
                Some(read_cookie),
                origin
            )
            .await
            .0,
            200
        );
        assert_eq!(
            call(
                &app,
                Method::GET,
                "/api/files?root=extra",
                empty(),
                Some(read_cookie),
                origin
            )
            .await
            .0,
            403
        );
        assert_eq!(
            call(
                &app,
                Method::POST,
                "/api/mkdir",
                json_body(serde_json::json!({"path":"denied"})),
                Some(read_cookie),
                origin
            )
            .await
            .0,
            403
        );
        assert_eq!(
            call(
                &app,
                Method::GET,
                "/api/settings/roots",
                empty(),
                Some(read_cookie),
                origin
            )
            .await
            .0,
            403
        );
        assert_eq!(
            call(
                &app,
                Method::POST,
                "/api/settings/users/delete",
                json_body(serde_json::json!({"id":"reader"})),
                s,
                origin
            )
            .await
            .0,
            204
        );
        assert_eq!(
            call(
                &app,
                Method::GET,
                "/api/files",
                empty(),
                Some(read_cookie),
                origin
            )
            .await
            .0,
            401
        );
        use base64::Engine;
        let authorization = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("admin:{value}"))
        );
        let dav_call = |method: &str, path: &str, body: Body, authorized: bool| {
            let mut r = Request::builder()
                .method(method)
                .uri(path)
                .header("host", "127.0.0.1:8788")
                .header("depth", "1");
            if authorized {
                r = r.header("authorization", &authorization);
            }
            let req = r.body(body).unwrap();
            let app = app.clone();
            async move {
                let r = app.oneshot(req).await.unwrap();
                let (parts, body) = r.into_parts();
                (
                    parts.status,
                    parts.headers,
                    body.collect().await.unwrap().to_bytes(),
                )
            }
        };
        let (code, h, _) = dav_call("OPTIONS", "/dav/local/", empty(), false).await;
        assert_eq!(code, 200);
        assert_eq!(h["dav"], "1");
        let (code, h, _) = dav_call("PROPFIND", "/dav/local/", empty(), false).await;
        assert_eq!(code, 401);
        assert_eq!(h["dav"], "1");
        let (code,_,xml)=dav_call("PROPFIND","/dav/local/",Body::from(r#"<D:propfind xmlns:D="DAV:" xmlns:X="urn:test"><D:prop><D:resourcetype/><D:getetag/><X:unknown/></D:prop></D:propfind>"#),true).await;
        assert_eq!(code, 207);
        let xml = std::str::from_utf8(&xml).unwrap();
        assert!(
            xml.contains("getetag")
                && xml.contains("404 Not Found")
                && xml.contains("/dav/local/docs/")
        );
        assert_eq!(
            dav_call("GET", "/dav/local/docs/a.txt", empty(), true)
                .await
                .2
                .as_ref(),
            b"edited"
        );
        assert_eq!(
            dav_call("PUT", "/dav/local/dav.txt", Body::from("dav"), true)
                .await
                .0,
            201
        );
        assert_eq!(
            dav_call("DELETE", "/dav/local/dav.txt", empty(), true)
                .await
                .0,
            204
        );
        assert!(!root.join("dav.txt").exists());
        assert_eq!(
            call(&app, Method::GET, "/api/update", empty(), s, origin)
                .await
                .0,
            200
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
