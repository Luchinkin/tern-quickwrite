# Builds the helper and installs it into plugin/bin. A running helper is stopped first;
# the plugin restarts it from the new binary.
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot
cargo build --release --manifest-path helper/Cargo.toml
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
Stop-Process -Name quickwrite-helper -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 300
New-Item -ItemType Directory -Force plugin/bin | Out-Null
Copy-Item helper/target/release/quickwrite-helper.exe plugin/bin/quickwrite-helper.exe -Force
