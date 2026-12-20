# MD Download Manager — Browser Extension

Shared **Manifest V3** extension for **Chrome / Chromium** and **Firefox** that connects to MD Download Manager's local loopback API (`http://127.0.0.1:15151`).

## Features
- Right-click context menu: **Download with MD Download Manager** on links, video, audio, and images.
- Optional **auto-intercept** toggle for regular browser downloads (falls back to the browser automatically if the desktop app isn't running).
- Popup showing live connection status, recent transfers, Pause/Resume buttons, queue selector, max connections, and a quick URL form.

## Load in Chrome / Edge / Brave
1. Open `chrome://extensions`
2. Enable **Developer mode**
3. Click **Load unpacked** and select this `extension/` directory.

## Load in Firefox (121+)
1. Open `about:debugging#/runtime/this-firefox`
2. Click **Load Temporary Add-on…**
3. Select `extension/manifest.json`.
