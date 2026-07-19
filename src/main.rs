//! Room-based file uploader.
//!
//! One Rust Lambda behind an API Gateway HTTP API. It:
//!   * serves a single static HTML page (the whole UI),
//!   * hands out S3 presigned URLs so the browser uploads/downloads bytes
//!     directly to/from S3 (this function never touches file contents),
//!   * lists the files in a room, and (for admins) all rooms.
//!
//! Access model:
//!   * Anyone with a room code can upload/download files in an *existing* room.
//!   * Only an admin (who supplies the admin password) can create rooms,
//!     delete files, delete rooms, or list every room.
//!
//! Files live under `rooms/<code>/<filename>` in a single S3 bucket. A room
//! "exists" iff the marker object `rooms/<code>/.room` is present.
//!
//! Configuration via environment variables:
//!   * `FILES_BUCKET` / `BUCKET_NAME`  (required) target S3 bucket
//!   * `ADMINPW_SECRET_ARN`            (required) Secrets Manager ARN whose
//!     JSON value holds `{ "password": "..." }`
//!   * `URL_TTL_SECS`                  (optional) presigned-URL lifetime (900s)

use std::time::Duration;

use aws_sdk_s3::presigning::PresigningConfig;
use aws_sdk_s3::Client as S3Client;
use aws_sdk_secretsmanager::Client as SecretsClient;
use lambda_http::{run, service_fn, Body, Error, Request, RequestExt, Response};
use serde::Serialize;
use serde_json::json;

const DEFAULT_TTL_SECS: u64 = 900;
const ROOM_MARKER: &str = ".room";
const ADMIN_HEADER: &str = "x-admin-password";

struct AppState {
    s3: S3Client,
    secrets: SecretsClient,
    /// ARN of the Secrets Manager secret holding `{ "password": "..." }`.
    secret_arn: String,
    bucket: String,
    ttl: Duration,
}

impl AppState {
    /// Fetch the admin password fresh from Secrets Manager on every call, so a
    /// password change takes effect immediately with no redeploy or cold start.
    async fn current_admin_password(&self) -> Result<String, ApiError> {
        let resp = self
            .secrets
            .get_secret_value()
            .secret_id(&self.secret_arn)
            .send()
            .await
            .map_err(|e| ApiError::internal(format!("failed to read admin secret: {e}")))?;

        let raw = resp
            .secret_string()
            .ok_or_else(|| ApiError::internal("admin secret has no string value"))?;

        // The secret is a JSON document; pull out the "password" key.
        let doc: serde_json::Value = serde_json::from_str(raw)
            .map_err(|e| ApiError::internal(format!("admin secret is not valid JSON: {e}")))?;

        let password = doc
            .get("password")
            .and_then(|v| v.as_str())
            .ok_or_else(|| ApiError::internal("admin secret is missing the 'password' key"))?;

        Ok(password.to_string())
    }
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .without_time() // CloudWatch already timestamps each line
        .init();

    let bucket = std::env::var("FILES_BUCKET")
        .or_else(|_| std::env::var("BUCKET_NAME"))
        .map_err(|_| Error::from("FILES_BUCKET (or BUCKET_NAME) environment variable is required"))?;

    // The Function->Secret connection injects this ARN and grants GetSecretValue.
    let secret_arn = std::env::var("ADMINPW_SECRET_ARN")
        .map_err(|_| Error::from("ADMINPW_SECRET_ARN environment variable is required"))?;

