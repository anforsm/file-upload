# Room Files

A dead-simple, room-based file uploader. Enter a room code and share files —
everyone with the same code sees the same files.

- **One Rust Lambda** behind a Function URL — serves the whole UI and signs URLs.
- **S3** for storage. Files live under `rooms/<code>/<filename>`.
- **Presigned URLs** mean file bytes go **browser ↔ S3 directly**. The Lambda
  never touches file contents, so there is no payload-size limit and the
  function stays tiny and cheap.

The frontend is a single HTML page embedded in the binary (`src/index.html`).

## How it works

```
Browser ──GET /──────────────▶ Lambda ──▶ returns index.html
Browser ──POST /api/upload-url▶ Lambda ──▶ returns presigned PUT URL
Browser ──PUT (file bytes)────────────────────────────▶ S3
Browser ──GET /api/list──────▶ Lambda ──▶ lists rooms/<code>/ in S3
Browser ──GET /api/download-url▶ Lambda ─▶ returns presigned GET URL
```

## API

| Method | Path                 | Purpose                                   |
|--------|----------------------|-------------------------------------------|
| GET    | `/`                  | The web UI                                |
| GET    | `/api/list?room=`    | List files in a room                      |
| POST   | `/api/upload-url`    | `{ room, filename }` → presigned PUT URL  |
| GET    | `/api/download-url?room=&filename=` | Presigned GET URL          |
| GET    | `/health`            | Health check                              |

## Configuration (environment variables)

| Variable        | Required | Default | Description                        |
|-----------------|----------|---------|------------------------------------|
| `BUCKET_NAME`   | yes      | —       | Target S3 bucket                   |
| `URL_TTL_SECS`  | no       | `900`   | Presigned-URL lifetime, in seconds |

## Build

Targets the Amazon Linux Lambda runtime as a single static `bootstrap` binary.
The easiest path is [`cargo-lambda`](https://www.cargo-lambda.info/):

```sh
cargo lambda build --release --arm64   # or --x86-64
```

The artifact lands at `target/lambda/bootstrap/bootstrap`.

<details>
<summary>Without cargo-lambda (manual musl build)</summary>

```sh
rustup target add x86_64-unknown-linux-musl
cargo build --release --target x86_64-unknown-linux-musl
# The Lambda expects the binary to be named `bootstrap`:
cp target/x86_64-unknown-linux-musl/release/bootstrap bootstrap
zip lambda.zip bootstrap
```
</details>

## Deploy (infra is yours to wire up)

You are provisioning the AWS resources. The pieces you need:

1. **S3 bucket** — private. No public access needed; the browser reaches it only
   via presigned URLs.
2. **Lambda function** — runtime `provided.al2023`, handler `bootstrap`, upload
   the built artifact. Set `BUCKET_NAME` (and optionally `URL_TTL_SECS`).
3. **Function URL** on the Lambda (auth type `NONE` for a public tool, or `AWS_IAM`
   if you front it with your own auth).
4. **IAM role** for the Lambda with permission on your bucket:

   ```json
   {
     "Version": "2012-10-17",
     "Statement": [{
       "Effect": "Allow",
       "Action": ["s3:PutObject", "s3:GetObject", "s3:ListBucket"],
       "Resource": [
         "arn:aws:s3:::YOUR_BUCKET",
         "arn:aws:s3:::YOUR_BUCKET/rooms/*"
       ]
     }]
   }
   ```

5. **CORS on the bucket** — the browser PUTs/GETs file bytes directly to S3, so
   the bucket must allow it. Set the allowed origin to your Function URL:

   ```json
   [{
     "AllowedMethods": ["GET", "PUT"],
     "AllowedOrigins": ["https://YOUR-FUNCTION-URL.lambda-url.REGION.on.aws"],
     "AllowedHeaders": ["*"],
     "ExposeHeaders": ["ETag"],
     "MaxAgeSeconds": 3000
   }]
   ```

Open the Function URL in a browser and you're done.

## Notes

- **Access model:** knowing the room code is enough — anyone with the code can
  upload, list, and download. Rooms are unlisted; treat the code like a
  shared secret. Add `AWS_IAM` on the Function URL (or your own auth layer) if
  you need real access control.
- Room codes and filenames are validated server-side to prevent path traversal
  outside a room's prefix.
