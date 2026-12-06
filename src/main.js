const invoke = window.__TAURI__?.core?.invoke;
const byId = (id) => document.getElementById(id);

const state = {
  polling: null,
  syncInFlight: false,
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

  const meetings = byId("meeting-list");
  meetings.replaceChildren();
  for (const meeting of review.meetings) {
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

  const failures = byId("failure-list");
  failures.replaceChildren();
  for (const failure of review.item_failures) {
    const row = document.createElement("div");
    row.className = "failure";
    row.textContent = `${failure.meeting_uuid}${failure.zoom_file_id ? ` / ${failure.zoom_file_id}` : ""}: ${failure.reason}`;
    failures.append(row);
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
  byId("run-state").textContent = run.running ? "running" : run.paused ? "paused" : "idle";
  const summary = byId("run-summary");
  summary.replaceChildren();
  const rows = [
    `Running: ${run.running}`,
    `Paused: ${run.paused}`,
    `Cancelled: ${run.cancelled}`,
    `Jobs: ${run.jobs.length}`,
    `Events: ${run.events.length}`,
  ];
  for (const row of rows) {
    const line = document.createElement("div");
    line.textContent = row;
    summary.append(line);
  }

  const jobs = byId("job-list");
  jobs.replaceChildren();
  if (!run.jobs.length) {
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
    for (const job of run.jobs) {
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
  if (!run.events.length) {
    events.textContent = "No events yet.";
  } else {
    for (const event of run.events) {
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
  const clientId = byId("drive-client-id").value.trim();
  const clientSecret = byId("drive-client-secret").value.trim();
  const refreshToken = byId("drive-refresh-token").value.trim();
  if (!clientId || !clientSecret || !refreshToken) {
    throw new Error("Enter all three Google Drive credentials before saving.");
  }
  await saveSecret(secretReferences.driveClientId, clientId);
  await saveSecret(secretReferences.driveClientSecret, clientSecret);
  await saveSecret(secretReferences.driveRefreshToken, refreshToken);
  byId("drive-client-secret").value = "";
  byId("drive-refresh-token").value = "";
  toast("Google Drive credentials saved to the OS keychain.");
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
  state.syncInFlight = true;
  setBusy(true);
  byId("sync-state").textContent = "running";
  try {
    const outcome = await call("start_sync", { start, end });
    renderSync(outcome);
    toast(outcome.cancelled ? "Export cancelled." : outcome.paused ? "Export paused." : "Export complete.");
    await refreshStatus();
    await refreshRunStatus();
  } finally {
    state.syncInFlight = false;
    setBusy(false);
  }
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
  byId("open-destination-btn").addEventListener("click", () => runAction(async () => {
    const result = await call("open_destination");
    toast(result);
  }));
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
  await refreshRunStatus();
  state.polling = setInterval(() => {
    if (document.visibilityState === "visible") refreshRunStatus();
  }, 2000);
}

window.addEventListener("beforeunload", () => clearInterval(state.polling));
init();
