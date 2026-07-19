//! Dead-simple room-based file uploader.
//!
//! One Rust Lambda behind a Function URL. It does exactly three things:
//!   * serves a single static HTML page (the whole UI),
//!   * hands out S3 presigned URLs so the browser uploads/downloads bytes
//!     directly to/from S3 (this function never touches file contents),
//!   * lists the files in a room.
//!
//! Files live under `rooms/<code>/<filename>` in a single S3 bucket.
//! Configuration is entirely via environment variables so the infra is yours:
//!   * `BUCKET_NAME`     (required) target S3 bucket
//!   * `URL_TTL_SECS`    (optional) presigned-URL lifetime, default 900s
//!   * `MAX_UPLOAD_BYTES`(optional) advisory max size shown/enforced client-side

use std::time::Duration;

use aws_sdk_s3::presigning::PresigningConfig;
use aws_sdk_s3::Client as S3Client;
use lambda_http::{run, service_fn, Body, Error, Request, RequestExt, Response};
use serde::Serialize;
use serde_json::json;

const DEFAULT_TTL_SECS: u64 = 900;

struct AppState {
    s3: S3Client,
    bucket: String,
    ttl: Duration,
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .without_time() // CloudWatch already timestamps each line
        .init();

    // `FILES_BUCKET` is what the spawned `Function -> Bucket` connection injects
    // (env var is `<BUCKET_NAME>_BUCKET`); `BUCKET_NAME` is honored as a fallback
    // for manual deploys.
    let bucket = std::env::var("FILES_BUCKET")
        .or_else(|_| std::env::var("BUCKET_NAME"))
        .map_err(|_| Error::from("FILES_BUCKET (or BUCKET_NAME) environment variable is required"))?;

    let ttl_secs = std::env::var("URL_TTL_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_TTL_SECS);

    let config = aws_config::load_from_env().await;
    let state = AppState {
        s3: S3Client::new(&config),
        bucket,
        ttl: Duration::from_secs(ttl_secs),
    };

    // Leak the state so the closure can borrow it for 'static without Arc juggling.
    // There is exactly one AppState for the lifetime of the Lambda execution env.
    let state: &'static AppState = Box::leak(Box::new(state));

    run(service_fn(move |req: Request| handler(state, req))).await
}

async fn handler(state: &'static AppState, req: Request) -> Result<Response<Body>, Error> {
    let method = req.method().as_str().to_owned();
    let path = req.uri().path().to_owned();

    let result = match (method.as_str(), path.as_str()) {
        ("GET", "/") => Ok(html_page()),
        ("GET", "/api/list") => list_files(state, &req).await,
        ("POST", "/api/upload-url") => upload_url(state, &req).await,
        ("GET", "/api/download-url") => download_url(state, &req).await,
        ("GET", "/health") => json_ok(&json!({ "ok": true })),
        _ => Err(ApiError::not_found("route not found")),
    };

    Ok(result.unwrap_or_else(|e| e.into_response()))
}

// ---------------------------------------------------------------------------
// Endpoints
// ---------------------------------------------------------------------------

/// GET /api/list?room=CODE  ->  { files: [{ name, size, lastModified }] }
async fn list_files(state: &AppState, req: &Request) -> Result<Response<Body>, ApiError> {
    let room = room_from_query(req)?;
    let prefix = format!("rooms/{room}/");

    let resp = state
        .s3
        .list_objects_v2()
        .bucket(&state.bucket)
        .prefix(&prefix)
        .send()
        .await
        .map_err(|e| ApiError::internal(format!("s3 list failed: {e}")))?;

    #[derive(Serialize)]
    struct FileEntry {
        name: String,
        size: i64,
        #[serde(rename = "lastModified")]
        last_modified: Option<String>,
    }

    let files: Vec<FileEntry> = resp
        .contents()
        .iter()
        .filter_map(|obj| {
            let key = obj.key()?;
            // Strip the "rooms/<code>/" prefix to get the bare filename.
            let name = key.strip_prefix(&prefix)?.to_string();
            if name.is_empty() {
                return None; // skip the folder placeholder, if any
            }
            Some(FileEntry {
                name,
                size: obj.size().unwrap_or(0),
                last_modified: obj.last_modified().map(|t| t.to_string()),
            })
        })
        .collect();

    json_ok(&json!({ "files": files }))
}

/// POST /api/upload-url  body: { room, filename }  ->  { url, key }
async fn upload_url(state: &AppState, req: &Request) -> Result<Response<Body>, ApiError> {
    #[derive(serde::Deserialize)]
    struct Req {
        room: String,
        filename: String,
    }

    let body = req.body();
    let parsed: Req = serde_json::from_slice(body)
        .map_err(|_| ApiError::bad_request("invalid JSON body; expected { room, filename }"))?;

    let room = sanitize_room(&parsed.room)?;
    let filename = sanitize_filename(&parsed.filename)?;
    let key = format!("rooms/{room}/{filename}");

    let presigned = state
        .s3
        .put_object()
        .bucket(&state.bucket)
        .key(&key)
        .presigned(presign_config(state.ttl)?)
        .await
        .map_err(|e| ApiError::internal(format!("presign put failed: {e}")))?;

    json_ok(&json!({ "url": presigned.uri().to_string(), "key": key }))
}

/// GET /api/download-url?room=CODE&filename=NAME  ->  { url }
async fn download_url(state: &AppState, req: &Request) -> Result<Response<Body>, ApiError> {
    let room = room_from_query(req)?;
    let filename = req
        .query_string_parameters_ref()
        .and_then(|q| q.first("filename").map(str::to_owned))
        .ok_or_else(|| ApiError::bad_request("missing 'filename' query parameter"))?;
    let filename = sanitize_filename(&filename)?;
    let key = format!("rooms/{room}/{filename}");

    let presigned = state
        .s3
        .get_object()
        .bucket(&state.bucket)
        .key(&key)
        .presigned(presign_config(state.ttl)?)
        .await
        .map_err(|e| ApiError::internal(format!("presign get failed: {e}")))?;

    json_ok(&json!({ "url": presigned.uri().to_string() }))
}

// ---------------------------------------------------------------------------
// Validation / helpers
// ---------------------------------------------------------------------------

fn presign_config(ttl: Duration) -> Result<PresigningConfig, ApiError> {
    PresigningConfig::expires_in(ttl)
        .map_err(|e| ApiError::internal(format!("bad presign config: {e}")))
}

fn room_from_query(req: &Request) -> Result<String, ApiError> {
    let raw = req
        .query_string_parameters_ref()
        .and_then(|q| q.first("room").map(str::to_owned))
        .ok_or_else(|| ApiError::bad_request("missing 'room' query parameter"))?;
    sanitize_room(&raw)
}

/// Room codes: letters, digits, dash, underscore. Keeps them safe as S3 prefixes
/// and prevents path traversal into other rooms.
fn sanitize_room(raw: &str) -> Result<String, ApiError> {
    let room = raw.trim();
    if room.is_empty() || room.len() > 64 {
        return Err(ApiError::bad_request("room code must be 1-64 characters"));
    }
    if !room
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(ApiError::bad_request(
            "room code may only contain letters, digits, '-' and '_'",
        ));
    }
    Ok(room.to_string())
}

