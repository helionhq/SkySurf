# Native Windows x64 MSVC Release Build Script
$ErrorActionPreference = "Stop"
$origRustFlags = $env:RUSTFLAGS
Push-Location (Join-Path $PSScriptRoot "..")
try {
    Write-Host "Building Skysurf (Windows x64 native MSVC release)..." -ForegroundColor Cyan
    if ([string]::IsNullOrWhiteSpace($env:RUSTFLAGS)) {
        $env:RUSTFLAGS = "-C target-feature=+crt-static"
    } elseif ($env:RUSTFLAGS -notmatch 'target-feature=[^ \t]*\+crt-static') {
        $env:RUSTFLAGS = "$($env:RUSTFLAGS) -C target-feature=+crt-static"
    }
    cargo build --release -p skysurf-app
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build failed with exit code $LASTEXITCODE"
    }
    $exe = Join-Path (Get-Location) "target\release\skysurf.exe"
    $sizeMb = [math]::Round((Get-Item $exe).Length / 1MB, 2)
    Write-Host "Built: $exe ($sizeMb MB)" -ForegroundColor Green
} finally {
    $env:RUSTFLAGS = $origRustFlags
    Pop-Location
}
