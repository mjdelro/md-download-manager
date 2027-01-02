const api = globalThis.browser ?? globalThis.chrome;
const API_BASE = "http://127.0.0.1:15151";
const NATIVE_HOST = "com.mjdelro.md_download_manager";
const MENU_LINK_ID = "md-dm-download-link";
const DOWNLOAD_MIME_RE =
  /^(application\/(octet-stream|zip|x-zip-compressed|x-rar-compressed|x-7z-compressed|x-tar|gzip|x-bzip2|x-xz|x-iso9660-image|x-msdownload|x-debian-package|x-rpm|x-apple-diskimage|pdf|epub\+zip)|audio\/|video\/)/i;
const DOWNLOAD_EXT_RE =
  /\.(mp4|mkv|webm|mov|avi|m4v|ts|m3u8|wav|mp3|flac|ogg|opus|aac|m4a|zip|rar|7z|tar|gz|bz2|xz|zst|iso|img|pdf|epub|exe|msi|dmg|pkg|deb|rpm|appimage)(\?|#|$)/i;

const DEFAULT_SETTINGS = {
  autoIntercept: true,
  minSizeBytes: 0,
  defaultQueueId: "default",
  defaultMaxConnections: 8
};

let desktopOnline = false;
let autoInterceptCached = true;
let lastPingMs = 0;
let wakePromise = null;
const pendingEraseIds = new Set();

function wakeDesktop() {
  if (!api.runtime?.sendNativeMessage) {
    return Promise.resolve(false);
  }
  if (wakePromise) {
    return wakePromise;
  }
  wakePromise = Promise.resolve()
    .then(() => api.runtime.sendNativeMessage(NATIVE_HOST, { action: "start" }))
    .then((resp) => {
      if (resp?.ok) {
        desktopOnline = true;
        updateBadge().catch(() => {});
        return true;
      }
      return false;
    })
    .catch(() => false)
    .finally(() => {
      wakePromise = null;
    });
  return wakePromise;
}

function sanitizeFilename(name) {
  if (!name) return undefined;
  const base = String(name).split(/[\\/]/).pop() || "";
  const cleaned = base
    .replace(/[\u0000-\u001f:*?"<>|]/g, "_")
    .replace(/^\.+|\.+$/g, "")
    .trim();
  return cleaned || undefined;
}

function parseContentDispositionFilename(value) {
  if (!value) return undefined;
  const parts = [];
  let cur = "";
  let inQuotes = false;
  let escaped = false;
  for (let i = 0; i < value.length; i += 1) {
    const ch = value[i];
    if (escaped) {
      cur += ch;
      escaped = false;
    } else if (ch === "\\" && inQuotes) {
      cur += ch;
      escaped = true;
    } else if (ch === "\"") {
      inQuotes = !inQuotes;
      cur += ch;
    } else if (ch === ";" && !inQuotes) {
      if (cur.trim()) parts.push(cur.trim());
      cur = "";
    } else {
      cur += ch;
    }
  }
  if (cur.trim()) parts.push(cur.trim());
  let plain;
  let ext;
  for (const part of parts) {
    const lower = part.toLowerCase();
    if (lower.startsWith("filename*=")) {
      const rest = part.slice(10);
      const val = rest.split("''")[1] || rest;
      try {
        ext = decodeURIComponent(val.trim().replace(/^"|"$/g, ""));
      } catch {
        ext = val.trim().replace(/^"|"$/g, "");
      }
    } else if (lower.startsWith("filename=")) {
      const rest = part.slice(9);
      try {
        plain = decodeURIComponent(rest.trim().replace(/^"|"$/g, ""));
      } catch {
        plain = rest.trim().replace(/^"|"$/g, "");
      }
    }
  }
  return sanitizeFilename(ext || plain);
}

async function getSettings() {
  const stored = await api.storage.local.get(DEFAULT_SETTINGS);
  autoInterceptCached = Boolean(stored.autoIntercept);
  return { ...DEFAULT_SETTINGS, ...stored };
}

async function updateBadge() {
  if (!api.action?.setBadgeText) return;
  const settings = await getSettings();
  if (!settings.autoIntercept) {
    await api.action.setBadgeText({ text: "" });
    return;
  }
  if (desktopOnline) {
    await api.action.setBadgeText({ text: "ON" });
    await api.action.setBadgeBackgroundColor?.({ color: "#145A2B" });
  } else {
    await api.action.setBadgeText({ text: "OFF" });
    await api.action.setBadgeBackgroundColor?.({ color: "#b33a44" });
  }
}

async function pingDesktop(force = false) {
  const now = Date.now();
  if (!force && now - lastPingMs < 4000) {
    return desktopOnline;
  }
  lastPingMs = now;
  try {
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), 800);
    const resp = await fetch(`${API_BASE}/ping`, { method: "GET", signal: controller.signal });
    clearTimeout(timer);
    desktopOnline = resp.ok;
  } catch {
    desktopOnline = false;
  }
  updateBadge().catch(() => {});
  return desktopOnline;
}

function isSameOrigin(a, b) {
  if (!a || !b) return false;
  try {
    return new URL(a).origin === new URL(b).origin;
  } catch {
    return false;
  }
}

async function buildCookieHeader(url, fallbackUrl, pageCookie) {
  const cookieMap = new Map();
  const sameOriginFallback = fallbackUrl && isHttpUrl(fallbackUrl) && isSameOrigin(url, fallbackUrl);

  // Only merge page cookies when the download target shares the page's origin.
  if (sameOriginFallback && typeof pageCookie === "string" && pageCookie.trim()) {
    for (const pair of pageCookie.split(";")) {
      const idx = pair.indexOf("=");
      if (idx > 0) {
        const name = pair.slice(0, idx).trim();
        const value = pair.slice(idx + 1).trim();
        if (name) cookieMap.set(name, value);
      }
    }
  }

  if (api.cookies?.getAll && isHttpUrl(url)) {
    const urlsToQuery = [url];
    if (sameOriginFallback && fallbackUrl !== url) {
      urlsToQuery.push(fallbackUrl);
    }

    for (const target of urlsToQuery) {
      // Query unpartitioned cookies first, then partitioned (Firefox Total Cookie Protection / Chrome CHIPS).
      for (const query of [{ url: target }, { url: target, partitionKey: {} }]) {
        try {
          const cookies = await api.cookies.getAll(query);
          if (Array.isArray(cookies)) {
            for (const c of cookies) {
              if (c?.name && !cookieMap.has(c.name)) {
                cookieMap.set(c.name, c.value ?? "");
              }
            }
          }
        } catch {
          // Ignore browsers that reject partitionKey or restricted domains.
        }
      }
    }
  }

  if (cookieMap.size === 0) return undefined;
  return Array.from(cookieMap.entries())
    .map(([k, v]) => `${k}=${v}`)
    .join("; ");
}

async function sendToDesktop({
  url,
  filename,
  queueId,
  maxConnections,
  referer,
  cookie,
  pageCookie,
  userAgent
}) {
  const settings = await getSettings();
  const resolvedCookie = cookie || (await buildCookieHeader(url, referer, pageCookie));
  const payload = {
    url,
    start_immediately: true,
    queue_id: queueId || settings.defaultQueueId || "default",
    max_connections: Number(maxConnections || settings.defaultMaxConnections || 8)
  };
  if (filename) {
    payload.filename = filename;
  }
  if (referer) {
    payload.referer = referer;
  }
  if (resolvedCookie) {
    payload.cookie = resolvedCookie;
  }
  if (userAgent) {
    payload.user_agent = userAgent;
  }

  const body = JSON.stringify(payload);
  let resp;
  try {
    resp = await fetch(`${API_BASE}/add`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body
    });
  } catch (err) {
    const woke = await wakeDesktop();
    if (!woke) {
      throw err;
    }
    resp = await fetch(`${API_BASE}/add`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body
    });
  }

  if (!resp.ok) {
    const text = await resp.text().catch(() => "");
    throw new Error(`HTTP ${resp.status}${text ? `: ${text}` : ""}`);
  }
  return resp.json();
}

