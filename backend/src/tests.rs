//! HTTP tests that drive the full router with real, signed NIP-98 requests.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use k256::schnorr::SigningKey;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

use crate::auth::test_util::signed_auth;
use crate::storage::MAX_FILE_SIZE;
use crate::{Config, build_app};

const HOST: &str = "memes.test";
const BOUNDARY: &str = "test-boundary";

/// Directory removed again when the test ends.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("memes-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct User {
    key: SigningKey,
    pubkey: String,
}

impl User {
    fn new(seed: u8) -> Self {
        let key = SigningKey::from_bytes(&[seed; 32].into()).unwrap();
        let pubkey = hex::encode(key.verifying_key().to_bytes());
        Self { key, pubkey }
    }

    fn auth(&self, method: &str, path: &str, payload: Option<&[u8]>) -> String {
        let mut tags = vec![
            json!(["u", format!("http://{HOST}{path}")]),
            json!(["method", method]),
            // Keeps otherwise identical requests from sharing an event id.
            json!(["nonce", uuid::Uuid::new_v4().to_string()]),
        ];
        if let Some(bytes) = payload {
            tags.push(json!(["payload", hex::encode(Sha256::digest(bytes))]));
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        signed_auth(&self.key, tags.into(), now).0
    }
}

/// A router over fresh temp dirs. Members are `alice`, `bob` and the admin `dni`.
struct TestApp {
    router: Router,
    dir: TempDir,
    alice: User,
    bob: User,
    admin: User,
    stranger: User,
}

impl TestApp {
    async fn new() -> Self {
        Self::with_memes(None).await
    }

    /// `memes` pre-populates `memes.json`.
    async fn with_memes(memes: Option<Value>) -> Self {
        let dir = TempDir::new();
        let (alice, bob, admin, stranger) =
            (User::new(1), User::new(2), User::new(3), User::new(4));

        let uploads_dir = dir.0.join("uploads");
        let static_dir = dir.0.join("static");
        let nostr_json = dir.0.join("nostr.json");
        let members_json = dir.0.join("members.json");
        std::fs::create_dir(&uploads_dir).unwrap();
        std::fs::create_dir(&static_dir).unwrap();
        std::fs::write(
            static_dir.join("index.html"),
            "<!DOCTYPE html><html><head><title>app</title></head><body></body></html>",
        )
        .unwrap();
        let names = json!({"names": {
            "alice": alice.pubkey, "bob": bob.pubkey, "dni": admin.pubkey,
        }});
        std::fs::write(&nostr_json, names.to_string()).unwrap();
        std::fs::write(&members_json, json!({"members": []}).to_string()).unwrap();
        if let Some(memes) = memes {
            std::fs::write(uploads_dir.join("memes.json"), memes.to_string()).unwrap();
        }

        let router = build_app(Config {
            uploads_dir,
            static_dir,
            nostr_json,
            members_json,
        })
        .await
        .unwrap();
        Self {
            router,
            dir,
            alice,
            bob,
            admin,
            stranger,
        }
    }

    fn uploads(&self) -> PathBuf {
        self.dir.0.join("uploads")
    }

    async fn send(&self, request: Request<Body>) -> (StatusCode, String) {
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    async fn upload(
        &self,
        user: &User,
        name: &str,
        mime: &str,
        bytes: &[u8],
    ) -> (StatusCode, Value) {
        let mut body = format!(
            "--{BOUNDARY}\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\n\
             Content-Type: {mime}\r\n\r\n"
        )
        .into_bytes();
        body.extend_from_slice(bytes);
        body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());

        let request = Request::post("/api/upload")
            .header("host", HOST)
            .header(
                "authorization",
                user.auth("POST", "/api/upload", Some(bytes)),
            )
            .header(
                "content-type",
                format!("multipart/form-data; boundary={BOUNDARY}"),
            )
            .body(Body::from(body))
            .unwrap();
        let (status, body) = self.send(request).await;
        (status, serde_json::from_str(&body).unwrap())
    }

