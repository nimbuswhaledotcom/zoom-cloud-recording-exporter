# Zoom Cloud Recording Exporter - Architecture and MVP Design

Status: **approved by the Product Manager on 2026-12-06 at commit c18ed67, with ten binding
additions folded into this document and the MVP plan. Implementation proceeds through M1-M8.**

This document defines the MVP architecture for a separate desktop application that exports the
authenticated Zoom user's cloud recordings to storage the user controls. It is written against
the Product Manager's binding conditions and the shared-core stability contract.

## Decision summary

| Decision | Choice |
|---|---|
| Product shape | Separate Tauri v2 desktop app plus a headless CLI/agent |
| Zoom authorization | Authorization Code + PKCE with a public client ID, loopback redirect, rotating refresh token |
| Zoom scope | Authenticated user's recordings only (`/users/me/recordings`); no account/admin export |
| Secret storage | Tokens and destination credentials in the OS keychain only; config holds references/placeholders |
| First destination | Local or network folder, zero credentials, end-to-end first |
| Cloud destination for MVP | Google Drive, using the shared core provider; S3-compatible follows |
| Shared core | Path dependency on `zoom-recording-core` at the current uploader HEAD; no edits or fork |
| Exporter state | Exporter-owned SQLite sidecar; core ledger remains authoritative for upload/manifest state |
| Download strategy | Stream Zoom bytes to a staging file in bounded chunks, hash while streaming, then hand the file to the core queue |
| Verification | Headless tests locally through `lowram-build.sh`; Tauri and three-OS proof in GitHub Actions only |

The brief cites uploader HEAD `44dca88`; the uploader workspace and the Product Manager's
shared-core stability record are now at `a1c10c2b58ae86463a5712bd2cc4c6c43c334e0c`
(`zoom-recording-core` 0.1.0). This plan uses that checkout as the path dependency and records
the exact commit in the repository documentation and CI checkout. No core change is currently
requested.

## Product scope and non-goals

### MVP scope

- Connect one Zoom user through OAuth.
- Enumerate that user's cloud recordings over a user-selected date range, using monthly API
  windows, pagination, and explicit rate-limit handling.
- Download video, audio, transcript, chat, caption, and other recording files exposed by Zoom.
- Stream every download; never hold a complete recording in memory.
- Upload each downloaded file through the shared core to a destination.
- Support a local/network folder as the zero-credential path and Google Drive as the MVP cloud
  destination. S3-compatible storage is the next destination, not required for the first
  acceptance run.
- Preserve the shared core's manifest schema v1 and dated layout.
- Resume interrupted downloads and uploads, and make reruns idempotent.
- Show connection status, enumeration review, destination configuration, progress, failures,
  retries, and logs in the desktop UI; provide the same engine through a headless CLI.

### Explicit non-goals

- Deleting recordings from Zoom.
- Account-level or admin export (server-to-server OAuth).
- Transcoding, editing, or previewing media.
- Webhook-driven real-time capture in the MVP. Enumeration is the source of truth.
- A browser session or dependency on nimbuswhale.com. The hosted exporter remains a read-only
  reference for the destination contract.
- Scheduling inside the desktop app beyond a manually started sync. The CLI can be scheduled by
  the operating system.

## Workspace and trust boundaries

```text
crates/zoom-exporter-core/     headless OAuth, Zoom API, enumeration, download, export state,
                               sync orchestration, core integration
crates/zoom-exporter-agent/    headless CLI, provider factory adapter, keychain adapter
crates/zoom-cloud-exporter/    Tauri v2 shell and commands; excluded from default-members
src/                           static desktop UI (HTML/CSS/JS), copied to dist by CI
docs/                          architecture, MVP plan, operations notes
.github/workflows/ci.yml       three-OS fmt, clippy, headless tests, static UI, Tauri debug build
```

The engine is usable without Tauri. The desktop shell only translates commands and events to
engine calls; it must not own provider, SQLite, hashing, or discovery logic. The CLI uses the same
engine API. The Tauri shell is not in the workspace's `default-members`, so a bare local check
cannot pull GTK/WebKit.

Trust boundaries:

- **Zoom OAuth and API**: HTTPS only. Access tokens, refresh tokens, authorization codes, PKCE
  verifiers, and download URLs are treated as secrets.
- **OS keychain**: the only persistent store for Zoom tokens and destination credentials. The
  exporter database and config contain references or `$secret` placeholders, never resolved
  values.
- **Local staging**: a private per-user directory. Temporary media is mode 0600 where the
  platform supports Unix permissions; directories are 0700.
- **Destination**: controlled by the user; credentials are resolved only inside the provider
  factory.
- **Logs and UI events**: no token values, no refresh-token values, no raw download URLs, and no
  resolved destination secrets.

## Low-RAM build policy

The host has about 2.6 GiB RAM and is shared with Happy Desktop and production nimbuswhale.com.
The following are mandatory:

- Workspace `Cargo.toml` sets `[profile.dev]` and `[profile.test]` with `debug = 0`,
  `incremental = false`, and `codegen-units = 1`.