function notify(title, message) {
  if (!api.notifications?.create) return;
  api.notifications.create({
    type: "basic",
    iconUrl: "icons/icon128.png",
    title,
    message
  });
}

function isHttpUrl(url) {
  return typeof url === "string" && (url.startsWith("http://") || url.startsWith("https://"));
}

function extractFilename(downloadItem, fallbackUrl) {
  if (downloadItem?.filename) {
    const parts = downloadItem.filename.split(/[\\/]/);
    const last = parts[parts.length - 1];
    if (last) return last;
  }
  try {
    const u = new URL(fallbackUrl);
    const seg = u.pathname.split("/").filter(Boolean).pop();
    if (seg) return decodeURIComponent(seg);
  } catch {
    // ignore
  }
  return undefined;
}

function setupContextMenu() {
  api.contextMenus.removeAll(() => {
    api.contextMenus.create({
      id: MENU_LINK_ID,
      title: "Download with MD Download Manager",
      contexts: ["link", "video", "audio", "image"]
    });
  });
}

api.runtime.onInstalled.addListener(() => {
  setupContextMenu();
  pingDesktop(true);
});

api.runtime.onStartup?.addListener(() => {
  setupContextMenu();
  pingDesktop(true);
});

api.storage.onChanged?.addListener((changes, area) => {
  if (area === "local" && changes.autoIntercept) {
    updateBadge().catch(() => {});
  }
});

