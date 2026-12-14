$ErrorActionPreference = "Stop"

Write-Host "==> 1. Building Rust Sidecar (release)..."
Push-Location backend
cargo build --release
Pop-Location

Write-Host "==> 2. Copying binary to bin/windows-x64/backend.exe..."
New-Item -ItemType Directory -Force -Path "bin/windows-x64" | Out-Null
Copy-Item -Force "backend/target/release/backend.exe" "bin/windows-x64/backend.exe"

Write-Host "==> 3. Packaging .dbxp candidate package..."
if (Get-Command dbx-plugin -ErrorAction SilentlyContinue) {
    dbx-plugin package .
    Write-Host "==> Done! Output files are in dist/"
} else {
    Write-Host "WARNING: dbx-plugin CLI not found. Install it via: npm install --global @dbx-app/plugin-cli"
    Write-Host "Binary is ready at bin/windows-x64/backend.exe"
}
