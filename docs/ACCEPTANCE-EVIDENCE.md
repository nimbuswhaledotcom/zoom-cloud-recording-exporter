# Acceptance Evidence - Zoom Cloud Recording Exporter

Status: **M8 documentation/CI handoff, prepared 2026-12-06.** This file records only evidence that
was actually observed. It does not claim a real Zoom account, real Google Drive account, or CI run
until those runs exist.

## Verification environment

All headless commands were run on the shared low-RAM host through the plain wrapper, one command at
a time, with no environment overrides:

```bash
export PATH=/home/dreamtcs/happy/workspaces/zoom-local-recording-uploader/local-uploader-build/.context/rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin:$PATH
export CARGO_HOME=/home/dreamtcs/happy/workspaces/zoom-local-recording-uploader/local-uploader-build/.context/cargo
export RUSTUP_HOME=/home/dreamtcs/happy/workspaces/zoom-local-recording-uploader/local-uploader-build/.context/rustup
```

No `LOWRAM_*` override was used. No local Tauri build was run.

## Exact commands and observed exit status

| Command | Exit | Observed result |
|---|---:|---|
| `/home/dreamtcs/happy/Bots/chief_of_staff/bin/lowram-build.sh cargo fmt -p zoom-exporter-core -p zoom-exporter-agent -p zoom-cloud-exporter -- --check` | 0 | No formatting differences. |
| `/home/dreamtcs/happy/Bots/chief_of_staff/bin/lowram-build.sh cargo clippy -p zoom-exporter-core -p zoom-exporter-agent --all-targets -j 1 -- -D warnings` | 0 | `Finished dev profile`; no warnings. |
| `/home/dreamtcs/happy/Bots/chief_of_staff/bin/lowram-build.sh cargo test -p zoom-exporter-core -j 1 -- --test-threads=1` | 0 | `131 passed; 0 failed; 0 ignored`; doc-tests 0. |
| `/home/dreamtcs/happy/Bots/chief_of_staff/bin/lowram-build.sh cargo test -p zoom-exporter-agent -j 1 -- --test-threads=1` | 0 | `34 passed; 0 failed; 0 ignored`; bin/doc-tests 0. |
| `git diff --check` | 0 | No whitespace errors. |
| `git status --short` in the exporter worktree | 0 | Empty immediately after commit `055ddd1`, before this evidence file was created; final status is reported in the completion summary. |
| `git status --short` in the uploader worktree | 0 | Empty at `a1c10c2b58ae86463a5712bd2cc4c6c43c334e0c`. |

The full test inventory observed in those runs is listed below.

## Additional M8 static checks observed locally

These are local checks of the workflow definition and the static UI copy, not a CI run:

| Check | Result |
|---|---|
| Parse `.github/workflows/ci.yml` as YAML | Pass; jobs/matrix parse, matrix is `ubuntu-22.04`, `macos-latest`, `windows-latest`. |
| Run the workflow's static UI copy check locally (`cp index.html dist/index.html`, `cp -R src dist/src`, `diff`, and both `grep` assertions) | Pass. |
| Simulate the workflow's uploader checkout verification against the sibling path | Pass; it printed the repository variable, pinned commit, expected path, and clean worktree. |
| `git -C <uploader> remote -v` | No output; the uploader repository has no remote, so no CI run exists yet. |

Re-checked after the pin-bump edit: the workflow YAML parsed, the matrix was unchanged, and
`CORE_COMMIT` was `719979f1c194125d219831891c1aca8184f9f6f5`.

## Final verification before handoff

After the M8 documentation and CI changes were committed, all four headless commands were re-run
sequentially at exporter HEAD `830b9c7b0b690a0b821cb3975bd97dd180290851` through the plain wrapper,
with no environment overrides:

- scoped `cargo fmt ... -- --check`: exit 0.
- `cargo clippy -p zoom-exporter-core -p zoom-exporter-agent --all-targets -j 1 -- -D warnings`:
  exit 0, no warnings.
- `cargo test -p zoom-exporter-core -j 1 -- --test-threads=1`: 131 passed, 0 failed, 0 ignored.
- `cargo test -p zoom-exporter-agent -j 1 -- --test-threads=1`: 34 passed, 0 failed, 0 ignored.

