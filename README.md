# Zoom Cloud Recording Exporter

Cross-platform desktop app that exports the authenticated Zoom user's cloud recordings to
storage the user controls. It is a separate application that shares the Local Uploader's reusable
`zoom-recording-core` engine; it is not a fork or a mode of the uploader.

Status: **M8.** The workspace, low-RAM build policy, headless crates, Tauri shell, static review UI,
three-OS CI workflow, README, and acceptance evidence are in place. OAuth Authorization Code + PKCE,
the keychain token bundle, authenticated-user recording enumeration, streaming downloads, exporter
phase persistence, the local-folder/core-ledger end-to-end path, and the Google Drive provider
integration through the shared factory are implemented and mock/local verified. A real Google Drive
smoke test is pending credentials. The desktop shell and three-OS proof are CI-only and remain
unobserved until a real workflow run exists; the headless CLI and service are tested locally.
CI run URL: **none yet** (the uploader repository has no remote).
Architecture and binding constraints are in
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md); milestone evidence is in
[docs/MVP-PLAN.md](docs/MVP-PLAN.md); the current verification record is in
[docs/ACCEPTANCE-EVIDENCE.md](docs/ACCEPTANCE-EVIDENCE.md).

## Scope

- Authenticated Zoom user's cloud recordings only (`/users/me/recordings`). Account-wide/admin
  export is a non-goal.
- OAuth Authorization Code + PKCE with a public client ID, a loopback redirect, and a rotating
  refresh token. Tokens live only in the OS keychain.
- Streaming downloads in bounded chunks. A recording is never held in memory as a whole.
- Local or network folder first (zero credentials), then Google Drive as the MVP cloud
  destination. S3-compatible storage follows after acceptance.
- Shared core reuse: the core ledger, destination providers, upload queue, verification, and
  manifest schema v1 are reused unchanged. Exporter-specific state (Zoom recording ID, download
  phase, staging, sync windows, rate limits) lives in a separate exporter database.
- Non-goals: deleting recordings from Zoom, account-level admin export, transcoding.

## Repository layout

```text
crates/zoom-exporter-core/     headless OAuth, Zoom API, enumeration, downloads, exporter state
crates/zoom-exporter-agent/    headless CLI and provider/keychain adapters
crates/zoom-cloud-exporter/    Tauri v2 desktop shell; excluded from default-members
index.html, src/               static desktop UI, copied to dist by CI
docs/                          architecture, MVP plan, acceptance evidence
.github/workflows/ci.yml       three-OS fmt, clippy, headless tests, non-publishing Tauri build
```

The engine is usable without Tauri. The desktop shell only translates commands and events to
engine calls. The same headless service backs the CLI and the shell; no SQLite, provider, keychain,
download, or upload logic lives in the Tauri crate.

## Build prerequisites

- Rust stable with `rustfmt` and `clippy`.
- Tauri v2 prerequisites for the desktop shell. CI installs these; local headless development does
  not need them.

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

The CI workflow is the executable dependency list.

## Installation

The MVP has no packaged installer yet; build from source.

1. Place the exporter checkout and the uploader checkout side by side. The workspace path dependency
   resolves `../../zoom-local-recording-uploader/local-uploader-build`; the uploader must be at the
   commit pinned by `CORE_COMMIT` in `.github/workflows/ci.yml`.
2. Install Rust stable with `rustfmt` and `clippy`, and the Tauri prerequisites for your OS.
3. Install the Tauri CLI:

   ```bash
   cargo install tauri-cli --version '^2' --locked
   ```

4. Copy the static UI into `dist`, then build the desktop app from the shell crate. The CI workflow
   performs the copy automatically:

   ```bash
   mkdir -p dist
   cp index.html dist/index.html
   cp -R src dist/src
   cd crates/zoom-cloud-exporter
   cargo tauri build
   ```

   Use `cargo tauri build --debug --no-bundle` for the same non-publishing debug build CI runs.
5. Build the headless CLI from the workspace root:

   ```bash
   cargo build --release -p zoom-exporter-agent
   ```

   The binary is `target/release/zoom-cloud-exporter-agent`.

On the shared low-memory host, use the wrapper for every cargo command; end-user machines and CI
may build normally.

## Local development on low-memory hosts

The shared development host has about 2.6 GiB RAM and is also running Happy Desktop and the
production nimbuswhale.com site. These rules are mandatory:

- Workspace `Cargo.toml` sets `debug = 0`, `incremental = false`, and `codegen-units = 1` for dev
  and test profiles. `.cargo/config.toml` sets `jobs = 1` and `incremental = false`.
