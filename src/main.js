const invoke = window.__TAURI__?.core?.invoke;
const byId = (id) => document.getElementById(id);

const state = {
  polling: null,
  syncInFlight: false,
  review: null,
  lastRange: null,
};

const secretReferences = {
  zoomClientId: "zoom-cloud-exporter/zoom-client-id",
  driveClientId: "zoom-cloud-exporter/google-drive/client-id",
  driveClientSecret: "zoom-cloud-exporter/google-drive/client-secret",
  driveRefreshToken: "zoom-cloud-exporter/google-drive/refresh-token",
};

function text(value, fallback = "—") {
  if (value === null || value === undefined || value === "") return fallback;
  return String(value);
}

function dateValue(date) {
  return date.toISOString().slice(0, 10);
}

function defaultRange() {
  const end = new Date();
  const start = new Date(end);
  start.setFullYear(end.getFullYear() - 1);
  byId("start-date").value = dateValue(start);
  byId("end-date").value = dateValue(end);
}

function toast(message, kind = "ok") {
  const node = byId("toast");
  node.textContent = message;
  node.className = `toast ${kind}`;
  clearTimeout(node._timer);
  node._timer = setTimeout(() => node.classList.add("is-hidden"), 6000);
}

async function call(command, args = {}) {
  if (!invoke) {
    throw new Error("The Tauri runtime is unavailable. Open the desktop app, not the raw HTML file.");
  }
  return invoke(command, args);
}

function setBusy(busy) {
  for (const id of ["connect-btn", "enumerate-btn", "sync-btn", "test-destination-btn", "cleanup-btn"]) {
    const button = byId(id);
    if (button) button.disabled = busy;
  }
}

function setBadge(kind, label) {
  const badge = byId("connection-badge");
  badge.textContent = label;
  badge.className = `badge ${kind}`;
}

function renderStatus(status) {
  const connected = status.connected;
  setBadge(
    connected ? "badge-ok" : status.connection_state === "reauth_required" ? "badge-warn" : "badge-muted",
    status.connection_state.replaceAll("_", " "),
  );
  byId("version").textContent = `v${status.version} · core ${status.core_version}`;
  byId("connection-state").textContent = status.connection_state.replaceAll("_", " ");
  const identity = status.identity;
  const connection = byId("connection-summary");
  connection.replaceChildren();
  if (identity) {
    const name = document.createElement("div");
    name.textContent = `${text(identity.display_name, "Zoom user")} (${text(identity.email, "no email")})`;
    const account = document.createElement("div");
    account.textContent = `Account ${text(identity.account_id)} · user ${text(identity.zoom_user_id)}`;
    const expiry = document.createElement("div");
    expiry.textContent = status.zoom_token_expires_at
      ? `Token expires ${new Date(status.zoom_token_expires_at).toLocaleString()}`
      : "No token bundle in the keychain";
    connection.append(name, account, expiry);
  } else {
    connection.textContent = "No Zoom identity recorded. Connect with your public client ID.";
  }
  if (status.zoom_token_scope) {
    const scope = document.createElement("div");
    scope.textContent = `Scope: ${status.zoom_token_scope}`;
    connection.append(scope);
  }

  const refs = byId("secret-references");
  refs.replaceChildren();
  for (const reference of status.secret_references) {
    const row = document.createElement("div");
    row.className = "reference";
    const code = document.createElement("code");
    code.textContent = reference.reference;
    const present = document.createElement("span");
    present.className = `badge ${reference.present ? "badge-ok" : "badge-muted"}`;
    present.textContent = reference.present ? "present" : "missing";
    row.append(code, present);
    refs.append(row);
  }

  const counts = byId("counts");
  counts.replaceChildren();
  const total = document.createElement("div");
  total.textContent = `${status.counts.total_jobs} download jobs · ${status.counts.active_parts} active partial files · ${status.counts.failed_files} failed files`;
  counts.append(total);
  for (const [phase, count] of Object.entries(status.counts.by_phase || {})) {
    const row = document.createElement("div");
    row.textContent = `${phase}: ${count}`;
    counts.append(row);
  }
}