`git diff --check` exited 0, and both worktrees were clean; the uploader remained at
`a1c10c2b58ae86463a5712bd2cc4c6c43c334e0c`. The handoff commit after this record changes only this
evidence file. M8 changed `.github/workflows/ci.yml`, `README.md`, `docs/MVP-PLAN.md`, and this file;
no Rust source changed.

## Pin-bump verification (uploader core `719979f`)

After the uploader core was fast-forwarded to `719979f1c194125d219831891c1aca8184f9f6f5` and the
exporter pin was changed, all four headless commands were re-run through the plain wrapper, with no
environment overrides, one command at a time, and with `--locked` on clippy and both test suites:

- scoped `cargo fmt -p zoom-exporter-core -p zoom-exporter-agent -p zoom-cloud-exporter -- --check`:
  exit 0.
- `cargo clippy -p zoom-exporter-core -p zoom-exporter-agent --all-targets -j 1 --locked -- -D
  warnings`: exit 0, no warnings.
- `cargo test -p zoom-exporter-core -j 1 --locked -- --test-threads=1`: 131 passed, 0 failed,
  0 ignored; `sync::tests::uploader_worktree_is_clean_after_local_export ... ok` (ran, not skipped).
- `cargo test -p zoom-exporter-agent -j 1 --locked -- --test-threads=1`: 34 passed, 0 failed,
  0 ignored.

`git -C <uploader> status --short` was empty at `719979f1c194125d219831891c1aca8184f9f6f5`, and
`git diff --check` exited 0. These results were observed on the exact tree committed as the
pin-bump commit; the pin-bump commit SHA is reported in the completion summary.

## Test inventory: `zoom-exporter-core` (131 passed)

