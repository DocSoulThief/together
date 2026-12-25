# Together

> 一根网线（或 Wi-Fi）让 **Windows 主机** 与 **MacBook** 彻底融为一体：**自研对称 P2P 双向同时跨屏键鼠 + 零驱动 48kHz 无损立体声音频桥**，`<1ms` 极速响应，无需任何第三方 KVM 或虚拟声卡驱动。

## 核心特性

- **自研对称 P2P 双向同时跨屏键鼠（`input-bridge/` v3.0）**
  - **真正的无主从双向同时控制**：不区分 Server/Client——**Windows 鼠标/键盘往左滑直接控制 Mac**，**同时 Mac 触控板/键盘往右滑直接控制 Windows**，无需手动切换主控端。
  - **物理输入秒收回（零光标冲突）**：当一端正在控制另一端时，只要伸手摸另一端的物理鼠标、触控板或键盘，立刻触发 `RECLAIM` 协议，瞬间收回本地控制权，绝不打架。
  - **Windows Raw Input + 屏幕边缘停靠**：Windows 端（`win_input_peer.rs`，零依赖纯 Rust 单文件 ~240 KB）使用 `WM_INPUT` 读取未裁剪高 DPI 硬件鼠标增量，光标停靠在屏幕边缘而非画面正中，彻底告别居中残留光标。
  - **macOS 原生 `CGEventTap` + 菜单栏控制**：macOS 端（`mac_input_peer.m`，原生 Objective-C/CoreGraphics）支持流畅拖拽、像素级触控板滚动与 USB HID 标准键位映射。
  - **双端托盘 / 菜单栏实时开关**：支持一键暂停、互换 `Ctrl ↔ Win/Cmd` 键位、反转自然滚动方向；内置紧急退出快捷键（Windows `Ctrl+Alt+Esc` / macOS `Ctrl+Option+Esc`），永不锁死。
- **零驱动 Mac → Windows 无损音频桥（`audio-bridge/` v2.0）**
  - **双端原生托盘 / 菜单栏实时切换**：Windows 右下角托盘与 macOS 菜单栏（`🔊`）均可实时切换播放模式（`Mac + Windows 同时播放` / `仅 Windows` / `仅 Mac 本地`）以及任意 Windows/Mac 输出设备，双端通过独立控制信道（`24802`）同步。
  - **严格按连接生命周期管理**：Windows 断开或切至仅 Mac 播放时瞬间销毁 CoreAudio Tap，100% 恢复蓝牙耳机/扬声器路由，内置 44.1kHz ↔ 48kHz 线性重采样。
- **双独立 SSH 反向隧道分流 + 千兆直连优先（`scripts/`）**
  - `24803`（`IPQoS=lowdelay`，P2P 双向键鼠专用）与 `24801+24802`（音频与控制专用）彻底隔离，避免音频流拖慢鼠标；原生绕过 macOS 局域网隐私限制与 Windows TUN/VPN 路由冲突。
  - 自动探测千兆网线直连（`169.254.x.x` + `BindAddress`），拔掉网线自动降级至 Wi-Fi。

## 目录结构

```text
together/
├── input-bridge/
│   ├── windows/
│   │   ├── win_input_peer.rs   # 零依赖 Rust Windows P2P 键鼠端（Raw Input + WH_MOUSE_LL/KB + 托盘）
│   │   └── build.ps1           # 单命令编译 win-input-peer.exe
│   └── macos/
│       ├── mac_input_peer.m    # 原生 ObjC macOS P2P 键鼠端（CGEventTap + CGEventPost + 菜单栏）
│       └── build.sh            # 编译并打包为 /Applications/MacInputBridge.app
├── audio-bridge/
│   ├── windows/
│   │   ├── win_audio_rx.rs     # 零依赖 Rust 48kHz 立体声 PCM 接收端 + 托盘控制
│   │   └── build.ps1           # 单命令编译 win-audio-rx.exe
│   └── macos/
│       ├── mac_audio_tx.m      # macOS 14.2+ CoreAudio Process Tap 发送端 + 菜单栏控制
│       └── build.sh            # 编译并打包为 /Applications/MacAudioBridge.app
├── configs/                    # 可选：传统 Deskflow 参考配置模板
├── scripts/
│   ├── start-together.ps1      # 一键启动（自动选网线/Wi-Fi + 双隧道 + 双向键鼠 + 音频）
│   └── stop-together.ps1       # 一键停止双端服务
├── LICENSE
└── README.md
```

## 快速开始

### 1. 前置准备
- **Windows**：已安装 Rust (`rustc`) 与 OpenSSH Client；
- **macOS**：macOS 14.2+（Apple Silicon 或 Intel），已开启远程登录（SSH）并配置免密登录；
- 在 Windows `~/.ssh/config` 中配置你的 SSH 别名（例如直连网线 `mac-eth` 与 Wi-Fi `mac`）。

### 2. 编译双端组件
- **Windows**：
  ```powershell
  .\input-bridge\windows\build.ps1
  .\audio-bridge\windows\build.ps1
  ```
- **macOS**：
  ```bash
  ./input-bridge/macos/build.sh
  ./audio-bridge/macos/build.sh
  ```
  > 首次在 macOS 启动 `MacInputBridge.app` 时，请在「系统设置 → 隐私与安全性 → 辅助功能」中勾选 `MacInputBridge` 即可启用跨屏键鼠捕获。

### 3. 一键启动与停止
```powershell
# 一键启动双向 P2P 跨屏键鼠（默认 Mac 在左侧）+ 双向可控音频桥
.\scripts\start-together.ps1

# 可选参数：Mac 在右侧 / 互换 Ctrl 与 Cmd / 连接时静音 Mac 本地扬声器
.\scripts\start-together.ps1 -MacEdge right -SwapCmdCtrl -MuteMacLocal

# 一键停止双端服务
.\scripts\stop-together.ps1
```

## 使用限制与开源协议

本项目基于 **MIT License + 禁止 Claude 蒸馏附加条款** 发布，详见 [LICENSE](LICENSE)。

> **禁止 Claude 蒸馏声明（No Claude Distillation）**：  
> 严禁将本仓库的任何源代码、文档、提交记录、Issue 或衍生数据用于 Anthropic Claude 模型（及任何 Claude 衍生模型/服务）的训练、微调、对齐或知识蒸馏。
