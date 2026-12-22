(() => {
  const api = globalThis.browser ?? globalThis.chrome;
  if (globalThis.__mdDmOverlayInjected) return;
  globalThis.__mdDmOverlayInjected = true;

  let overlayEnabled = true;
  let autoInterceptEnabled = true;
  let desktopOnline = false;
  let cachedStreams = []; // sorted highest quality first from background webRequest sniffer
  let lastStreamsFetchMs = 0;
  let toastTimer = null;
  let toastEl = null;
  let promptTimer = null;
  let promptEl = null;
  const tracked = new Map(); // mediaEl -> { btn }

  function dismissDuplicatePrompt() {
    if (promptTimer) {
      clearTimeout(promptTimer);
      promptTimer = null;
    }
    if (promptEl) {
      promptEl.remove();
      promptEl = null;
    }
  }

  function showDuplicatePrompt(existingId, filename) {
    if (!existingId) return;
    dismissDuplicatePrompt();
    const label = filename || "this file";

    const box = document.createElement("div");
    box.className = "md-dm-prompt";
    box.setAttribute("role", "region");
    box.setAttribute("aria-live", "polite");
    box.setAttribute("aria-label", "Redownload duplicate file");

    const msg = document.createElement("div");
    msg.textContent = `Already downloaded "${label}". Redownload?`;

    const actions = document.createElement("div");
    actions.className = "md-dm-prompt-actions";

    const noBtn = document.createElement("button");
    noBtn.type = "button";
    noBtn.className = "md-dm-prompt-btn no";
    noBtn.textContent = "No";
    noBtn.addEventListener("click", () => {
      // Date Added was already bumped on the desktop app when the duplicate arrived.
      dismissDuplicatePrompt();
    });

    const yesBtn = document.createElement("button");
    yesBtn.type = "button";
    yesBtn.className = "md-dm-prompt-btn yes";
    yesBtn.textContent = "Yes";
    yesBtn.addEventListener("click", async () => {
      yesBtn.disabled = true;
      noBtn.disabled = true;
      dismissDuplicatePrompt();
      try {
        const resp = await api.runtime.sendMessage({
          type: "md-dm-redownload",
          existingId
        });
        if (resp?.ok) {
          showToast(`Redownloading "${label}"`);
        } else {
          showToast("Could not redownload file", true);
        }
      } catch {
        showToast("Could not reach MD Download Manager", true);
      }
    });

    actions.appendChild(noBtn);
    actions.appendChild(yesBtn);
    box.appendChild(msg);
    box.appendChild(actions);
    document.documentElement.appendChild(box);
    promptEl = box;

    promptTimer = setTimeout(() => {
      dismissDuplicatePrompt();
    }, 12000);
  }

  const SVG_NS = "http://www.w3.org/2000/svg";

  function makeSvg(children) {
    const svg = document.createElementNS(SVG_NS, "svg");
    svg.setAttribute("viewBox", "0 0 24 24");
    svg.setAttribute("fill", "none");
    svg.setAttribute("stroke", "currentColor");
    svg.setAttribute("stroke-linecap", "round");
    svg.setAttribute("stroke-linejoin", "round");
    svg.setAttribute("aria-hidden", "true");
    for (const [tag, attrs] of children) {
      const el = document.createElementNS(SVG_NS, tag);
      for (const [k, v] of Object.entries(attrs)) {
        el.setAttribute(k, v);
      }
      svg.appendChild(el);
    }
    return svg;
  }

  function setButtonIcon(btn, state) {
    let svg;
    if (state === "pending") {
      svg = makeSvg([
        ["circle", { cx: "6", cy: "12", r: "2", fill: "currentColor", stroke: "none" }],
        ["circle", { cx: "12", cy: "12", r: "2", fill: "currentColor", stroke: "none" }],
        ["circle", { cx: "18", cy: "12", r: "2", fill: "currentColor", stroke: "none" }]
      ]);
    } else if (state === "sent") {
      svg = makeSvg([["path", { d: "M5 12.5l4.5 4.5L19 7.5", "stroke-width": "2.8" }]]);
    } else if (state === "err") {
      svg = makeSvg([
        ["path", { d: "M12 6v8", "stroke-width": "2.6" }],
        ["circle", { cx: "12", cy: "18", r: "1", fill: "currentColor", stroke: "none" }]
      ]);
    } else {
      svg = makeSvg([
        ["path", { d: "M12 4v12", "stroke-width": "2.6" }],
        ["path", { d: "M6.5 11.5L12 17l5.5-5.5", "stroke-width": "2.6" }],
        ["path", { d: "M5 20h14", "stroke-width": "2.6" }]
      ]);
    }
    btn.replaceChildren(svg);
  }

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

  function scoreSource(url, hintText = "", sizeAttr = 0) {
    const combined = `${url || ""} ${hintText || ""}`.toLowerCase();
    let score = 0;
    let qualityLabel = "";

    if (/\.m3u8(\?|#|$)/i.test(url)) {
      if (/(master|index|playlist)\.m3u8(\?|#|$)/i.test(url)) {
        score += 5000;
        qualityLabel = "Best (HLS)";
      } else {
        score += 2000;
        qualityLabel = "HLS";
      }
    } else if (/\.mpd(\?|#|$)/i.test(url)) {
      score += 1800;
      qualityLabel = "DASH";
    }

    const resMatch = combined.match(/(?:^|[^0-9])(4320|2160|1440|1080|720|540|480|360|240)p?(?:[^0-9]|$)/);
    if (resMatch) {
      const h = Number.parseInt(resMatch[1], 10);
      score += h;
      if (!qualityLabel) qualityLabel = `${h}p`;
    } else if (/(^|[_\-./=?&\s])(4k|uhd)([_\-./=?&\s]|$)/.test(combined)) {
      score += 2160;
      if (!qualityLabel) qualityLabel = "4K";
    } else if (/(^|[_\-./=?&\s])(2k|qhd)([_\-./=?&\s]|$)/.test(combined)) {
      score += 1440;
      if (!qualityLabel) qualityLabel = "1440p";
    } else if (/(^|[_\-./=?&\s])(fhd|fullhd)([_\-./=?&\s]|$)/.test(combined)) {
      score += 1080;
      if (!qualityLabel) qualityLabel = "1080p";
    } else if (/(^|[_\-./=?&\s])hd([_\-./=?&\s]|$)/.test(combined)) {
      score += 720;
      if (!qualityLabel) qualityLabel = "HD";
    }

    if (Number.isFinite(sizeAttr) && sizeAttr > 0) {
      score += Math.min(400, sizeAttr);
    }

    return { score, qualityLabel };
  }

  function isActiveVideo(el) {
    if (el.tagName !== "VIDEO") return false;
    return !el.paused || el.readyState >= 2 || el.videoWidth > 0;
  }

  function resolveMediaCandidate(el) {
    const candidates = [];

    for (const s of el.querySelectorAll("source")) {
      const src = s.src || s.getAttribute("src") || "";
      if (!isHttpUrl(src)) continue;
      const hint = [
        s.getAttribute("label"),
        s.getAttribute("res"),
        s.getAttribute("data-res"),
        s.getAttribute("data-quality"),
        s.getAttribute("title"),
        s.getAttribute("media")
      ]
        .filter(Boolean)
        .join(" ");
      const sizeAttr = Number.parseInt(s.getAttribute("size") || "", 10) || 0;
      const { score, qualityLabel } = scoreSource(src, hint, sizeAttr);
      candidates.push({ url: src, score, qualityLabel, kind: el.tagName.toLowerCase() });
    }

    if (isHttpUrl(el.currentSrc)) {
      const { score, qualityLabel } = scoreSource(el.currentSrc);
      candidates.push({ url: el.currentSrc, score, qualityLabel, kind: el.tagName.toLowerCase() });
    }
    if (isHttpUrl(el.src)) {
      const { score, qualityLabel } = scoreSource(el.src);
      candidates.push({ url: el.src, score, qualityLabel, kind: el.tagName.toLowerCase() });
    }

    if (candidates.length > 0) {
      candidates.sort((a, b) => b.score - a.score);
      return candidates[0];
    }

    // Fallback for blob: / MSE playing videos: pick the highest-ranked network-sniffed stream.
    if (isActiveVideo(el) && cachedStreams.length > 0) {
      const top = cachedStreams[0];
      if (top && isHttpUrl(top.url)) {
        return {
          url: top.url,
          score: top.score || 0,
          qualityLabel: top.qualityLabel || (top.kind === "hls" ? "HLS" : top.kind === "dash" ? "DASH" : ""),
          kind: top.kind || "video",
          referer: top.referer
        };
      }
    }

    return null;
  }

  function resolveMediaUrl(el) {
    return resolveMediaCandidate(el)?.url || null;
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

  function buildButtonTitle(candidate) {
    if (candidate?.qualityLabel) {
      return `Download ${candidate.qualityLabel} with MD Download Manager`;
    }
    return "Download with MD Download Manager";
  }

  function positionButton(el, btn) {
    if (!overlayEnabled || !el.isConnected) {
      btn.classList.add("hidden");
      return;
    }
    const candidate = resolveMediaCandidate(el);
    if (!candidate) {
      btn.classList.add("hidden");
      return;
    }
    btn.title = buildButtonTitle(candidate);
    const rect = el.getBoundingClientRect();
    const minW = el.tagName === "VIDEO" ? 120 : 60;
    const minH = el.tagName === "VIDEO" ? 68 : 24;
    const visible =
      rect.width >= minW &&
      rect.height >= minH &&
      rect.bottom > 0 &&
      rect.right > 0 &&
      rect.top < window.innerHeight &&
      rect.left < window.innerWidth;

    if (!visible) {
      btn.classList.add("hidden");
      return;
    }

    btn.classList.remove("hidden");
    const btnSize = 30;
    const top = Math.max(6, Math.min(window.innerHeight - btnSize - 6, rect.top + 8));
    const left = Math.max(6, Math.min(window.innerWidth - btnSize - 6, rect.right - btnSize - 8));
    btn.style.top = `${Math.round(top)}px`;
    btn.style.left = `${Math.round(left)}px`;
  }

  function attachToMedia(el) {
    if (tracked.has(el)) return;
    const initialCandidate = resolveMediaCandidate(el);
    if (!initialCandidate) return;

    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "md-dm-overlay-btn hidden";
    setButtonIcon(btn, "arrow");
    btn.setAttribute("aria-label", "Download with MD Download Manager");
    btn.title = buildButtonTitle(initialCandidate);

    btn.addEventListener("click", async (e) => {
      e.preventDefault();
      e.stopPropagation();
      const candidate = resolveMediaCandidate(el);
      if (!candidate) return;

      setButtonIcon(btn, "pending");
      btn.classList.add("sending");
      btn.classList.remove("sent", "err");
      try {
        const resp = await api.runtime.sendMessage({
          type: "md-dm-add",
          url: candidate.url,
          filename: inferFilename(candidate.url),
          referer: candidate.referer || window.location.href,
          pageCookie: document.cookie || ""
        });
        btn.classList.remove("sending");
        if (resp && resp.ok) {
          setButtonIcon(btn, "sent");
          btn.classList.add("sent");
          if (resp.duplicate) {
            if (resp.existingId) {
              showDuplicatePrompt(resp.existingId, inferFilename(candidate.url) || candidate.qualityLabel || "video");
            }
          } else {
            const label = candidate.qualityLabel ? ` (${candidate.qualityLabel})` : "";
            showToast(`Grabbed${label} with MD Download Manager`);
          }
        } else {
          setButtonIcon(btn, "err");
          btn.classList.add("err");
          showToast("MD Download Manager is offline", true);
        }
      } catch {
        btn.classList.remove("sending");
        setButtonIcon(btn, "err");
        btn.classList.add("err");
        showToast("Could not reach MD Download Manager", true);
      }
      setTimeout(() => {
        setButtonIcon(btn, "arrow");
        btn.classList.remove("sending", "sent", "err");
      }, 2000);
    });

    document.documentElement.appendChild(btn);
    tracked.set(el, { btn });
    positionButton(el, btn);
  }

  async function refreshStreams(force = false) {
    const now = Date.now();
    if (!force && now - lastStreamsFetchMs < 1500) return;
    lastStreamsFetchMs = now;
    try {
      const resp = await api.runtime.sendMessage({ type: "md-dm-get-streams" });
      if (resp?.ok && Array.isArray(resp.streams)) {
        cachedStreams = resp.streams;
      }
    } catch {
      // ignore
    }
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
            if (resp.duplicate) {
              if (resp.existingId) {
                showDuplicatePrompt(resp.existingId, filename);
              }
            } else {
              showToast(`Grabbed "${filename}"`);
            }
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
    setInterval(() => {
      if (!document.hidden) syncStatus();
    }, 5000);

    api.runtime.onMessage.addListener((msg) => {
      if (msg?.type === "md-dm-toast" && msg.message) {
        showToast(msg.message, Boolean(msg.isError));
      } else if (msg?.type === "md-dm-duplicate-prompt" && msg.existingId) {
        showDuplicatePrompt(msg.existingId, msg.filename);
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
      setTimeout(async () => {
        scanScheduled = false;
        if (!overlayEnabled) {
          for (const { btn } of tracked.values()) {
            btn.classList.add("hidden");
          }
        } else {
          const mediaEls = document.querySelectorAll("video, audio");
          const hasUnresolvedVideo = Array.from(mediaEls).some(
            (el) => el.tagName === "VIDEO" && !isHttpUrl(el.currentSrc) && !isHttpUrl(el.src)
          );
          if (hasUnresolvedVideo) {
            await refreshStreams(includeLinks);
          }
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

    // React when a video starts playing or loads metadata (throttled to avoid bursts).
    for (const evt of ["play", "playing", "loadedmetadata"]) {
      document.addEventListener(
        evt,
        () => {
          refreshStreams(false).then(() => scheduleScan(false));
        },
        true
      );
    }

    document.addEventListener("visibilitychange", () => {
      if (!document.hidden) {
        syncStatus();
        scheduleScan(true);
      }
    });

    window.addEventListener("scroll", () => scheduleScan(false), { passive: true });
    window.addEventListener("resize", () => scheduleScan(false), { passive: true });
    setInterval(() => {
      if (!document.hidden) scheduleScan(true);
    }, 2500);
  }

  init();
})();
