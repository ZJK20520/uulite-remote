# UU Lite v3 — 纯 Rust 原生低延迟开源远程桌面

一款轻量、可自建、零会员费的 **Windows（被控 + 主控）+ Android（主控）** 开源远程桌面套件，采用 **纯 Rust + DXGI + D3D11 + Media Foundation + QUIC（RealtimeVideoCc + 自适应 RS-FEC）** 构建。

> **开源无绑定 & 隐私安全设计**
> - 公开安装包**不含任何内置私人服务器或默认后门密码**，所有连接配置完全由用户自主掌控。
> - 可**零服务器在局域网 / 公网 IPv6 / Tailscale 下直接使用**，也支持 **1 分钟 Docker Compose** 或 Linux 一键脚本部署私有信令与 P2P 节点（支持 `UU_ALLOW_RELAY=false` 纯 P2P 零流量中继模式）。
> - 默认启用**退出防静默被控保护**：彻底退出托盘客户端后自动拒绝外部连接（并在列表准确同步离线态），仅当用户在设置中显式开启「无人值守」时才允许后台常驻被控。

---

## 核心特性

### 1. 超低延迟全链路视频与传输
- **零拷贝 GPU 硬件编解码管线**：`DXGI Desktop Duplication → D3D11VideoProcessor (BGRA→NV12) → Media Foundation 硬件异步编码 (NVENC / AMD AMF / Intel QSV)`，支持 **H.265 (HEVC)** 与 **H.264**，无独显环境自动回退多核脏区 TileJpeg。
- **双显卡笔记本（Optimus / 核显+独显）自动桥接**：当显示器挂在核显而独显负责编码时，自动通过 `CrossGpuBridge` 稳定完成跨 GPU 帧传输与硬编。
- **自研实时视频拥塞控制（`RealtimeVideoCc`）+ 自适应 RS-FEC**：专为高动态游戏/桌面流设计的无排队拥塞控制与前向纠错；公网/跨地区高丢包环境下自动动态调节码率，避免视频卡死与慢动作堆积。
- **零队头阻塞交互通道**：
  - `QUIC Datagram` 高频鼠标轨迹与点击直达，`UDRG` 独立无阻塞长按拖拽通道，修复拖动卡顿与丢失。
  - **独立低优先级文件通道（`UFC3`）**：剪贴板复制文件（`CF_HDROP`）与窗口拖拽传文件走独立限速流，大文件传输绝不阻塞画面与键鼠。
  - 远控端 D3D11 `SetMaximumFrameLatency(1)` + `ALLOW_TEARING` 渲染，内置 **Lanczos + AMD CAS 锐化着色器**，跨分辨率缩放（如 1080p ↔ 2K）依然清晰锐利。

### 2. 游戏、多屏与协作体验
- **多显示器一键热切**：远控顶栏标签页实时切换远端多块屏幕，支持跨屏负坐标精确映射。
- **控制 / 观看双模式 + 观看画笔标注**：支持多人同时观看、严格防双控互斥（至多 1 台主控 + 多台观看）；观看模式内置实时激光/画笔标注，并可随时调整画质/帧率/编码器。
- **游戏与输入法友好**：
  - 默认原生分辨率不破坏全屏游戏；支持 FPS 相对鼠标锁定（`Ctrl+Alt+G`）、系统组合键透传（`Win` / `Alt+Tab`）、XInput → ViGEmBus 虚拟手柄透传。
  - 远控窗口聚焦时自动抑制本机输入法弹窗（IME Suppression），避免打字冲突。
  - WASAPI 低延迟立体声音频，支持静音与音量持久化记忆。
- **安全与隐私**：
  - 独立访问 PIN 密码、被控端可收起悬浮控制条（支持一键强制断开）、自定义防窥隐私屏壁纸、远端锁屏 / 重启 / 关机 / `Ctrl+Alt+Del`、局域网 Wake-on-LAN 唤醒。

