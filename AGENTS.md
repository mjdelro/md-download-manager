# MD Download Manager — Project Rules

## Signed Firefox XPI & Releases
- Always include the latest Mozilla-signed Firefox XPI in `packaging/extension/md-download-manager-<version>-signed.xpi` on commits, pushes, and releases unless doing so would break the build/system.
- `.github/workflows/release.yml` automatically copies `packaging/extension/*-signed.xpi` into release artifacts and `SHA256SUMS.txt`.
- Whenever `extension/` changes and no matching signed XPI exists for the new `extension/manifest.json` version, package the unsigned `.xpi` into `dist/` and `~/` and ask the user to sign it on AMO before releasing.
- Update the signed XPI links in `README.md` when bumping to a newer signed XPI.

## Local Binary & Restart Verification (Linux)
- The Cargo release binary is `target/release/md-gui`; install it atomically (`.update-tmp` + `chmod 755` + `mv`) to `/home/mikey/.local/bin/md-download-manager`.
- Never run `pkill -f md-download-manager` or `pkill -f '/home/mikey/.local/bin/md-download-manager'` (it matches the invoking shell command line). Inspect running instances with `ps -eo pid,comm,args | grep -i md-` (the active app may be a mounted AppImage running as `md-gui`).
- After updating and restarting the app, verify `curl -s http://127.0.0.1:15151/ping` reports the expected version before testing API routes or extension integration.

## Windows MSI (WiX v4)
- In `packaging/windows/md-download-manager.wxs`, use WiX v4 attributes (`EnableCondition` / `DisableCondition`) on `<Control>` elements — never WiX v3 `<Condition>` child elements (`error WIX0005`).
- Validate WXS edits with `python3 -c "import xml.etree.ElementTree as ET; ET.parse('packaging/windows/md-download-manager.wxs')"` before committing.
- Keep `if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }` after `wix build` in `packaging/windows/build-msi.ps1`.