- `.cargo/config.toml` sets `[build] jobs = 1` and `incremental = false`.
- `default-members` contains only `zoom-exporter-core` and `zoom-exporter-agent`.
- Every cargo/npm/build command runs through
  `/home/dreamtcs/happy/Bots/chief_of_staff/bin/lowram-build.sh`.
- Local compiling is limited to one command at a time and to headless crates:
  `cargo check -p <headless-crate> -j 1` and
  `cargo test -p <headless-crate> -j 1 -- --test-threads=1`.
- No local Tauri/GTK/WebKit build, no `--workspace`, no release build, no `cargo doc`, no watcher,
  and no dev server.
- GitHub Actions may use `--workspace` and is the only place the desktop shell is built.

## OAuth and token lifecycle

### Marketplace configuration

The user supplies a dedicated Zoom Marketplace app owned by the user. For the desktop MVP the app
must enable **Use Public Client OAuth** and use a loopback redirect. The public client ID is not a
client secret. The public client has no client secret in the token exchange, refresh, or revoke
requests. If the Marketplace app exposes a client secret for confidential use, this application
ignores it for the PKCE flow.

Register the public client's loopback redirect as `http://127.0.0.1/callback`. With **Use Public
Client OAuth** enabled, Marketplace stores this URL on the public client; it is separate from the
confidential client's OAuth Redirect URL and changing one does not change the other. Zoom matches
loopback redirects while ignoring only the port: the scheme, numeric loopback host, path, query,
and user info must otherwise match the registered URI exactly. The app binds an ephemeral port on
`127.0.0.1` and uses the actual port in the authorization and token requests.

Required granular scopes for a new Marketplace app:

- `user:read:user` - identify the authenticated user with `GET /users/me`.
- `cloud_recording:read:list_user_recordings` - list the user's recordings.
- `cloud_recording:read:list_recording_files` - retrieve per-meeting recording files and download
  URLs.

No `admin` or `master` scope is requested. If the Marketplace app is a legacy/classic app, the
equivalent classic scopes are `user:read` and `recording:read`; the implementation must document
which set the user's app uses. Transcript files are obtained from the recording file list, so the
separate meeting-transcript endpoint and `cloud_recording:read:meeting_transcript` are not needed
in the MVP.

### Authorization flow

1. Generate a cryptographically random PKCE verifier (32 random bytes, base64url without padding;
   43 characters) and a cryptographically random `state` (32 random bytes, base64url). Derive the
   S256 challenge as SHA-256(verifier), base64url without padding.
2. Bind `TcpListener` to `127.0.0.1:0`; read the assigned port. Build
   `http://127.0.0.1:{port}/callback`. Start the listener before opening the browser.
3. Open the system browser to:
   `https://zoom.us/oauth/authorize?response_type=code&client_id=...&redirect_uri=...&state=...&code_challenge=...&code_challenge_method=S256`.
4. Accept exactly one callback request. Validate the path is `/callback`, the returned `state`
   matches exactly, and `error` is absent. Reject missing/duplicate/wrong-state callbacks. Close
   the listener immediately after the result. The whole flow has a five-minute timeout.
5. Exchange the code at `https://zoom.us/oauth/token` with
   `application/x-www-form-urlencoded` body fields:
   `grant_type=authorization_code`, `code`, `client_id` (public client ID), `redirect_uri`, and
   `code_verifier`. Do not send an `Authorization` header and do not send a client secret.
6. Persist the token bundle in the OS keychain before reporting success. The bundle contains the
   public client ID, access token, refresh token, expiry time, granted scope, `api_url`, and
   non-sensitive Zoom identity fields. Tokens are never written to config or the exporter
   database.
7. Call `GET /users/me` with the access token to record the Zoom user ID, account ID, display name,
   and email in the exporter database for display and deduplication. These identity fields are
   non-secret.

The callback HTML response contains only a short success/failure message and a close instruction;
it contains no tokens. The browser opener is abstracted behind a trait so headless tests do not
open a real browser.

### Refresh and rotation

- Access tokens are kept in memory for the current process and refreshed proactively with a
  five-minute safety margin.
- Refresh uses `POST https://zoom.us/oauth/token` with
  `grant_type=refresh_token`, the latest refresh token, and the public `client_id`; no
  `Authorization` header and no client secret.
- Refresh is single-flight: an async mutex serializes refresh operations so concurrent API calls
  cannot race on a rotated refresh token.
- The rotated bundle - new access token, new refresh token, expiry, granted scope, public client
  ID, and API base URL - is written to the keychain as one JSON value before the new access token
  is used. A single write keeps the bundle internally consistent; a crash cannot leave a new
  refresh token paired with an old expiry or vice versa. If the keychain write fails, the operation
  fails closed and the UI reports that the rotated token could not be saved; the app does not
  silently continue with a token that will be invalid after restart.
- On a 401 from the Zoom API, force one refresh and retry the original request once. If the retry
  still returns 401, or refresh fails with an invalid/expired refresh token, mark the connection
  as requiring reauthorization and stop the run cleanly. Do not loop.