- `default-members` contains only the headless crates. The Tauri shell is never compiled locally.
- Never run `--workspace`, a release build, `cargo doc`, a watcher, or a dev server locally.
- Run every cargo/npm/build command through the low-RAM wrapper:

```bash
/home/dreamtcs/happy/Bots/chief_of_staff/bin/lowram-build.sh \
  cargo check -p zoom-exporter-core -j 1

/home/dreamtcs/happy/Bots/chief_of_staff/bin/lowram-build.sh \
  cargo test -p zoom-exporter-core -j 1 -- --test-threads=1
```

If the wrapper exits 75, wait and retry; do not bypass it or lower its thresholds. Only one
compiling command may run on the host at a time.

The desktop shell and three-OS proof come from GitHub Actions only.

## Zoom Marketplace app setup

The user supplies a dedicated Zoom Marketplace app owned by the user. Credentials arrive through
the secret form; they are never pasted into chat or written to config.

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
the separate meeting-transcript endpoint is not needed for the MVP.

## Google Drive destination setup

The MVP uses the uploader core's Google Drive provider. The user supplies three Google OAuth
values through the secret form; they are stored only in the OS keychain. **The exporter does not
run a second browser OAuth flow for Google Drive in this MVP; it uses the supplied refresh token.**
That manual step is required: a user who has never used the Drive API must create a Google Cloud
OAuth client, enable the Drive API, authorize the Drive scope, and obtain a refresh token before
`test-destination` can succeed. A browser-based Drive flow is post-MVP.

1. Create or select a Google Cloud project and enable the Google Drive API.
2. Create an OAuth client (Desktop app type) and note the client ID and client secret.
3. Authorize the Drive scope required by the core provider and obtain a refresh token.
4. Create or select the Drive folder that should hold the exports. Its folder ID is non-secret.
5. Enter the three credentials through the secret form so they are stored under these keychain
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
  keychain. This is the CLI equivalent of the secret form.

Startup cleanup runs before `connect`, `status`, `enumerate`, `sync`, `test-destination`, and
`logout`; `cleanup` runs it once explicitly. It never deletes a `.part` referenced by an active
download job.

The desktop app exposes the same engine through connection, review, destination, progress,
activity, and results screens. Its Tauri commands are thin adapters over `ExporterService`; the
shell is built only in CI. The CLI is suitable for OS schedulers.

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

Historical M5/M6 evidence on the low-RAM host (mock Zoom server, synthetic fixtures, local-folder
and fake-cloud destinations; no real account or cloud credentials):

- `cargo test -p zoom-exporter-core -j 1 -- --test-threads=1`: 122 passed (M6 adds the two
  Google-Drive-style cloud tests).
- `cargo test -p zoom-exporter-agent -j 1 -- --test-threads=1`: 8 passed (M6 adds the provider
  factory, secret-resolution, and credential-isolation tests).
- `cargo clippy -p zoom-exporter-core -p zoom-exporter-agent --all-targets -- -D warnings`: clean.
- Scoped `cargo fmt -p zoom-exporter-core -p zoom-exporter-agent -p zoom-cloud-exporter -- --check`:
  clean.
- The uploader worktree was clean at the pinned uploader commit after the local export test.

M7 adds headless CLI/service evidence for the desktop path. The acceptance-critical tests are:

- `cli::tests::cli_sync_requires_two_copies_for_a_same_volume_local_destination` - drives the CLI
  dispatch and proves the local destination root is wired into the doubled disk preflight.
- `cli::tests::cli_status_runs_startup_cleanup_without_deleting_active_parts` and
  `cli::tests::cli_cleanup_removes_orphaned_parts_and_manifested_staging_only` - startup and
  explicit cleanup, with active `.part` protection.
- `cli::tests::cli_status_prints_references_not_secret_values`,
  `service::tests::status_uses_references_and_never_token_values`, and
  `service::tests::drive_missing_refresh_token_error_explains_manual_setup` - keychain references,
  redaction, and the Drive out-of-band setup error.
- `cli::tests::cli_test_destination_reports_local_success_without_credentials` - the zero-credential
  local destination path.
- `control::tests::pause_resume_and_cancel_flags_are_visible_to_the_engine` - the pause/resume/cancel
  state used by the desktop commands.

The Tauri shell itself is intentionally not built on the low-RAM host. Its compile and desktop
smoke proof come from the three-OS GitHub Actions workflow; the shell contains only command
adapters over the headless service.

