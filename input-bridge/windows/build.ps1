# Build zero-dependency Windows symmetric P2P input peer (win-input-peer.exe)
param(
    [string]$OutPath = "$PSScriptRoot\win-input-peer.exe"
)
$ErrorActionPreference = "Stop"

if (-not (Get-Command rustc -ErrorAction SilentlyContinue)) {
    throw "rustc not found. Install Rust from https://rustup.rs first."
}

rustc -O "$PSScriptRoot\win_input_peer.rs" -o $OutPath
Write-Host "Built: $OutPath" -ForegroundColor Green