- Zoom currently documents a 90-day refresh-token lifetime. The client treats expiry as provider
  behavior and starts a new authorization flow on refresh failure rather than guessing the
  lifetime. Refresh-token requests do not show consent again; a scope change may require a new
  authorization.

### Keychain adapter

The exporter reuses the uploader agent's keychain helper semantics: a reference in
`service/account` form, with `store_secret`, `load_secret`, `secret_exists`, and `delete_secret`.
The Zoom OAuth bundle is stored as JSON under a single service/account reference such as
`zoom-cloud-exporter/zoom-oauth`. Google Drive credentials use three distinct entries:
`zoom-cloud-exporter/google-drive/client-id`,
`zoom-cloud-exporter/google-drive/client-secret`, and
`zoom-cloud-exporter/google-drive/refresh-token`. The destination provider factory resolves
`$secret` placeholders through an injectable resolver; production uses the same keychain helper,
and tests use a shared in-memory backend. A Zoom refresh rotation replaces only the Zoom bundle
entry, and a Drive refresh-token rotation replaces only the Drive entry, so neither can clobber
the other. Tests assert the references are distinct, that a Zoom bundle write leaves the Drive
entries unchanged, and that a Drive write leaves the Zoom bundle unchanged. No test touches the
real OS keychain.

## Zoom API client and enumeration

### Client behavior

- Base URL: the `api_url` returned by the token response when present, otherwise
  `https://api.zoom.us`. Production base URLs must use HTTPS; loopback HTTP is accepted only for
  the in-process test server.
- Requests are serialized through one API semaphore. Enumeration is not parallelized by page.
- The HTTP client uses `reqwest` with rustls, connection pooling, a 15-second connect timeout, a
  60-second API request timeout, and an idle read timeout for downloads.
- Every request carries the current access token as a Bearer header. Tokens are never placed in
  API query strings except where Zoom's download URL already contains one.
- Error messages use endpoint paths and status codes; full URLs are redacted before logging.

### Recording enumeration

The authenticated-user endpoint is `GET /users/me/recordings`, not an account/admin endpoint.
The MVP's per-account/per-user scope is exactly the authenticated user represented by the token.

Enumeration proceeds in date windows:

- The user supplies a start date, or the app defaults to the last 12 months. The UI displays the
  effective window (the exact start and end dates being queried) and never silently truncates a
  user-selected range. "All available" means choosing an earlier start date; the app does not
  guess a Zoom retention policy. If the chosen range predates the account's retention, the result
  is explicitly "no recordings in this range", not an error.
- Windows are calendar months in UTC, with a maximum of one month per request. If Zoom rejects a
  window because of its range limit, the client splits the window into smaller ranges and retries.
  The exact server limit is treated as provider behavior, not hard-coded beyond the month cap.
- For each window, request `page_size=300` and follow `next_page_token`. A token is used once and
  then discarded. An empty/missing token ends the window. The client never reuses an old token.
- Pagination is idempotent: if the process crashes mid-window, the next run restarts that window
  from its first page rather than trusting a possibly consumed token.
- The list response is used to identify meetings. For each meeting, the client calls
  `GET /meetings/{meeting_uuid}/recordings` to obtain authoritative recording-file details,
  download URLs, file sizes, extensions, status, and recording times.
- Meeting UUIDs that begin with `/` or contain `//` are double URL-encoded before insertion into
  the path, as required by Zoom. The raw UUID is retained as the stable meeting identity. Numeric
  meeting IDs are retained for display/fallback only.
- Empty results are successful and produce an explicit "no recordings in this range" review
  state, not an error.

The enumeration result is stored in the exporter database with the meeting metadata and recording
files. It is also exposed to the UI as a review model before downloads begin.

### Rate limits, retries, and errors

Zoom rate limits are shared across apps on the account. The client treats them as a shared
resource and does not assume a single-app budget.

- The client observes `X-RateLimit-Category`, `X-RateLimit-Type`, `X-RateLimit-Limit`,
  `X-RateLimit-Remaining`, `X-RateLimit-Reset`, and `Retry-After`.
- When remaining quota is low, it proactively waits until the reset time (bounded to a short
  interval). When a 429 arrives:
  - If `Retry-After` is an HTTP date or a delay in seconds, wait for it, with jitter and a
    configurable cap.
  - If the daily limit is exhausted and the reset is far away, persist the reset time in the
    exporter database, stop the run cleanly, and surface "rate limited until ..." rather than
    holding a worker for hours.
  - Without headers, use exponential backoff with jitter and a maximum attempt count.
- 5xx and connection errors are retryable with exponential backoff and jitter; the run records the
  attempt and continues with other files where possible.
- 401 triggers one refresh and one retry. A second 401 marks reauthorization required.
- 403 and 404 on a meeting or file are treated as per-item failures/skips, not whole-run failures.
  The Zoom recording file ID and a redacted reason are persisted in the exporter database, and the
  item is surfaced for a targeted retry.
- 400 from an invalid date window is handled by splitting the window; a malformed response is a
  permanent request error with a redacted message.
