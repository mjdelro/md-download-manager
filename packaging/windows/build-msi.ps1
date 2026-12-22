param(
    [string]$Version = "0.2.16"
)
$ErrorActionPreference = "Stop"

$RootDir = Resolve-Path (Join-Path $PSScriptRoot "..\..")
Set-Location $RootDir

cargo build --release -p md-gui

New-Item -ItemType Directory -Force -Path (Join-Path $RootDir "dist") | Out-Null

$OutMsi = Join-Path $RootDir "dist\MDDownloadManager-$Version-x64.msi"
wix build `
    -arch x64 `
    -ext WixToolset.UI.wixext `
    -d "Version=$Version" `
    -o $OutMsi `
    (Join-Path $RootDir "packaging\windows\md-download-manager.wxs")
if ($LASTEXITCODE -ne 0) {
    exit $LASTEXITCODE
}

Write-Host "Built: $OutMsi"