function renderConfig(config) {
  const active = config.destinations.find((destination) => destination.id === config.active_destination);
  const summary = byId("destination-summary");
  summary.replaceChildren();
  if (active) {
    const name = document.createElement("div");
    name.textContent = `${active.name} (${active.kind})`;
    const id = document.createElement("div");
    id.textContent = `ID ${active.id} · concurrency ${active.concurrency}`;
    summary.append(name, id);
    const configText = document.createElement("pre");
    configText.className = "muted";
    configText.textContent = JSON.stringify(active.config, null, 2);
    summary.append(configText);
    byId("destination-id").value = active.id;
    byId("destination-name").value = active.name;
    byId("destination-kind").value = active.kind;
    if (active.kind === "local") {
      byId("destination-root").value = active.config.root || "";
    } else if (active.kind === "google_drive") {
      byId("destination-folder").value = active.config.root_folder_id || "";
    }
    syncDestinationFields();
  } else {
    summary.textContent = "No active destination is configured.";
  }
  const select = byId("destination-select");
  select.replaceChildren();
  for (const destination of config.destinations) {
    const option = document.createElement("option");
    option.value = destination.id;
    option.textContent = `${destination.name} (${destination.kind})`;
    option.selected = destination.id === config.active_destination;
    select.append(option);
  }
  const configPath = document.createElement("div");
  configPath.textContent = `Config: ${config.config_path}`;
  summary.append(configPath);
}

function renderReview(review) {
  const count = byId("review-count");
  count.textContent = review.empty ? "empty" : `${review.meetings.length} meetings`;
  const summary = byId("review-summary");
  summary.replaceChildren();
  const window = document.createElement("div");
  window.textContent = `Requested ${review.requested.start} to ${review.requested.end}; effective windows: ${review.effective_windows.map((range) => `${range.start}–${range.end}`).join(", ") || "none"}`;
  summary.append(window);
  if (review.empty) {
    const empty = document.createElement("div");
    empty.className = "empty";
    empty.textContent = review.empty_message || "No recordings in this range.";
    summary.append(empty);
  }
  if (review.rate_limited_until) {
    const rate = document.createElement("div");
    rate.textContent = `Zoom rate limit pause until ${new Date(review.rate_limited_until).toLocaleString()}`;
    summary.append(rate);
  }

  state.review = review;
  renderMeetingList();
  renderFailureList(review.item_failures);
}

function renderFailureList(failures) {
  const list = byId("failure-list");
  list.replaceChildren();
  for (const failure of failures) {
    const row = document.createElement("div");
    row.className = "failure";
    row.textContent = `${failure.meeting_uuid}${failure.zoom_file_id ? ` / ${failure.zoom_file_id}` : ""}: ${failure.reason}`;
    list.append(row);
  }
}

function renderMeetingList() {
  const meetings = byId("meeting-list");
  meetings.replaceChildren();
  const review = state.review;
  if (!review) return;
  const filter = byId("review-filter").value.trim().toLowerCase();
  let shown = 0;
  for (const meeting of review.meetings) {
    const haystack = [
      meeting.topic,
      meeting.meeting_uuid,
      meeting.start_time,
      ...meeting.files.map((file) => `${file.file_type} ${file.file_extension}`),
    ]
      .filter(Boolean)
      .join(" ")
      .toLowerCase();
    if (filter && !haystack.includes(filter)) continue;
    shown += 1;
    const card = document.createElement("div");
    card.className = "meeting";
    const heading = document.createElement("div");
    heading.className = "meeting-heading";
    const title = document.createElement("strong");
    title.textContent = text(meeting.topic, "Zoom recording");
    const meta = document.createElement("span");
    meta.className = "muted";
    meta.textContent = meeting.start_time ? new Date(meeting.start_time).toLocaleString() : "start time unavailable";
    heading.append(title, meta);
    card.append(heading);
    if (meeting.detail_error) {
      const error = document.createElement("div");
      error.className = "muted";
      error.textContent = `Detail error: ${meeting.detail_error}`;
      card.append(error);
    }
    for (const file of meeting.files) {
      const row = document.createElement("div");
      row.className = "file-row";
      const left = document.createElement("span");
      left.textContent = `${text(file.file_type, "FILE")} · ${text(file.file_extension, "?")}`;
      const right = document.createElement("span");
      right.textContent = `${text(file.availability)}${file.reason ? ` · ${file.reason}` : ""}`;
      row.append(left, right);
      card.append(row);
    }
    meetings.append(card);
  }
  if (!shown) {
    const empty = document.createElement("div");
    empty.className = "empty";
    empty.textContent = filter ? "No meetings match the filter." : "No meetings in this range.";
    meetings.append(empty);
  }
}