- Retries and rate-limit state are persisted so a restart respects the last observed reset time.

## Download engine

### Streaming and integrity

Downloads never allocate a buffer sized to the whole recording. The downloader:

1. Preflights free space with `fs2::available_space` (or a testable disk-space trait). For a
   staging-only upload (cloud destination, or a destination on another volume), it requires the
   expected file size plus a 64 MiB safety margin. For a local-folder destination on the same
   volume as staging, it requires `2 x expected file size + 64 MiB`, because the download is
   staged and then copied to the destination. Insufficient space pauses the run with a persisted
   reason instead of failing the batch.
2. Creates the staging directory and a mode-0600 `.part` file.
3. Sends a GET to the Zoom `download_url` with the Bearer token and `Accept-Encoding: identity`.
4. Reads the response stream in chunks of at most 256 KiB, writes each chunk immediately, and
   updates a SHA-256 hasher incrementally.
5. Checks `Content-Length`/`Content-Range` against Zoom's reported file size. A mismatch fails the
   download and leaves the partial file for diagnosis/cleanup.
6. On a complete response, flushes/syncs the file, renames `.part` to the final staging path,
   verifies the final size and SHA-256, and records the result.

The downloader does not hold a whole file in a `Vec`. The only per-stream buffers are the HTTP
client's internal buffers and the fixed chunk buffer. A bounded-memory test streams a fixture
larger than the chunk size and asserts that the writer never receives a chunk larger than the
configured limit, including when the test server emits larger TCP segments than the chunk size.
The reader enforces the 256 KiB cap on its own framing rather than trusting transport boundaries.

### Resume and URL refresh

- A partial download is resumable with `Range: bytes=<offset>-` and `If-Range` using the stored
  ETag/Last-Modified when available.
- If the server returns 206, validate `Content-Range`, append, and continue hashing from the
  persisted state. If the server returns 200 (range ignored), truncate and restart the file.
- The Zoom `download_url` may expire. On 401/403/410 from the download URL, the exporter refreshes
  the meeting's recording-file details through the API, obtains a fresh URL, and retries. The URL
  itself is not logged. A persisted URL is only a hint: a restart, an expired/rejected URL, or a
  size/hash mismatch re-reads the meeting detail before the item can fail.
- Redirects are followed with a maximum of five hops. HTTPS is required for download hosts; plain
  HTTP is accepted only for loopback test/dev hosts, and an HTTPS-to-HTTP redirect is rejected.
  Authorization is sent to the initial Zoom download endpoint; redirect errors use structural,
  redacted text rather than the signed URL.
- The `.part` file and its offset/hash state are recorded in the exporter database. On startup,
  orphaned `.part` files without a matching job are moved to a cleanup set or removed after a
  configurable age.
- Resume is driven solely by `download_jobs` and the staged `.part` file. `sync_windows` records
  which enumeration windows completed; it is not consulted to decide whether a download resumes.

### File selection and failure isolation

- Map Zoom file types to core `AssetKind`: video -> `Video`, audio -> `Audio`, transcript ->
  `Transcript`, chat -> `Chat`, caption -> `Caption`, everything else -> `Other`.
- Skip files whose Zoom status is not completed, whose `download_url` is missing, or whose size is
  zero, and record a reason in the exporter database.
- Passcode-protected and in-trash recordings are handled defensively: a 401/403/404 on one file is
  recorded as a per-file error or skip with its Zoom recording file ID and reason in the exporter
  database. The UI can retry just those items. The rest of the sync continues.
- One inaccessible file never aborts the entire run. The UI and CLI report the per-file result.

### Staging and cleanup

Staging is under the exporter's per-user data directory, keyed by account and meeting. Staging
paths are deterministic for a given content hash so reruns can reuse a completed file. Files are
deleted only after the core queue reports a fully successful run with no remaining
verified-but-unmanifested jobs. If any upload failed, the staging files remain available for retry.
A startup cleanup removes orphaned `.part` files and files whose exporter record says the export
is manifested. The UI exposes a "Clean staging" action; the CLI exposes a cleanup command.

In M7 the startup path is wired on both surfaces: the CLI runs cleanup before its normal commands,
and the desktop shell spawns the same `ExporterService::cleanup` at startup. The active `.part` set
comes from the exporter database, so cleanup never removes a partial file belonging to a downloading
job. The explicit cleanup command and UI action run the same service method.

Local-folder exports on the same volume require staging space plus destination space. The disk
preflight therefore requires `2 x file size + 64 MiB` in that case, and file size plus 64 MiB
otherwise; insufficient space pauses the run rather than failing the batch. The destination
provider's own behavior remains the core's responsibility. This trade-off is documented in the
README.

## Exporter state and idempotency

The exporter owns a separate SQLite database, `exporter.sqlite3`, next to but distinct from the
core ledger, `core-ledger.sqlite3`. The core ledger remains authoritative for upload job states,
attempts, verification, and manifest publication. The exporter database owns Zoom-specific state
and download phases. No core table is altered.

Proposed additive schema (versioned with `PRAGMA user_version`):

