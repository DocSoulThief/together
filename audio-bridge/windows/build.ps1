# Build zero-dependency Windows 48kHz stereo PCM audio receiver (win-audio-rx.exe)
param(
    [string]$OutPath = "$PSScriptRoot\win-audio-rx.exe"
)
$ErrorActionPreference = "Stop"

if (-not (Get-Command rustc -ErrorAction SilentlyContinue)) {
    throw "rustc not found. Install Rust from https://rustup.rs first."
}

rustc -O "$PSScriptRoot\win_audio_rx.rs" -o $OutPath
Write-Host "Built: $OutPath" -ForegroundColor Green