### 3. 现代原生桌面端 & Android 手机主控端
- **Windows 客户端（WebView2 + Win32 原生渲染）**：浅色 / 黑曜深色一键切换、自定义液态玻璃/普通壁纸、自动抓取远端真实桌面壁纸（原生壁纸与 Wallpaper Engine 静态/场景/视频壁纸）、远端完整硬件与链路面板、中英文双语、一键 `uulite://` 配置分享与导入、系统托盘常驻。
- **Android 手机主控端（Rust QUIC JNI + Kotlin MediaCodec）**：原生硬解高帧率画面、手势触控/鼠标模式切换、实体 PC 虚拟键盘面板、观看模式画笔、竖屏主页 + 横屏远控自适应、`uulite://` 扫码/粘贴一键导入配置。

---

## 快速上手（三种组网方式）

### 方式 1：纯局域网（零服务器，开箱即用）
1. 前往 [GitHub Releases](https://github.com/ZJK20520/uulite-remote/releases) 下载最新 `UULite-v*-Setup.exe` 并在两台 Windows 电脑上安装。
2. 打开客户端进入 **偏好与安全设置 → 网络与本机**，保持「中心服务器地址」留空，设置相同的**房间号**与**房间共享密钥**并保存。
3. 同局域网设备会在几秒内自动出现在左侧「我的设备」列表，直接享受 `<1ms` 物理网卡局域网直连（自动绕过代理/TUN 虚拟网卡）。

### 方式 2：公网 IPv6 / Tailscale / ZeroTier 点对点直连（零服务器）
1. 两台设备保持「中心服务器地址」留空，填入相同的**房间共享密钥**。
2. 在左侧 **远程协助 / 直连** 中输入对方地址（如 `100.64.0.10:48200` 或 `[2001:db8::1]:48200`），即可建立 TLS 1.3 加密 QUIC 远控。

### 方式 3：自建私有信令与 P2P 节点（跨公网 NAT 打洞）
仅需一台 1 核 1G 的 Linux VPS 即可为所有电脑与 Android 手机提供设备上线发现、公网 IPv6 直连交换与 EasyTier NAT 打洞：
- **`uu-relay-server`**（纯 Rust，~2 MB 单文件）：中心信令、房间密钥鉴权与虚拟 IP 协调（默认端口 `8090/tcp`）。
- **`EasyTier`**（独立外部进程，默认端口 `11010/tcp+udp`）：NAT 打洞与可选中继兜底；设置 `UU_ALLOW_RELAY=false` 可强制纯 P2P、零服务器视频流量。

> 部署前请在云服务器安全组放行 **`8090/tcp`** 与 **`11010/tcp+udp`**。

#### 部署方式 A：Docker Compose 一键部署（推荐）
```bash
git clone https://github.com/ZJK20520/uulite-remote.git
cd uulite-remote/deploy
cp .env.example .env
# 编辑 .env，修改 PUBLIC_IP、UU_ROOM、UU_SECRET（可用 openssl rand -hex 12 生成强密钥）
# 若希望全程纯 P2P 禁止服务器中继视频流量，可将 UU_ALLOW_RELAY 设为 false
nano .env
docker compose up -d
```
验证健康状态：
```bash
curl http://127.0.0.1:8090/health
```

#### 部署方式 B：Linux VPS 一键脚本（自动拉取 GitHub Releases 预编译服务端）
在 Linux 服务器以 `root` 运行：
```bash
# 标准模式（P2P 优先 + 中继兜底）
bash deploy/deploy_server.sh "<房间号>" "<强密钥>" "<服务器公网IP>"

# 纯 P2P 模式（服务端仅做信令与打洞协调，不转发视频流量）
UU_ALLOW_RELAY=false bash deploy/deploy_server.sh "<房间号>" "<强密钥>" "<服务器公网IP>"
```
脚本会自动配置 systemd 托管、将密钥以 `chmod 640` 独立存入 `/etc/uulite/server.env`，并在结束时输出 **`uulite://...` 一键导入配置码**（直接粘贴进 PC 或 Android 客户端即可完成全部配置）。

#### 部署方式 C：纯源码编译服务端
```bash
cargo build --release -p uu-relay-server

UU_ADDR=0.0.0.0:8090 \
UU_ROOM=my-home-room \
UU_SECRET=your-strong-secret \
UU_ET_PEER=tcp://YOUR_PUBLIC_IP:11010 \
UU_ALLOW_RELAY=true \
./target/release/uu-relay-server
```

---

## 从源码构建

### 1. 构建 Windows 客户端与公开安装包
环境要求：Windows 10/11 x64（脚本会自动引导 Rust `x86_64-pc-windows-gnu`、`w64devkit`、WebView2 Bootstrapper、EasyTier sidecar 与 Inno Setup 6.7+）：

```powershell
# 编译、运行全量工作区测试并打包公开通用安装包（零写死服务器/密钥）
powershell -ExecutionPolicy Bypass -File tools\package-v3.ps1 -Mode public
# 产物：out\UULite-v3.9.25-Setup.exe
```

> 公开安装包支持静默命令行预配，便于个人多机或内网批量部署：
> ```powershell
> .\UULite-v3.9.25-Setup.exe /VERYSILENT /SERVER=http://your-vps:8090 /ROOM=my-room /SECRET=your-secret
> ```

如需打包个人自用预配安装包：
```powershell
Copy-Item deploy\params.iss.example deploy\params.iss
# 编辑 deploy\params.iss 填入你自己的服务器/房间/密钥（已在 .gitignore 中忽略）
powershell -ExecutionPolicy Bypass -File tools\package-v3.ps1 -Mode private
# 产物：out\UULite-v3.9.25-Setup-Private.exe
```

### 2. 构建 Android 主控端 APK（可选）
环境要求：JDK 17、Android SDK / NDK（API 26+）、Gradle、Rust `aarch64-linux-android` target 及 EasyTier arm64 静态二进制：
```powershell
powershell -ExecutionPolicy Bypass -File tools\build-android.ps1
```

---

## 仓库结构

```text
crates/
├── proto/          # 统一 QUIC 帧协议、设备码、信令/控制/文件/画笔/外设消息定义
├── net/            # QUIC (Quinn + Rustls)、RealtimeVideoCc 拥塞控制、RS-FEC、物理网卡隔离、Wake-on-LAN
├── media/          # DXGI 零拷贝抓屏、Optimus CrossGpuBridge、MF H.265/H.264、TileJpeg、WASAPI、D3D11 Lanczos+CAS、壁纸抓取、剪贴板/光标/手柄/隐私屏
├── app/            # Windows 服务 (UULiteService)、Session 1 抓屏代理、LAN 发现、EasyTier 托管、WebView2 主界面 & 远控窗口
├── relay-server/   # 纯 Rust 中心信令、房间鉴权与 EasyTier 虚拟 IP 协调服务端
└── android-core/   # Android 端 Rust QUIC + JNI 核心库
android/            # Kotlin Android 主控端应用源码（MediaCodec 硬解 + 虚拟键盘 + 观看画笔）
deploy/             # Dockerfile、docker-compose.yml、.env.example、Linux 一键部署脚本、systemd 模板
installer/          # Inno Setup 6.7+ 现代化深浅色安装向导资源与中文许可协议
tools/              # Windows 全自动构建/打包脚本与 Android 构建脚本
.github/workflows/  # GitHub Actions 自动编译与 Release 发布流水线
```

---

## 开源协议与第三方声明

- 本项目源码基于 [MIT License](LICENSE) 开源。
- 第三方组件与独立外部进程声明（包含 EasyTier LGPL-3.0 与 Microsoft Edge WebView2 Runtime）详见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
- 请严格在合法授权范围内使用本软件。