| Table | Purpose |
|---|---|
| `accounts` | Non-secret Zoom identity, keychain reference, connection status |
| `sync_runs` | Date range, start/end, status, counters, redacted error |
| `meetings` | Zoom meeting UUID, numeric ID, topic, times, host fields, trash/passcode flags |
| `recording_files` | Zoom recording file ID, type, extension, size, recording times, availability |
| `download_jobs` | Exporter phase, staging path, bytes, expected size, SHA-256, ETag, attempts, next retry, core asset ID |
| `sync_windows` | Completed month windows and restart markers |
| `rate_limits` | Observed category/limit/remaining/reset/retry-after |
| `run_events` | Bounded, redacted progress/error events for UI/CLI history |

Download phases are exporter-specific and distinct from core upload states:
`discovered`, `queued`, `downloading`, `downloaded`, `core_queued`, `manifested`, `failed`,
`skipped`, `rate_limited`, `reauth_required`, `insufficient_disk`. The core ledger's
`UploadJobStatus` values are not duplicated or redefined.

Stable identity:

- Exporter job identity: `account_id + meeting_uuid + recording_file_id + destination_id`.
- Content identity: SHA-256 of the fully downloaded file.
- Core asset ID: `zoom-v1-<64-hex SHA-256>` derived from the account ID, raw Zoom meeting UUID,
  Zoom recording file ID, and the completed file's SHA-256. The full digest lets a changed file
  become a new core asset instead of colliding with the old primary key. The core asset
  fingerprint includes the same four inputs. Including `account_id` now, even though the MVP
  connects one account, prevents two accounts' recordings from colliding if a second account is
  added later. The core's `destination_id + asset_fingerprint` identity remains unique and
  idempotent.
- Before enqueueing, the exporter verifies that the staging file still matches the recorded hash.
  If it does not, the file is re-downloaded rather than handed to the queue.

Duplicate prevention:

- "Already manifested" is decided from evidence, not from the exporter's phase column alone: the
  core ledger's public `verified`/`manifested` state and the destination manifest/index are the
  authority. The exporter phase is a cache that can be rebuilt. Deleting `exporter.sqlite3`, or
  pointing at a destination that already contains a manifest, must not cause a re-upload of
  already-verified content.
- A recording file whose stable identity and size are present in the destination manifest/index,
  or whose core ledger job is `verified` or `manifested`, is skipped or reconciled rather than
  re-downloaded/re-uploaded.
- A `downloaded` or `core_queued` file is reused if its hash/size still match.
- A `downloading` file resumes from the recorded offset.
- Core ledger recovery from `verified` to `manifested` is respected; the exporter does not reupload
  a verified file just because metadata publication was interrupted.
- If the core has no direct job lookup by `(destination_id, asset_id)`, the exporter requests one
  additive public ledger method from the Product Manager; it never queries core tables directly.

Destination configuration is stored as JSON with `$secret` placeholders. Resolved values are
never written back to the exporter database. The keychain reference and Zoom identity are
non-secret; tokens are not.

## Shared-core reuse contract

The exporter depends on the uploader workspace by path for now:

```toml
zoom-recording-core = { path = "../../zoom-local-recording-uploader/local-uploader-build/crates/zoom-recording-core" }
zoom-uploader-agent = { path = "../../zoom-local-recording-uploader/local-uploader-build/crates/zoom-uploader-agent" }
```

The second dependency is used only for its public provider factory and keychain helpers; the
exporter does not call the uploader's local-discovery `run_agent_once` entry point. The core is
never edited or forked.

Stable surfaces the exporter relies on:

- `DestinationProvider` semantics, including the checked small-write limit.
- Destination implementations and their provider names.
- Core ledger state machine and `destination_id + asset_fingerprint` identity, including
  `verified -> manifested` recovery.
- Manifest schema v1, merge/idempotency semantics, dated paths, `index.json`, per-meeting JSON, and
  README layout.
- Public ledger methods as the intended API. The exporter does not query core tables directly.
  `verified_jobs(destination_id, limit)` is sufficient for the M5 verified-to-manifested recovery;
  destination manifest/index evidence and the exporter sidecar cover the rest. No direct
  `(destination_id, asset_id)` job lookup is needed at present.

Evolving surfaces the exporter treats defensively:

- Provider config structs (`GoogleDriveConfig`, `OneDriveConfig`, `S3Config`,
  `AzureBlobConfig`, `FileTransferConfig`) are constructed through serde/`Default`, never
  exhaustive struct literals.
- `QueueLimits`, `RunReport`, `MeetingRecord`, `RecordingAsset`, and `UploadJob` are pre-1.0
  records. Configs use `Default`/serde. Core records are built through serde-compatible JSON
  helpers where practical so added optional fields do not require external struct literals.
- `UploadSession.state` is opaque; the exporter never inspects its internals.
- Ledger schema changes are additive; the exporter uses public methods and its own sidecar for
  joins.

Manifest compatibility:

- The exporter hands staging files to the core queue; the core writes the v1 manifest/index and
  performs remote read-back verification.