```text
api::tests::daily_limit_pauses_instead_of_sleeping
api::tests::default_api_url_is_https
api::tests::empty_recordings_page_is_successful
api::tests::identity_request_uses_bearer_and_parses_fields
api::tests::lists_recordings_with_pagination_and_one_use_tokens
api::tests::malformed_recording_file_is_an_error
api::tests::malformed_recordings_response_is_an_error
api::tests::meeting_uuid_double_encoding_is_used_for_slash_uuids
api::tests::meeting_uuid_encoding_handles_normal_and_slash_uuids
api::tests::proactive_rate_limit_wait_is_short_and_then_retries
api::tests::production_constructors_use_the_shared_client_policy
api::tests::retries_a_short_429_response
api::tests::rotated_api_url_after_refresh_is_used_for_the_retry
api::tests::second_unauthorized_response_requires_reauthorization
api::tests::server_error_is_retried_with_backoff
api::tests::unauthorized_response_refreshes_once_and_retries
assets::tests::asset_identity_is_stable_and_account_aware
assets::tests::classifies_known_zoom_file_types
assets::tests::core_asset_fingerprint_includes_account_id
assets::tests::meeting_folder_is_deterministic_and_collision_free
assets::tests::staging_extension_matches_the_asset_name_when_extension_is_missing
assets::tests::staging_paths_are_inside_the_meeting_folder
db::tests::download_jobs_round_trip_and_preserve_completed_fields
db::tests::failed_download_increments_attempts_and_retains_part
db::tests::file_backed_database_never_stores_signed_download_urls
db::tests::file_backed_database_uses_wal_and_owner_only_permissions
db::tests::migrates_and_round_trips_identity
db::tests::migrates_v1_database_to_current
db::tests::persists_meeting_and_failed_file
db::tests::records_sync_run_and_windows
db::tests::rejects_a_newer_schema_version
db::tests::round_trips_rate_limit_state
db::tests::run_events_are_bounded_and_newest_first
db::tests::updates_an_existing_account
download::tests::changed_validator_on_restart_refresh_discards_part
download::tests::completed_download_reports_response_validators_for_persistence
download::tests::disk_preflight_requires_two_copies_on_the_same_volume
download::tests::download_401_uses_token_manager_generation_refresh
download::tests::download_request_debug_redacts_signed_url_and_token
download::tests::existing_final_file_is_replaced_after_verified_download
download::tests::expired_url_is_reported_without_the_url
download::tests::insufficient_space_is_persisted_as_paused_not_failed
download::tests::integrity_mismatch_refreshes_and_redownloads
download::tests::mismatched_content_range_restarts_from_zero
download::tests::mismatched_etag_restarts_from_zero
download::tests::missing_fresh_validator_keeps_part_and_resumes
download::tests::missing_stored_validator_on_resume_restarts_from_zero
download::tests::orphaned_part_cleanup_keeps_active_parts
download::tests::redirect_chain_is_bounded_and_redacted
download::tests::refresh_retries_after_expired_url
download::tests::restart_reuses_persisted_downloaded_phase_without_network
download::tests::restart_with_existing_part_refreshes_url_before_download
download::tests::resume_uses_range_and_if_range_and_appends
download::tests::server_ignored_range_restarts_from_zero
download::tests::size_mismatch_fails_and_keeps_partial_file
download::tests::streams_with_chunk_cap_regardless_of_server_framing
download::tests::transport_error_is_redacted
download::tests::unauthorized_download_refreshes_url_and_retries
enumeration::tests::daily_limit_pauses_enumeration_with_effective_window
enumeration::tests::empty_range_is_explicit_not_an_error
enumeration::tests::enumerates_multiple_pages_with_one_use_tokens
enumeration::tests::enumeration_401_refreshes_and_continues
enumeration::tests::invalid_window_is_split_and_retried
enumeration::tests::malformed_meeting_detail_is_isolated
enumeration::tests::meeting_detail_403_is_isolated_and_persisted
enumeration::tests::meeting_detail_404_is_isolated_and_persisted
enumeration::tests::month_windows_are_used_for_a_multi_month_range
http::tests::https_and_loopback_http_are_allowed
http::tests::non_loopback_http_is_rejected
http::tests::production_clients_build
http::tests::redacted_url_keeps_host_and_path_only
http::tests::redirects_reject_https_to_http_downgrade
identity::tests::falls_back_to_first_and_last_name
identity::tests::parses_identity_fields
identity::tests::rejects_missing_account_id
identity::tests::rejects_missing_id
model::tests::classifies_completed_file_as_ready
model::tests::classifies_unavailable_file_as_skipped
model::tests::last_months_ends_today
model::tests::month_windows_cover_a_single_day
model::tests::month_windows_split_calendar_months
model::tests::rejects_inverted_range
model::tests::single_day_cannot_split
model::tests::split_produces_two_non_empty_windows
oauth::tests::authorize_flow_opens_browser_and_exchanges_code
oauth::tests::authorize_url_contains_pkce_and_no_secret
oauth::tests::browser_open_failure_is_reported
oauth::tests::callback_accepts_matching_state_and_code
oauth::tests::callback_html_escapes_apostrophes
oauth::tests::callback_ignores_an_empty_connection_then_accepts_the_code
oauth::tests::callback_ignores_unrelated_paths
oauth::tests::callback_rejects_authorization_error
oauth::tests::callback_rejects_duplicate_parameters
oauth::tests::callback_rejects_missing_parameters
oauth::tests::callback_rejects_state_mismatch
oauth::tests::callback_times_out_without_a_request
oauth::tests::concurrent_refresh_is_single_flight
oauth::tests::exchange_rejects_malformed_token_response
oauth::tests::exchange_rejects_non_https_api_url
oauth::tests::exchange_sends_public_client_form_without_secret_or_auth_header
oauth::tests::identity_fetch_uses_bearer_and_parses_non_secret_fields
oauth::tests::pkce_matches_rfc7636_vector
oauth::tests::pkce_verifier_has_expected_shape_and_is_random
oauth::tests::production_oauth_flow_uses_the_shared_client_policy
oauth::tests::refresh_fails_closed_when_keychain_write_fails
oauth::tests::refresh_invalid_grant_requires_reauthorization
oauth::tests::refresh_rotates_and_persists_one_bundle
oauth::tests::run_with_retry_gives_up_after_second_unauthorized
oauth::tests::run_with_retry_refreshes_once_after_unauthorized
oauth::tests::stale_generation_does_not_double_refresh
oauth::tests::state_is_random_and_url_safe
oauth::tests::token_bundle_json_has_no_client_secret
oauth::tests::token_debug_output_redacts_secrets
rate_limit::tests::exponential_backoff_is_capped
rate_limit::tests::parses_http_date_retry_after
rate_limit::tests::parses_numeric_retry_after
rate_limit::tests::parses_rate_limit_headers
rate_limit::tests::proactive_wait_only_for_a_near_reset
rate_limit::tests::unparseable_reset_is_ignored
sync::tests::deleted_exporter_database_reuses_destination_manifest
sync::tests::failed_download_is_retryable_and_keeps_staging
sync::tests::google_drive_style_cloud_first_export_is_staging_only_and_rerun_is_idempotent
sync::tests::google_drive_style_cloud_preexisting_index_skips_network_and_upload
sync::tests::interrupted_part_resumes_with_range_and_saved_validators
sync::tests::local_folder_end_to_end_is_idempotent_and_manifest_uses_raw_zoom_uuid
sync::tests::orchestrator_records_redacted_events
sync::tests::pause_during_download_phase_waits_and_resumes
sync::tests::preexisting_destination_index_skips_upload
sync::tests::uploader_worktree_is_clean_after_local_export
sync::tests::verified_core_job_is_recovered_without_redownload
tests::version_is_present
```

