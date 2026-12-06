# Zoom Cloud Recording Exporter - MVP Plan and Acceptance Map

Status: **approved by the Product Manager on 2026-12-06 at commit c18ed67.** Scope is locked with
the binding additions recorded below. Implementation proceeds through M1-M8.

This plan turns `docs/ARCHITECTURE.md` into a sequence of buildable milestones. It is written to
the Product Manager's binding conditions, the ten binding additions in its sign-off message, and
the shared-core stability contract.

## Locked assumptions for this plan

- Separate desktop application that shares the uploader's reusable core; not a fork or an
  uploader feature.
- Authenticated Zoom user's recordings only. Account-wide/admin export is a non-goal.
- Zoom OAuth Authorization Code + PKCE with a public client ID, loopback redirect, and rotating
  refresh token. No client secret in the desktop flow.
- Tokens and destination credentials only in the OS keychain; config contains references.
- Local/network folder is the first, zero-credential destination. Google Drive is the one MVP cloud
  destination. S3-compatible follows after acceptance.
- The uploader's `zoom-recording-core` is a path dependency at the current checkout
  `a1c10c2b58ae86463a5712bd2cc4c6c43c334e0c` (0.1.0). No core edits or fork. Any needed core
  change is requested through the Product Manager with a precise justification.
- Exporter-specific state (Zoom recording ID, download phase, staging, rate-limit state) stays in
  the exporter. Core ledger state remains authoritative for upload/verification/manifest.
- Downloads stream to disk in bounded chunks; no whole recording is held in RAM.
- Headless tests run locally through `lowram-build.sh`; the Tauri shell is built only in CI.
- Deleting Zoom recordings, account-level export, and transcoding are out of scope.
- The core asset fingerprint includes `account_id` in addition to the meeting UUID, Zoom recording
  file ID, and SHA-256, even though the MVP connects one account, so a second account cannot
  collide later.
- `MeetingRecord.meeting_id` is the raw Zoom meeting UUID, and the staging meeting folder is unique
  and deterministic per meeting, so the manifest `meeting_uuid` is the Zoom UUID.
- "Already manifested" detection is evidence-based from the core ledger's public state or the
  destination manifest/index, never solely from the exporter phase column.
- The rotated OAuth bundle is persisted as one keychain JSON value before use, so a crash cannot
  leave a half-rotated token state.
- Disk preflight requires `2 x file size + 64 MiB` when a local-folder destination shares a volume
  with staging, and file size + 64 MiB otherwise; insufficient space pauses the run.

## Milestones and deliverables

### M0 - Plan sign-off

Deliverable: this plan and `docs/ARCHITECTURE.md`.

Verification: Product Manager confirms scope, OAuth approach, authenticated-user boundary,
destination priority, core reuse, and acceptance evidence. No code starts before that reply.

### M1 - Workspace scaffold and low-RAM guardrails

Deliverables:

- Workspace `Cargo.toml` with core, agent, and shell members; shell excluded from
  `default-members`.
- `[profile.dev]`/`[profile.test]`: `debug = 0`, `incremental = false`, `codegen-units = 1`.
- `.cargo/config.toml`: `[build] jobs = 1`, `incremental = false`.
- Path dependency on the uploader core and its thin provider/keychain helpers.
- `.gitignore` for `target/`, `.context/`, local databases, and staging fixtures.
- Initial CI workflow skeleton with the three-OS matrix; the sibling uploader checkout uses a
  `CORE_REPOSITORY` variable and pinned commit, and fails loudly with a clear message when the
  checkout is missing.

Verification:

- `cargo check -p zoom-exporter-core -j 1` through the wrapper.
- `cargo check -p zoom-exporter-agent -j 1` through the wrapper.
- No Tauri build locally.

### M2 - OAuth, keychain, and identity

Deliverables:

- PKCE S256 generation, random state, loopback listener on `127.0.0.1:0`, exact path/state
  validation, one-callback timeout, and browser opener trait.
- Public-client token exchange and refresh with no `Authorization` header and no client secret.
- Keychain token bundle with single-flight refresh, proactive expiry handling, 401 retry-once, and
  the rotated bundle (access token, refresh token, expiry, scope) persisted as one keychain JSON
  value before use.