    /// Uploads a small PNG and returns its generated filename.
    async fn upload_png(&self, user: &User) -> String {
        let (status, body) = self.upload(user, "cat.png", "image/png", &png()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["filename"].as_str().unwrap().to_owned()
    }

    async fn list(&self) -> Vec<Value> {
        let request = Request::get("/api/memes").body(Body::empty()).unwrap();
        let (status, body) = self.send(request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        serde_json::from_str(&body).unwrap()
    }

    async fn delete(&self, user: &User, filename: &str) -> (StatusCode, Value) {
        let path = format!("/api/memes/{filename}");
        let request = Request::delete(&path)
            .header("host", HOST)
            .header("authorization", user.auth("DELETE", &path, None))
            .body(Body::empty())
            .unwrap();
        let (status, body) = self.send(request).await;
        (status, serde_json::from_str(&body).unwrap())
    }
}

fn png() -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    image::RgbImage::new(4, 4)
        .write_to(&mut out, image::ImageFormat::Png)
        .unwrap();
    out.into_inner()
}

fn thumb_of(filename: &str) -> String {
    let stem = Path::new(filename).file_stem().unwrap().to_str().unwrap();
    format!("{stem}_thumb.jpg")
}

async fn assert_nothing_stored(app: &TestApp) {
    assert!(app.list().await.is_empty());
    assert_eq!(std::fs::read_dir(app.uploads()).unwrap().count(), 0);
}

#[tokio::test]
async fn member_upload_shows_up_in_list() {
    let app = TestApp::new().await;
    assert!(app.list().await.is_empty());

    let (status, body) = app.upload(&app.alice, "cat.png", "image/png", &png()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let filename = body["filename"].as_str().unwrap();
    assert_eq!(body["url"], format!("/uploads/{filename}"));
    assert_eq!(body["uploader_pubkey"], app.alice.pubkey.as_str());
    assert_eq!(body["uploader_name"], "alice");

    let memes = app.list().await;
    assert_eq!(memes.len(), 1);
    assert_eq!(memes[0]["filename"], filename);
    assert_eq!(memes[0]["url"], body["url"]);
    assert_eq!(memes[0]["uploader_pubkey"], app.alice.pubkey.as_str());
    assert_eq!(memes[0]["uploader_name"], "alice");
    assert_eq!(memes[0]["mime_type"], "image/png");
    assert_eq!(std::fs::read(app.uploads().join(filename)).unwrap(), png());
    assert!(app.uploads().join(thumb_of(filename)).exists());
}

#[tokio::test]
async fn upload_extension_comes_from_mime_type_not_client_filename() {
    let app = TestApp::new().await;
    let (status, body) = app
        .upload(&app.alice, "evil.html", "image/png", &png())
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let filename = body["filename"].as_str().unwrap();
    assert!(filename.ends_with(".png"), "{filename}");

    let request = Request::get(format!("/uploads/{filename}"))
        .body(Body::empty())
        .unwrap();
    let response = app.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "image/png");
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
}

#[tokio::test]
async fn non_member_upload_is_forbidden() {
    let app = TestApp::new().await;
    let (status, body) = app
        .upload(&app.stranger, "cat.png", "image/png", &png())
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_nothing_stored(&app).await;
}

#[tokio::test]
async fn wrong_mime_type_is_refused() {
    let app = TestApp::new().await;
    let (status, body) = app
        .upload(&app.alice, "page.html", "text/html", b"<p>hi</p>")
        .await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{body}");
    assert_eq!(body["detail"], "MIME type not allowed: text/html");
    assert_nothing_stored(&app).await;
}

#[tokio::test]
async fn oversize_upload_is_refused() {
    let app = TestApp::new().await;
    // Just over the file limit: caught by the handler.
    let big = vec![0; MAX_FILE_SIZE + 1];
    let (status, body) = app.upload(&app.alice, "big.png", "image/png", &big).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");

    // Over the request body limit too: caught by the multipart parser.
    let huge = vec![0; MAX_FILE_SIZE + 2 * 1024 * 1024];
    let (status, body) = app.upload(&app.alice, "big.png", "image/png", &huge).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert_eq!(body["detail"], "Request payload is too large");

    assert_nothing_stored(&app).await;
}

#[tokio::test]
async fn malformed_multipart_upload_is_refused() {
    let app = TestApp::new().await;
    // The body ends in the middle of the part headers.
    let body = format!("--{BOUNDARY}\r\nContent-Disposition: form-data");
    let request = Request::post("/api/upload")
        .header("host", HOST)
        .header("authorization", app.alice.auth("POST", "/api/upload", None))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(Body::from(body))
        .unwrap();
    let (status, body) = app.send(request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_nothing_stored(&app).await;
}

#[tokio::test]
async fn owner_and_admin_may_delete() {
    let app = TestApp::new().await;
    for deleter in [&app.alice, &app.admin] {
        let filename = app.upload_png(&app.alice).await;
        let (status, body) = app.delete(deleter, &filename).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!({ "deleted": filename }));
        assert!(app.list().await.is_empty());
        assert!(!app.uploads().join(&filename).exists());
        assert!(!app.uploads().join(thumb_of(&filename)).exists());
    }
}

#[tokio::test]
async fn others_may_not_delete() {
    let app = TestApp::new().await;
    let filename = app.upload_png(&app.alice).await;
    for user in [&app.bob, &app.stranger] {
        let (status, body) = app.delete(user, &filename).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }
    assert_eq!(app.list().await.len(), 1);
    assert!(app.uploads().join(&filename).exists());
}

#[tokio::test]
async fn deleting_unknown_file_is_not_found() {
    let app = TestApp::new().await;
    app.upload_png(&app.alice).await;
    let (status, body) = app.delete(&app.alice, "nope.png").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(app.list().await.len(), 1);
}

#[tokio::test]
async fn share_page_escapes_meme_fields() {
    // Uploads can't produce these values, so plant them in the database.
    let app = TestApp::with_memes(Some(json!([{
        "filename": "a\"<b>&'.png",
        "uploader_name": "\"><script>alert('x')</script>&",
        "mime_type": "image/png",
    }, {
        "filename": "anon.png",
        "uploader_pubkey": "<i>\"'&xyz-rest",
        "mime_type": "image/png",
    }])))
    .await;

    let page = |path: &str| {
        let request = Request::get(path)
            .header("host", HOST)
            .body(Body::empty())
            .unwrap();
        app.send(request)
    };

    let (status, html) = page("/m/a%22%3Cb%3E%26%27.png").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains(
        "content=\"meme by @&quot;&gt;&lt;script&gt;alert(&#x27;x&#x27;)&lt;/script&gt;&amp; — "
    ));
    assert!(html.contains("content=\"http://memes.test/m/a&quot;&lt;b&gt;&amp;&#x27;.png\""));
    assert!(
        html.contains(
            "content=\"http://memes.test/uploads/a&quot;&lt;b&gt;&amp;&#x27;_thumb.jpg\""
        )
    );
    assert!(!html.contains("<script>"));
    assert!(!html.contains("<b>"));
    // The tags are injected into the frontend's index.html.
    assert!(html.contains("<title>app</title>"));

