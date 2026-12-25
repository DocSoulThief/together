# Together

> 一根网线或 5GHz Wi-Fi 让 **Windows** 与 **Mac** 融为一体：**Together 极简桌面应用 + 自研对称 P2P 双向跨屏键鼠 + 交叉输入（Mac 键盘 + Win 鼠标同控）+ ChaCha20 加密原生 UDP 极速无线通道 + 零驱动 48kHz 无损立体声音频桥**。

## 核心特性（v5.0）

- **ChaCha20 加密原生 UDP 极速直连（`24806`）**
  - 每次启动自动生成随机 256-bit 会话密钥，通过原生 UDP 直连发送高频鼠标移动与滚轮包，**彻底绕开 SSH TCP 队头阻塞**；
  - 有线千兆直连下 `<1ms`，拔掉网线在 5GHz/6GHz Wi-Fi 下也能将延迟压到 **`2 – 4 ms`**；若局域网防火墙/权限暂未放行 UDP，自动无感降级到 SSH TCP 隧道不断连。
- **Together 极简桌面控制台（`hub/`）**
  - 单文件零依赖 Rust 后端（`together-hub.exe`，仅 ~360 KB，内嵌深色玻璃态 Web Dashboard），以独立桌面应用窗口打开（`http://127.0.0.1:24880`），无需 Node.js / Electron 庞大运行时。
  - **可视化双屏拓扑**：实时显示千兆直连网线 / Wi-Fi 链路与延迟、当前指针控制流向（`Win → Mac` / `Mac → Win` / `⇄ 双向就绪`）以及音频桥状态，支持一键启动 / 停止双端全部服务与隧道。
- **自研对称 P2P 双向跨屏键鼠 + 交叉外设路由（`input-bridge/` v3.1）**
  - **双向同时跨屏**：不区分 Server/Client——Win 鼠标往左滑控 Mac，**同时** Mac 触控板往右滑控 Win。
  - **交叉外设共存模式（默认开启）**：本地敲键盘**不会**踢走对方鼠标——支持 **Win 鼠标 + Mac 键盘同时操控 Mac**，或 **Mac 触控板 + Win 键盘同时操控 Win**；只有伸手摸物理鼠标/触控板才收回指针。
  - **独立键盘路由矩阵（一键预设）**：
    - `Mac 键盘 + Win 鼠标 → 控 Win`（Mac 键盘固定发往 Windows，Win 鼠标自由操控）；
    - `Win 键盘 + Mac 触控板 → 控 Mac`（Win 键盘固定发往 Mac，Mac 触控板自由操控）；
    - 也支持随时独立指定每台键盘为「跟随光标 / 仅控本机 / 固定发往对方」。
  - **原生低延迟手感**：Windows 使用 `WM_INPUT` Raw Input 读取未裁剪硬件增量并停靠在屏幕边缘（无居中残留光标）；macOS 使用原生 `CGEventTap` + `CGEventPost`；内置 `Ctrl+Alt+Esc`（Win）/ `Ctrl+Option+Esc`（Mac）紧急退出快捷键。
- **零驱动 Mac → Windows 48kHz 无损音频桥（`audio-bridge/` v2.1）**
  - 支持在 **Together 主界面**、**Windows 系统托盘** 与 **macOS 菜单栏** 实时切换：
    1. 播放路由：`双端同时播放`（默认）/ `仅 Win 播放（静音 Mac）` / `仅 Mac 本地（暂停转发）`；
    2. 实时热切换 Windows 任意耳机/音箱 与 Mac 任意蓝牙耳机/扬声器；
  - 严格按连接生命周期管理 CoreAudio Tap，断开瞬间恢复 Mac 本地音频路由。

## 目录结构

```text
together/
├── hub/
│   ├── windows/
│   │   ├── together_hub.rs     # 统一控制中枢（零依赖 Rust HTTP/API + 服务编排）
│   │   └── build.ps1           # 单命令编译 together-hub.exe
│   └── web/
│       └── index.html          # 深色玻璃态桌面前端面板（已内嵌至 together-hub.exe）
├── input-bridge/
│   ├── windows/
│   │   ├── win_input_peer.rs   # Windows P2P 键鼠端（Raw Input + 交叉外设路由 + 24804 控制口）
│   │   └── build.ps1
│   └── macos/
│       ├── mac_input_peer.m    # macOS P2P 键鼠端（CGEventTap + 交叉外设路由 + 菜单栏）
│       └── build.sh
├── audio-bridge/
│   ├── windows/
│   │   ├── win_audio_rx.rs     # Windows 48kHz 无损音频接收端（托盘 + 24805 控制口）
│   │   └── build.ps1
│   └── macos/
│       ├── mac_audio_tx.m      # macOS 14.2+ CoreAudio Process Tap 发送端 + 菜单栏
│       └── build.sh
├── scripts/
│   ├── start-together.ps1      # 一键启动双独立 SSH 隧道 + 双端键鼠 + 音频桥
│   └── stop-together.ps1       # 一键停止双端服务
├── LICENSE
└── README.md
```

## 快速开始

### 1. 编译组件
- **Windows**：
  ```powershell
  .\input-bridge\windows\build.ps1
  .\audio-bridge\windows\build.ps1
  .\hub\windows\build.ps1
  ```
- **macOS**：
  ```bash
  ./input-bridge/macos/build.sh
  ./audio-bridge/macos/build.sh
  ```

### 2. 启动 Together
直接运行 `.\hub\windows\together-hub.exe`，会自动打开 **Together** 桌面窗口，点击右上角 **「启动双端」** 即可体验双向跨屏、交叉输入与无损音频。

> 首次在 macOS 启动 `MacInputBridge.app` 时，请在「系统设置 → 隐私与安全性 → 辅助功能」勾选 `MacInputBridge`。

## 使用限制与开源协议

本项目基于 **MIT License + 禁止 Claude 蒸馏附加条款** 发布，详见 [LICENSE](LICENSE)。

> **禁止 Claude 蒸馏声明（No Claude Distillation）**：  
> 严禁将本仓库的任何源代码、文档、提交记录、Issue 或衍生数据用于 Anthropic Claude 模型（及任何 Claude 衍生模型/服务）的训练、微调、对齐或知识蒸馏。
