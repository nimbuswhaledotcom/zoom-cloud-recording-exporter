# Zoom Cloud Recording Exporter

Cross-platform desktop app that exports the authenticated Zoom user's cloud recordings to
storage the user controls. It shares the Local Uploader's reusable `zoom-recording-core` engine
(destination providers, upload queue, verification, and manifest) and adds Zoom OAuth,
recording enumeration, and streaming downloads on top of it.

It ships as a Tauri v2 desktop app and as a headless CLI (`zoom-cloud-exporter-agent`) that is
suitable for operating-system schedulers. Both use the same engine.

## Scope

- Authenticated Zoom user's cloud recordings only (`/v2/users/me/recordings`). Account-wide or
  admin export is a non-goal.
- OAuth Authorization Code + PKCE with a public client ID, a loopback redirect, and a rotating
  refresh token. Tokens live only in the OS keychain.
- Streaming downloads in bounded chunks. A recording is never held in memory as a whole.
- Local or network folder first (zero credentials), then Google Drive as the cloud destination.
  S3-compatible storage is planned.
- Shared core reuse: the core ledger, destination providers, upload queue, verification, and
  manifest schema v1 are reused unchanged. Exporter-specific state (Zoom recording ID, download
  phase, staging, sync windows, rate limits) lives in a separate exporter database.
- Non-goals: deleting recordings from Zoom, account-level admin export, transcoding.

## Repository layout

```text
crates/zoom-exporter-core/     headless OAuth, Zoom API, enumeration, downloads, exporter state
crates/zoom-exporter-agent/    headless CLI and provider/keychain adapters
crates/zoom-cloud-exporter/    Tauri v2 desktop shell; excluded from default-members
src/                           static desktop UI (index.html, main.js, styles.css)
docs/                          architecture notes
```

The engine is usable without Tauri. The desktop shell only translates commands and events to
engine calls. The same headless service backs the CLI and the shell; no SQLite, provider, keychain,
download, or upload logic lives in the Tauri crate.

## Build prerequisites

- Rust stable with `rustfmt` and `clippy`.
- Tauri v2 prerequisites for the desktop shell. Headless development does not need them.

### Windows

- Microsoft C++ Build Tools with the Windows SDK.
- WebView2 Runtime (included with current Windows releases).

### macOS

- Xcode command-line tools.

### Linux / Debian or Ubuntu 22.04

```bash
sudo apt-get install -y --no-install-recommends \
  build-essential curl wget file pkg-config libssl-dev libgtk-3-dev \
  libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev patchelf
```

## Installation

There is no packaged installer yet; build from source.

1. Clone this repository. The shared core is a Git dependency pinned to an exact revision in the
   workspace `Cargo.toml`, so no sibling checkout is needed.
2. Install Rust stable with `rustfmt` and `clippy`, and the Tauri prerequisites for your OS.
3. Install the Tauri CLI:

   ```bash
   cargo install tauri-cli --version '^2' --locked
   ```

4. Build the desktop app from the shell crate. The static UI in `src/` is bundled directly; there is
   no separate frontend build step:

   ```bash
   cd crates/zoom-cloud-exporter
   cargo tauri build
   ```

   Use `cargo tauri build --debug --no-bundle` for a faster debug build that skips installers.
5. Build the headless CLI from the workspace root:

   ```bash
   cargo build --release -p zoom-exporter-agent
   ```

   The binary is `target/release/zoom-cloud-exporter-agent`.

## Development

`default-members` contains only the headless crates, so these commands never pull in
GTK/WebKit:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test -- --test-threads=1
```

The Tauri shell is built only with `cargo tauri` from `crates/zoom-cloud-exporter`.

## Zoom Marketplace app setup

You need a dedicated Zoom Marketplace app that you own. Its public client ID is entered in the app
(or passed to `connect`) and stored in the OS keychain; nothing secret is written to config.

1. Create a General app in the Zoom Marketplace.
2. Enable **Use Public Client OAuth**. Copy the **public client ID**. The desktop flow does not use
   the client secret and does not send an `Authorization` header.
3. Register the loopback redirect `http://127.0.0.1/callback` on the public client. Zoom matches
   loopback redirects while ignoring only the port; scheme, host, and path must match exactly.
