# Build zero-dependency Together Control Hub (together-hub.exe)
param(
    [string]$OutPath = "$PSScriptRoot\together-hub.exe"
)
$ErrorActionPreference = "Stop"

if (-not (Get-Command rustc -ErrorAction SilentlyContinue)) {
    throw "rustc not found. Install Rust from https://rustup.rs first."
}

rustc -O "$PSScriptRoot\together_hub.rs" -o $OutPath
Write-Host "Built: $OutPath" -ForegroundColor Green
