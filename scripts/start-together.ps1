# Together v3.0 — One-click Launcher (Windows)
# Launches:
#   1. Dedicated low-latency SSH reverse tunnel for Symmetric P2P InputBridge (24803)
#   2. Separate SSH reverse tunnel for Lossless 48kHz AudioBridge v2.0 (24801 + 24802)
#   3. Windows win-input-peer.exe (P2P KB/Mouse) + win-audio-rx.exe (AudioBridge Tray)
#   4. macOS MacInputBridge.app (P2P KB/Mouse Menu Bar) + MacAudioBridge.app (AudioBridge Menu Bar)
param(
    [string]$SshEthHost = "mac-eth",
    [string]$SshFallbackHost = "mac",
    [string]$InputPeerExe = "$PSScriptRoot\..\bin\win-input-peer.exe",
    [string]$AudioRxExe = "$PSScriptRoot\..\bin\win-audio-rx.exe",
    [ValidateSet("left", "right")]
    [string]$MacEdge = "left",
    [switch]$MuteMacLocal,
    [switch]$SwapCmdCtrl,
    [switch]$NoAudio
)
$ErrorActionPreference = "Continue"
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8

Write-Host "=== Starting Together v3.0 (Symmetric P2P InputBridge + AudioBridge) ===" -ForegroundColor Cyan

# 1. Auto-detect best SSH link (prefer 1Gbps direct Ethernet; auto-refresh link-local IP; fallback to Wi-Fi)
$winEthIp = (Get-NetIPAddress -AddressFamily IPv4 -ErrorAction SilentlyContinue | Where-Object { $_.IPAddress -like "169.254.*" -and ($_.InterfaceAlias -match "以太网|Ethernet") } | Select-Object -First 1 -ExpandProperty IPAddress)
$sshCfgPath = "$env:USERPROFILE\.ssh\config"
if ($winEthIp -and (Test-Path $sshCfgPath)) {
    $cfg0 = [System.IO.File]::ReadAllText($sshCfgPath, [System.Text.Encoding]::UTF8)
    if ($cfg0 -match "Host\s+$([regex]::Escape($SshEthHost))[\r\n]+\s+HostName\s+[^\r\n]+[\r\n]+\s+BindAddress\s+") {
        $cfg0 = $cfg0 -replace "(Host\s+$([regex]::Escape($SshEthHost))[\r\n]+\s+HostName\s+[^\r\n]+[\r\n]+\s+BindAddress\s+)[^\r\n]+", "`${1}$winEthIp"
        [System.IO.File]::WriteAllText($sshCfgPath, $cfg0, (New-Object System.Text.UTF8Encoding $false))
    }
}

$sshTarget = $SshEthHost
$null = ssh -o BatchMode=yes -o ConnectTimeout=2 $SshEthHost "exit" 2>$null
if ($LASTEXITCODE -ne 0) {
    $ifOut = (ssh -o BatchMode=yes -o ConnectTimeout=4 $SshFallbackHost "ifconfig" 2>$null) -join "`n"
    $ethIp = if ($ifOut -match "inet\s+(169\.254\.\d+\.\d+)") { $Matches[1] } else { "" }
    if ($ethIp -match "^169\.254\.\d+\.\d+$" -and (Test-Path $sshCfgPath)) {
        $cfg = [System.IO.File]::ReadAllText($sshCfgPath, [System.Text.Encoding]::UTF8)
        $cfg = $cfg -replace "(Host\s+$([regex]::Escape($SshEthHost))[\r\n]+\s+HostName\s+)[^\r\n]+", "`${1}$ethIp"
        [System.IO.File]::WriteAllText($sshCfgPath, $cfg, (New-Object System.Text.UTF8Encoding $false))
        $null = ssh -o BatchMode=yes -o ConnectTimeout=2 $SshEthHost "exit" 2>$null
        if ($LASTEXITCODE -ne 0) { $sshTarget = $SshFallbackHost }
    } else {
        $sshTarget = $SshFallbackHost
    }
}
Write-Host "Selected link: $sshTarget" -ForegroundColor Green

