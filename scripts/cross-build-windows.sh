#!/usr/bin/env bash
set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
cd "$(dirname "$0")/.."
echo "Building Skysurf native Windows x64 release binary..."
cargo build --release --target x86_64-pc-windows-gnu -p skysurf-app
ls -lh target/x86_64-pc-windows-gnu/release/skysurf.exe
file target/x86_64-pc-windows-gnu/release/skysurf.exe
