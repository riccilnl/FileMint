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
    crate::db::migrate(&base.join("meta.db")).unwrap();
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
        trial_active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        dav: Arc::new(dav::Dav::new()),
        thumbs: Arc::new(thumbs::Thumbs::new(None)),
    };
    let thumb_gate = state.thumbs.gate.clone();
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
    let (status, headers, _) = call(&app, Method::POST, "/api/login", body(), None, origin).await;
    assert_eq!(status, 204);
    let cookie = headers["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let s = Some(cookie);
    let whoami = call(&app, Method::GET, "/api/me", empty(), s, origin).await;
    let capabilities: serde_json::Value = serde_json::from_slice(&whoami.2).unwrap();
    assert_eq!(capabilities["preview_mimes"]["png"], "image/png");
    assert!(
        capabilities["thumbnail_exts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x == "png")
    );
    let permit = thumb_gate.try_acquire_owned().unwrap();
    let busy = call(
        &app,
        Method::GET,
        "/api/thumbnail?root=local&path=fixture.png",
        empty(),
        s,
        origin,
    )
    .await;
    assert_eq!(busy.0, 429);
    assert_eq!(busy.1["retry-after"], "1");
    drop(permit);
    // Thumbnail route must use the same root/session protections as download.
    image::RgbImage::from_pixel(800, 400, image::Rgb([80, 120, 40]))
        .save(root.join("fixture.png"))
        .unwrap();
    assert_eq!(
        call(
            &app,
            Method::GET,
            "/api/thumbnail?root=local&path=fixture.png",
            empty(),
            None,
            origin
        )
        .await
        .0,
        401
    );
    let response = call(
        &app,
        Method::GET,
        "/api/thumbnail?root=local&path=fixture.png",
        empty(),
        s,
        origin,
    )
    .await;
    assert_eq!(response.0, 200);
    assert_eq!(response.1["content-type"], "image/jpeg");
    assert_eq!(response.1["cache-control"], "no-store");
    let image = image::load_from_memory_with_format(&response.2, image::ImageFormat::Jpeg).unwrap();
    assert_eq!((image.width(), image.height()), (320, 160));
    let original = call(
        &app,
        Method::GET,
        "/api/download?root=local&path=fixture.png&preview=true",
        empty(),
        s,
        origin,
    )
    .await;
    assert_eq!(original.0, 200);
    assert_eq!(original.1["content-type"], "image/png");
    let original_image =
        image::load_from_memory_with_format(&original.2, image::ImageFormat::Png).unwrap();
    assert_eq!(
        (original_image.width(), original_image.height()),
        (800, 400)
    );

    std::os::unix::fs::symlink(root.join("fixture.png"), root.join("link.png")).unwrap();
    assert_eq!(
        call(
            &app,
            Method::GET,
            "/api/thumbnail?root=local&path=link.png",
            empty(),
            s,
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
            "/api/thumbnail?root=local&path=../fixture.png",
            empty(),
            s,
            origin
        )
        .await
        .0,
        400
    );
    std::fs::remove_file(root.join("link.png")).unwrap();
    std::fs::remove_file(root.join("fixture.png")).unwrap();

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
            json_body(serde_json::json!({"root":"local","paths":["docs"],"target":"archive.zip"})),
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
            json_body(serde_json::json!({"root":"local","path":"archive.zip","target":"unzipped"})),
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
    let setting = |enabled| json_body(serde_json::json!({"sharing_enabled":enabled}));
    assert_eq!(
        call(
            &app,
            Method::POST,
            "/api/settings/features",
            setting(false),
            None,
            origin
        )
        .await
        .0,
        401
    );
    assert_eq!(
        call(
            &app,
            Method::POST,
            "/api/settings/features",
            setting(false),
            s,
            "http://wrong.example"
        )
        .await
        .0,
        403
    );
    assert_eq!(
        call(
            &app,
            Method::POST,
            "/api/settings/features",
            setting(false),
            s,
            origin
        )
        .await
        .0,
        200
    );
    let identity = call(&app, Method::GET, "/api/me", empty(), s, origin).await;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&identity.2).unwrap()["sharing_enabled"],
        false
    );
    for method in [Method::GET, Method::HEAD] {
        assert_eq!(call(&app, method, url, empty(), None, origin).await.0, 404);
    }
    assert_eq!(
        call(&app, Method::GET, "/api/shares", empty(), s, origin)
            .await
            .0,
        403
    );
    assert_eq!(
        call(
            &app,
            Method::POST,
            "/api/shares",
            json_body(serde_json::json!({"root":"local","path":"docs/a.txt","seconds":3600})),
            s,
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
            "/api/shares/revoke",
            json_body(serde_json::json!({"id":shares[0]["id"]})),
            s,
            origin
        )
        .await
        .0,
        403
    );
    assert_eq!(
        call(&app, Method::GET, "/api/files", empty(), s, origin)
            .await
            .0,
        200
    );
    // Reopen the same DB as a restarted server would.
    let reopened = meta::Meta::open(&base.join("meta.db")).unwrap();
    assert!(!reopened.sharing_enabled());
    assert!(reopened.shares("admin").is_err());
    drop(reopened);
    assert_eq!(
        call(
            &app,
            Method::POST,
            "/api/settings/features",
            setting(true),
            s,
            origin
        )
        .await
        .0,
        200
    );
    assert_eq!(
        call(&app, Method::GET, url, empty(), None, origin).await.2,
        b"edited"
    );
    assert!(
        meta::Meta::open(&base.join("meta.db"))
            .unwrap()
            .sharing_enabled()
    );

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
    let req = serde_json::json!({"root":"local","path":"resumed.bin","total":6,"tag":"fixture"});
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
            "/api/settings/features",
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
            "/api/settings/features",
            setting(false),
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