- The exporter's asset ID is used as `source_file_id`; the SHA-256 is the verified content hash;
  the status is `completed`; paths are dated and sanitized by the core.
- `MeetingRecord.meeting_id` is set to the raw Zoom meeting UUID (the same value used as the
  stable identity), so the core's manifest `meeting_uuid` is the Zoom UUID and does not fall back
  to the folder name. The staging meeting folder is unique and deterministic per meeting: a
  sanitized topic plus a short stable suffix derived from the meeting UUID. The core's optional
  end-time/duration fields may be enriched later through core merge helpers without changing
  schema version 1.
- The exporter does not replace or reinterpret the core's ledger semantics. If a core change is
  genuinely needed, it is requested from the Product Manager with a precise justification.

### Path dependency to git or registry

Local development uses the sibling uploader checkout. To move to a Git dependency later:

1. Publish the uploader repository and record the exact commit.
2. Replace each path dependency with
   `zoom-recording-core = { git = "https://.../zoom-local-recording-uploader", rev = "<commit>" }`
   (and the same for `zoom-uploader-agent` if still used).
3. Run `cargo update -p zoom-recording-core` and commit `Cargo.lock`.
4. Verify the shared-core contract against that commit; update this document's pinned commit.

For a registry dependency, replace the path with the published crate version and pin it in
`Cargo.lock`. Do not vendor a copy as a substitute for either path or Git dependency. CI currently
needs the uploader repository available at the sibling path; the workflow section below records
that constraint.

## Destination integration

### Local/network folder (first)

- Provider: core `LocalFolderDestination` through the uploader agent provider factory.
- Credentials: none. The destination config is a root path.
- This is the first end-to-end acceptance path: mock Zoom enumeration -> synthetic streamed files
  -> core queue -> local destination -> remote read-back -> manifest/index -> rerun idempotency.
- The test creates all media under a temporary directory. It never touches real recordings.

### Google Drive (MVP cloud destination)

- Provider: core `GoogleDriveDestination` through the uploader agent provider factory.
- Credentials: Google OAuth client ID, client secret, and refresh token, supplied as `$secret`
  placeholders and resolved from the OS keychain only.
- The destination factory builds the provider by deserializing `GoogleDriveConfig`; it does not use
  an exhaustive literal.
- Persisted config shape (the root folder ID is non-secret):

```json
{
  "id": "drive-primary",
  "name": "Google Drive",
  "kind": "google_drive",
  "concurrency": 1,
  "config": {
    "client_id": { "$secret": "zoom-cloud-exporter/google-drive/client-id" },
    "client_secret": { "$secret": "zoom-cloud-exporter/google-drive/client-secret" },
    "refresh_token": { "$secret": "zoom-cloud-exporter/google-drive/refresh-token" },
    "root_folder_id": "<drive-folder-id>"
  }
}
```

- `zoom-exporter-agent::provider` resolves the placeholders with an injectable resolver and then
  delegates to `zoom_uploader_agent::provider::destination_provider`. The shared factory owns the
  core provider construction; the exporter does not implement upload, manifest, or ledger logic.
- `test_connection` performs the core's temporary write/read/delete probe.
- The queue uses the provider's resumable upload and read-back verification.
- Disk preflight for Google Drive is staging-only: file size + 64 MiB. The destination volume is
  remote, so the preflight never consults `same_volume`. Insufficient space pauses the run and
  persists `insufficient_disk`; it never fails the item.
- Tests use a fake cloud `DestinationProvider` for the full queue/manifest path and a provider
  factory/config test for Google Drive. The fake cloud is seeded with the manifest/index produced
  by a first export, then a rerun after deleting `exporter.sqlite3` proves zero downloads and zero
  uploads. A real Google Drive smoke test is deferred until the user supplies credentials; the
  core provider itself is reused unchanged. The factory tests do not make network calls, and
  `test_connection` is exercised by the real smoke test when credentials arrive.

### S3-compatible (next)

- Provider: core `ObjectStoreProvider` with `S3Config`; custom endpoint, region, path-style,
  prefix, and multipart behavior are core-owned.
- Credentials use `$secret` placeholders.
- Not required for the first MVP acceptance run; it follows Google Drive.

## Sync workflow

1. Acquire a single-run file lock in the exporter data directory. A second sync fails fast with a
   clear "already running" message.
2. Load non-secret settings and destination references. Resolve destination secrets only when
   building the provider.
3. Load the keychain token bundle. If absent/expired and not refreshable, start OAuth.
4. Enumerate the requested date range with monthly windows, pagination, rate-limit handling, and
   per-meeting detail calls. Persist meetings/files and present them for review.
5. Apply user selection/filters (date, meeting text, file type, destination). Default selection
   is all available files in the range, excluding files already manifested.
6. For each selected file, decide skip/reuse/download/resume from the exporter database and
   staging state. Download with bounded streaming and integrity checks.
7. Convert completed downloads into core `MeetingRecord`/`RecordingAsset` records, record
   discovery in the core ledger, upsert the destination, and enqueue ready assets.