The acceptance-critical M5 tests are `assets::tests::core_asset_fingerprint_includes_account_id`,
`sync::tests::local_folder_end_to_end_is_idempotent_and_manifest_uses_raw_zoom_uuid`,
`sync::tests::deleted_exporter_database_reuses_destination_manifest`,
`sync::tests::preexisting_destination_index_skips_upload`,
`sync::tests::verified_core_job_is_recovered_without_redownload`,
`sync::tests::failed_download_is_retryable_and_keeps_staging`,
`sync::tests::orchestrator_records_redacted_events`, and
`sync::tests::uploader_worktree_is_clean_after_local_export`.

The M6 acceptance tests are:

- `sync::tests::google_drive_style_cloud_first_export_is_staging_only_and_rerun_is_idempotent` -
  first export through a fake Drive-like provider writes the core manifest/index; deleting the
  exporter database and rerunning downloads nothing and uploads nothing; the staging-only probe
  supplies exactly file size + 64 MiB and fails if the destination volume is consulted.
- `sync::tests::google_drive_style_cloud_preexisting_index_skips_network_and_upload` - a cloud
  folder that already holds a compatible `index.json` is reconciled without any network call,
  download, upload, or manifest rewrite.
- `provider::tests::google_drive_config_uses_secret_placeholders_and_the_core_provider` - builds
  the core `GoogleDriveDestination` through the shared factory, resolves exactly the three Drive
  references, and leaves the caller's config with placeholders.
- `provider::tests::local_and_s3_configs_still_parse_through_the_shared_factory` and
  `provider::tests::unknown_destination_kind_is_rejected` - factory pass-through coverage.
- `provider::tests::missing_drive_secret_reports_the_reference_without_the_value` - missing
  credential diagnostics name the reference, not a secret value.
- `keychain::tests::zoom_and_drive_credentials_use_distinct_keychain_entries` and
  `keychain::tests::zoom_rotation_does_not_clobber_drive_credentials` - Zoom/Drive isolation in
  both directions.

The real Google Drive smoke test (`test_connection` plus an actual upload/read-back) is explicitly
pending credentials. Until then, the core Drive provider is built and reused unchanged, and the
queue/manifest/evidence behavior is exercised through the fake cloud provider.

### Current M8 headless verification

Observed on the low-RAM host on 2026-12-06 through the plain `lowram-build.sh` wrapper, one command
at a time, with no environment overrides:

- `cargo fmt -p zoom-exporter-core -p zoom-exporter-agent -p zoom-cloud-exporter -- --check`:
  exit 0.
- `cargo clippy -p zoom-exporter-core -p zoom-exporter-agent --all-targets -j 1 -- -D warnings`:
  exit 0, no warnings.
- `cargo test -p zoom-exporter-core -j 1 -- --test-threads=1`: 131 passed, 0 failed, 0 ignored.
- `cargo test -p zoom-exporter-agent -j 1 -- --test-threads=1`: 34 passed, 0 failed, 0 ignored.
- `git diff --check`: exit 0; both worktrees clean, with the uploader core at the pinned commit.

These are mock/local-fixture results. No real Zoom account, real multi-page pagination, real Google
Drive smoke, or CI run has been observed. The full command log, test inventory, and condition map
are in `docs/ACCEPTANCE-EVIDENCE.md`.

Re-verified after the PM-gated pin bump to `719979f1c194125d219831891c1aca8184f9f6f5` with
`--locked` on clippy and both test suites: the same counts;
`sync::tests::uploader_worktree_is_clean_after_local_export` ran and passed, and the uploader
worktree remained clean at that commit.

## Troubleshooting

- **Wrapper exit 75**: the low-RAM gate refused the build. Wait and retry; do not bypass the
  wrapper or lower its thresholds.
- **OAuth callback timeout or connection refused**: confirm the Marketplace app registers
  `http://127.0.0.1/callback`. Zoom ignores only the port; scheme, host, and path must match. Close
  stale browser tabs and retry `connect`. The listener accepts only `GET /callback` and times out
  after 300 seconds.
- **Keychain unavailable**: `status` reports reference presence without values. On Linux, ensure a
  Secret Service provider (GNOME Keyring or KWallet) is running. `logout` removes only the Zoom
  bundle; Drive entries remain.
- **Drive missing refresh token**: `test-destination` names the exact keychain reference and repeats
  the out-of-band Google setup. A browser Drive flow is post-MVP.
- **Insufficient disk space**: the run pauses instead of failing. Free space; a same-volume local
  destination needs `2 x file size + 64 MiB`, a remote destination needs `file size + 64 MiB`.