- Non-secret Zoom identity stored in the exporter database.
- Mock token store and mock browser for tests.

Verification:

- Unit tests for PKCE vectors/length/charset, state rejection, callback timeout, token request
  shapes, refresh rotation, single-bundle persistence, keychain failure, and 401/reauth behavior.
- No token appears in config, exporter DB, or log-event fixtures.

### M3 - Zoom enumeration, pagination, and rate limits

Deliverables:

- `GET /users/me` identity lookup.
- `GET /users/me/recordings` monthly-window enumeration with `page_size=300` and one-use
  `next_page_token` handling.
- `GET /meetings/{double-encoded-uuid}/recordings` per-meeting file details.
- 429 handling with `Retry-After`/`X-RateLimit-*`, proactive throttling, daily-limit pause, 5xx
  backoff, 401 refresh, and per-meeting/file 403/404 isolation.
- The UI/review model displays the effective date window and never silently truncates it; an empty
  result is an explicit "no recordings in this range" state, not an error.
- Persisted sync windows and rate-limit state.
- Mock Zoom API trait and in-process HTTP test server.

Verification:

- Tests for multiple pages, month windows, one-use tokens, empty results, malformed responses,
  UUID double encoding, 429 with headers, daily-limit pause, 401 refresh, per-item failures, the
  displayed effective window, and the explicit empty-range state.
- Milestone update sent to the Product Manager: core dependency integrated and enumeration working
  against mocks.

### M4 - Streaming download, resume, and exporter state

Deliverables:

- Streaming GET to a mode-0600 `.part` file in fixed chunks with incremental SHA-256.
- Content-length/size checks; disk-space preflight. Staging-only uploads require file size plus
  64 MiB; a local-folder destination on the staging volume requires `2 x file size + 64 MiB`.
  Insufficient space pauses the run with a persisted reason.
- Range resume with ETag/Last-Modified, server-ignores-range restart, and download-URL refresh.
- Bounded redirects; Bearer auth; no raw download URL logging.
- Exporter SQLite schema and migrations for accounts, meetings, recording files, download jobs,
  sync windows, rate limits, and redacted run events.
- Startup cleanup for orphaned `.part` files; cleanup after fully manifested runs.
- Per-item 403/404 failures persist the Zoom recording file ID and a redacted reason so the UI can
  retry just those items.

Verification:

- Bounded-memory/chunk-size test with a synthetic file larger than the chunk size, asserting the
  reader's cap even when the test server writes larger TCP segments.
- Hash/size mismatch, content-length mismatch, range resume, restart, redirect, disk-preflight, and
  cleanup tests.
- Disk-preflight tests for both the staging-only and shared-volume local-folder cases, including
  the pause-not-fail behavior.
- Per-item failure tests assert the Zoom file ID and reason are persisted for targeted retry.
- Exporter database restart/resume/idempotency tests.

Implemented M4 evidence (test names):

- Shared client policy: `http::tests::production_clients_build`,
  `api::tests::production_constructors_use_the_shared_client_policy`,
  `oauth::tests::production_oauth_flow_uses_the_shared_client_policy`.
- Redacted download errors and Debug output: `download::tests::transport_error_is_redacted`,
  `download::tests::expired_url_is_reported_without_the_url`,
  `download::tests::download_request_debug_redacts_signed_url_and_token`,
  `download::tests::redirect_chain_is_bounded_and_redacted`,
  `http::tests::redacted_url_keeps_host_and_path_only`.
- Persisted URL as a hint: `download::tests::restart_with_existing_part_refreshes_url_before_download`,
  `download::tests::refresh_retries_after_expired_url`,
  `download::tests::integrity_mismatch_refreshes_and_redownloads`.
- Bounded memory: `download::tests::streams_with_chunk_cap_regardless_of_server_framing`.
- Disk preflight both ways: `download::tests::disk_preflight_requires_two_copies_on_the_same_volume`,
  `download::tests::insufficient_space_is_persisted_as_paused_not_failed`.