4. Add the granular scopes:
   - `user:read:user`
   - `cloud_recording:read:list_user_recordings`
   - `cloud_recording:read:list_recording_files`
5. For a classic app, use the equivalent classic scopes `user:read` and `recording:read`.

The app requests no admin or master scope. Transcript files come from the recording file list, so
the separate meeting-transcript endpoint is not needed.

## Google Drive destination setup

The exporter uses the shared core's Google Drive provider. You supply three Google OAuth values
through the app's Drive credentials form or the CLI `set-secret` command; they are stored only in
the OS keychain. **The exporter does not
run a second browser OAuth flow for Google Drive; it uses the supplied refresh token.**
That manual step is required: a user who has never used the Drive API must create a Google Cloud
OAuth client, enable the Drive API, authorize the Drive scope, and obtain a refresh token before
`test-destination` can succeed. A browser-based Drive flow is planned.

1. Create or select a Google Cloud project and enable the Google Drive API.
2. Create an OAuth client (Desktop app type) and note the client ID and client secret.
3. Authorize the Drive scope required by the core provider and obtain a refresh token.
4. Create or select the Drive folder that should hold the exports. Its folder ID is non-secret.
5. Enter the three credentials through the form or `set-secret` so they are stored under these keychain
   references:

   - `zoom-cloud-exporter/google-drive/client-id`
   - `zoom-cloud-exporter/google-drive/client-secret`
   - `zoom-cloud-exporter/google-drive/refresh-token`

The destination config persists only `$secret` references:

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

The Zoom OAuth bundle is stored separately at `zoom-cloud-exporter/zoom-oauth`. A Zoom refresh
rotation rewrites only that bundle entry; rotating the Drive refresh token rewrites only its entry.
Neither can clobber the other.

If `test-destination` fails with a missing Drive credential, the error names the exact keychain
reference and repeats these out-of-band setup instructions. No secret value is included in the
error, the UI, the logs, or the exporter database.

## Run modes

The headless CLI binary is `zoom-cloud-exporter-agent`. It prints one JSON object on success and a
redacted JSON error on failure. The config path defaults to the exporter data directory and can be
overridden with `--config <path>` or `ZOOM_CLOUD_EXPORTER_CONFIG`.

Implemented commands:

- `connect [--client-id <public-client-id>]` - run the PKCE loopback flow and store the token
  bundle in the OS keychain. The client ID is also accepted from `ZOOM_CLIENT_ID` and is stored in
  the keychain, not in config.
- `status` - show connection identity, token expiry/scope, keychain reference presence, counts,
  recent redacted events, and failed files. It never prints token or secret values.
- `enumerate --start YYYY-MM-DD --end YYYY-MM-DD` (or `--months N`) - return a review JSON; no
  downloads. The report includes requested/effective windows and an explicit empty state.
- `sync --start YYYY-MM-DD --end YYYY-MM-DD` (or `--months N`) - enumerate, download, and upload
  through the shared core, then print a JSON report. The local-folder path is wired into the disk
  preflight, so a same-volume destination requires `2 x file size + 64 MiB`.
- `test-destination [--id <destination-id>]` - build the configured provider through the shared
  factory and run its connection probe. Local folders need no credentials; Google Drive failures
  include the out-of-band refresh-token instructions.
- `logout` - delete only the Zoom token bundle; Drive credentials and the public client ID remain.
- `cleanup` - remove orphaned `.part` files and manifested staging while retaining active, failed,
  downloaded, and core-queued staging for retry.