    let ttl_secs = std::env::var("URL_TTL_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_TTL_SECS);

    let config = aws_config::load_from_env().await;
    let state = AppState {
        s3: S3Client::new(&config),
        secrets: SecretsClient::new(&config),
        secret_arn,
        bucket,
        ttl: Duration::from_secs(ttl_secs),
    };

    // One AppState for the lifetime of this execution environment.
    let state: &'static AppState = Box::leak(Box::new(state));

    run(service_fn(move |req: Request| handler(state, req))).await
}

async fn handler(state: &'static AppState, req: Request) -> Result<Response<Body>, Error> {
    let method = req.method().as_str().to_owned();
    let path = req.uri().path().to_owned();

    let result = match (method.as_str(), path.as_str()) {
        ("GET", "/") => Ok(html_page()),
        ("GET", "/health") => json_ok(&json!({ "ok": true })),

        // Open to anyone with a room code (room must exist).
        ("GET", "/api/list") => list_files(state, &req).await,
        ("POST", "/api/upload-url") => upload_url(state, &req).await,
        ("GET", "/api/download-url") => download_url(state, &req).await,

        // Admin only.
        ("GET", "/api/session") => admin_session(state, &req).await,
        ("GET", "/api/rooms") => list_rooms(state, &req).await,
        ("POST", "/api/rooms/create") => create_room(state, &req).await,
        ("POST", "/api/rooms/delete") => delete_room(state, &req).await,
        ("POST", "/api/delete") => delete_file(state, &req).await,

        _ => Err(ApiError::not_found("route not found")),
    };

    Ok(result.unwrap_or_else(|e| e.into_response()))
}

// ---------------------------------------------------------------------------
// Auth
// ---------------------------------------------------------------------------

/// Returns true if the request carries the correct admin password header.
/// Reads the current password from Secrets Manager on every call.
async fn is_admin(state: &AppState, req: &Request) -> Result<bool, ApiError> {
    let supplied = req
        .headers()
        .get(ADMIN_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let expected = state.current_admin_password().await?;
    Ok(constant_time_eq(supplied.as_bytes(), expected.as_bytes()))
}

/// Require admin; otherwise a 401.
async fn require_admin(state: &AppState, req: &Request) -> Result<(), ApiError> {
    if is_admin(state, req).await? {
        Ok(())
    } else {
        Err(ApiError::new(401, "admin password required"))
    }
}

/// Length-independent byte comparison to avoid leaking the password via timing.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ---------------------------------------------------------------------------
// Endpoints
// ---------------------------------------------------------------------------

/// GET /api/session  ->  { admin: bool }  (lets the UI know if the stored password is valid)
async fn admin_session(state: &AppState, req: &Request) -> Result<Response<Body>, ApiError> {
    json_ok(&json!({ "admin": is_admin(state, req).await? }))
}

/// GET /api/list?room=CODE  ->  { files: [{ name, size, lastModified }] }
async fn list_files(state: &AppState, req: &Request) -> Result<Response<Body>, ApiError> {
    let room = room_from_query(req)?;
    ensure_room_exists(state, &room).await?;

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
            let name = key.strip_prefix(&prefix)?.to_string();
            // Hide the room marker and any folder placeholder.
            if name.is_empty() || name == ROOM_MARKER {
                return None;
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
/// Open to anyone once the room exists. Admins may upload to a not-yet-existing
/// room, which implicitly creates it.
async fn upload_url(state: &AppState, req: &Request) -> Result<Response<Body>, ApiError> {
    #[derive(serde::Deserialize)]
    struct Req {
        room: String,
        filename: String,
    }

    let parsed: Req = serde_json::from_slice(req.body())
        .map_err(|_| ApiError::bad_request("invalid JSON body; expected { room, filename }"))?;

    let room = sanitize_room(&parsed.room)?;
    let filename = sanitize_filename(&parsed.filename)?;

    if !room_exists(state, &room).await? {
        if is_admin(state, req).await? {
            write_room_marker(state, &room).await?;
        } else {
            return Err(ApiError::not_found("room not found"));
        }
    }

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
    ensure_room_exists(state, &room).await?;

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

/// POST /api/delete  body: { room, filename }  ->  { deleted: true }   (admin only)
async fn delete_file(state: &AppState, req: &Request) -> Result<Response<Body>, ApiError> {
    require_admin(state, req).await?;

    #[derive(serde::Deserialize)]
    struct Req {
        room: String,
        filename: String,
    }

    let parsed: Req = serde_json::from_slice(req.body())
        .map_err(|_| ApiError::bad_request("invalid JSON body; expected { room, filename }"))?;

    let room = sanitize_room(&parsed.room)?;
    let filename = sanitize_filename(&parsed.filename)?;
    let key = format!("rooms/{room}/{filename}");

    state
        .s3
        .delete_object()
        .bucket(&state.bucket)
        .key(&key)
        .send()
        .await
        .map_err(|e| ApiError::internal(format!("s3 delete failed: {e}")))?;

    json_ok(&json!({ "deleted": true }))
}

/// GET /api/rooms  ->  { rooms: [{ code, files }] }   (admin only)
async fn list_rooms(state: &AppState, req: &Request) -> Result<Response<Body>, ApiError> {
    require_admin(state, req).await?;

    // List everything under rooms/ and tally per-room file counts.
    let mut counts: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
    let mut token: Option<String> = None;

    loop {
        let mut builder = state
            .s3
            .list_objects_v2()
            .bucket(&state.bucket)
            .prefix("rooms/");
        if let Some(t) = &token {
            builder = builder.continuation_token(t);
        }
        let resp = builder
            .send()
            .await
            .map_err(|e| ApiError::internal(format!("s3 list failed: {e}")))?;

        for obj in resp.contents() {
            let Some(key) = obj.key() else { continue };
            // key looks like rooms/<code>/<name>
            let rest = match key.strip_prefix("rooms/") {
                Some(r) => r,
                None => continue,
            };
            let Some((code, name)) = rest.split_once('/') else {
                continue;
            };
            if code.is_empty() {
                continue;
            }
            // Ensure the room shows up even if it only has a marker.
            let entry = counts.entry(code.to_string()).or_insert(0);
            if name != ROOM_MARKER && !name.is_empty() {
                *entry += 1;
            }
        }

        if resp.is_truncated().unwrap_or(false) {
            token = resp.next_continuation_token().map(str::to_owned);
        } else {
            break;
        }
    }

    let rooms: Vec<_> = counts
        .into_iter()
        .map(|(code, files)| json!({ "code": code, "files": files }))
        .collect();

    json_ok(&json!({ "rooms": rooms }))
}

/// POST /api/rooms/create  body: { room }  ->  { created: true }   (admin only)
async fn create_room(state: &AppState, req: &Request) -> Result<Response<Body>, ApiError> {
    require_admin(state, req).await?;

    #[derive(serde::Deserialize)]
    struct Req {
        room: String,
    }
    let parsed: Req = serde_json::from_slice(req.body())
        .map_err(|_| ApiError::bad_request("invalid JSON body; expected { room }"))?;
    let room = sanitize_room(&parsed.room)?;

    write_room_marker(state, &room).await?;
    json_ok(&json!({ "created": true, "room": room }))
}

/// POST /api/rooms/delete  body: { room }  ->  { deleted: N }   (admin only)
/// Deletes every object under the room, including the marker.
async fn delete_room(state: &AppState, req: &Request) -> Result<Response<Body>, ApiError> {
    require_admin(state, req).await?;

    #[derive(serde::Deserialize)]
    struct Req {
        room: String,
    }
    let parsed: Req = serde_json::from_slice(req.body())
        .map_err(|_| ApiError::bad_request("invalid JSON body; expected { room }"))?;
    let room = sanitize_room(&parsed.room)?;
    let prefix = format!("rooms/{room}/");

    let mut deleted = 0i64;
    let mut token: Option<String> = None;

    loop {
        let mut builder = state
            .s3
            .list_objects_v2()
            .bucket(&state.bucket)
            .prefix(&prefix);
        if let Some(t) = &token {
            builder = builder.continuation_token(t);
        }
        let resp = builder
            .send()
            .await
            .map_err(|e| ApiError::internal(format!("s3 list failed: {e}")))?;

        for obj in resp.contents() {
            if let Some(key) = obj.key() {
                state
                    .s3
                    .delete_object()
                    .bucket(&state.bucket)
                    .key(key)
                    .send()
                    .await
                    .map_err(|e| ApiError::internal(format!("s3 delete failed: {e}")))?;
                deleted += 1;
            }
        }

        if resp.is_truncated().unwrap_or(false) {
            token = resp.next_continuation_token().map(str::to_owned);
        } else {
            break;
        }
    }

    json_ok(&json!({ "deleted": deleted }))
}

// ---------------------------------------------------------------------------
// Room helpers
// ---------------------------------------------------------------------------

fn marker_key(room: &str) -> String {
    format!("rooms/{room}/{ROOM_MARKER}")
}

async fn write_room_marker(state: &AppState, room: &str) -> Result<(), ApiError> {
    state
        .s3
        .put_object()
        .bucket(&state.bucket)
        .key(marker_key(room))
        .body(Vec::new().into())
        .send()
        .await
        .map_err(|e| ApiError::internal(format!("failed to create room: {e}")))?;
    Ok(())
}

async fn room_exists(state: &AppState, room: &str) -> Result<bool, ApiError> {
    match state
        .s3
        .head_object()
        .bucket(&state.bucket)
        .key(marker_key(room))
        .send()
        .await
    {
        Ok(_) => Ok(true),
        Err(e) => {
            // A 404 (NotFound) means the room doesn't exist; anything else is real.
            let svc = e.into_service_error();
            if svc.is_not_found() {
                Ok(false)
            } else {
                Err(ApiError::internal(format!("head marker failed: {svc}")))
            }
        }
    }
}

async fn ensure_room_exists(state: &AppState, room: &str) -> Result<(), ApiError> {
    if room_exists(state, room).await? {
        Ok(())
    } else {
        Err(ApiError::not_found("room not found"))
    }
}

// ---------------------------------------------------------------------------
// Validation / plumbing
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

/// Room codes: letters, digits, dash, underscore. Safe as S3 prefixes and
/// prevents path traversal into other rooms.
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

/// Filenames: reject anything that could escape the room prefix.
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
    if name == ROOM_MARKER {
        return Err(ApiError::bad_request("reserved filename"));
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
