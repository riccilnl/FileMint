mod auth;
mod dav;
mod db;
mod files;
mod meta;
mod roots;
mod thumbs;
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
    trial_active: Arc<std::sync::atomic::AtomicBool>,
    dav: Arc<dav::Dav>,
    thumbs: Arc<thumbs::Thumbs>,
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
    match worker(move || {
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
async fn setup_status(State(state): State<AppState>) -> Result<Json<bool>, ApiError> {
    Ok(Json(worker(move || state.auth.needs_setup()).await?))
}
async fn setup(State(state): State<AppState>, Json(body): Json<Login>) -> Response {
    match worker(move || state.auth.setup(&body.password)).await {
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
    blocking(move || store.mkdir(&q.path)).await?;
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
) -> Result<Json<Vec<roots::RootInfo>>, ApiError> {
    Ok(Json(blocking(move || state.roots.list_for(&who)).await?))
}
async fn whoami(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
) -> Json<serde_json::Value> {
    Json(
        serde_json::json!({"name":who.name,"admin":who.is_admin(),"sharing_enabled":state.meta.sharing_enabled()}),
    )
}
#[derive(serde::Serialize, Deserialize)]
struct Features {
    sharing_enabled: bool,
}
async fn features(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
) -> Result<Json<Features>, ApiError> {
    admin(&who)?;
    Ok(Json(Features {
        sharing_enabled: state.meta.sharing_enabled(),
    }))
}
async fn features_save(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
    Json(q): Json<Features>,
) -> Result<Json<Features>, ApiError> {
    admin(&who)?;
    blocking(move || {
        state.meta.set_sharing(q.sharing_enabled)?;
        Ok(q)
    })
    .await
    .map(Json)
}
async fn root_configs(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
) -> Result<Json<Vec<roots::RootConfig>>, ApiError> {
    admin(&who)?;
    Ok(Json(blocking(move || state.roots.configs()).await?))
}
async fn root_save(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
    Json(q): Json<roots::RootConfig>,
) -> Result<StatusCode, ApiError> {
    admin(&who)?;
    blocking(move || state.roots.upsert(q)).await?;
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
    worker(move || {
        state.transfers.with_root_change(|| {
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
            Ok(())
        })
    })
    .await??;
    Ok(StatusCode::NO_CONTENT)
}
async fn users(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
) -> Result<Json<Vec<meta::UserInfo>>, ApiError> {
    admin(&who)?;
    Ok(Json(blocking(move || state.meta.users()).await?))
}
async fn user_save(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
    Json(q): Json<meta::UserInput>,
) -> Result<StatusCode, ApiError> {
    admin(&who)?;
    let name = q.name.clone();
    blocking(move || {
        state.meta.upsert_user(q, &state.roots)?;
        state.auth.revoke_user(&name);
        Ok::<_, io::Error>(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn user_delete(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
    Json(q): Json<Id>,
) -> Result<StatusCode, ApiError> {
    admin(&who)?;
    blocking(move || {
        state.meta.delete_user(&q.id)?;
        state.auth.revoke_user(&q.id);
        Ok(())
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn favorites(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
) -> Result<Json<Vec<meta::Location>>, ApiError> {
    Ok(Json(
        blocking(move || {
            Ok(state
                .meta
                .favorites(&who.name)?
                .into_iter()
                .filter(|l| state.roots.get_for(&who, &l.root, false).is_ok())
                .collect())
        })
        .await?,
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
    blocking(move || {
        let store = state.roots.get_for(&who, &q.location.root, false)?;
        if q.on {
            store.check_directory(&q.location.path)?;
        }
        state.meta.favorite(&who.name, &q.location, q.on)
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn text_read(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
    Query(q): Query<FileQuery>,
) -> Result<Json<files::TextDocument>, ApiError> {
    let store = access(&state, &who, &q.root, false)?;
    Ok(Json(blocking(move || store.read_text(&q.path)).await?))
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
    blocking(move || store.save_text(&q.path, &q.revision, &q.text)).await?;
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
    let result = worker(move || {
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
    .await?;
    Ok(Json(result))
}
async fn upload(
    Extension(who): Extension<meta::Identity>,
    State(state): State<AppState>,
    Query(q): Query<FileQuery>,
    body: Body,
) -> Result<StatusCode, ApiError> {
    let store = access(&state, &who, &q.root, true)?;
    receive_to_stage(store, q.path, body).await?;
    Ok(StatusCode::CREATED)
}
async fn receive_to_stage(
    store: Arc<files::Store>,
    path: String,
    mut body: Body,
) -> Result<(), ApiError> {
    let (stage, name, writer) = blocking(move || {
        let (stage, name) = store.upload_stage(&path)?;
        let writer = stage.writer()?;
        Ok((stage, name, writer))
    })
    .await?;
    let mut file = tokio::fs::File::from_std(writer);
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| (StatusCode::BAD_REQUEST, "upload interrupted"))?;
        if let Ok(data) = frame.into_data() {
            file.write_all(&data).await.map_err(error)?;
        }
    }
    file.flush().await.map_err(error)?;
    drop(file);
    blocking(move || stage.publish(&name)).await?;
    Ok(())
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
    Ok(Json(blocking(move || store.search(&q.path, &q.q)).await?))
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
    blocking(move || store.archive(&q.paths, &q.target)).await?;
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
    blocking(move || store.extract(&q.path, &q.target)).await?;
    Ok(StatusCode::CREATED)
}
async fn resume_start(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
    Json(q): Json<uploads::Start>,
) -> Result<Json<uploads::Progress>, ApiError> {
    Ok(Json(
        blocking(move || state.uploads.start(&who, &state.roots, q)).await?,
    ))
}
async fn resume_status(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<Json<uploads::Progress>, ApiError> {
    Ok(Json(
        blocking(move || state.uploads.status(&who, &state.roots, &id)).await?,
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
        blocking(move || {
            state
                .uploads
                .append(&who, &state.roots, &id, q.offset, &data)
        })
        .await?,
    ))
}
async fn resume_cancel(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<StatusCode, ApiError> {
    blocking(move || state.uploads.cancel(&who, &state.roots, &id)).await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn update_status(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
) -> Result<Json<update::Status>, ApiError> {
    admin(&who)?;
    Ok(Json(worker(move || state.update.status()).await?))
}
async fn update_stage(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
) -> Result<Json<update::Manifest>, ApiError> {
    admin(&who)?;
    Ok(Json(blocking(move || state.update.stage_online()).await?))
}
async fn update_apply(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
) -> Result<StatusCode, ApiError> {
    admin(&who)?;
    let updater = state.update.clone();
    blocking(move || updater.request_apply()).await?;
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
    Ok(Json(blocking(move || state.transfers.pending()).await?))
}
async fn recover_moves(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
) -> Result<Json<Vec<transfers::Recovery>>, ApiError> {
    admin(&who)?;
    Ok(Json(
        blocking(move || state.transfers.recover(&state.roots)).await?,
    ))
}
type ApiError = (StatusCode, &'static str);
async fn worker<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))
}
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, ApiError> {
    worker(f).await?.map_err(error)
}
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
    let entries = blocking(move || store.list(&q.path)).await?;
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
            "bmp" => "image/bmp",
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
async fn thumbnail(
    Extension(who): Extension<meta::Identity>,
    State(state): State<AppState>,
    Query(q): Query<FileQuery>,
) -> Result<Response, ApiError> {
    let format = thumbs::format(&q.path)
        .ok_or((StatusCode::UNSUPPORTED_MEDIA_TYPE, "thumbnail unavailable"))?;
    let store = access(&state, &who, &q.root, false)?;
    let permit = state
        .thumbs
        .gate
        .clone()
        .try_acquire_owned()
        .map_err(|_| (StatusCode::TOO_MANY_REQUESTS, "thumbnail busy"))?;
    let data = blocking(move || {
        let _permit = permit;
        let (file, _) = store.open(&q.path)?;
        state.thumbs.get(file, format)
    })
    .await?;
    Ok((
        [
            (header::CONTENT_TYPE, "image/jpeg"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        data,
    )
        .into_response())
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
    let (file, len) = blocking(move || store.open(&q.path)).await?;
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
    Ok(Json(blocking(move || state.meta.shares(&who.name)).await?))
}
async fn share_create(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
    Json(q): Json<ShareInput>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if !state.meta.sharing_enabled() {
        return Err((StatusCode::FORBIDDEN, "sharing disabled"));
    }
    if q.location.root.is_empty() {
        return Err((StatusCode::NOT_FOUND, "root not found"));
    }
    let (key, expires) = blocking(move || {
        let (root, store) = state.roots.get_for_config(&who, &q.location.root, false)?;
        let (file, _) = store.open(&q.location.path)?;
        state.meta.share(
            &who.name,
            &q.location,
            &root.path,
            &file_identity(&file)?,
            q.seconds,
        )
    })
    .await?;
    Ok(Json(
        serde_json::json!({"url":format!("/s/{key}"),"expires":expires}),
    ))
}
async fn share_revoke(
    State(state): State<AppState>,
    Extension(who): Extension<meta::Identity>,
    Json(q): Json<Id>,
) -> Result<StatusCode, ApiError> {
    blocking(move || state.meta.revoke_share(&who.name, &q.id)).await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn shared_file(
    State(state): State<AppState>,
    axum::extract::Path(key): axum::extract::Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let missing = (StatusCode::NOT_FOUND, "share unavailable");
    if !state.meta.sharing_enabled() {
        return Err(missing);
    }
    let meta = state.meta.clone();
    let (file, len, name) = worker(move || -> Result<_, ApiError> {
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
        let store = state
            .roots
            .get_bound_for(&who, &share.root, &share.root_path, false)
            .map_err(|_| missing)?;
        let name = attachment(&share.path);
        let (file, len) = store.open(&share.path).map_err(|_| missing)?;
        if file_identity(&file).map_err(|_| missing)? != share.file_id {
            return Err(missing);
        }
        Ok((file, len, name))
    })
    .await??;
    if !meta.sharing_enabled() {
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
    if !matches!(req.uri().path(), "/health" | "/version")
        && (state.upgrading.load(std::sync::atomic::Ordering::Acquire)
            || (state
                .trial_active
                .load(std::sync::atomic::Ordering::Acquire)
                && {
                    let update = state.update.clone();
                    let trial = worker(move || update.is_trial()).await.unwrap_or(true);
                    if !trial {
                        state
                            .trial_active
                            .store(false, std::sync::atomic::Ordering::Release);
                    }
                    trial
                }))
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
        let identity = if name == "admin" {
            meta::Identity::admin()
        } else {
            let meta = state.meta.clone();
            let Ok(Some(identity)) = blocking(move || meta.identity(&name)).await else {
                return StatusCode::UNAUTHORIZED.into_response();
            };
            identity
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
            "default-src 'self'; img-src 'self' blob:; object-src 'none'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'",
        ),
    );
    response
}
mod value_parser {
    pub struct Origin(pub String);
    impl std::str::FromStr for Origin {
        type Err = std::io::Error;
        fn from_str(s: &str) -> Result<Self, Self::Err> {
            let u: axum::http::Uri = s.parse().map_err(|_| std::io::ErrorKind::InvalidInput)?;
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
        .route("/api/settings/features", get(features).post(features_save))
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
        .route("/api/thumbnail", get(thumbnail))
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
    // Only cache on disk when the config directory is disjoint from the managed
    // default root. Roots already protect that directory from other root grants.
    let config_dir = config.canonicalize()?;
    let managed = root.canonicalize()?;
    let cache = (!managed.starts_with(&config_dir) && !config_dir.starts_with(&managed))
        .then(|| config_dir.join("thumbnail-cache-v1"));
    let updater = update::Updater::new(base, config);
    let trial_active = Arc::new(std::sync::atomic::AtomicBool::new(updater.is_trial()));
    let state = AppState {
        origin,
        proxy_peer,
        lan,
        update: Arc::new(updater),
        trial_active,
        shutdown: shutdown.clone(),
        upgrading: upgrading.clone(),
        dav: Arc::new(dav::Dav::new()),
        thumbs: Arc::new(thumbs::Thumbs::new(cache)),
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
    // Cleanup only terminal records; never remove a managed file or an unfinished receipt.
    let maintenance_meta = state.meta.clone();
    let maintenance_uploads = state.uploads.clone();
    let mut maintenance_stop = shutdown.subscribe();
    let maintenance_update = state.update.clone();
    let maintenance = tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(24 * 3600));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = maintenance_stop.changed() => break,
                _ = tick.tick() => {
                    let meta = maintenance_meta.clone();
                    let uploads = maintenance_uploads.clone();
                    let update = maintenance_update.clone();
                    match blocking(move || { if !update.is_trial() { meta.prune_expired()?; uploads.prune_completed()?; } Ok(()) }).await {
                        Ok(()) => {},
                        Err(_) => eprintln!("FileMint metadata maintenance failed"),
                    }
                }
            }
        }
    });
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
    let _ = maintenance.await;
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
mod http_tests;