function renderSync(outcome) {
  byId("sync-state").textContent = outcome.cancelled ? "cancelled" : outcome.paused ? "paused" : "complete";
  const summary = byId("sync-summary");
  summary.replaceChildren();
  const rows = [
    `Meetings ${outcome.meetings} · ready files ${outcome.files_ready}`,
    `Downloads completed ${outcome.downloads_completed} · reused ${outcome.downloads_reused}`,
    `Already manifested ${outcome.already_manifested} · enqueued ${outcome.assets_enqueued} · manifested ${outcome.manifested}`,
    `Core processed ${outcome.core_processed} · verified ${outcome.core_verified} · manifested ${outcome.core_manifested} · failed ${outcome.core_failed} · stopped ${outcome.core_stopped}`,
    `Staging cleaned ${outcome.staging_cleaned}`,
  ];
  if (outcome.paused) rows.push(`Paused: ${outcome.paused}`);
  for (const row of rows) {
    const line = document.createElement("div");
    line.textContent = row;
    summary.append(line);
  }
  for (const failure of outcome.failed_files) {
    const line = document.createElement("div");
    line.textContent = `Failed ${failure.meeting_uuid}${failure.zoom_file_id ? ` / ${failure.zoom_file_id}` : ""}: ${failure.reason}`;
    summary.append(line);
  }
}

function renderRunStatus(run) {
  const progress = run.progress || {};
  const counts = progress.counts || {};
  byId("run-state").textContent = run.running ? "running" : run.paused ? "paused" : run.cancelled ? "cancelled" : "idle";
  const summary = byId("run-summary");
  summary.replaceChildren();
  const rows = [
    `Running: ${run.running} · paused: ${run.paused} · cancelled: ${run.cancelled}`,
    `Download jobs: ${text(counts.total_jobs, "0")} · active partial files: ${text(counts.active_parts, "0")} · failed files: ${text(counts.failed_files, "0")}`,
  ];
  for (const [phase, count] of Object.entries(counts.by_phase || {})) rows.push(`${phase}: ${count}`);
  if (run.error) rows.push(`Last error: ${run.error}`);
  if (run.outcome) {
    rows.push(`Last export: ${run.outcome.cancelled ? "cancelled" : run.outcome.paused ? "paused" : "complete"} · manifested ${run.outcome.manifested} · core failed ${run.outcome.core_failed}`);
  }
  for (const failure of progress.failed_files || []) {
    rows.push(`Failed ${failure.meeting_uuid}${failure.zoom_file_id ? ` / ${failure.zoom_file_id}` : ""}: ${text(failure.reason, "unknown reason")}`);
  }
  for (const row of rows) {
    const line = document.createElement("div");
    line.textContent = row;
    summary.append(line);
  }
  if (run.outcome) renderSync(run.outcome);

  const jobs = byId("job-list");
  jobs.replaceChildren();
  const progressJobs = progress.jobs || [];
  if (!progressJobs.length) {
    jobs.textContent = "No download jobs yet.";
  } else {
    const table = document.createElement("table");
    const head = document.createElement("thead");
    const headRow = document.createElement("tr");
    for (const label of ["Meeting", "File", "Phase", "Bytes", "Failure"]) {
      const cell = document.createElement("th");
      cell.textContent = label;
      headRow.append(cell);
    }
    head.append(headRow);
    const body = document.createElement("tbody");
    for (const job of progressJobs) {
      const row = document.createElement("tr");
      const values = [job.meeting_uuid, job.zoom_file_id, job.phase, job.bytes_downloaded, job.failure_reason || ""];
      for (const value of values) {
        const cell = document.createElement("td");
        const code = document.createElement("code");
        code.textContent = text(value, "");
        cell.append(code);
        row.append(cell);
      }
      body.append(row);
    }
    table.append(head, body);
    jobs.append(table);
  }

  const events = byId("event-list");
  events.replaceChildren();
  const progressEvents = progress.events || [];
  if (!progressEvents.length) {
    events.textContent = "No events yet.";
  } else {
    for (const event of progressEvents) {
      const row = document.createElement("div");
      row.className = "event";
      const heading = document.createElement("div");
      heading.className = "event-heading";
      const title = document.createElement("strong");
      title.textContent = event.event;
      const meta = document.createElement("span");
      meta.className = "muted";
      meta.textContent = `${event.level} · ${new Date(event.created_at).toLocaleString()}`;
      heading.append(title, meta);
      row.append(heading);
      if (event.detail) {
        const detail = document.createElement("div");
        detail.className = "muted";
        detail.textContent = event.detail;
        row.append(detail);
      }
      events.append(row);
    }
  }
}