- Resume correctness: `download::tests::resume_uses_range_and_if_range_and_appends`,
  `download::tests::server_ignored_range_restarts_from_zero`,
  `download::tests::mismatched_content_range_restarts_from_zero`,
  `download::tests::mismatched_etag_restarts_from_zero`,
  `download::tests::missing_stored_validator_on_resume_restarts_from_zero`,
  `download::tests::changed_validator_on_restart_refresh_discards_part`,
  `download::tests::missing_fresh_validator_on_restart_discards_part`,
  `download::tests::size_mismatch_fails_and_keeps_partial_file`,
  `download::tests::orphaned_part_cleanup_keeps_active_parts`.
- Redirects and scheme policy: `download::tests::redirect_chain_is_bounded_and_redacted`,
  `http::tests::https_and_loopback_http_are_allowed`,
  `http::tests::non_loopback_http_is_rejected`,
  `http::tests::redirects_reject_https_to_http_downgrade`.

Resume decision: resume is driven solely by exporter `download_jobs` and the staged `.part` file.
`sync_windows` records which enumeration windows completed; it is not consulted to decide whether
a download resumes.

### M5 - Core integration and local-folder end-to-end

Deliverables:

- Convert completed downloads into core `MeetingRecord`/`RecordingAsset` records through
  serde-compatible helpers; construct configs with serde/`Default`, not exhaustive literals.
- Set `MeetingRecord.meeting_id` to the raw Zoom meeting UUID and use a unique, deterministic
  staging folder per meeting; assert the resulting manifest `meeting_uuid` equals the raw UUID.
- Record discovery in the core ledger, upsert the destination, enqueue ready assets, and run the
  core queue with pause/resume/stop.
- Core manifest schema v1 output with dated paths, `index.json`, per-meeting JSON, SHA-256,
  completed status, and read-back verification.
- Local-folder destination through the uploader provider factory.
- Stable identity: account + meeting UUID + recording file ID + destination; the core asset
  fingerprint includes account ID, meeting UUID, recording file ID, and SHA-256; a versioned core
  asset ID on content change.
- Recovery from `verified` to `manifested` without reupload.
- Evidence-based "already manifested" detection from core ledger public state and the destination
  manifest/index; the exporter phase is a rebuildable cache.

Verification:

- Full synthetic run: mock Zoom enumeration -> streamed fixture -> local folder -> core upload ->
  remote read-back -> manifest/index -> rerun skips completed items.
- Delete `exporter.sqlite3` between runs and verify the rerun still skips already-manifested
  content, proving detection does not depend on the exporter phase column.
- Point the exporter at a destination that already contains a compatible manifest/index and
  verify already-present content is not re-uploaded.
- Test that the uploader core worktree is unchanged (`git status --short` clean) after the run.
- Test that failed items remain retryable and staging is retained.
- If the core lacks a direct `(destination_id, asset_id)` job lookup, request one additive public
  ledger method from the Product Manager; never query core tables directly.
- Milestone update sent to the Product Manager: local end-to-end working against fixtures.

Observed M5 evidence (mock/local; no real account, no cloud provider):

- `cargo test -p zoom-exporter-core -j 1 -- --test-threads=1` -> 120 passed, 0 failed.
- `cargo test -p zoom-exporter-agent -j 1 -- --test-threads=1` -> 2 passed, 0 failed.
- `cargo clippy -p zoom-exporter-core -p zoom-exporter-agent -- -D warnings` -> clean.
- Core pin: `a1c10c2b58ae86463a5712bd2cc4c6c43c334e0c`; uploader worktree `git status --short`
  clean after the local export test.
- Exact acceptance test names:
  - `assets::tests::core_asset_fingerprint_includes_account_id`
  - `sync::tests::local_folder_end_to_end_is_idempotent_and_manifest_uses_raw_zoom_uuid`
  - `sync::tests::deleted_exporter_database_reuses_destination_manifest`
  - `sync::tests::preexisting_destination_index_skips_upload`
  - `sync::tests::verified_core_job_is_recovered_without_redownload`
  - `sync::tests::failed_download_is_retryable_and_keeps_staging`
  - `sync::tests::orchestrator_records_redacted_events`
  - `sync::tests::uploader_worktree_is_clean_after_local_export`
  - `download::tests::download_401_uses_token_manager_generation_refresh`
  - `download::tests::restart_reuses_persisted_downloaded_phase_without_network`