async function notifyActiveTabToast(message, isError = false) {
  try {
    const tabs = await api.tabs.query({ active: true, currentWindow: true });
    const tabId = tabs?.[0]?.id;
    if (typeof tabId === "number") {
      await api.tabs.sendMessage(tabId, { type: "md-dm-toast", message, isError });
    }
  } catch {
    // ignore pages without content script (e.g. about:, chrome://)
  }
}

async function notifyActiveTabDuplicatePrompt(existingId, filename) {
  try {
    const tabs = await api.tabs.query({ active: true, currentWindow: true });
    const tabId = tabs?.[0]?.id;
    if (typeof tabId === "number") {
      await api.tabs.sendMessage(tabId, {
        type: "md-dm-duplicate-prompt",
        existingId,
        filename
      });
    }
  } catch {
    // ignore pages without content script (e.g. about:, chrome://)
  }
}

// Message bridge for content script (overlay button + click interceptor) and popup.
api.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  if (!msg) return;
  if (msg.type === "md-dm-status") {
    getSettings().then((settings) => {
      sendResponse({
        online: desktopOnline,
        autoIntercept: Boolean(settings.autoIntercept)
      });
    });
    return true;
  }
  if (msg.type === "md-dm-redownload") {
    const id = msg.existingId;
    if (!id) {
      sendResponse({ ok: false, error: "missing id" });
      return;
    }
    fetch(`${API_BASE}/downloads/${encodeURIComponent(id)}/redownload`, {
      method: "POST"
    })
      .then((resp) => {
        if (!resp.ok) {
          throw new Error(`HTTP ${resp.status}`);
        }
        sendResponse({ ok: true });
      })
      .catch((err) => {
        sendResponse({ ok: false, error: String(err?.message || err) });
      });
    return true;
  }
  if (msg.type !== "md-dm-add") return;
  if (!isHttpUrl(msg.url)) {
    sendResponse({ ok: false, error: "non-http url" });
    return;
  }
  const referer = msg.referer || sender?.tab?.url || undefined;
  sendToDesktop({
    url: msg.url,
    filename: msg.filename,
    referer,
    pageCookie: msg.pageCookie
  })
    .then((data) => {
      desktopOnline = true;
      updateBadge().catch(() => {});
      const isDuplicate = Boolean(data?.duplicate);
      if (!isDuplicate) {
        const label = sanitizeFilename(msg.filename) || extractFilename(null, msg.url) || "download";
        notify("MD Download Manager", `Grabbed "${label}"`);
      }
      sendResponse({ ok: true, duplicate: isDuplicate, existingId: data?.existing_id || null });
    })
    .catch((err) => {
      desktopOnline = false;
      updateBadge().catch(() => {});
      sendResponse({ ok: false, error: String(err?.message || err) });
    });
  return true; // keep sendResponse channel open asynchronously
});

// Keep desktop status warm so downloads.onCreated doesn't stall on a network probe.
setInterval(() => {
  pingDesktop(true);
}, 5000);
pingDesktop(true);

api.contextMenus.onClicked.addListener(async (info) => {
  if (info.menuItemId !== MENU_LINK_ID) return;
  const targetUrl = info.linkUrl || info.srcUrl;
  if (!isHttpUrl(targetUrl)) {
    notify(
      "MD Download Manager",
      "Only direct http:// and https:// links can be sent (blob:/data: URLs cannot be handed off)."
    );
    return;
  }

  try {
    await sendToDesktop({
      url: targetUrl,
      filename: extractFilename(null, targetUrl),
      referer: info.pageUrl || undefined
    });
    notify("MD Download Manager", "Sent link to desktop app.");
  } catch (err) {
    notify(
      "MD Download Manager unavailable",
      `Could not reach ${API_BASE} (${err.message}). Make sure the desktop app is running.`
    );
  }
});