async function refreshStatus() {
  const status = await call("app_status");
  renderStatus(status);
  const config = await call("config_view");
  renderConfig(config);
}

async function refreshRunStatus() {
  try {
    const run = await call("run_status");
    renderRunStatus(run);
  } catch (error) {
    toast(error.message || String(error), "error");
  }
}

async function pollRun() {
  if (!state.syncInFlight) return;
  try {
    const run = await call("run_status");
    renderRunStatus(run);
    if (!run.running) {
      state.syncInFlight = false;
      setBusy(false);
      stopPolling();
      if (run.error) {
        toast(run.error, "error");
      } else if (run.outcome) {
        toast(run.outcome.cancelled ? "Export cancelled." : run.outcome.paused ? "Export paused." : "Export complete.");
      }
      await refreshStatus();
    }
  } catch (error) {
    toast(error.message || String(error), "error");
  }
}

/// Polls progress only while a run is active, so an idle window makes no
/// keychain or database calls in the background.
function ensurePolling() {
  if (state.polling) return;
  state.polling = setInterval(pollRun, 2000);
  pollRun();
}

function stopPolling() {
  clearInterval(state.polling);
  state.polling = null;
}

function syncDestinationFields() {
  const kind = byId("destination-kind").value;
  byId("local-root-field").classList.toggle("is-hidden", kind !== "local");
  byId("drive-folder-field").classList.toggle("is-hidden", kind !== "google_drive");
}

function destinationFromForm() {
  const kind = byId("destination-kind").value;
  const id = byId("destination-id").value.trim();
  const name = byId("destination-name").value.trim();
  if (!id || !name) throw new Error("Destination ID and name are required.");
  if (kind === "local") {
    const root = byId("destination-root").value.trim();
    if (!root) throw new Error("Local folder path is required.");
    return {
      id,
      name,
      kind,
      concurrency: 1,
      config: { root },
    };
  }
  const folder = byId("destination-folder").value.trim();
  if (!folder) throw new Error("Drive folder ID is required.");
  return {
    id,
    name,
    kind,
    concurrency: 1,
    config: {
      client_id: { $secret: secretReferences.driveClientId },
      client_secret: { $secret: secretReferences.driveClientSecret },
      refresh_token: { $secret: secretReferences.driveRefreshToken },
      root_folder_id: folder,
    },
  };
}

async function saveSecret(reference, value) {
  await call("set_secret", { reference, value });
}

async function saveDriveSecrets() {
  const fields = [
    { reference: secretReferences.driveClientId, input: byId("drive-client-id"), secret: false },
    { reference: secretReferences.driveClientSecret, input: byId("drive-client-secret"), secret: true },
    { reference: secretReferences.driveRefreshToken, input: byId("drive-refresh-token"), secret: true },
  ];
  let saved = 0;
  for (const field of fields) {
    const value = field.input.value.trim();
    if (!value) continue;
    await saveSecret(field.reference, value);
    if (field.secret) field.input.value = "";
    saved += 1;
  }
  if (!saved) throw new Error("Enter at least one Google Drive credential to save.");
  toast(`Saved ${saved} credential${saved === 1 ? "" : "s"} to the OS keychain.`);
  await refreshStatus();
}

async function connect() {
  const clientId = byId("zoom-client-id").value.trim();
  const report = await call("connect", { clientId: clientId || null });
  byId("zoom-client-id").value = "";
  toast(`Connected as ${text(report.identity.display_name, report.identity.zoom_user_id)}.`);
  await refreshStatus();
}

async function enumerate() {
  const start = byId("start-date").value;
  const end = byId("end-date").value;
  if (!start || !end) throw new Error("Choose both a start and end date.");
  const review = await call("enumerate", { start, end });
  renderReview(review);
  toast(review.empty ? "No recordings in this range." : `Found ${review.meetings.length} meetings.`);
}