8. Run the core upload queue with configured limits. Pause/resume/stop are honored. Core handles
   upload retries, resumable uploads, remote verification, and manifest publication.
9. Record the run report and per-file outcomes. Keep staging on failure; clean staging only after
   a fully successful, manifested run.
10. Record completed enumeration windows in `sync_windows` as bookkeeping. They are deliberately
    not consulted on resume: every run re-enumerates the requested range, because enumeration is
    inexpensive relative to downloads, newly added or late-completing recordings must still be
    discovered, and cached window state can go stale after a database delete or retention change.
    Duplicate work is prevented by evidence from the core ledger and the destination manifest/index,
    not by skipping enumeration windows. Nothing is deleted from Zoom.

## Desktop UI and CLI

### Desktop UI

- Connection panel: public client ID setup/keychain status, Connect/Reconnect/Disconnect, Zoom
  identity, granted scope, token expiry/reauth state.
- Export setup: start date, optional end date, meeting/topic filters, file-type filters, destination
  selection and test.
- Review: meetings and files with size/type/status, already-exported markers, and per-file
  selection.
- Progress: enumeration/download/upload phases, bytes, current file, retry/rate-limit status,
  pause/resume/cancel, and redacted log events.
- Results: verified/manifested/failed/skipped counts, per-file errors, open-destination-folder
  action, retry failed items, clean staging.

The UI never receives token values. It receives non-secret status, counts, paths, and redacted
messages. A background task owns the run; commands mutate its pause/stop flags and return status.

The M7 shell registers thin Tauri commands for status, config view, connect/logout, enumerate,
start sync, pause/resume/cancel, run status, destination test, cleanup, secret storage, destination
save, and opening a local destination folder. It manages only the service handle and the atomic
pause/cancel flags; all database, provider, ledger, keychain, download, and upload work is in
`zoom-exporter-agent`/`zoom-exporter-core`.

### CLI/agent

Commands:

- `connect` - run the PKCE loopback flow; store tokens in the keychain.
- `status` - show connection identity, last run, and pending/failed counts.
- `enumerate` - write a review JSON for a date range; no downloads.
- `sync` - enumerate, download, and upload selected files; print a JSON report.
- `test-destination` - build the configured provider and run its connection probe.
- `logout` - delete the keychain token bundle.
- `cleanup` - remove orphaned/exported staging files.

Config is JSON with destination `$secret` references and no tokens. The CLI reads the public client
ID from the keychain; a `connect --client-id` or `ZOOM_CLIENT_ID` environment value is accepted
only to seed the keychain. The CLI prints structured reports and redacted errors. It is suitable
for OS schedulers and is the headless test surface.

## Testing strategy

All tests are deterministic and use synthetic data. No real Zoom account, recording, or cloud
destination is required locally.

- OAuth unit tests: PKCE known vector/length/charset; state mismatch/missing/duplicate rejection;
  loopback path/port handling; token exchange and refresh request shapes (no Authorization header,
  no client secret); rotated refresh token persisted before use; 401 refresh once; refresh failure
  reauth; keychain mock; redaction.
- Zoom API tests: monthly windows, page-size/next-page-token loops, one-use token handling, empty
  results, malformed responses, 429 with `Retry-After`/rate headers, daily-limit pause, 401
  refresh, 403/404 per-file skip, UUID double encoding, and API base URL validation.
- Download tests: bounded chunk streaming, SHA-256/size verification, content-length mismatch,
  Range resume, server-ignores-range restart, redirect handling, disk preflight, `.part` cleanup,
  and file permissions where supported.
- Exporter database tests: migrations, phases, stable identity, restart/resume, duplicate
  prevention, and no-token persistence.
- Core integration tests: fake Zoom -> staging -> core discovery/enqueue -> fake cloud provider ->
  core queue -> manifest schema v1 -> idempotent rerun; local-folder end-to-end with actual
  `LocalFolderDestination`; verified-to-manifested recovery; failed-item retry.
- Provider factory tests: local, Google Drive, and S3 config parsing through serde; unknown kind
  rejection; `$secret` resolution via a mock keychain.
- Test infrastructure: a small in-process HTTP/1.1 test server built on Tokio. Zoom is exercised
  through that server with the real API client, so pagination, one-use tokens, UUID encoding, 429
  headers, daily-limit pauses, 401 refresh, and malformed responses are tested at the HTTP boundary
  rather than through a substitute trait. Trait mocks cover the keychain, disk space, and cloud
  destinations. Avoid a heavy mock framework. `tempfile` for all paths.

The bounded-memory test is a behavior test, not a profiler: a fixture larger than the chunk size
is streamed through the downloader into a sink that records the maximum chunk length. It asserts
the maximum is <= the configured chunk size, including when the test server writes larger TCP
segments, and that the full hash/size is correct.

## CI and release proof

GitHub Actions runs on `ubuntu-22.04`, `macos-latest`, and `windows-latest`. Each job:

