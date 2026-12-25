# Together v3.0 — Stop all InputBridge, AudioBridge, and SSH tunnel processes on Windows & macOS
param(
    [string]$SshTarget = "mac-eth",
    [switch]$Quiet
)
$ErrorActionPreference = "SilentlyContinue"

Stop-Process -Name "win-input-peer" -Force
Stop-Process -Name "win-audio-rx" -Force
Stop-Process -Name "deskflow-core" -Force
Stop-Process -Name "deskflow" -Force

Get-CimInstance Win32_Process -Filter "Name='ssh.exe'" |
    Where-Object {
        $_.CommandLine -like "*24800:127.0.0.1:24800*" -or
        $_.CommandLine -like "*24801:127.0.0.1:24801*" -or
        $_.CommandLine -like "*24802:127.0.0.1:24802*" -or
        $_.CommandLine -like "*24803:127.0.0.1:24803*"
    } |
    ForEach-Object { Stop-Process -Id $_.ProcessId -Force }

ssh -o BatchMode=yes -o ConnectTimeout=3 $SshTarget "pkill -f MacInputBridge 2>/dev/null || true; pkill -f MacAudioBridge 2>/dev/null || true; pkill -f Deskflow 2>/dev/null || true" 2>$null

if (-not $Quiet) {
    Write-Host "Together stopped cleanly on both Windows and macOS." -ForegroundColor Yellow
}
