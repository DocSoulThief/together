# Together: One-click Windows <-> Mac Cross-Screen KB/Mouse (Deskflow) + Lossless Audio Bridge
# Features:
#   - Auto-selects <1ms direct Gigabit Ethernet SSH alias (default: mac-eth), with Wi-Fi fallback (default: mac)
#   - Automatically refreshes 169.254.x.x link-local IP & BindAddress (immune to TUN/VPN routing conflicts)
#   - Uses TWO independent SSH reverse tunnels: 24800 (IPQoS=lowdelay for mouse/KB) + 24801 (48kHz stereo PCM audio)
#   - Keeps Mac local audio (Bluetooth headphones / speakers) UNMUTED by default; pass -MuteMacLocal to mute Mac while connected
param(
    [string]$EthSshHost = "mac-eth",
    [string]$WifiSshHost = "mac",
    [string]$EthernetAdapterName = "Ethernet",
    [string]$DeskflowExe = "$PSScriptRoot\..\dist\deskflow\deskflow.exe",
    [string]$AudioRxExe = "$PSScriptRoot\..\audio-bridge\windows\win-audio-rx.exe",
    [int]$DeskflowPort = 24800,
    [int]$AudioPort = 24801,
    [int]$AudioCtrlPort = 24802,
    [switch]$MuteMacLocal,
    [switch]$NoAudio,
    [switch]$NoElevate
)

$ErrorActionPreference = "Continue"
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8

Write-Host "=== Together: Starting Win <-> Mac Keyboard/Mouse + Audio Bridge ===" -ForegroundColor Cyan

# 1. Auto-sync Windows Ethernet BindAddress (if Ethernet adapter is up)
$sshCfgPath = "$env:USERPROFILE\.ssh\config"
$winEthIp = (Get-NetIPAddress -InterfaceAlias $EthernetAdapterName -AddressFamily IPv4 -ErrorAction SilentlyContinue |
    Select-Object -First 1 -ExpandProperty IPAddress)
if (-not $winEthIp) {
    $winEthIp = (Get-NetIPAddress -AddressFamily IPv4 -ErrorAction SilentlyContinue |
        Where-Object { $_.IPAddress -like "169.254.*" -and $_.InterfaceAlias -notlike "*Bluetooth*" -and $_.InterfaceAlias -notlike "*Local Area Connection*" } |
        Select-Object -First 1 -ExpandProperty IPAddress)
}
if ($winEthIp -and (Test-Path $sshCfgPath)) {
    $cfg0 = [System.IO.File]::ReadAllText($sshCfgPath, [System.Text.Encoding]::UTF8)
    $escHost = [regex]::Escape($EthSshHost)
    if ($cfg0 -match "Host\s+$escHost[\r\n]+[\s\S]*?BindAddress\s+[^\r\n]+") {
        $cfg0 = $cfg0 -replace "(Host\s+$escHost[\r\n]+\s+HostName\s+[^\r\n]+[\r\n]+\s+BindAddress\s+)[^\r\n]+", "`${1}$winEthIp"
        [System.IO.File]::WriteAllText($sshCfgPath, $cfg0, (New-Object System.Text.UTF8Encoding $false))
    }
}

# 2. Detect best SSH transport (prefer direct Ethernet; refresh link-local IP via Wi-Fi if changed; fallback to Wi-Fi)
$sshTarget = $EthSshHost
$null = ssh -o BatchMode=yes -o ConnectTimeout=2 $EthSshHost "exit" 2>$null
if ($LASTEXITCODE -ne 0) {
    Write-Host "Probing Mac link-local Ethernet IP via $WifiSshHost..." -ForegroundColor Yellow
    $ifOut = (ssh -o BatchMode=yes -o ConnectTimeout=4 $WifiSshHost "ifconfig" 2>$null) -join "`n"
    $macEthIp = if ($ifOut -match "inet\s+(169\.254\.\d+\.\d+)") { $Matches[1] } else { "" }
    if ($macEthIp -match "^169\.254\.\d+\.\d+$" -and (Test-Path $sshCfgPath)) {
        $cfg = [System.IO.File]::ReadAllText($sshCfgPath, [System.Text.Encoding]::UTF8)
        $escHost = [regex]::Escape($EthSshHost)
        $cfg = $cfg -replace "(Host\s+$escHost[\r\n]+\s+HostName\s+)[^\r\n]+", "`${1}$macEthIp"
        [System.IO.File]::WriteAllText($sshCfgPath, $cfg, (New-Object System.Text.UTF8Encoding $false))
        Write-Host "Updated $EthSshHost -> $macEthIp" -ForegroundColor Green
        $null = ssh -o BatchMode=yes -o ConnectTimeout=2 $EthSshHost "exit" 2>$null
        if ($LASTEXITCODE -ne 0) {
            $sshTarget = $WifiSshHost
        }
    } else {
        Write-Host "Direct Ethernet unavailable, falling back to $WifiSshHost..." -ForegroundColor Yellow
        $sshTarget = $WifiSshHost
    }
}
Write-Host "Active transport: $sshTarget" -ForegroundColor Green