async function startSync() {
  const start = byId("start-date").value;
  const end = byId("end-date").value;
  if (!start || !end) throw new Error("Choose both a start and end date.");
  state.lastRange = { start, end };
  await call("start_sync", { start, end });
  state.syncInFlight = true;
  setBusy(true);
  byId("sync-state").textContent = "running";
  toast("Export started.");
  ensurePolling();
  await refreshRunStatus();
}

function bindTabs() {
  for (const tab of document.querySelectorAll(".tab")) {
    tab.addEventListener("click", () => {
      for (const other of document.querySelectorAll(".tab")) other.classList.toggle("is-active", other === tab);
      for (const panel of document.querySelectorAll(".tab-panel")) {
        panel.classList.toggle("is-hidden", panel.id !== `tab-${tab.dataset.tab}`);
      }
    });
  }
}

function bindActions() {
  byId("connect-btn").addEventListener("click", () => runAction(connect));
  byId("logout-btn").addEventListener("click", () => runAction(async () => {
    await call("logout");
    toast("Zoom token bundle removed from the keychain.");
    await refreshStatus();
  }));
  byId("enumerate-btn").addEventListener("click", () => runAction(enumerate));
  byId("sync-btn").addEventListener("click", () => runAction(startSync));
  byId("pause-btn").addEventListener("click", () => runAction(async () => {
    const report = await call("pause_sync");
    toast(report.running ? "Pause requested." : "Pause requested; the next export will start normally.");
    await refreshRunStatus();
  }));
  byId("resume-btn").addEventListener("click", () => runAction(async () => {
    await call("resume_sync");
    toast("Resume requested.");
    await refreshRunStatus();
  }));
  byId("cancel-btn").addEventListener("click", () => runAction(async () => {
    await call("cancel_sync");
    toast("Cancel requested.");
    await refreshRunStatus();
  }));
  byId("test-destination-btn").addEventListener("click", () => runAction(async () => {
    const report = await call("test_destination", { id: null });
    toast(`${report.kind} test: ${report.message}`);
  }));
  byId("activate-destination-btn").addEventListener("click", () => runAction(async () => {
    const id = byId("destination-select").value;
    const config = await call("config_view");
    const destination = config.destinations.find((candidate) => candidate.id === id);
    if (!destination) throw new Error("Choose a destination to switch to.");
    await call("save_destination", { destination, makeActive: true });
    toast(`Active destination is now ${destination.name}.`);
    await refreshStatus();
  }));
  byId("open-destination-btn").addEventListener("click", () => runAction(async () => {
    const result = await call("open_destination");
    toast(result);
  }));
  byId("retry-failed-btn").addEventListener("click", () => runAction(async () => {
    if (!state.lastRange) throw new Error("Start an export first; failed jobs are retried by the next run.");
    await startSync();
  }));
  byId("review-filter").addEventListener("input", renderMeetingList);
  byId("cleanup-btn").addEventListener("click", () => runAction(async () => {
    const report = await call("cleanup");
    toast(`Cleanup removed ${report.removed_orphaned_parts.length} orphan parts and ${report.removed_manifested_files.length} manifested staging files.`);
    await refreshStatus();
    await refreshRunStatus();
  }));
  byId("save-drive-secrets-btn").addEventListener("click", () => runAction(saveDriveSecrets));
  byId("destination-kind").addEventListener("change", syncDestinationFields);
  byId("destination-form").addEventListener("submit", (event) => {
    event.preventDefault();
    runAction(async () => {
      const destination = destinationFromForm();
      await call("save_destination", {
        destination,
        makeActive: byId("destination-active").checked,
      });
      toast("Destination saved without secret values.");
      await refreshStatus();
    });
  });
}

async function runAction(action) {
  try {
    await action();
  } catch (error) {
    toast(error.message || String(error), "error");
  }
}

async function init() {
  bindTabs();
  bindActions();
  defaultRange();
  syncDestinationFields();
  await runAction(refreshStatus);
  await runAction(async () => {
    const run = await call("run_status");
    renderRunStatus(run);
    if (run.running) {
      state.syncInFlight = true;
      setBusy(true);
      ensurePolling();
    }
  });
}

window.addEventListener("beforeunload", stopPolling);
init();