## Test inventory: `zoom-exporter-agent` (34 passed)

```text
cli::tests::cli_cleanup_removes_orphaned_parts_and_manifested_staging_only
cli::tests::cli_drive_missing_refresh_token_names_the_reference_and_manual_setup
cli::tests::cli_status_prints_references_not_secret_values
cli::tests::cli_status_runs_startup_cleanup_without_deleting_active_parts
cli::tests::cli_sync_requires_two_copies_for_a_same_volume_local_destination
cli::tests::cli_test_destination_reports_local_success_without_credentials
cli::tests::cli_usage_is_explicit_when_no_command_is_given
cli::tests::local_destination_helper_builds_a_local_config
cli::tests::parse_range_requires_both_bounds_or_neither
config::tests::config_round_trips_without_secret_values
config::tests::default_config_creates_the_zero_credential_local_destination
config::tests::rejects_an_active_destination_that_is_not_defined
config::tests::rejects_duplicate_destination_ids
config::tests::rejects_plaintext_credentials_and_saves_with_owner_only_mode
control::tests::pause_resume_and_cancel_flags_are_visible_to_the_engine
keychain::tests::default_reference_is_stable
keychain::tests::zoom_and_drive_credentials_use_distinct_keychain_entries
keychain::tests::zoom_rotation_does_not_clobber_drive_credentials
provider::tests::google_drive_config_uses_secret_placeholders_and_the_core_provider
provider::tests::local_and_s3_configs_still_parse_through_the_shared_factory
provider::tests::missing_drive_secret_reports_the_reference_without_the_value
provider::tests::unknown_destination_kind_is_rejected
service::tests::cleanup_keeps_active_parts_and_removes_only_manifested_staging
service::tests::connect_stores_one_bundle_and_records_the_non_secret_identity
service::tests::date_range_parser_rejects_invalid_and_reversed_ranges
service::tests::default_date_range_is_twelve_months
service::tests::drive_missing_refresh_token_error_explains_manual_setup
service::tests::local_destination_test_connection_is_zero_credential
service::tests::logout_removes_only_the_zoom_bundle
service::tests::partial_enumeration_keeps_staging_and_reports_item_failures
service::tests::saved_destination_is_visible_to_config_status_and_test_destination
service::tests::status_reports_reauth_required_when_identity_exists_without_tokens
service::tests::status_uses_references_and_never_token_values
tests::version_is_present
```

## PM condition mapping

Legend: **mock** = in-process HTTP server or mock keychain; **fixture** = temp-dir/local-folder
fixture; **fake cloud** = fake core destination provider; **unit** = pure unit test; **code** =
inspection of code or workflow; **CI** = workflow definition only, not yet run; **real** = live
account/service, not yet run.

