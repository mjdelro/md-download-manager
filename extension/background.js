const api = globalThis.browser ?? globalThis.chrome;
const API_BASE = "http://127.0.0.1:15151";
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
const sniffedByTab = new Map(); // tabId -> Array<{url, filename, kind}>
const pendingEraseIds = new Set();

function parseContentDispositionFilename(value) {
  if (!value) return undefined;
  const parts = value.split(";").map((p) => p.trim());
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
  return ext || plain;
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

async function buildCookieHeader(url) {
  if (!api.cookies?.getAll || !isHttpUrl(url)) return undefined;
  try {
    const cookies = await api.cookies.getAll({ url });
    if (!Array.isArray(cookies) || cookies.length === 0) return undefined;
    return cookies.map((c) => `${c.name}=${c.value}`).join("; ");
  } catch {
    return undefined;
  }
}

async function sendToDesktop({ url, filename, queueId, maxConnections, referer, cookie, userAgent }) {
  const settings = await getSettings();
  const resolvedCookie = cookie || (await buildCookieHeader(url));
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
  if (userAgent || globalThis.navigator?.userAgent) {
    payload.user_agent = userAgent || globalThis.navigator.userAgent;
  }

  const resp = await fetch(`${API_BASE}/add`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload)
  });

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

// Message bridge for content script (overlay button + media sniffer + click interceptor) and popup.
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
  if (msg.type === "md-dm-sniffed") {
    const tabId = sender?.tab?.id;
    if (typeof tabId === "number" && Array.isArray(msg.items)) {
      sniffedByTab.set(tabId, msg.items);
    }
    sendResponse({ ok: true });
    return;
  }
  if (msg.type === "md-dm-get-sniffed") {
    const items = sniffedByTab.get(msg.tabId) || [];
    sendResponse({ ok: true, items });
    return;
  }
  if (msg.type !== "md-dm-add") return;
  if (!isHttpUrl(msg.url)) {
    sendResponse({ ok: false, error: "non-http url" });
    return;
  }
  const referer = msg.referer || sender?.tab?.url || undefined;
  sendToDesktop({ url: msg.url, filename: msg.filename, referer })
    .then((data) => {
      desktopOnline = true;
      updateBadge().catch(() => {});
      sendResponse({ ok: true, duplicate: Boolean(data?.duplicate) });
    })
    .catch((err) => {
      desktopOnline = false;
      updateBadge().catch(() => {});
      sendResponse({ ok: false, error: String(err?.message || err) });
    });
  return true; // keep sendResponse channel open asynchronously
});

api.tabs?.onRemoved?.addListener((tabId) => {
  sniffedByTab.delete(tabId);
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
    await sendToDesktop({ url: targetUrl, filename: extractFilename(null, targetUrl) });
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
        const isInlineMediaNav =
          details.type === "main_frame" && /^(audio|video)\//i.test(contentType);
        const isDownloadMime = DOWNLOAD_MIME_RE.test(contentType);
        const hasDownloadExt = DOWNLOAD_EXT_RE.test(details.url);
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
        sendToDesktop({ url: details.url, filename, referer })
          .then((data) => {
            if (data?.duplicate) {
              notifyActiveTabToast(`"${filename}" is already in MD Download Manager`);
            } else {
              notifyActiveTabToast(`Sent "${filename}" to MD Download Manager`);
            }
          })
          .catch(() => {
            notifyActiveTabToast("Could not reach MD Download Manager", true);
          });

        return { cancel: true };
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

  const online = await pingDesktop(false);
  if (!online) {
    return;
  }

  const filename = extractFilename(item, targetUrl);
  pendingEraseIds.add(item.id);
  try {
    await api.downloads.cancel(item.id).catch(() => {});
    await api.downloads.erase?.({ id: item.id }).catch(() => {});
    // Retry erase shortly afterward in case Firefox finishes marking it "interrupted" asynchronously.
    setTimeout(() => {
      pendingEraseIds.delete(item.id);
      api.downloads.erase?.({ id: item.id }).catch(() => {});
    }, 300);
    await sendToDesktop({ url: targetUrl, filename });
    await notifyActiveTabToast(`Sent "${filename || "download"}" to MD Download Manager`);
  } catch (err) {
    console.warn("[MD-DM] handoff failed:", err);
  }
});