- `config` - print the non-secret config view, including destination `$secret` placeholders.
- `set-secret --reference service/account` - read a secret value from stdin and store it in the OS
  keychain. This is the CLI equivalent of the app's credentials form.

Startup cleanup runs before `connect`, `status`, `enumerate`, `sync`, `test-destination`, and
`logout`; `cleanup` runs it once explicitly. It never deletes a `.part` referenced by an active
download job.

The desktop app exposes the same engine through connection, review, destination, progress,
activity, and results screens. Its Tauri commands are thin adapters over `ExporterService`; the
CLI is suitable for OS schedulers.

## Configuration and secrets

- Zoom tokens are stored as one JSON bundle in the OS keychain. Config files contain no tokens.
- Destination credentials use `$secret` placeholders with a `service/account` reference. Resolved
  values are never written back to the exporter database.
- Google Drive credentials use three keychain entries distinct from the Zoom bundle
  (`zoom-cloud-exporter/google-drive/client-id`, `.../client-secret`, `.../refresh-token`). Zoom
  refresh rotation and Drive refresh-token rotation write only their own entries.
- Logs and UI events contain no token values, no refresh tokens, and no raw download URLs.
- Deleting `exporter.sqlite3` is safe: already-manifested content is detected from the core ledger
  and destination manifest/index, not from the exporter phase column alone.

## Verification and idempotency

The exporter reuses the core queue's upload verification and manifest schema v1. A rerun is
idempotent: already-verified or manifested content is reconciled rather than re-uploaded, and
interrupted downloads resume from a recorded offset. Failed items stay retryable and staging files
are retained until a fully successful run.

Local-folder exports on the same volume as staging require `2 x file size + 64 MiB` of free space;
Google Drive and other remote destinations require only the staging copy: file size + 64 MiB.
Insufficient space pauses the run rather than failing the batch.

Completed enumeration windows are recorded in `sync_windows` as bookkeeping only. They are always
re-enumerated: enumeration is inexpensive relative to downloads, new or late-completing recordings
must still be discovered, and cached window state can go stale after a database delete or a Zoom
retention change. Duplicate downloads/uploads are prevented by evidence from the core ledger and
the destination manifest/index, not by skipping enumeration windows.

## Troubleshooting

- **OAuth callback timeout or connection refused**: confirm the Marketplace app registers
  `http://127.0.0.1/callback`. Zoom ignores only the port; scheme, host, and path must match. Close
  stale browser tabs and retry `connect`. The listener accepts only `GET /callback` and times out
  after 300 seconds.
- **Keychain unavailable**: `status` reports reference presence without values. On Linux, ensure a
  Secret Service provider (GNOME Keyring or KWallet) is running. `logout` removes only the Zoom
  bundle; Drive entries remain.
- **Drive missing refresh token**: `test-destination` names the exact keychain reference and repeats
  the out-of-band Google setup. A browser Drive flow is planned.
- **Insufficient disk space**: the run pauses instead of failing. Free space; a same-volume local
  destination needs `2 x file size + 64 MiB`, a remote destination needs `file size + 64 MiB`.
- **Expired download URL or interrupted download**: rerun `sync`; saved validators and the `.part`
  offset are used for a range resume, and failed items remain retryable.
- **Linux Tauri build**: install the GTK/WebKit/AppIndicator packages listed above.

## Known limitations

- **Drive refresh token**: acquired out of band through a Google Cloud OAuth client. The exporter
  does not run a browser flow for Drive yet.
- **Not yet verified against live services**: the Zoom OAuth, enumeration, pagination, rate-limit,
  download, and Drive paths are covered by automated tests that use an in-process mock server,
  temporary-directory fixtures, an in-memory keychain, and a fake cloud provider. Live Zoom and
  Google Drive accounts have not been exercised.
- **No installer**: build from source for now.

## Privacy

The exporter never deletes anything from Zoom. It reads recording metadata and downloads bytes
unchanged.

## License

MIT. See [LICENSE](LICENSE).