| PM condition | Evidence | Kind |
|---|---|---|
| 1. Authenticated-user enumeration with explicit pagination and 429 backoff | `enumeration::tests::enumerates_multiple_pages_with_one_use_tokens`, `api::tests::lists_recordings_with_pagination_and_one_use_tokens`, `api::tests::retries_a_short_429_response`, `enumeration::tests::daily_limit_pauses_enumeration_with_effective_window`, `enumeration::tests::month_windows_are_used_for_a_multi_month_range`, `enumeration::tests::empty_range_is_explicit_not_an_error`, `api::tests::identity_request_uses_bearer_and_parses_fields`; `/users/me` and monthly windows in `crates/zoom-exporter-core/src/api.rs`, `crates/zoom-exporter-core/src/enumeration.rs` | mock |
| 2. OAuth Authorization Code + PKCE, loopback redirect, rotating refresh token, keychain only | `oauth::tests::pkce_matches_rfc7636_vector`, `oauth::tests::authorize_url_contains_pkce_and_no_secret`, `oauth::tests::callback_accepts_matching_state_and_code`, `oauth::tests::callback_rejects_state_mismatch`, `oauth::tests::callback_ignores_an_empty_connection_then_accepts_the_code`, `oauth::tests::callback_html_escapes_apostrophes`, `oauth::tests::exchange_sends_public_client_form_without_secret_or_auth_header`, `oauth::tests::refresh_rotates_and_persists_one_bundle`, `oauth::tests::refresh_fails_closed_when_keychain_write_fails`, `oauth::tests::concurrent_refresh_is_single_flight`, `oauth::tests::stale_generation_does_not_double_refresh`, `oauth::tests::token_debug_output_redacts_secrets`, `oauth::tests::token_bundle_json_has_no_client_secret`, `keychain::tests::zoom_and_drive_credentials_use_distinct_keychain_entries`, `keychain::tests::zoom_rotation_does_not_clobber_drive_credentials`, `service::tests::connect_stores_one_bundle_and_records_the_non_secret_identity`; loopback listener and PKCE in `crates/zoom-exporter-core/src/oauth.rs` | mock + unit |
| 3. Streaming downloads, no whole-file RAM | `download::tests::streams_with_chunk_cap_regardless_of_server_framing`, `download::tests::resume_uses_range_and_if_range_and_appends`, `download::tests::server_ignored_range_restarts_from_zero`, `download::tests::mismatched_content_range_restarts_from_zero`, `download::tests::mismatched_etag_restarts_from_zero`, `download::tests::missing_stored_validator_on_resume_restarts_from_zero`, `download::tests::changed_validator_on_restart_refresh_discards_part`, `download::tests::missing_fresh_validator_keeps_part_and_resumes`, `download::tests::size_mismatch_fails_and_keeps_partial_file`, `download::tests::disk_preflight_requires_two_copies_on_the_same_volume`, `download::tests::insufficient_space_is_persisted_as_paused_not_failed`, `sync::tests::interrupted_part_resumes_with_range_and_saved_validators`, `download::tests::orphaned_part_cleanup_keeps_active_parts` | mock + fixture |
| 4. Core reuse without edits/fork; exporter-specific state isolated | `sync::tests::uploader_worktree_is_clean_after_local_export`, `db::tests::migrates_and_round_trips_identity`, `db::tests::rejects_a_newer_schema_version`, `db::tests::download_jobs_round_trip_and_preserve_completed_fields`, `db::tests::failed_download_increments_attempts_and_retains_part`, `db::tests::records_sync_run_and_windows`, `db::tests::round_trips_rate_limit_state`, `db::tests::run_events_are_bounded_and_newest_first`; path dependencies in `Cargo.toml`; uploader worktree clean at `719979f1c194125d219831891c1aca8184f9f6f5` | fixture + code |
| 5. Separate app sharing the core | Workspace members/default-members and Tauri shell in `Cargo.toml`, `crates/zoom-cloud-exporter/`, `index.html`, `src/`; non-publishing Tauri build in `.github/workflows/ci.yml` | code + CI |
| 6. Local folder first, then one cloud destination | `sync::tests::local_folder_end_to_end_is_idempotent_and_manifest_uses_raw_zoom_uuid`, `sync::tests::google_drive_style_cloud_first_export_is_staging_only_and_rerun_is_idempotent`, `sync::tests::google_drive_style_cloud_preexisting_index_skips_network_and_upload`, `provider::tests::google_drive_config_uses_secret_placeholders_and_the_core_provider`, `provider::tests::local_and_s3_configs_still_parse_through_the_shared_factory`, `provider::tests::unknown_destination_kind_is_rejected`, `provider::tests::missing_drive_secret_reports_the_reference_without_the_value`, `cli::tests::cli_test_destination_reports_local_success_without_credentials`, `cli::tests::cli_drive_missing_refresh_token_names_the_reference_and_manual_setup`; real Drive smoke not yet run | fixture + fake cloud + unit; real unverified |
| 7. Headless tests through wrapper, README, three-OS workflow; desktop CI-only | Commands and results above; README sections "Installation", "Local development on low-memory hosts", "CI enablement"; `.github/workflows/ci.yml` matrix Ubuntu 22.04/macOS/Windows with fmt, clippy, headless tests, static UI copy check, and non-publishing Tauri debug build; no local Tauri build | local headless + code + CI |
| 8. No deletion, account-level export, or transcoding | No DELETE call in the Zoom API client; `/users/me` authenticated-user path; downloads copy bytes unchanged; no transcoding path. Tests: `api::tests::identity_request_uses_bearer_and_parses_fields`, `enumeration::tests::enumerates_multiple_pages_with_one_use_tokens`, `sync::tests::local_folder_end_to_end_is_idempotent_and_manifest_uses_raw_zoom_uuid` | code + mock/fixture |

