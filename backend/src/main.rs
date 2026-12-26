mod auth;
mod error;
mod health;
mod members;
mod storage;
#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, Multipart, Path, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{Html, IntoResponse};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use tower_http::services::ServeDir;
use tower_http::set_header::SetResponseHeader;
use tower_http::trace::TraceLayer;

use error::ApiError;
use members::Members;
use storage::{MAX_FILE_SIZE, Storage, thumb_filename};

struct AppState {
    members: Members,
    admin_pubkey: Option<String>,
    storage: Storage,
    static_dir: PathBuf,
    seen_events: auth::SeenEvents,
}

type AppResult<T> = Result<T, ApiError>;

fn env_path(key: &str, default: &str) -> PathBuf {
    std::env::var_os(key)
        .map(PathBuf::from)
        .unwrap_or_else(|| default.into())
}

/// Public base URL as seen by the client (honours X-Forwarded-Proto like
/// uvicorn's `--proxy-headers`), without trailing slash.
fn base_url(headers: &HeaderMap) -> String {
    let header = |k: &str| headers.get(k).and_then(|v| v.to_str().ok());
    let scheme = header("x-forwarded-proto")
        .and_then(|v| v.split(',').next())
        .map(str::trim)
        .unwrap_or("http");
    let host = header("host").unwrap_or("localhost");
    format!("{scheme}://{host}")
}

fn authorization(headers: &HeaderMap) -> AppResult<&str> {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| ApiError::new(422, "Missing authorization header"))
}

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            c => out.push(c),
        }
    }
    out
}

async fn list_memes(State(st): State<Arc<AppState>>) -> AppResult<Json<Vec<storage::Meme>>> {
    Ok(Json(
        st.storage.get_memes().await.map_err(ApiError::internal)?,
    ))
}

async fn upload_meme(
    State(st): State<Arc<AppState>>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> AppResult<Json<Value>> {
    let authorization = authorization(&headers)?;

    let mut file = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| ApiError::new(e.status().as_u16(), e.body_text()))?
    {
        if field.name() != Some("file") {
            continue;
        }
        let Some(name) = field.file_name().map(str::to_owned) else {
            return Err(ApiError::new(422, "Field 'file' must be a file upload"));
        };
        let content_type = field.content_type().map(str::to_owned);
        let bytes = field
            .bytes()
            .await
            .map_err(|e| ApiError::new(e.status().as_u16(), e.body_text()))?;
        file = Some((name, content_type, bytes));
        break;
    }
    let (original_name, content_type, bytes) =
        file.ok_or_else(|| ApiError::new(422, "Missing file field"))?;

    if bytes.len() > MAX_FILE_SIZE {
        return Err(ApiError::new(413, "File too large (max 50 MB)"));
    }

    let mime = storage::validate_mime(content_type.as_deref(), &original_name)
        .map_err(|e| ApiError::new(415, e))?;

    let expected_url = format!("{}/api/upload", base_url(&headers));
    let pubkey = auth::validate_upload(
        authorization,
        &expected_url,
        &bytes,
        &st.members.pubkeys,
        &st.seen_events,
    )?;
    let name = st.members.names.get(&pubkey).map(String::as_str);
    let avatar = st.members.avatars.get(&pubkey).map(String::as_str);

    let (filename, url) = st
        .storage
        .save_upload(&bytes, &mime)
        .await
        .map_err(ApiError::internal)?;
    st.storage.generate_thumbnail(&filename, &mime).await;
    st.storage
        .append_meme(&filename, &url, &pubkey, &mime, name, avatar)
        .await
        .map_err(ApiError::internal)?;

    tracing::info!(
        "Upload: {filename} by {} ({})",
        name.unwrap_or("unknown"),
        &pubkey[..8.min(pubkey.len())]
    );
    Ok(Json(json!({
        "filename": filename,
        "url": url,
        "uploader_pubkey": pubkey,
        "uploader_name": name,
    })))
}

async fn meme_og_page(
    State(st): State<Arc<AppState>>,
    Path(filename): Path<String>,
    headers: HeaderMap,
) -> AppResult<impl IntoResponse> {
    let meme = st
        .storage
        .find(&filename)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| ApiError::not_found("Meme"))?;

    let base = base_url(&headers);
    let mime = meme.get("mime_type").and_then(Value::as_str).unwrap_or("");
    let thumb = thumb_filename(&filename, mime);
    let og_image = html_escape(&format!("{base}/uploads/{thumb}"));
    let og_url = html_escape(&format!("{base}/m/{filename}"));
    let uploader = meme
        .get("uploader_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            meme.get("uploader_pubkey")
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(8)
                .collect()
        });
    let title = html_escape(&format!("meme by @{uploader} — 600 000 000 000 memes"));

    let og_tags = format!(
        "  <meta property=\"og:title\" content=\"{title}\" />\n\
         \x20 <meta property=\"og:image\" content=\"{og_image}\" />\n\
         \x20 <meta property=\"og:url\" content=\"{og_url}\" />\n\
         \x20 <meta property=\"og:type\" content=\"website\" />\n\
         \x20 <meta name=\"twitter:card\" content=\"summary_large_image\" />\n\
         \x20 <meta name=\"twitter:image\" content=\"{og_image}\" />\n"
    );

    let page = match tokio::fs::read_to_string(st.static_dir.join("index.html")).await {
        Ok(index) => index.replacen("</head>", &format!("{og_tags}</head>"), 1),
        Err(_) => format!("<!DOCTYPE html><html><head>{og_tags}</head><body></body></html>"),
    };
    Ok(Html(page))
}