/// Filenames: reject anything that could escape the room prefix or hide slashes.
fn sanitize_filename(raw: &str) -> Result<String, ApiError> {
    let name = raw.trim();
    if name.is_empty() || name.len() > 255 {
        return Err(ApiError::bad_request("filename must be 1-255 characters"));
    }
    if name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err(ApiError::bad_request(
            "filename may not contain '/', '\\' or '..'",
        ));
    }
    if name.contains('\0') {
        return Err(ApiError::bad_request("filename contains invalid characters"));
    }
    Ok(name.to_string())
}

fn json_ok<T: Serialize>(value: &T) -> Result<Response<Body>, ApiError> {
    let body = serde_json::to_string(value)
        .map_err(|e| ApiError::internal(format!("serialize failed: {e}")))?;
    Response::builder()
        .status(200)
        .header("content-type", "application/json")
        .header("cache-control", "no-store")
        .body(Body::from(body))
        .map_err(|e| ApiError::internal(format!("response build failed: {e}")))
}

fn html_page() -> Response<Body> {
    Response::builder()
        .status(200)
        .header("content-type", "text/html; charset=utf-8")
        .body(Body::from(INDEX_HTML))
        .expect("static html response is always valid")
}

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

struct ApiError {
    status: u16,
    message: String,
}

impl ApiError {
    fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
    fn bad_request(m: impl Into<String>) -> Self {
        Self::new(400, m)
    }
    fn not_found(m: impl Into<String>) -> Self {
        Self::new(404, m)
    }
    fn internal(m: impl Into<String>) -> Self {
        // Log the detail; return the detail too since this is a private tool.
        tracing::error!("{}", m.into());
        Self::new(500, "internal error")
    }

    fn into_response(self) -> Response<Body> {
        let body = json!({ "error": self.message }).to_string();
        Response::builder()
            .status(self.status)
            .header("content-type", "application/json")
            .header("cache-control", "no-store")
            .body(Body::from(body))
            .expect("error response is always valid")
    }
}

const INDEX_HTML: &str = include_str!("index.html");