1. Checks out the exporter repository into
   `zoom-cloud-recording-exporter/cloud-exporter-build` and the uploader repository into
   `zoom-local-recording-uploader/local-uploader-build`, so the documented relative path dependency
   resolves. The uploader checkout is pinned to `a1c10c2b58ae86463a5712bd2cc4c6c43c334e0c`.
2. Installs Rust stable with rustfmt and clippy; Linux installs GTK/WebKit/AppIndicator build
   dependencies.
3. Runs scoped formatting:
   `cargo fmt -p zoom-exporter-core -p zoom-exporter-agent -p zoom-cloud-exporter -- --check`.
   (`--all` would also format the path dependency and fail on the uploader's pre-existing
   formatting; the uploader workspace is not ours to change.)
4. Runs `cargo clippy --workspace --all-targets --locked -- -D warnings`.
5. Runs headless tests for `zoom-exporter-core` and `zoom-exporter-agent` single-threaded.
6. Copies the static UI into `dist`.
7. Runs `cargo tauri build --debug --no-bundle` in the shell crate.

CI may use `--workspace`; local development must not. The desktop shell and three-OS proof are
CI-only. A green CI run is required before claiming desktop support.

The uploader repository currently has no Git remote. Until one exists, CI cannot perform the
sibling checkout; this is an explicit open dependency. The workflow uses a repository variable
such as `CORE_REPOSITORY` and a pinned commit, checks out the uploader repository into the sibling
path, and fails loudly with a clear message naming `CORE_REPOSITORY`, the pinned commit, and the
expected path when the checkout is missing. The README CI section documents the manual enablement
steps. Local path development remains unaffected.

## Dependencies and cost notes

The exporter adds a small headless dependency set. Heavy dependencies are inherited from the
shared core and are not duplicated:

- `reqwest` with rustls and streaming: Zoom API and downloads.
- `rusqlite` with bundled SQLite: exporter sidecar; the core already brings the same dependency.
- `keyring` 3: OS keychain; reused adapter semantics from the uploader agent.
- `fs2`: cross-platform free-space preflight; `walkdir`: bounded staging cleanup walk.
- `webbrowser`: open the system browser for OAuth; abstracted for tests.
- `getrandom`, `base64`, `sha2`, `hex`, `urlencoding`: PKCE, hashing, URL safety.
- `tokio`, `serde`, `serde_json`, `thiserror`, `chrono`, `futures-util`, `dirs`: async runtime,
  serialization, errors, time, and streaming.

No `clap`, no web framework, and no mock HTTP framework are added; the CLI is a small hand-written
parser and tests use a Tokio test server. The core's `object_store` (AWS/Azure), `suppaftp`, and
`ssh2` dependencies are reused rather than reimplemented. `webbrowser` and `fs2` are small; the
main compile cost remains the core's existing provider stack.

## Risks and open items

1. **Marketplace app and scopes**: the user must enable Public Client OAuth and register the
   loopback redirect, then grant the three granular scopes. Credentials arrive through the secret
   form; mocks are used until then. If the app is classic, document/use `recording:read` and
   `user:read` instead.
2. **Uploader repository remote**: the path dependency is local-only until the uploader repository
   is published. CI's sibling checkout requires that remote and the pinned commit. This does not
   block local headless work, but it blocks a three-OS CI run.
3. **Real-account acceptance**: PM acceptance item "pagination verified against a real account
   with >1 page" and a real Google Drive smoke test need credentials. Until then, the evidence is
   mock-based and must be labelled as such.
4. **Zoom window limit**: the API's exact date-window cap is provider behavior. The client starts
   with calendar months and splits on rejection; this is tested with a mock that rejects an
   over-wide window.
5. **Download redirects/auth**: Zoom download URLs can redirect. The implementation follows a
   bounded redirect policy and tests both same-host and cross-host redirects; the bearer token is
   not logged.
6. **Disk pressure**: local-folder export may need staging plus destination space. Preflight and
   cleanup are mandatory; low disk pauses the run rather than failing the whole batch.
7. **Core topic semantics**: the core queue derives manifest topic text from the meeting folder
   name. The exporter uses a readable, sanitized folder name with a unique suffix where needed;
   optional end-time/duration enrichment can use core merge helpers without changing schema v1.

## MVP plan

The detailed milestone and acceptance mapping is in `docs/MVP-PLAN.md`. In short:

1. Scope sign-off on this document and the MVP plan.
2. Scaffold the workspace with the low-RAM profiles, path dependencies, and CI workflow.
3. Implement OAuth/PKCE/keychain and identity against mocks.
4. Implement enumeration/pagination/rate-limit handling against mocks; report the milestone to the
   Product Manager.
5. Implement streaming downloads, resume, disk preflight, and exporter state.
6. Integrate the core ledger/queue and prove local-folder end-to-end with synthetic files; report
   the milestone.
7. Add Google Drive through the shared provider and prove the cloud contract with mocks.
8. Build the Tauri shell/UI and CLI; verify headless crates locally through the wrapper and the
   desktop build only in CI.
9. Write the README (install, Marketplace setup, run modes, CI), finish tests and documentation,
   and send the completion summary for PM confirmation.

No implementation claim will be made beyond what has actually been run and observed.
