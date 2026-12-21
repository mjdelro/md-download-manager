(() => {
  const api = globalThis.browser ?? globalThis.chrome;
  if (globalThis.__mdDmOverlayInjected) return;
  globalThis.__mdDmOverlayInjected = true;

  let overlayEnabled = true;
  let autoInterceptEnabled = true;
  let desktopOnline = false;
  let toastTimer = null;
  let toastEl = null;
  const tracked = new Map(); // mediaEl -> { btn }

  function showToast(message, isError = false) {
    if (!toastEl) {
      toastEl = document.createElement("div");
      toastEl.className = "md-dm-toast";
      document.documentElement.appendChild(toastEl);
    }
    toastEl.textContent = message;
    toastEl.classList.toggle("err", isError);
    // Force reflow so transition plays cleanly on consecutive toasts.
    void toastEl.offsetWidth;
    toastEl.classList.add("show");
    if (toastTimer) clearTimeout(toastTimer);
    toastTimer = setTimeout(() => {
      toastEl.classList.remove("show");
    }, 3200);
  }

  function isHttpUrl(url) {
    return typeof url === "string" && (url.startsWith("http://") || url.startsWith("https://"));
  }

  function resolveMediaUrl(el) {
    if (isHttpUrl(el.currentSrc)) return el.currentSrc;
    if (isHttpUrl(el.src)) return el.src;
    const sources = el.querySelectorAll("source");
    for (const s of sources) {
      if (isHttpUrl(s.src)) return s.src;
    }
    return null;
  }

  function inferFilename(url) {
    try {
      const u = new URL(url);
      const seg = u.pathname.split("/").filter(Boolean).pop();
      if (seg) return decodeURIComponent(seg);
    } catch {
      // ignore
    }
    return undefined;
  }

  function positionButton(el, btn) {
    if (!overlayEnabled || !el.isConnected) {
      btn.classList.add("hidden");
      return;
    }
    const url = resolveMediaUrl(el);
    if (!url) {
      btn.classList.add("hidden");
      return;
    }
    const rect = el.getBoundingClientRect();
    const visible =
      rect.width >= 60 &&
      rect.height >= 24 &&
      rect.bottom > 0 &&
      rect.right > 0 &&
      rect.top < window.innerHeight &&
      rect.left < window.innerWidth;

    if (!visible) {
      btn.classList.add("hidden");
      return;
    }

    btn.classList.remove("hidden");
    const btnWidth = btn.offsetWidth || 108;
    const top = Math.max(6, Math.min(window.innerHeight - 32, rect.top + 8));
    const left = Math.max(6, Math.min(window.innerWidth - btnWidth - 6, rect.right - btnWidth - 8));
    btn.style.top = `${Math.round(top)}px`;
    btn.style.left = `${Math.round(left)}px`;
  }

  function attachToMedia(el) {
    if (tracked.has(el)) return;
    if (!resolveMediaUrl(el)) return;

    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "md-dm-overlay-btn hidden";
    btn.textContent = "↓ Download";
    btn.title = "Download with MD Download Manager";

    btn.addEventListener("click", async (e) => {
      e.preventDefault();
      e.stopPropagation();
      const url = resolveMediaUrl(el);
      if (!url) return;

      btn.textContent = "Sending…";
      btn.classList.remove("sent", "err");
      try {
        const resp = await api.runtime.sendMessage({
          type: "md-dm-add",
          url,
          filename: inferFilename(url)
        });
        if (resp && resp.ok) {
          btn.textContent = "✓ Sent";
          btn.classList.add("sent");
        } else {
          btn.textContent = "Offline";
          btn.classList.add("err");
        }
      } catch {
        btn.textContent = "Error";
        btn.classList.add("err");
      }
      setTimeout(() => {
        btn.textContent = "↓ Download";
        btn.classList.remove("sent", "err");
      }, 2200);
    });

    document.documentElement.appendChild(btn);
    tracked.set(el, { btn });
    positionButton(el, btn);
  }

  const DOWNLOADABLE_EXT_RE =
    /\.(mp4|mkv|webm|mov|avi|m4v|ts|m3u8|wav|mp3|flac|ogg|opus|aac|m4a|zip|rar|7z|tar|gz|bz2|xz|zst|iso|img|pdf|epub|exe|msi|dmg|pkg|deb|rpm|appimage)(\?|#|$)/i;
  let lastReportedKey = "";

  function reportSniffedMedia() {
    const found = new Map();

    for (const el of document.querySelectorAll("video, audio")) {
      const url = resolveMediaUrl(el);
      if (url && !found.has(url)) {
        found.set(url, {
          url,
          filename: inferFilename(url) || url,
          kind: el.tagName.toLowerCase()
        });
      }
    }

    for (const a of document.querySelectorAll("a[href]")) {
      const href = a.href;
      if (isHttpUrl(href) && DOWNLOADABLE_EXT_RE.test(href) && !found.has(href)) {
        const isHls = /\.m3u8(\?|#|$)/i.test(href);
        found.set(href, {
          url: href,
          filename: inferFilename(href) || a.textContent.trim().slice(0, 60) || href,
          kind: isHls ? "hls" : "file"
        });
      }
    }

    const items = Array.from(found.values()).slice(0, 30);
    const key = items.map((i) => i.url).join("|");
    if (key !== lastReportedKey) {
      lastReportedKey = key;
      api.runtime.sendMessage({ type: "md-dm-sniffed", items }).catch(() => {});
    }
  }

  function scanAll() {
    if (!overlayEnabled) {
      for (const { btn } of tracked.values()) {
        btn.classList.add("hidden");
      }
    } else {
      const mediaEls = document.querySelectorAll("video, audio");
      for (const el of mediaEls) {
        if (!tracked.has(el)) {
          attachToMedia(el);
        }
      }

      for (const [el, { btn }] of tracked.entries()) {
        if (!el.isConnected) {
          btn.remove();
          tracked.delete(el);
        } else {
          positionButton(el, btn);
        }
      }
    }

    reportSniffedMedia();
  }

  async function syncStatus() {
    try {
      const resp = await api.runtime.sendMessage({ type: "md-dm-status" });
      if (resp) {
        desktopOnline = Boolean(resp.online);
        if (typeof resp.autoIntercept === "boolean") {
          autoInterceptEnabled = resp.autoIntercept;
        }
      }
    } catch {
      desktopOnline = false;
    }
  }

  // Intercept downloadable link clicks BEFORE the browser download manager sees them,
  // so Firefox never flashes a scary "Download failed/canceled" warning.
  function installClickInterceptor() {
    document.addEventListener(
      "click",
      async (e) => {
        if (e.defaultPrevented || e.button !== 0) return;
        if (!autoInterceptEnabled || !desktopOnline) return;
        if (e.altKey || e.ctrlKey || e.shiftKey || e.metaKey) return;

        const link = e.target?.closest?.("a[href]");
        if (!link) return;
        if (link.hasAttribute("data-no-md") || link.getAttribute("role") === "button") return;
        const href = link.href;
        if (!isHttpUrl(href)) return;
        // Skip links that only jump to a #hash on the current page.
        if (href.split("#")[0] === window.location.href.split("#")[0]) return;

        const hasDownloadAttr = link.hasAttribute("download");
        const matchesExt = DOWNLOADABLE_EXT_RE.test(href);
        if (!hasDownloadAttr && !matchesExt) return;

        e.preventDefault();
        e.stopPropagation();

        const filename =
          (hasDownloadAttr && link.getAttribute("download")?.trim()) ||
          inferFilename(href) ||
          "download";

        try {
          const resp = await api.runtime.sendMessage({
            type: "md-dm-add",
            url: href,
            filename,
            referer: window.location.href,
            pageCookie: document.cookie || ""
          });
          if (resp && resp.ok) {
            showToast(`Sent "${filename}" to MD Download Manager`);
          } else {
            showToast("MD Download Manager is offline", true);
          }
        } catch {
          showToast("Could not reach MD Download Manager", true);
        }
      },
      true // capture phase
    );
  }

  async function init() {
    try {
      const stored = await api.storage.local.get({
        showOverlay: true,
        autoIntercept: true
      });
      overlayEnabled = stored.showOverlay !== false;
      autoInterceptEnabled = stored.autoIntercept !== false;
    } catch {
      overlayEnabled = true;
      autoInterceptEnabled = true;
    }

    await syncStatus();
    setInterval(syncStatus, 5000);

    api.runtime.onMessage.addListener((msg) => {
      if (msg?.type === "md-dm-toast" && msg.message) {
        showToast(msg.message, Boolean(msg.isError));
      }
    });

    api.storage.onChanged?.addListener((changes, area) => {
      if (area !== "local") return;
      if (changes.showOverlay) {
        overlayEnabled = changes.showOverlay.newValue !== false;
        scanAll();
      }
      if (changes.autoIntercept) {
        autoInterceptEnabled = changes.autoIntercept.newValue !== false;
      }
    });

    let scanScheduled = false;
    let lastSniffMs = 0;

    function scheduleScan(includeLinks = false) {
      if (scanScheduled) return;
      scanScheduled = true;
      setTimeout(() => {
        scanScheduled = false;
        if (!overlayEnabled) {
          for (const { btn } of tracked.values()) {
            btn.classList.add("hidden");
          }
        } else {
          const mediaEls = document.querySelectorAll("video, audio");
          for (const el of mediaEls) {
            if (!tracked.has(el)) {
              attachToMedia(el);
            }
          }
          for (const [el, { btn }] of tracked.entries()) {
            if (!el.isConnected) {
              btn.remove();
              tracked.delete(el);
            } else {
              positionButton(el, btn);
            }
          }
        }

        const now = Date.now();
        if (includeLinks || now - lastSniffMs >= 2000) {
          lastSniffMs = now;
          reportSniffedMedia();
        }
      }, 200);
    }

    installClickInterceptor();
    scheduleScan(true);

    const observer = new MutationObserver(() => {
      scheduleScan(false);
    });
    observer.observe(document.documentElement, {
      childList: true,
      subtree: true,
      attributes: true,
      attributeFilter: ["src"]
    });

    window.addEventListener("scroll", () => scheduleScan(false), { passive: true });
    window.addEventListener("resize", () => scheduleScan(false), { passive: true });
    setInterval(() => scheduleScan(true), 2500);
  }

  init();
})();
