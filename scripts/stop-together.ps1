# Stop all Together Windows & Mac bridge processes cleanly
param(
    [string]$SshHost = "mac",
    [int]$DeskflowPort = 24800,
    [int]$AudioPort = 24801
)

Stop-Process -Name "deskflow-core" -Force -ErrorAction SilentlyContinue
Stop-Process -Name "deskflow" -Force -ErrorAction SilentlyContinue
Stop-Process -Name "win-audio-rx" -Force -ErrorAction SilentlyContinue
Get-CimInstance Win32_Process -Filter "Name='ssh.exe'" |
    Where-Object {
        $_.CommandLine -like "*${DeskflowPort}:127.0.0.1:${DeskflowPort}*" -or
        $_.CommandLine -like "*${AudioPort}:127.0.0.1:${AudioPort}*"
    } |
    ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }

ssh -o BatchMode=yes -o ConnectTimeout=3 $SshHost 'UID_NUM=$(id -u); launchctl bootout gui/$UID_NUM ~/Library/LaunchAgents/com.deskflow.client.plist 2>/dev/null || true; pkill -f Deskflow 2>/dev/null || true; pkill -f MacAudioBridge 2>/dev/null || true' 2>$null

Write-Host "Together stopped cleanly on Windows and Mac." -ForegroundColor Green
