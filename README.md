# Together

> 一根网线（或 Wi-Fi）让 **Windows 主机** 与 **MacBook** 共享一套 **键鼠 + 双向剪贴板 + 48kHz 无损立体声音频**——键鼠与耳机全插在 Windows 上，零虚拟声卡驱动，`<1ms` 跨屏协同。

## 核心特性

- **零驱动 Mac → Windows 无损音频桥（`audio-bridge/` v2.0）**
  - **双端原生托盘 / 菜单栏实时切换**：
    - **Windows 右下角系统托盘** 与 **macOS 右上角菜单栏（`🔊`）** 均支持实时切换：
      1. **声音播放位置**：`Mac + Windows 同时播放`（默认）/ `仅 Windows 播放（静音 Mac）` / `仅 Mac 本地播放（暂停转发）`；
      2. **Windows 播放设备**：实时枚举并热切换 Windows 任意耳机/音箱（无需断连）；
      3. **Mac 播放设备**：实时枚举并切换 Mac 系统默认输出设备（蓝牙耳机 / 内置扬声器 / USB 声卡）；
    - 双端状态通过独立控制信道（`24802`）双向实时同步，在任意一台电脑上切换，另一台立刻生效。
  - **严格按连接生命周期管理**：Windows 未连接或切至“仅 Mac 本地播放”时不创建任何音频 Tap；断开瞬间自动销毁 Tap，100% 恢复 Mac 本地音频路由。
  - **蓝牙/多设备自适应**：监听 `kAudioHardwarePropertyDefaultOutputDevice` 与热插拔事件，内置 44.1kHz ↔ 48kHz 线性重采样。
  - **Windows 端（`win_audio_rx.rs`）**：零外部依赖纯 Rust 原生 `winmm` + Win32 托盘，单文件编译仅 ~220 KB。
- **跨屏键鼠 + 剪贴板整合（`scripts/` + `configs/`）**
  - 结合开源 [Deskflow](https://github.com/deskflow/deskflow)（按需从官方 Release 获取），提供开箱即用的配置模板与一键启动/停止脚本。
  - **双独立 SSH 反向隧道分流**：`24800`（`IPQoS=lowdelay`，键鼠专用）与 `24801`（音频专用）彻底隔离，避免持续音频流造成鼠标延迟；同时原生绕过 macOS 局域网隐私限制与 Windows TUN/VPN 路由冲突。
  - **千兆直连优先 + Wi-Fi 自动降级**：自动识别并刷新 `169.254.x.x` 直连网线地址与 `BindAddress`，拔掉网线自动无缝切回 Wi-Fi。

## 目录结构

```text
together/
├── audio-bridge/
│   ├── macos/
│   │   ├── mac_audio_tx.m      # macOS 14.2+ CoreAudio Process Tap 发送端
│   │   └── build.sh            # 编译并打包为 /Applications/MacAudioBridge.app
│   └── windows/
│       ├── win_audio_rx.rs     # 零依赖 Rust 48kHz 立体声 PCM 接收端
│       └── build.ps1           # 单命令编译 win-audio-rx.exe
├── configs/
│   ├── Deskflow.windows.conf.example
│   ├── deskflow-server.conf.example
│   └── Deskflow.macos.conf.example
├── scripts/
│   ├── start-together.ps1      # 一键启动（自动选网线/Wi-Fi + 双隧道 + 键鼠 + 音频）
│   └── stop-together.ps1       # 一键停止双端服务
├── LICENSE
└── README.md
```

## 快速开始

### 1. 前置准备
- **Windows**：已安装 Rust (`rustc`)、OpenSSH Client，并从 [Deskflow Releases](https://github.com/deskflow/deskflow/releases/latest) 下载便携版；
- **macOS**：macOS 14.2+（Apple Silicon 或 Intel），已开启远程登录（SSH）并配置免密登录，已安装 `/Applications/Deskflow.app`；
- 在 Windows `~/.ssh/config` 中配置你的 SSH 别名（例如直连网线 `mac-eth` 与 Wi-Fi `mac`）。

### 2. 编译无损音频桥
- **Windows**：
  ```powershell
  .\audio-bridge\windows\build.ps1
  ```
- **macOS**：
  ```bash
  ./audio-bridge/macos/build.sh
  # 可选：指定本机签名证书以永久保留系统音频录制权限
  CODESIGN_IDENTITY="Your Signing Cert" ./audio-bridge/macos/build.sh
  ```

### 3. 配置并一键启动
1. 参考 `configs/*.example` 放入 Windows Deskflow 的 `settings/` 与 Mac 的 `~/Library/Deskflow/Deskflow.conf`；
2. 在 Windows 执行一键启动：
   ```powershell
   # 默认：Mac 本地输出与 Windows 耳机同时播放
   .\scripts\start-together.ps1 -DeskflowExe "C:\path\to\deskflow.exe"

   # 可选：连接 Windows 时静音 Mac 本地扬声器（断开自动恢复）
   .\scripts\start-together.ps1 -DeskflowExe "C:\path\to\deskflow.exe" -MuteMacLocal
   ```
3. 运行时可在 Mac 终端热切换本地静音状态（不中断转发）：
   ```bash
   kill -USR1 $(pgrep MacAudioBridge)
   ```
4. 一键停止：
   ```powershell
   .\scripts\stop-together.ps1
   ```

## 使用限制与开源协议

本项目基于 **MIT License + 禁止 Claude 蒸馏附加条款** 发布，详见 [LICENSE](LICENSE)。

> **禁止 Claude 蒸馏声明（No Claude Distillation）**：  
> 严禁将本仓库的任何源代码、文档、提交记录、Issue 或衍生数据用于 Anthropic Claude 模型（及任何 Claude 衍生模型/服务）的训练、微调、对齐或知识蒸馏。