- CI (three-OS Tauri build, clippy, and tests) remains pending until the uploader repository has a
  remote and `CORE_REPOSITORY` is configured.

### M6 - Google Drive MVP cloud destination

Deliverables:

- Google Drive provider through the uploader provider factory; config deserialized into
  `GoogleDriveConfig`.
- Destination `$secret` placeholders resolved only through the keychain adapter.
- Connection test via the core's temporary write/read/delete probe.
- Queue/manifest end-to-end against a fake cloud `DestinationProvider`, plus Google Drive
  factory/config tests.

Verification:

- Provider factory tests for local, Google Drive, and S3 config parsing; unknown kind rejection;
  secret placeholder resolution.
- Fake-cloud queue test verifies manifest publication and idempotent rerun.
- Real Google Drive smoke test is explicitly labelled pending credentials; the core provider is
  reused unchanged.

Implemented M6 evidence (mock/local; no real Google credentials):

- `zoom-exporter-agent::provider` resolves `$secret` placeholders with an injectable resolver and
  delegates destination construction to `zoom_uploader_agent::provider::destination_provider`. The
  core `GoogleDriveDestination` is reused unchanged; no upload, manifest, or ledger code is
  reimplemented.
- Google Drive config persists only placeholders:
  `zoom-cloud-exporter/google-drive/client-id`,
  `zoom-cloud-exporter/google-drive/client-secret`, and
  `zoom-cloud-exporter/google-drive/refresh-token`. These are distinct from the Zoom OAuth bundle
  at `zoom-cloud-exporter/zoom-oauth`.
- Credential isolation tests: `keychain::tests::zoom_and_drive_credentials_use_distinct_keychain_entries`
  and `keychain::tests::zoom_rotation_does_not_clobber_drive_credentials`. A Zoom rotation writes
  only the Zoom entry; a Drive refresh-token rotation writes only the Drive entry.
- Provider factory/config tests: `provider::tests::google_drive_config_uses_secret_placeholders_and_the_core_provider`,
  `provider::tests::local_and_s3_configs_still_parse_through_the_shared_factory`,
  `provider::tests::unknown_destination_kind_is_rejected`, and
  `provider::tests::missing_drive_secret_reports_the_reference_without_the_value`.
- Cloud acceptance tests: `sync::tests::google_drive_style_cloud_first_export_is_staging_only_and_rerun_is_idempotent`
  and `sync::tests::google_drive_style_cloud_preexisting_index_skips_network_and_upload`. The first
  proves the fake Drive-like provider receives the core manifest/index, a rerun after deleting
  `exporter.sqlite3` downloads and uploads nothing, and the staging-only probe supplies exactly
  file size + 64 MiB without consulting the destination volume. The second proves a compatible
  pre-existing `index.json` is reconciled with zero network calls, downloads, uploads, or manifest
  rewrites.
- Observed wrapper results: `cargo test -p zoom-exporter-core -j 1 -- --test-threads=1` -> 122
  passed; `cargo test -p zoom-exporter-agent -j 1 -- --test-threads=1` -> 8 passed;
  `cargo clippy -p zoom-exporter-core -p zoom-exporter-agent --all-targets -- -D warnings` ->
  clean; scoped `cargo fmt ... -- --check` -> clean.
- Core pin remains `a1c10c2b58ae86463a5712bd2cc4c6c43c334e0c`; the uploader worktree is clean
  after the export test. No core change was needed.
- `sync_windows` decision: completed enumeration windows are bookkeeping only and are always
  re-enumerated. Enumeration is inexpensive relative to downloads, new or late-completing
  recordings must still be discovered, and cached windows can go stale after a database delete or
  retention change. Duplicate work is prevented by core-ledger and destination manifest/index
  evidence, not by skipping enumeration windows.
- Real Google Drive smoke test remains pending credentials. The core `test_connection` probe is
  wired through the provider factory but is not exercised locally; the factory tests make no
  network calls.

### M7 - Desktop shell, UI, and CLI

Deliverables:

- Tauri v2 shell with thin commands for status, connect/reconnect/disconnect, enumerate, start
  sync, pause/resume/cancel, destination test, run status, and cleanup.