// Primary Firefox interception: cancel attachment responses in webRequest.onHeadersReceived
// BEFORE Firefox creates a download entry, so "Canceled" never appears in the Downloads popup.
if (api.webRequest?.onHeadersReceived) {
  try {
    api.webRequest.onHeadersReceived.addListener(
      (details) => {
        if (!autoInterceptCached || !desktopOnline) return {};
        if (details.method && details.method.toUpperCase() !== "GET") return {};
        if (details.statusCode < 200 || details.statusCode >= 300) return {};
        if (!isHttpUrl(details.url)) return {};
        // Ignore our own loopback calls and XHR/fetch/media element playback streams.
        if (details.url.startsWith(API_BASE)) return {};
        if (details.type !== "main_frame" && details.type !== "sub_frame") return {};

        const headers = details.responseHeaders || [];
        let contentDisp = "";
        let contentType = "";
        for (const h of headers) {
          const name = (h.name || "").toLowerCase();
          if (name === "content-disposition") contentDisp = h.value || "";
          if (name === "content-type") contentType = h.value || "";
        }

        const isAttachment = /attachment/i.test(contentDisp);
        const isHtml = /^text\/html/i.test(contentType);
        const isInlineMediaNav =
          details.type === "main_frame" && /^(audio|video)\//i.test(contentType);
        const isDownloadMime = DOWNLOAD_MIME_RE.test(contentType);
        const hasDownloadExt = DOWNLOAD_EXT_RE.test(details.url);
        if (isHtml && !isAttachment) return {};
        if (!isAttachment && !isInlineMediaNav && !(isDownloadMime && hasDownloadExt)) return {};

        let filename =
          parseContentDispositionFilename(contentDisp) ||
          extractFilename(null, details.url) ||
          "download";

        // Append extension from Content-Type when a direct media URL lacks one.
        if (isInlineMediaNav && !/\.[a-z0-9]{2,5}$/i.test(filename)) {
          const mimeExtMap = {
            "audio/mpeg": ".mp3",
            "audio/mp3": ".mp3",
            "audio/wav": ".wav",
            "audio/x-wav": ".wav",
            "audio/flac": ".flac",
            "audio/ogg": ".ogg",
            "audio/opus": ".opus",
            "audio/mp4": ".m4a",
            "audio/aac": ".aac",
            "video/mp4": ".mp4",
            "video/webm": ".webm",
            "video/x-matroska": ".mkv"
          };
          const mimeKey = contentType.split(";")[0].trim().toLowerCase();
          if (mimeExtMap[mimeKey]) {
            filename += mimeExtMap[mimeKey];
          }
        }

        const referer = details.originUrl || details.documentUrl || undefined;
        return sendToDesktop({ url: details.url, filename, referer })
          .then((data) => {
            if (data?.duplicate) {
              if (data.existing_id) {
                notifyActiveTabDuplicatePrompt(data.existing_id, filename);
              }
              return { cancel: true };
            }
            notify("MD Download Manager", `Grabbed "${filename}"`);
            notifyActiveTabToast(`Grabbed "${filename}"`);
            return { cancel: true };
          })
          .catch(() => {
            notifyActiveTabToast("Could not reach MD Download Manager — using browser", true);
            return {};
          });
      },
      { urls: ["http://*/*", "https://*/*"] },
      ["blocking", "responseHeaders"]
    );
  } catch (err) {
    console.debug("[MD-DM] blocking webRequest unavailable (expected in Chrome MV3):", err);
  }
}

// Keep pending-erased canceled downloads completely out of the Downloads panel.
if (api.downloads?.onChanged) {
  api.downloads.onChanged.addListener((delta) => {
    if (pendingEraseIds.has(delta.id) && delta.state?.current === "interrupted") {
      pendingEraseIds.delete(delta.id);
      api.downloads.erase?.({ id: delta.id }).catch(() => {});
    }
  });
}

// Auto-intercept fallback for downloads that didn't pass through webRequest.onHeadersReceived.
api.downloads.onCreated.addListener(async (item) => {
  const settings = await getSettings();
  if (!settings.autoIntercept) {
    return;
  }

  const targetUrl = item.finalUrl || item.url;
  if (!isHttpUrl(targetUrl)) {
    return;
  }

  if (
    settings.minSizeBytes > 0 &&
    item.totalBytes > 0 &&
    item.totalBytes < settings.minSizeBytes
  ) {
    return;
  }

  let online = await pingDesktop(false);
  if (!online) {
    online = await wakeDesktop();
  }
  if (!online) {
    return;
  }

  const filename = extractFilename(item, targetUrl);
  try {
    await api.downloads.pause?.(item.id).catch(() => {});
    const data = await sendToDesktop({
      url: targetUrl,
      filename,
      referer: item.referrer || undefined
    });
    pendingEraseIds.add(item.id);
    await api.downloads.cancel(item.id).catch(() => {});
    await api.downloads.erase?.({ id: item.id }).catch(() => {});
    setTimeout(() => {
      pendingEraseIds.delete(item.id);
      api.downloads.erase?.({ id: item.id }).catch(() => {});
    }, 300);
    const label = filename || "download";
    if (data?.duplicate) {
      if (data.existing_id) {
        await notifyActiveTabDuplicatePrompt(data.existing_id, label);
      }
    } else {
      notify("MD Download Manager", `Grabbed "${label}"`);
      await notifyActiveTabToast(`Grabbed "${label}"`);
    }
  } catch (err) {
    console.warn("[MD-DM] handoff failed, resuming browser download:", err);
    await api.downloads.resume?.(item.id).catch(() => {});
  }
});