# 2. Stop previous instances
& "$PSScriptRoot\stop-together.ps1" -SshTarget $sshTarget -Quiet
Start-Sleep -Milliseconds 400

# 3. Start isolated SSH tunnels: 24803 (P2P Input, IPQoS=lowdelay) and 24801+24802 (Audio + control)
Start-Process -FilePath "ssh.exe" `
    -ArgumentList "-N","-o","BatchMode=yes","-o","ServerAliveInterval=10","-o","ServerAliveCountMax=3","-o","IPQoS=lowdelay","-R","24803:127.0.0.1:24803",$sshTarget `
    -WindowStyle Hidden

if (-not $NoAudio -and (Test-Path $AudioRxExe)) {
    Start-Process -FilePath "ssh.exe" `
        -ArgumentList "-N","-o","BatchMode=yes","-o","ServerAliveInterval=10","-o","ServerAliveCountMax=3","-R","24801:127.0.0.1:24801","-R","24802:127.0.0.1:24802",$sshTarget `
        -WindowStyle Hidden
    Start-Process -FilePath $AudioRxExe -ArgumentList "127.0.0.1:24801","127.0.0.1:24802","--no-tray"
}

# 4. Launch Windows P2P InputBridge (with ChaCha20 Encrypted UDP Fast Path on port 24806)
if (-not (Test-Path $InputPeerExe)) {
    throw "win-input-peer.exe not found at $InputPeerExe. Run input-bridge\windows\build.ps1 first."
}
$keyBytes = New-Object byte[] 32
[System.Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($keyBytes)
$udpKey = ($keyBytes | ForEach-Object { $_.ToString("x2") }) -join ""

# Pick matching Windows IP for Mac UDP fast path (Ethernet 169.254.x.x when wired, real WLAN/LAN IP when on Wi-Fi)
$winUdpIp = if ($sshTarget -eq $SshEthHost -and $winEthIp) {
    $winEthIp
} else {
    (Get-NetIPAddress -AddressFamily IPv4 -ErrorAction SilentlyContinue |
        Where-Object {
            $_.IPAddress -notlike "127.*" -and
            $_.IPAddress -notlike "169.254.*" -and
            $_.IPAddress -notlike "198.18.*" -and
            $_.IPAddress -notlike "100.*" -and
            $_.IPAddress -notlike "192.168.137.*" -and
            $_.InterfaceAlias -match "WLAN|Wi-Fi|以太网|Ethernet"
        } |
        Select-Object -First 1 -ExpandProperty IPAddress)
}

$winPeerArgs = @("--listen","127.0.0.1:24803","--peer-edge",$MacEdge,"--udp-port","24806","--udp-key",$udpKey,"--no-tray")
if ($SwapCmdCtrl) { $winPeerArgs += "--swap-cmd-ctrl" }
Start-Process -FilePath $InputPeerExe -ArgumentList $winPeerArgs -Verb RunAs
Start-Sleep -Milliseconds 800

# 5. Launch macOS P2P InputBridge + AudioBridge
$macPeerEdge = if ($MacEdge -eq "left") { "right" } else { "left" }
$inputArgs = "--args --connect 127.0.0.1:24803 --peer-edge $macPeerEdge"
if ($winUdpIp) { $inputArgs += " --udp-target ${winUdpIp}:24806 --udp-key $udpKey" }
if ($SwapCmdCtrl) { $inputArgs += " --swap-cmd-ctrl" }

$remoteCmd = "open -n -a /Applications/MacInputBridge.app $inputArgs"
if (-not $NoAudio) {
    $audioArgs = if ($MuteMacLocal) { "--args --mute-local --no-menubar" } else { "--args --keep-local --no-menubar" }
    $remoteCmd += "; open -n -a /Applications/MacAudioBridge.app $audioArgs"
}
ssh -o BatchMode=yes -o ConnectTimeout=5 $sshTarget $remoteCmd 2>$null

Write-Host "Together v3.0 is running ($sshTarget): Win <-> Mac simultaneous P2P input ready!" -ForegroundColor Green