- Static UI for connection, date range/filters, review, destination setup, progress, redacted logs,
  results, retry, and open-folder actions.
- Headless CLI commands: `connect`, `status`, `enumerate`, `sync`, `test-destination`, `logout`,
  `cleanup`.
- Config JSON with no tokens; keychain references only.

Verification:

- Headless CLI tests against mocks and synthetic fixtures.
- Local headless `cargo check`/`cargo test` only; no local Tauri build.
- Desktop shell build is proven only by CI.

Implementation notes (M7):

- `zoom-exporter-agent` exposes a headless `ExporterService` and CLI dispatch shared by the binary
  and the Tauri shell. The binary supports `--config` and `ZOOM_CLOUD_EXPORTER_CONFIG`; the CLI
  uses the same `ExporterService` as the UI.
- `ExporterService::sync` calls `local_destination_root(&destination)` before constructing
  `SyncEngine`, so a same-volume local destination receives the doubled disk preflight requirement.
- Startup cleanup and the explicit `cleanup` command use `cleanup_orphaned_parts` with the exporter
  database's active `.part` paths. Manifested final staging is removed only when no non-manifested
  job still references it; failed, downloaded, core-queued, and active staging is retained.
- The Tauri crate contains only command adapters and managed pause/cancel state. Startup cleanup is
  spawned in the background, and the shell never constructs a provider, ledger, downloader, or
  database directly.
- `status` and `run_status` expose keychain reference names and presence flags only. The UI receives
  no token values, refresh tokens, client secrets, or signed download URLs.
- Google Drive errors include the out-of-band refresh-token setup instructions, and the README
  repeats the manual step and the exact keychain references.

M7 acceptance test names (headless, wrapper-run):

- `cli::tests::cli_sync_requires_two_copies_for_a_same_volume_local_destination` - drives the CLI
  dispatch, not just the engine, and asserts the doubled preflight requirement.
- `cli::tests::cli_status_runs_startup_cleanup_without_deleting_active_parts` - startup cleanup
  retains an active `.part` and removes an orphan.
- `cli::tests::cli_cleanup_removes_orphaned_parts_and_manifested_staging_only` - explicit cleanup
  removes only the expected orphan and manifested staging.
- `cli::tests::cli_status_prints_references_not_secret_values` - status output contains reference
  names and presence flags, never secret values.
- `cli::tests::cli_test_destination_reports_local_success_without_credentials` and
  `cli::tests::cli_drive_missing_refresh_token_names_the_reference_and_manual_setup` - local
  zero-credential path and Drive manual setup diagnostics.
- `service::tests::cleanup_keeps_active_parts_and_removes_only_manifested_staging`,
  `service::tests::status_uses_references_and_never_token_values`, and
  `service::tests::drive_missing_refresh_token_error_explains_manual_setup` - service-level
  equivalents used by the shell.
- `control::tests::pause_resume_and_cancel_flags_are_visible_to_the_engine` - pause/resume/cancel
  state used by the UI commands.

### M8 - Documentation, CI proof, and acceptance handoff

Deliverables:

- README with install, Zoom Marketplace public-client setup, loopback redirect registration, scopes,
  keychain behavior, local-folder and Google Drive configuration, CLI run modes, troubleshooting,
  low-RAM development rules, and CI section.
- Three-OS GitHub Actions workflow: fmt, clippy `-D warnings`, headless tests, static UI copy, and
  non-publishing Tauri debug build. The workflow fails loudly with a clear message naming
  `CORE_REPOSITORY`, the pinned commit, and the expected sibling path when the uploader checkout is
  missing.
- Pinned uploader core checkout and documented path-to-Git/registry migration.
- README CI section documents the manual enablement steps for the sibling uploader checkout.
- Test evidence: commands, test names, wrapper results, CI run URL, and explicit CI-only/real-account
  caveats.
- Acceptance evidence: `docs/ACCEPTANCE-EVIDENCE.md` with the exact commands/exit status, per-crate
  test counts and names, PM-condition/binding-addition mapping, worktree commits, and CI status.

Verification:

- All headless tests green through the wrapper.
- CI workflow present and, once the uploader remote exists, green on Ubuntu, macOS, and Windows.
- Completion summary sent to the Product Manager with exact verified/unverified claims; wait for
  confirmation.