# 3. Clean up stale local Deskflow / AudioBridge / SSH tunnels
Stop-Process -Name "deskflow-core" -Force -ErrorAction SilentlyContinue
Stop-Process -Name "deskflow" -Force -ErrorAction SilentlyContinue
Stop-Process -Name "win-audio-rx" -Force -ErrorAction SilentlyContinue
Get-CimInstance Win32_Process -Filter "Name='ssh.exe'" |
    Where-Object {
        $_.CommandLine -like "*${DeskflowPort}:127.0.0.1:${DeskflowPort}*" -or
        $_.CommandLine -like "*${AudioPort}:127.0.0.1:${AudioPort}*" -or
        $_.CommandLine -like "*${AudioCtrlPort}:127.0.0.1:${AudioCtrlPort}*"
    } |
    ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
Start-Sleep -Milliseconds 400

# 4. Start TWO separate SSH reverse tunnels (mouse/KB isolated from continuous audio)
Start-Process -FilePath "ssh.exe" `
    -ArgumentList "-N","-o","ExitOnForwardFailure=yes","-o","ServerAliveInterval=30","-o","IPQoS=lowdelay","-R","${DeskflowPort}:127.0.0.1:${DeskflowPort}",$sshTarget `
    -WindowStyle Hidden

if (-not $NoAudio -and (Test-Path $AudioRxExe)) {
    Start-Process -FilePath "ssh.exe" `
        -ArgumentList "-N","-o","ExitOnForwardFailure=yes","-o","ServerAliveInterval=30","-R","${AudioPort}:127.0.0.1:${AudioPort}","-R","${AudioCtrlPort}:127.0.0.1:${AudioCtrlPort}",$sshTarget `
        -WindowStyle Hidden
    Start-Process -FilePath $AudioRxExe -ArgumentList "127.0.0.1:$AudioPort","127.0.0.1:$AudioCtrlPort"
}

# 5. Start Windows Deskflow Server (elevated by default so parked center cursor hides cleanly on Win11)
if (Test-Path $DeskflowExe) {
    if ($NoElevate) {
        Start-Process -FilePath $DeskflowExe
    } else {
        Start-Process -FilePath $DeskflowExe -Verb RunAs
    }
    Start-Sleep -Seconds 2
} else {
    Write-Warning "Deskflow not found at $DeskflowExe. Pass -DeskflowExe <path> or install Deskflow."
}

# 6. Start Mac Deskflow client + MacAudioBridge.app
$audioCmd = ""
if (-not $NoAudio) {
    $audioArgs = if ($MuteMacLocal) { "--args --mute-local" } else { "--args --keep-local" }
    $audioCmd = "; pkill -f MacAudioBridge 2>/dev/null || true; open -n -a /Applications/MacAudioBridge.app $audioArgs"
}
ssh -o BatchMode=yes -o ConnectTimeout=5 $sshTarget "UID_NUM=`$(id -u); pkill -f Deskflow 2>/dev/null || true; sleep 0.3; launchctl kickstart -k gui/`$UID_NUM/com.deskflow.client 2>/dev/null || open -a /Applications/Deskflow.app${audioCmd}" 2>$null

Write-Host "Together is running over [$sshTarget]." -ForegroundColor Green
Start-Sleep -Seconds 2