    // Without a name, the start of the pubkey is shown instead.
    let (status, html) = page("/m/anon.png").await;
    assert_eq!(status, StatusCode::OK, "{html}");
    assert!(html.contains("content=\"meme by @&lt;i&gt;&quot;&#x27;&amp;xy — "));
    assert!(!html.contains("<i>"));

    let (status, _) = page("/m/missing.png").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn share_page_links_the_thumbnail_matching_the_type() {
    let app = TestApp::with_memes(Some(json!([
        { "filename": "moving.gif", "mime_type": "image/gif" },
        { "filename": "still.png", "mime_type": "image/png" },
        { "filename": "photo.jpg", "mime_type": "image/jpeg" },
        { "filename": "clip.mp4", "mime_type": "video/mp4" },
    ])))
    .await;

    for (filename, thumb) in [
        ("moving.gif", "moving_thumb.gif"),
        ("still.png", "still_thumb.jpg"),
        ("photo.jpg", "photo_thumb.jpg"),
        ("clip.mp4", "clip_thumb.jpg"),
    ] {
        let request = Request::get(format!("/m/{filename}"))
            .header("host", HOST)
            .body(Body::empty())
            .unwrap();
        let (status, html) = app.send(request).await;
        assert_eq!(status, StatusCode::OK, "{html}");
        let url = format!("content=\"http://memes.test/uploads/{thumb}\"");
        for tag in ["property=\"og:image\"", "name=\"twitter:image\""] {
            assert!(html.contains(&format!("<meta {tag} {url} />")), "{html}");
        }
    }
}