## Binding addition mapping

| Addition | Evidence | Kind |
|---|---|---|
| 1. Core asset fingerprint includes `account_id` | `assets::tests::core_asset_fingerprint_includes_account_id` | unit |
| 2. `MeetingRecord.meeting_id` is the raw Zoom UUID; folder unique and deterministic | `sync::tests::local_folder_end_to_end_is_idempotent_and_manifest_uses_raw_zoom_uuid`, `assets::tests::meeting_folder_is_deterministic_and_collision_free` | fixture + unit |
| 3. Already-manifested detection is evidence-based | `sync::tests::deleted_exporter_database_reuses_destination_manifest`, `sync::tests::preexisting_destination_index_skips_upload`, `sync::tests::verified_core_job_is_recovered_without_redownload` | fixture + fake cloud |
| 4. Local-folder disk preflight is 2x + 64 MiB on the same volume | `download::tests::disk_preflight_requires_two_copies_on_the_same_volume`, `download::tests::insufficient_space_is_persisted_as_paused_not_failed`, `cli::tests::cli_sync_requires_two_copies_for_a_same_volume_local_destination` | unit + fixture + CLI |
| 5. `Accept-Encoding: identity`; cap independent of TCP framing | `download::tests::streams_with_chunk_cap_regardless_of_server_framing` asserts the identity header and the 256 KiB reader cap with larger server segments | mock |
| 6. Refresh rotation is fail-closed and persisted as one bundle | `oauth::tests::refresh_rotates_and_persists_one_bundle`, `oauth::tests::refresh_fails_closed_when_keychain_write_fails`, `oauth::tests::concurrent_refresh_is_single_flight`, `oauth::tests::stale_generation_does_not_double_refresh` | mock + unit |
| 7. "All available" shows the effective window and never silently truncates | `enumeration::tests::month_windows_are_used_for_a_multi_month_range`, `enumeration::tests::empty_range_is_explicit_not_an_error`, `enumeration::tests::invalid_window_is_split_and_retried`, `enumeration::tests::daily_limit_pauses_enumeration_with_effective_window`; static UI copy check verifies `effective_windows` and `No recordings in this range` in `src/main.js` | mock + code |
| 8. Per-item 403/404 records Zoom file ID and reason for retry | `enumeration::tests::meeting_detail_403_is_isolated_and_persisted`, `enumeration::tests::meeting_detail_404_is_isolated_and_persisted`, `enumeration::tests::malformed_meeting_detail_is_isolated`, `sync::tests::failed_download_is_retryable_and_keeps_staging` | mock + fixture |
| 9. Direct core job lookup by `(destination_id, asset_id)` if needed | No core change: `sync::tests::verified_core_job_is_recovered_without_redownload` and `sync::tests::deleted_exporter_database_reuses_destination_manifest` prove the public ledger/manifest evidence path; no core tables or core SQL touched | fixture + code |
| 10. CI sibling checkout fails loudly; README documents manual enablement | `.github/workflows/ci.yml` defines `CORE_REPOSITORY`, `CORE_COMMIT`, and `CORE_PATH` once; verifies path, exact commit, and clean worktree with error text naming all three; README "CI enablement" documents manual steps. CI run not yet observed | code + CI |

## M7 audit finding mapping