- **Expired download URL or interrupted download**: rerun `sync`; saved validators and the `.part`
  offset are used for a range resume, and failed items remain retryable.
- **CI sibling checkout**: the workflow fails loudly with `CORE_REPOSITORY`, `CORE_COMMIT`, and
  `CORE_PATH` when the uploader checkout is missing, dirty, or at the wrong commit.
- **Linux Tauri build**: install the GTK/WebKit/AppIndicator packages listed above.

## Known limitations and verification status

- **Drive refresh token**: acquired out-of-band today through a Google Cloud OAuth client. The
  exporter does not run a browser flow for Drive in the MVP; browser flow is post-MVP.
- **Drive upload timeout**: the pinned uploader core includes the HTTP destination timeout fix: a
  15 s connect timeout and a 60 s per-request cap. Each Drive chunk must finish uploading within
  60 s; at the default 1 MiB chunk size that requires about 140 kbit/s. Slower links retry or fail
  rather than hang. The exporter does not patch core.
- **Mock-verified only**: Zoom OAuth, enumeration/pagination, rate limits, downloads, and the Drive
  queue path are proven against the in-process mock server, temp-dir fixtures, memory keychain, and
  a fake cloud provider. Real Zoom accounts, real multi-page pagination, and a real Google Drive
  upload/read-back remain unverified until credentials are supplied.
- **CI-only/unobserved**: the Tauri desktop shell and the Ubuntu/macOS/Windows matrix are not built
  or run on the low-RAM host. No CI run URL exists yet because the uploader repository has no
  remote; the workflow is present but unobserved until a real GitHub Actions run succeeds.
- **No installer**: build from source until packaging/release work is scheduled.

## CI enablement

The workflow at `.github/workflows/ci.yml` defines the uploader checkout in exactly one workflow
`env` block, which is the operational source of truth:

- `CORE_REPOSITORY`: repository variable in `owner/name` form.
- `CORE_COMMIT`: the pinned uploader commit SHA.
- `CORE_PATH`: `zoom-local-recording-uploader/local-uploader-build`.

A later pin bump changes only `CORE_COMMIT` in that block. The workflow checks out the exporter at
`zoom-cloud-recording-exporter/cloud-exporter-build` and the uploader at `CORE_PATH`, then asserts
the uploader HEAD equals `CORE_COMMIT` and `git status --porcelain` is empty. A missing, dirty, or
wrong-commit checkout fails with an error naming `CORE_REPOSITORY`, `CORE_COMMIT`, and `CORE_PATH`.

The exporter keeps the uploader core as a sibling path dependency in this MVP. CI checks out the
same repository at the pinned commit; moving to a Git dependency or a registry later changes only
the dependency declaration and the pin, not the exporter code.

The matrix is Ubuntu 22.04, macOS, and Windows. Each job runs scoped formatting, clippy with
warnings denied (`--locked`), headless tests for both crates with
`--locked -- --test-threads=1`, a static UI copy check into `dist`, and a non-publishing
`cargo tauri build --debug --no-bundle`. There are no publish, release, or upload steps and no
application secrets; the uploader checkout uses `secrets.CORE_CHECKOUT_TOKEN || github.token`.

**CI run URL: none yet.** The uploader repository has no remote, so no GitHub Actions run has been
observed. The workflow is present but unproven until a real run succeeds on all three operating
systems.

### Manual enablement steps

1. Publish the uploader repository (or make it accessible to the exporter repository's Actions).
2. Set the repository variable `CORE_REPOSITORY` to the uploader repository in `owner/name` form.
3. Trigger the workflow. It needs no application secrets. The uploader checkout uses
   `secrets.CORE_CHECKOUT_TOKEN || github.token`. The default `github.token` is scoped to the
   exporter repository and cannot read a different private repository, so for a private uploader
   repository create a read-only checkout credential (a fine-grained PAT with read-only Contents
   access to the uploader repository, or a deploy key with read access) and store it as the
   repository secret `CORE_CHECKOUT_TOKEN`. A public uploader repository needs no extra secret.
4. The workflow copies the static UI into `dist` and builds the shell without publishing bundles.

Local development uses the sibling path dependency and does not need `CORE_REPOSITORY`.

## Privacy and source safety

The exporter never deletes anything from Zoom. It reads recording metadata and downloads bytes
unchanged. The hosted exporter at nimbuswhale.com is a read-only reference for the destination
contract; this project never touches its processes or files.