## Acceptance mapping to the Product Manager's conditions

| PM condition | Implementation | Evidence |
|---|---|---|
| 1. Authenticated-user enumeration with explicit pagination and 429 backoff | `/users/me/recordings`, monthly windows, `next_page_token`, rate-limit parser/backoff, persisted reset state | Mock API tests for pagination, one-use tokens, 429 headers, daily-limit pause, 401 refresh; real-account pagination explicitly pending credentials |
| 2. OAuth Authorization Code + PKCE, loopback redirect, rotating refresh token, keychain only | Public client ID, S256 verifier/challenge, random state, `127.0.0.1:0/callback`, no client secret, single-flight refresh, keychain write before use | OAuth/PKCE tests, keychain mock, request-shape tests, redaction tests |
| 3. Streaming downloads, no whole-file RAM | Fixed 256 KiB chunks to `.part`, incremental SHA-256, disk preflight, core queue streams from disk | Bounded-memory/chunk test, resume/disk tests; local wrapper results |
| 4. Core reuse without edits/fork; exporter-specific state isolated | Path dependencies; core ledger/queue/manifest/providers reused; exporter SQLite sidecar; no core table changes | Core worktree clean check; exporter DB tests; architecture contract section |
| 5. Separate app sharing the core | Separate Tauri shell and headless engine; core path dependency | Workspace layout and CI |
| 6. Local folder first, then one cloud destination | Local-folder synthetic end-to-end; Google Drive provider/factory and fake-cloud queue test | Local E2E test output; Google Drive config/factory test; real Drive smoke pending credentials |
| 7. Headless tests through wrapper, README, three-OS workflow; desktop CI-only | `lowram-build.sh` commands; README CI section; three-OS workflow; no local Tauri | Wrapper outputs, README, workflow file, CI run URL |
| 8. No deletion, account-level export, or transcoding | No delete calls; `/users/me`; bytes copied unchanged | Code review and tests; non-goals documented |

## Binding additions from the PM sign-off

| Addition | Implementation | Evidence |
|---|---|---|
| 1. Core asset fingerprint includes `account_id` | Account ID is part of the core asset ID and fingerprint alongside meeting UUID, recording file ID, and SHA-256 | Unit test asserts the fingerprint changes with account ID and is stable otherwise |
| 2. `MeetingRecord.meeting_id` is the raw Zoom UUID; folder unique and deterministic | M5 mapping sets the raw UUID and uses a sanitized topic plus stable UUID-derived suffix | Manifest assertion that `meeting_uuid` equals the raw UUID; folder collision test |
| 3. Already-manifested detection is evidence-based | Core ledger public state and destination manifest/index are the authority; exporter phase is a rebuildable cache | Delete `exporter.sqlite3` rerun test; pre-existing destination manifest test |
| 4. Local-folder disk preflight is 2x + 64 MiB on the same volume | Preflight chooses 2x + 64 MiB for shared-volume local-folder, file size + 64 MiB otherwise; pause, do not fail | Disk-preflight tests for both cases and pause behavior |
| 5. `Accept-Encoding: identity`; cap independent of TCP framing | Reader enforces 256 KiB on its own framing; downloads send identity encoding | Bounded-memory test with server TCP segments larger than the cap |
| 6. Refresh rotation is fail-closed and persisted as one bundle | Rotated access token, refresh token, expiry, and scope written as one keychain JSON value before use | Single-bundle persistence test; keychain-failure test; no partial-state path |
| 7. "All available" shows the effective window and never silently truncates | UI/review model displays exact start/end; empty results are "no recordings in this range" | UI/review-model test; empty-range test |
| 8. Per-item 403/404 records Zoom file ID and reason for retry | Persist file ID and redacted reason in the exporter DB; expose targeted retry | Per-item failure tests and retry-by-file-ID test |
| 9. Direct core job lookup by `(destination_id, asset_id)` if needed | No additive method needed: the public ledger's `verified_jobs(destination_id, limit)` plus the destination manifest/index and exporter sidecar cover evidence-based duplicate detection. No core tables or core SQL are touched. | M5 review and recovery/idempotency tests; no core change requested |
| 10. CI sibling checkout fails loudly; README documents manual enablement | `CORE_REPOSITORY` variable and pinned `a1c10c2`; explicit missing-checkout error; README CI steps | Workflow check and README CI section |

