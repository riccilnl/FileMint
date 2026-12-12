use crate::{
    AppState, access, error,
    files::{Entry, Store},
    meta::Identity,
    stream_file,
};
use axum::{
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use http_body_util::BodyExt;
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant, UNIX_EPOCH},
};
use tokio::io::AsyncWriteExt;
pub struct Dav {
    cache: Mutex<HashMap<String, (String, String, Instant)>>,
    gate: Arc<tokio::sync::Semaphore>,
    failed: Mutex<Option<Instant>>,
}
impl Dav {
    pub fn new() -> Self {
        Self {
            cache: Mutex::new(HashMap::new()),
            gate: Arc::new(tokio::sync::Semaphore::new(4)),
            failed: Mutex::new(None),
        }
    }
    async fn identity(&self, state: &AppState, headers: &HeaderMap) -> Option<Identity> {
        let value = headers
            .get(header::AUTHORIZATION)?
            .to_str()
            .ok()?
            .strip_prefix("Basic ")?;
        if value.len() > 2048 {
            return None;
        }
        let bytes = STANDARD.decode(value).ok()?;
        let text = std::str::from_utf8(&bytes).ok()?;
        let (user, pass) = text.split_once(':')?;
        if user.len() > 64 || pass.len() > 1024 {
            return None;
        }
        let stored = if user == "admin" {
            String::new()
        } else {
            state.meta.credentials(user).ok()??
        };
        let key = format!("{:x}", Sha256::digest(value.as_bytes()));
        let marker = format!("{:x}", Sha256::digest(stored.as_bytes()));
        let cached = self
            .cache
            .lock()
            .ok()?
            .get(&key)
            .is_some_and(|(name, old, t)| {
                name == user && old == &marker && t.elapsed() < Duration::from_secs(60)
            });
        if !cached {
            if self
                .failed
                .lock()
                .ok()?
                .is_some_and(|t| t.elapsed() < Duration::from_millis(500))
            {
                return None;
            }
            let _permit = self.gate.clone().try_acquire_owned().ok()?;
            let auth = state.auth.clone();
            let name = user.to_owned();
            let password = pass.to_owned();
            let hash = stored;
            let verified = tokio::task::spawn_blocking(move || {
                if name == "admin" {
                    auth.verify_admin(&password)
                } else {
                    crate::auth::verify_hash(&hash, &password)
                }
            })
            .await
            .ok()?;
            if !verified {
                *self.failed.lock().ok()? = Some(Instant::now());
                return None;
            }
            let mut cache = self.cache.lock().ok()?;
            cache.retain(|_, (_, _, t)| t.elapsed() < Duration::from_secs(60));
            if cache.len() >= 128 {
                cache.clear();
            }
            cache.insert(key, (user.to_owned(), marker, Instant::now()));
        }
        state.meta.identity(user).ok()?
    }
}
fn parse_path(raw: &str) -> Option<(String, String)> {
    let tail = raw.strip_prefix("/dav/")?.trim_end_matches('/');
    let mut pieces = tail.split('/');
    let decode = |s: &str| -> Option<String> {
        let value = percent_decode_str(s).decode_utf8().ok()?.into_owned();
        if value.is_empty() || value == "." || value == ".." || value.contains(['/', '\\', '\0']) {
            return None;
        }
        Some(value)
    };
    let root = decode(pieces.next()?)?;
    let path = pieces.map(decode).collect::<Option<Vec<_>>>()?.join("/");
    Some((root, path))
}
fn href(root: &str, path: &str, dir: bool) -> String {
    let mut value = format!("/dav/{}", utf8_percent_encode(root, NON_ALPHANUMERIC));
    if !path.is_empty() {
        for part in path.split('/') {
            value.push('/');
            value.push_str(&utf8_percent_encode(part, NON_ALPHANUMERIC).to_string());
        }
    }
    if dir {
        value.push('/');
    }
    value
}
fn escape(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t'))
        .collect::<String>()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
const ALLOW: &str = "OPTIONS, PROPFIND, GET, HEAD, PUT, MKCOL, DELETE, COPY, MOVE";
fn dav_headers(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert("dav", header::HeaderValue::from_static("1"));
    response
        .headers_mut()
        .insert(header::ALLOW, header::HeaderValue::from_static(ALLOW));
    response
}
fn challenge() -> Response {
    dav_headers(
        (
            [(
                header::WWW_AUTHENTICATE,
                "Basic realm=\"FileMint\", charset=\"UTF-8\"",
            )],
            StatusCode::UNAUTHORIZED,
        )
            .into_response(),
    )
}
fn xml(status: StatusCode, body: String) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/xml; charset=utf-8")],
        body,
    )
        .into_response()
}
fn properties(
    entry: &Entry,
    root: &str,
    path: &str,
    requested: &[(String, String)],
    names_only: bool,
) -> String {
    let dir = entry.kind == "directory";
    let time = entry
        .modified
        .map(|n| httpdate::fmt_http_date(UNIX_EPOCH + Duration::from_secs(n)))
        .unwrap_or_default();
    let known = [
        (
            "resourcetype",
            if dir {
                "<D:collection/>".to_owned()
            } else {
                String::new()
            },
        ),
        (
            "displayname",
            escape(if entry.name.is_empty() {
                root
            } else {
                &entry.name
            }),
        ),
        (
            "getcontentlength",
            if dir {
                "0".into()
            } else {
                entry.size.to_string()
            },
        ),
        ("getlastmodified", time),
        ("getetag", escape(&entry.etag)),
        ("supportedlock", String::new()),
        ("lockdiscovery", String::new()),
        (
            "getcontenttype",
            if dir {
                "httpd/unix-directory".into()
            } else {
                "application/octet-stream".into()
            },
        ),
    ];
    let mut good = String::new();
    let mut bad = String::new();
    for (name, value) in &known {
        if requested.is_empty() || requested.iter().any(|(ns, x)| ns == "DAV:" && x == name) {
            if names_only {
                good.push_str(&format!("<D:{name}/>"));
            } else {
                good.push_str(&format!("<D:{name}>{value}</D:{name}>"));
            }
        }
    }
    for (ns, name) in requested {
        if ns != "DAV:" || !known.iter().any(|(n, _)| n == name) {
            if ns.is_empty() {
                bad.push_str(&format!("<{name} xmlns=\"\"/>"));
            } else {
                bad.push_str(&format!("<X:{name} xmlns:X=\"{}\"/>", escape(ns)));
            }
        }
    }
    let mut out = format!(
        "<D:response><D:href>{}</D:href>",
        escape(&href(root, path, dir))
    );
    if !good.is_empty() {
        out.push_str(&format!(
            "<D:propstat><D:prop>{good}</D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat>"
        ));
    }
    if !bad.is_empty() {
        out.push_str(&format!("<D:propstat><D:prop>{bad}</D:prop><D:status>HTTP/1.1 404 Not Found</D:status></D:propstat>"));
    }
    out.push_str("</D:response>");
    out
}
fn parse_properties(data: &[u8]) -> Result<(Vec<(String, String)>, bool), StatusCode> {
    if data.is_empty() || data.iter().all(|x| x.is_ascii_whitespace()) {
        return Ok((vec![], false));
    }
    let doc =
        roxmltree::Document::parse(std::str::from_utf8(data).map_err(|_| StatusCode::BAD_REQUEST)?)
            .map_err(|_| StatusCode::BAD_REQUEST)?;
    let root = doc.root_element();
    if root.tag_name().namespace() != Some("DAV:") || root.tag_name().name() != "propfind" {
        return Err(StatusCode::BAD_REQUEST);
    }
    if root.children().any(|n| {
        n.is_element()
            && n.tag_name().namespace() == Some("DAV:")
            && n.tag_name().name() == "propname"
    }) {
        return Ok((vec![], true));
    }
    let requested = root
        .children()
        .find(|n| {
            n.is_element()
                && n.tag_name().namespace() == Some("DAV:")
                && n.tag_name().name() == "prop"
        })
        .map(|n| {
            n.children()
                .filter(|x| x.is_element())
                .map(|x| {
                    (
                        x.tag_name().namespace().unwrap_or("").to_owned(),
                        x.tag_name().name().to_owned(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    Ok((requested, false))
}
async fn propfind(
    store: Arc<Store>,
    root: String,
    path: String,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, crate::ApiError> {
    let depth = match headers
        .get("depth")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("infinity")
    {
        "0" => 0,
        "1" => 1,
        _ => {
            return Ok(xml(
                StatusCode::FORBIDDEN,
                "<D:error xmlns:D=\"DAV:\"><D:propfind-finite-depth/></D:error>".into(),
            ));
        }
    };
    let data = axum::body::to_bytes(body, 64 * 1024)
        .await
        .map_err(|_| (StatusCode::PAYLOAD_TOO_LARGE, "propfind body"))?;
    let (requested, names_only) = parse_properties(&data).map_err(|s| (s, "invalid XML"))?;
    let result = tokio::task::spawn_blocking(move || -> std::io::Result<String> {
        let stat = store.stat(&path)?;
        let mut out = String::from(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?><D:multistatus xmlns:D=\"DAV:\">",
        );
        out.push_str(&properties(&stat, &root, &path, &requested, names_only));
        if depth == 1 && stat.kind == "directory" {
            for item in store.list(&path)? {
                if !matches!(item.kind, "file" | "directory") {
                    continue;
                }
                let full = if path.is_empty() {
                    item.name.clone()
                } else {
                    format!("{path}/{}", item.name)
                };
                out.push_str(&properties(&item, &root, &full, &requested, names_only));
            }
        }
        out.push_str("</D:multistatus>");
        Ok(out)
    })
    .await
    .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
    .map_err(error)?;
    Ok(xml(StatusCode::MULTI_STATUS, result))
}
async fn put(store: Arc<Store>, path: String, mut body: Body) -> Result<Response, crate::ApiError> {
    let (stage, name) = tokio::task::spawn_blocking(move || store.upload_stage(&path))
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
    Ok(StatusCode::CREATED.into_response())
}
async fn dispatch(
    state: AppState,
    req: Request,
    who: Identity,
    root: String,
    path: String,
) -> Result<Response, crate::ApiError> {
    let (parts, body) = req.into_parts();
    let method = parts.method.as_str();
    let write = matches!(method, "PUT" | "MKCOL" | "DELETE" | "MOVE");
    if matches!(method, "PUT" | "MKCOL" | "DELETE" | "COPY" | "MOVE") {
        let conditional = parts.headers.contains_key(header::IF_MATCH)
            || parts.headers.contains_key(header::IF_UNMODIFIED_SINCE)
            || parts.headers.contains_key("if");
        let none = parts
            .headers
            .get(header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok());
        if conditional || none.is_some_and(|v| !(method == "PUT" && v == "*")) {
            return Err((
                StatusCode::PRECONDITION_FAILED,
                "unsupported mutation precondition",
            ));
        }
    }
    let store = access(&state, &who, &root, write)?;
    match method {
        "OPTIONS" => Ok(StatusCode::OK.into_response()),
        "PROPFIND" => propfind(store, root, path, parts.headers, body).await,
        "GET" | "HEAD" => {
            let name = crate::attachment(&path);
            let (file, len) = tokio::task::spawn_blocking(move || store.open(&path))
                .await
                .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
                .map_err(error)?;
            let mut res = stream_file(file, len, None, name, parts.headers).await?;
            if method == "HEAD" {
                *res.body_mut() = Body::empty();
            }
            Ok(res)
        }
        "PUT" => put(store, path, body).await,
        "MKCOL" | "DELETE" => {
            let mkdir = method == "MKCOL";
            if mkdir
                && !axum::body::to_bytes(body, 64 * 1024)
                    .await
                    .map_err(|_| (StatusCode::PAYLOAD_TOO_LARGE, "MKCOL body"))?
                    .is_empty()
            {
                return Err((StatusCode::UNSUPPORTED_MEDIA_TYPE, "MKCOL body unsupported"));
            }

            tokio::task::spawn_blocking(move || {
                if mkdir {
                    store.mkdir(&path)
                } else {
                    store.remove(&path)
                }
            })
            .await
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
            .map_err(error)?;
            Ok(if mkdir {
                StatusCode::CREATED
            } else {
                StatusCode::NO_CONTENT
            }
            .into_response())
        }
        "COPY" | "MOVE" => {
            let destination = parts
                .headers
                .get("destination")
                .and_then(|v| v.to_str().ok())
                .ok_or((StatusCode::BAD_REQUEST, "missing destination"))?;
            let uri: Uri = destination
                .parse()
                .map_err(|_| (StatusCode::BAD_REQUEST, "invalid destination"))?;
            let host = parts
                .headers
                .get(header::HOST)
                .and_then(|v| v.to_str().ok());
            if uri.authority().is_some_and(|a| Some(a.as_str()) != host) || uri.query().is_some() {
                return Err((StatusCode::FORBIDDEN, "foreign destination"));
            }
            let (dest_root, dest_path) =
                parse_path(uri.path()).ok_or((StatusCode::BAD_REQUEST, "invalid destination"))?;
            let target = access(&state, &who, &dest_root, true)?;
            let moving = method == "MOVE";
            let depth = parts
                .headers
                .get("depth")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("infinity");
            if !matches!(depth, "0" | "infinity") || (moving && depth != "infinity") {
                return Err((StatusCode::BAD_REQUEST, "invalid depth"));
            }
            let shallow = depth == "0";
            tokio::task::spawn_blocking(move || {
                if moving {
                    state.transfers.execute(
                        &state.roots,
                        &who,
                        &root,
                        &path,
                        &dest_root,
                        &dest_path,
                    )
                } else {
                    if shallow && store.stat(&path)?.kind == "directory" {
                        target.mkdir(&dest_path)
                    } else {
                        store.copy_between(&path, &target, &dest_path)
                    }
                }
            })
            .await
            .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "worker failed"))?
            .map_err(error)?;
            Ok(StatusCode::CREATED.into_response())
        }
        _ => Ok(StatusCode::METHOD_NOT_ALLOWED.into_response()),
    }
}
pub async fn handle(State(state): State<AppState>, req: Request) -> Response {
    let Some((root, path)) = parse_path(req.uri().path()) else {
        return dav_headers(StatusCode::BAD_REQUEST.into_response());
    };
    // DAV class 1 only. No fake locks or silent overwrites.
    if req.method() == axum::http::Method::OPTIONS
        && req.headers().get(header::AUTHORIZATION).is_none()
    {
        return dav_headers(StatusCode::OK.into_response());
    }
    let Some(who) = state.dav.identity(&state, req.headers()).await else {
        return challenge();
    };
    dav_headers(
        dispatch(state, req, who, root, path)
            .await
            .unwrap_or_else(IntoResponse::into_response),
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paths() {
        assert_eq!(
            parse_path("/dav/local/a%20b/"),
            Some(("local".into(), "a b".into()))
        );
        assert!(parse_path("/dav/local/%2e%2e/").is_none());
        assert!(parse_path("/dav/local/a%2fb").is_none());
        assert!(parse_path("/dav/local/a//b").is_none());
    }
}