| Audit item | Evidence | Kind |
|---|---|---|
| 1. Config stays live after destination saves | `service::tests::saved_destination_is_visible_to_config_status_and_test_destination` | local fixture |
| 2. Interrupted `.part` resume uses saved validators | `sync::tests::interrupted_part_resumes_with_range_and_saved_validators`, `download::tests::missing_fresh_validator_keeps_part_and_resumes` | mock + fixture |
| 3. Signed download URLs stay out of SQLite and Debug | `db::tests::file_backed_database_never_stores_signed_download_urls`, `download::tests::download_request_debug_redacts_signed_url_and_token` | fixture + unit |
| 4. Speculative/empty OAuth callback connections do not abort login | `oauth::tests::callback_ignores_an_empty_connection_then_accepts_the_code` | mock |
| 5. Staging extension matches the manifest asset name | `assets::tests::staging_extension_matches_the_asset_name_when_extension_is_missing` | unit |
| 6. Partial enumeration results retain staging and report item failures | `service::tests::partial_enumeration_keeps_staging_and_reports_item_failures` | local fixture |
| 7. Download-phase pause waits cooperatively for resume | `sync::tests::pause_during_download_phase_waits_and_resumes` | fixture |
| 8. Secret placeholders and atomic config save | `config::tests::rejects_plaintext_credentials_and_saves_with_owner_only_mode` | unit |
| 9. SQLite WAL and owner-only database files | `db::tests::file_backed_database_uses_wal_and_owner_only_permissions` | fixture |
| 10. Rate-limit reset, rotated API URL, OAuth escaping/state, shell redaction, destination-root reuse, setup cleanup | `rate_limit::tests::unparseable_reset_is_ignored`, `api::tests::rotated_api_url_after_refresh_is_used_for_the_retry`, `oauth::tests::callback_html_escapes_apostrophes`, `oauth::tests::callback_rejects_state_mismatch`; `redacted_error_text` wired in `crates/zoom-cloud-exporter/src/lib.rs` and `crates/zoom-exporter-agent/src/bin/agent.rs`; `local_destination_root` reused in `open_destination`; startup cleanup spawned in `.setup(...)`. The Tauri shell was fmt-checked but not compiled locally; the agent binary was built by the agent suite. | unit + mock + code |

## Worktree and commit state

| Worktree | Commit | `git status --short` |
|---|---|---|
| Exporter code baseline (M7 accepted) | `8aa1f214bc63c8f8664799789243599b6f7a3beb` | clean |
| M8 documentation/CI pin-source commit | `055ddd11ae85d2da2a1207ad989240979406856e` | clean immediately after that commit, before this evidence file was created |
| M8 single-source pin wording | `0fd9ad92473b7c45b367292859c011146cc012fb` | clean |
| M8 acceptance evidence | `830b9c7b0b690a0b821cb3975bd97dd180290851` | clean |
| M8 final verification record | `46005b0327e663d912f99d8eb6a1d2ffb6c0a9cd` | clean |
| M8 private-checkout credential fix | `0940c31dd17f18c386e612f1516403acbfc5cac2` | clean |
| Pin-bump commit | exact SHA reported in the completion summary | clean after commit |
| Uploader core | `719979f1c194125d219831891c1aca8184f9f6f5` | clean |

This evidence file is committed after `055ddd1`; the exact evidence commit and final exporter HEAD,
with the final clean status, are reported in the completion summary. The uploader checkout was not
modified by this worktree; it is clean at the PM-gated pin `719979f1c194125d219831891c1aca8184f9f6f5`.

## CI status

- Workflow: `.github/workflows/ci.yml` present.
- Matrix: Ubuntu 22.04, macOS, Windows.
- Steps: scoped fmt, clippy `--locked -D warnings`, headless tests for both crates with
  `--locked -- --test-threads=1`, static UI copy check, non-publishing
  `cargo tauri build --debug --no-bundle`.
- No publish/release/upload steps; no application secrets referenced. The uploader checkout uses
  `secrets.CORE_CHECKOUT_TOKEN || github.token`. The default token is scoped to the exporter
  repository and cannot read a different private repository, so a private uploader repository
  requires a read-only checkout secret named `CORE_CHECKOUT_TOKEN` (fine-grained PAT with read-only
  Contents access or a read-only deploy key). A public uploader repository needs no extra secret.
- **CI run URL: none yet.** The uploader repository has no remote, so no GitHub Actions run has been
  observed. The workflow YAML, static UI copy step, and uploader checkout verification were checked
  locally, but the three-OS matrix and Tauri shell build remain unverified until a real run succeeds.

## Explicitly unverified claims

- Real Zoom account OAuth, enumeration, and pagination across more than one live page.
- Real Google Drive `test_connection` and an actual upload/read-back.
- Tauri desktop build on Ubuntu, macOS, or Windows.
- The GitHub Actions workflow itself, on any operating system.
- A packaged installer (the MVP builds from source).
- S3-compatible destinations (post-MVP).
