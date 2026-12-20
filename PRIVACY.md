# Privacy Policy

MD Download Manager is an open-source desktop application and companion browser extension. It is designed to operate locally on your device without collecting, selling, or transmitting personal data to the developer or third parties.

## Data Storage
- **Downloads & History:** Download URLs, filenames, progress metadata, category rules, and verification checksums are stored locally on your device in an SQLite database (`md.sqlite3`).
- **No Telemetry:** The application contains no analytics, tracking, crash-reporting beacons, or advertising SDKs.

## Network Requests
- **Downloads:** The application only connects to URLs you explicitly add or intercept through the browser extension.
- **Update Checks:** On startup (and when manually triggered), the desktop app queries the public GitHub Releases API (`api.github.com/repos/mjdelro/md-download-manager/releases`) to check for newer versions. No user identifiers are sent.

## Browser Extension
- **Local Communication Only:** The extension communicates solely with the desktop app's loopback API on `http://127.0.0.1:15151`.
- **Headers & Cookies:** When you send or intercept a download, the extension may forward the request's `Referer`, `User-Agent`, and matching site `Cookie` header directly to `127.0.0.1:15151` so authenticated downloads succeed. These values are never transmitted to any external server other than the download URL's own origin.
- **No Remote Code:** All extension code is packaged locally; no remote scripts are fetched or executed.

## Contact
For privacy questions or security reports, open an issue at:
https://github.com/mjdelro/md-download-manager/issues
