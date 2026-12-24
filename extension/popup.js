const api = globalThis.browser ?? globalThis.chrome;
const API_BASE = "http://127.0.0.1:15151";

const statusEl = document.getElementById("status-text");
const refreshBtn = document.getElementById("refresh-btn");
const addForm = document.getElementById("add-form");
const urlInput = document.getElementById("url-input");
const connInput = document.getElementById("conn-input");
const formMsg = document.getElementById("form-msg");
const autoInterceptEl = document.getElementById("auto-intercept");
const showOverlayEl = document.getElementById("show-overlay");
const sniffedSectionEl = document.getElementById("sniffed-section");
const sniffedListEl = document.getElementById("sniffed-list");
const downloadsListEl = document.getElementById("downloads-list");

let pollTimer = null;

function formatBytes(bytes) {
  if (!bytes || bytes <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB"];
  let i = 0;
  let val = bytes;
  while (val >= 1024 && i < units.length - 1) {
    val /= 1024;
    i++;
  }
  return `${val >= 10 || i === 0 ? Math.round(val) : val.toFixed(1)} ${units[i]}`;
}

function setMsg(text, kind = "") {
  formMsg.textContent = text;
  formMsg.className = `form-msg ${kind}`;
}

async function loadSettings() {
  const stored = await api.storage.local.get({
    autoIntercept: true,
    showOverlay: true,
    defaultMaxConnections: 8
  });
  autoInterceptEl.checked = Boolean(stored.autoIntercept);
  if (showOverlayEl) showOverlayEl.checked = stored.showOverlay !== false;
  connInput.value = stored.defaultMaxConnections;
}

async function fetchJson(path) {
  const resp = await fetch(`${API_BASE}${path}`);
  if (!resp.ok) throw new Error(`HTTP ${resp.status}`);
  return resp.json();
}

function setEmptyMessage(container, text) {
  container.replaceChildren();
  const div = document.createElement("div");
  div.className = "empty";
  div.textContent = text;
  container.appendChild(div);
}

async function refreshSniffed() {
  try {
    const tabs = await api.tabs.query({ active: true, currentWindow: true });
    const tabId = tabs?.[0]?.id;
    if (typeof tabId !== "number") return;
    const resp = await api.runtime.sendMessage({ type: "md-dm-get-sniffed", tabId });
    const items = resp?.items || [];
    if (!items.length) {
      sniffedSectionEl.style.display = "none";
      return;
    }
    sniffedSectionEl.style.display = "block";
    sniffedListEl.replaceChildren();
    for (const item of items.slice(0, 8)) {
      const card = document.createElement("div");
      card.className = "dl-item";
      const top = document.createElement("div");
      top.className = "dl-top";

      const name = document.createElement("div");
      name.className = "dl-name";
      name.textContent = item.filename || item.url;
      name.title = item.url;

      const btn = document.createElement("button");
      btn.className = "mini-btn";
      btn.textContent = "↓";
      btn.title = "Send to MD Download Manager";
      btn.addEventListener("click", async () => {
        btn.textContent = "…";
        try {
          const r = await api.runtime.sendMessage({
            type: "md-dm-add",
            url: item.url,
            filename: item.filename
          });
          btn.textContent = r?.ok ? "✓" : "!";
        } catch {
          btn.textContent = "!";
        }
        refresh();
      });

      top.appendChild(name);
      top.appendChild(btn);

      const meta = document.createElement("div");
      meta.className = "dl-meta";
      meta.textContent = `${(item.kind || "file").toUpperCase()} • ${item.url}`;
      meta.style.overflow = "hidden";
      meta.style.textOverflow = "ellipsis";
      meta.style.whiteSpace = "nowrap";

      card.appendChild(top);
      card.appendChild(meta);
      sniffedListEl.appendChild(card);
    }
  } catch {
    sniffedSectionEl.style.display = "none";
  }
}

async function refresh() {
  refreshSniffed();

  try {
    const ping = await fetchJson("/ping");
    statusEl.textContent = `Connected • v${ping.version}`;
    statusEl.className = "status online";
  } catch {
    statusEl.textContent = "Desktop app offline (127.0.0.1:15151)";
    statusEl.className = "status offline";
    setEmptyMessage(downloadsListEl, "Launch MD Download Manager to connect.");
    return;
  }

  try {
    const downloads = await fetchJson("/downloads");
    renderDownloads(downloads.slice(0, 6));
  } catch {
    setEmptyMessage(downloadsListEl, "Failed to fetch downloads.");
  }
}

function renderDownloads(items) {
  if (!items.length) {
    setEmptyMessage(downloadsListEl, "No downloads yet.");
    return;
  }

  downloadsListEl.replaceChildren();
  for (const d of items) {
    const total = d.total_bytes || 0;
    const pct = total > 0 ? Math.min(100, (d.downloaded_bytes / total) * 100) : (d.status === "completed" ? 100 : 0);

    const card = document.createElement("div");
    card.className = "dl-item";

    const top = document.createElement("div");
    top.className = "dl-top";

    const name = document.createElement("div");
    name.className = "dl-name";
    name.textContent = d.filename;
    name.title = d.filename;

    const actions = document.createElement("div");
    actions.className = "dl-actions";

    if (d.status === "downloading" || d.status === "probing" || d.status === "queued") {
      const btn = document.createElement("button");
      btn.className = "mini-btn";
      btn.textContent = "Pause";
      btn.addEventListener("click", async () => {
        try {
          const resp = await fetch(`${API_BASE}/downloads/${encodeURIComponent(d.id)}/pause`, { method: "POST" });
          if (!resp.ok) setMsg(`Pause failed: HTTP ${resp.status}`, "err");
        } catch (err) {
          setMsg(`Pause failed: ${err.message}`, "err");
        }
        refresh();
      });
      actions.appendChild(btn);
    } else if (d.status === "paused" || d.status === "failed") {
      const btn = document.createElement("button");
      btn.className = "mini-btn";
      btn.textContent = "Resume";
      btn.addEventListener("click", async () => {
        try {
          const resp = await fetch(`${API_BASE}/downloads/${encodeURIComponent(d.id)}/resume`, { method: "POST" });
          if (!resp.ok) setMsg(`Resume failed: HTTP ${resp.status}`, "err");
        } catch (err) {
          setMsg(`Resume failed: ${err.message}`, "err");
        }
        refresh();
      });
      actions.appendChild(btn);
    }

    top.appendChild(name);
    top.appendChild(actions);

    const bar = document.createElement("div");
    bar.className = "bar";
    const fill = document.createElement("div");
    fill.className = `bar-fill ${d.status}`;
    fill.style.width = `${pct.toFixed(1)}%`;
    bar.appendChild(fill);

    const meta = document.createElement("div");
    meta.className = "dl-meta";
    const left = document.createElement("span");
    left.textContent = total > 0 ? `${formatBytes(d.downloaded_bytes)} / ${formatBytes(total)}` : formatBytes(d.downloaded_bytes);
    const right = document.createElement("span");
    right.textContent = d.status === "downloading" ? `${formatBytes(d.speed_bps)}/s` : d.status.toUpperCase();
    meta.appendChild(left);
    meta.appendChild(right);

    card.appendChild(top);
    card.appendChild(bar);
    card.appendChild(meta);
    downloadsListEl.appendChild(card);
  }
}

addForm.addEventListener("submit", async (e) => {
  e.preventDefault();
  const url = urlInput.value.trim();
  if (!url) return;

  const maxConnections = Number(connInput.value) || 8;
  await api.storage.local.set({ defaultMaxConnections: maxConnections });

  try {
    const resp = await fetch(`${API_BASE}/add`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        url,
        max_connections: maxConnections,
        start_immediately: true
      })
    });
    if (!resp.ok) {
      throw new Error(`HTTP ${resp.status}`);
    }
    const data = await resp.json().catch(() => null);
    if (data?.duplicate) {
      setMsg("Already in MD Download Manager.", "err");
    } else {
      urlInput.value = "";
      setMsg("Added to MD Download Manager.", "ok");
    }
    refresh();
  } catch (err) {
    setMsg(`Failed: ${err.message}`, "err");
  }
});

autoInterceptEl.addEventListener("change", async () => {
  await api.storage.local.set({ autoIntercept: autoInterceptEl.checked });
});

if (showOverlayEl) {
  showOverlayEl.addEventListener("change", async () => {
    await api.storage.local.set({ showOverlay: showOverlayEl.checked });
  });
}

refreshBtn.addEventListener("click", refresh);

(async () => {
  await loadSettings();
  await refresh();
  pollTimer = setInterval(refresh, 1500);
})();

window.addEventListener("unload", () => {
  if (pollTimer) clearInterval(pollTimer);
});