## Evidence plan

For each milestone, retain:

- The exact wrapper command and exit status.
- Test names and counts, not just "tests pass".
- A note on whether the result came from a mock, a local fixture, CI, or a real account.
- For CI, the workflow run URL and OS matrix result.
- For the core dependency, the exact commit and a clean `git status --short` in the uploader
  workspace.

Do not claim a pass that has not been observed. In particular:

- Local Tauri/GTK/WebKit builds are not evidence; CI is.
- Mock pagination is not proof against a real Zoom account; it is proof of the client behavior.
- A Google Drive factory test is not a real Drive upload; a real smoke test needs credentials.

## Open items and dependencies

1. **Marketplace app**: dedicated app owned by the user; enable Public Client OAuth; register
   `http://127.0.0.1/callback`; grant `user:read:user`,
   `cloud_recording:read:list_user_recordings`, and
   `cloud_recording:read:list_recording_files`. Credentials via the secret form only; mocks until
   then. If the app is classic, use `user:read` and `recording:read` and document the difference.
2. **Uploader repository remote**: no remote exists yet. Local path dependency works; CI needs a
   sibling checkout of the uploader repository at the pinned commit. The workflow will use a
   repository variable (for example `CORE_REPOSITORY`), fail loudly when it is missing, and the
   README CI section documents the manual enablement steps.
3. **Real-account pagination and Google Drive smoke**: require credentials; schedule after the
   mock-based acceptance run. Real-account pagination over more than one page is required before
   public release, not for the Stage-1 gate. Do not ask for credentials in chat.
4. **Date range default**: the app defaults to the last 12 months; the user can choose an earlier
   start date for "everything". The exact Zoom retention window is not guessed.
5. **Core topic metadata**: the core queue derives manifest topic text from the meeting folder name.
   The exporter uses a readable, sanitized folder name with a unique suffix where needed; optional
   end-time/duration enrichment can use core merge helpers without schema changes.
6. **Core job lookup**: no additive method is currently needed. `verified_jobs(destination_id,
   limit)` plus destination manifest/index evidence and the exporter sidecar cover M5 duplicate
   detection and verified-to-manifested recovery. Revisit only if the UI later needs per-asset
   upload-job status; never reach into core tables or add exporter tables to the core database.

## Definition of done

The MVP is done when:

- The Product Manager has signed off this scope.
- OAuth/PKCE, keychain token storage, refresh rotation, and identity work against mocks.
- Authenticated-user enumeration handles month windows, pagination, one-use tokens, 429/backoff,
  and per-item failures against mocks.
- Streaming downloads are bounded, resumable, integrity-checked, and disk-preflighted.
- The core asset fingerprint includes `account_id`, and `MeetingRecord.meeting_id` is the raw Zoom
  meeting UUID with a unique, deterministic meeting folder.
- Local-folder export is proven end-to-end with synthetic files and is idempotent on rerun.
- Rerunning after deleting `exporter.sqlite3` still skips already-manifested content, proving
  evidence-based detection; a pre-existing destination manifest is reconciled without re-upload.
- Local-folder disk preflight requires 2x file size + 64 MiB on the shared volume and pauses
  rather than fails when space is insufficient.
- Rotated OAuth bundles are persisted as one keychain JSON value before use.
- The review UI shows the effective window, and an empty range is an explicit "no recordings in
  this range" state.
- Per-item 403/404 failures persist the Zoom recording file ID and reason and are individually
  retryable.
- Google Drive is integrated through the shared provider and the cloud contract is tested; a real
  Drive smoke test is completed when credentials are available.
- The core ledger and manifest schema v1 are reused without core edits; exporter-specific state is
  isolated.
- README, architecture, MVP plan, and CI workflow are present; the workflow fails loudly when the
  sibling uploader checkout is missing, and the README documents manual enablement; headless tests
  pass through the wrapper; the desktop build is proven in CI only.
- The completion summary is sent to the Product Manager and its confirmation is received.
