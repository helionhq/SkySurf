# Native Windows x64 MSVC Release Build Script
$ErrorActionPreference = "Stop"
Push-Location (Join-Path $PSScriptRoot "..")
try {
    Write-Host "Building Skysurf (Windows x64 native MSVC release)..." -ForegroundColor Cyan
    cargo build --release -p skysurf-app
    $exe = Join-Path (Get-Location) "target\release\skysurf.exe"
    $sizeMb = [math]::Round((Get-Item $exe).Length / 1MB, 2)
    Write-Host "Built: $exe ($sizeMb MB)" -ForegroundColor Green
} finally {
    Pop-Location
}