async fn delete_meme(
    State(st): State<Arc<AppState>>,
    Path(filename): Path<String>,
    headers: HeaderMap,
) -> AppResult<Json<Value>> {
    let authorization = authorization(&headers)?;
    let expected_url = format!("{}/api/memes/{filename}", base_url(&headers));
    let pubkey = auth::validate_delete(
        authorization,
        &expected_url,
        &st.members.pubkeys,
        &st.seen_events,
    )?;

    let meme = st
        .storage
        .find(&filename)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| ApiError::not_found("Meme"))?;
    let owner = meme.get("uploader_pubkey").and_then(Value::as_str);
    if owner != Some(pubkey.as_str()) && st.admin_pubkey.as_deref() != Some(pubkey.as_str()) {
        return Err(ApiError::new(403, "Not allowed to delete this meme"));
    }

    if !st
        .storage
        .delete_meme(&filename)
        .await
        .map_err(ApiError::internal)?
    {
        return Err(ApiError::not_found("Meme"));
    }

    let name = st
        .members
        .names
        .get(&pubkey)
        .map(String::as_str)
        .unwrap_or("unknown");
    tracing::info!(
        "Delete: {filename} by {name} ({})",
        &pubkey[..8.min(pubkey.len())]
    );
    Ok(Json(json!({ "deleted": filename })))
}

struct Config {
    uploads_dir: PathBuf,
    static_dir: PathBuf,
    nostr_json: PathBuf,
    members_json: PathBuf,
}

/// Loads members and storage and wires up all routes.
async fn build_app(config: Config) -> std::io::Result<Router> {
    let Config {
        uploads_dir,
        static_dir,
        nostr_json,
        members_json,
    } = config;
    let members = Members::load(&nostr_json, &members_json);
    let admin_pubkey = members
        .names
        .iter()
        .find(|(_, n)| n.as_str() == "dni")
        .map(|(pk, _)| pk.clone());
    let storage = Storage::new(uploads_dir)?;

    // Like the original lifespan hook: finish backfilling before accepting requests.
    storage.backfill_thumbnails().await;

    // Uploads are user content: browsers must not sniff them into HTML.
    let uploads = SetResponseHeader::overriding(
        ServeDir::new(storage.uploads_dir()),
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    let state = Arc::new(AppState {
        members,
        admin_pubkey,
        storage,
        static_dir: static_dir.clone(),
        seen_events: auth::SeenEvents::default(),
    });

    let mut app = Router::new()
        .route("/healthz", get(health::healthz))
        .route("/api/memes", get(list_memes))
        .route(
            "/api/upload",
            // Allow some multipart overhead so slightly-oversized files get a proper 413 JSON error.
            post(upload_meme).layer(DefaultBodyLimit::max(MAX_FILE_SIZE + 1024 * 1024)),
        )
        .route("/api/memes/{filename}", delete(delete_meme))
        .route("/m/{filename}", get(meme_og_page))
        .nest_service("/uploads", uploads);
    if static_dir.exists() {
        app = app.fallback_service(ServeDir::new(&static_dir));
    }
    Ok(app.with_state(state).layer(TraceLayer::new_for_http()))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,tower_http=info".into()),
        )
        .init();

    let app = build_app(Config {
        uploads_dir: env_path("UPLOADS_DIR", "/app/uploads"),
        static_dir: env_path("STATIC_DIR", "/app/static"),
        nostr_json: env_path("NOSTR_JSON", "/app/nostr.json"),
        members_json: env_path("MEMBERS_JSON", "/app/members.json"),
    })
    .await?;

    let addr = std::env::var("BIND_ADDR").unwrap_or_else(|_| "0.0.0.0:8000".into());
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!("listening on {addr}");
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let ctrl_c = tokio::signal::ctrl_c();
            let mut term =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .expect("signal handler");
            tokio::select! { _ = ctrl_c => {}, _ = term.recv() => {} }
        })
        .await?;
    Ok(())
}
