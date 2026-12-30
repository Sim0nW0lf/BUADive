# Build the single executable used by setup and the GitHub updater.
$ErrorActionPreference = 'Stop'
Push-Location (Split-Path -Parent $PSScriptRoot)
try {
    cargo rustc --locked --release -p buadive-app --bin buadive -j 2 -- -C target-feature=+crt-static
    if ($LASTEXITCODE -ne 0) { throw 'Release build failed' }
    $app = Join-Path $PWD 'target\release\buadive.exe'
    $setup = Join-Path $PWD 'target\release\BUA-Dive-Setup.exe'
    Copy-Item -LiteralPath $app -Destination $setup -Force
    & $setup --version
    if ($LASTEXITCODE -ne 0) { throw 'Installer version check failed' }
    Get-FileHash -LiteralPath $setup -Algorithm SHA256
    pwsh -NoProfile -File (Join-Path $PSScriptRoot 'test-setup.ps1') -Setup $setup
    Write-Output "Installer test exit code: $LASTEXITCODE"
    cargo test --locked --workspace verify_local_voice -- --ignored --nocapture
    Write-Output "Voice test exit code: $LASTEXITCODE"
    $global:LASTEXITCODE = 0
} finally {
    Pop-Location
}
