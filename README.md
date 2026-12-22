> [!CAUTION]
> **当前为 `test` 测试分支（非正式发布版）**
>
> 本分支包含**连接时自动双向互发未脱敏全部日志（`ULG1`）**功能，以及多轮尚未完成双机实测的实验性改动。请仅用于本地受控环境排查，切勿用于日常或生产环境。
>
> - **隐私与日志外发警告**：两端均安装本测试版时，每次建立连接会自动双向传输未脱敏原始日志（`uulite.log` / `uulite-client.log`、`.log.old` 及最近 3 个诊断 JSON，单文件上限 12 MiB、总上限 32 MiB），**可能包含设备名、IP 地址与连接信息**。收到后保存在本机 `peer-logs\` 目录，切勿公开分享、截图外发或提交至仓库。
> - **无屏虚拟屏警告**：内置 MttVDD 26.12.3 驱动包（默认关闭）。**如果电脑接有显示器只是被禁用、休眠或关闭，请勿勾选“创建虚拟屏幕”**，否则可能导致黑屏。
> - **验证范围警告**：目前仅完成本机 `cargo test`（148 通过、0 失败、1 忽略）及 Release 编译打包，**尚未完成双机实测、安装验证与全面回归**（含 `Ctrl+Alt+A` 组合键透传、跨格式剪贴板并发、SK 硬编回退、无屏驱动加载与断开回收等）。
> - **兼容性与已知风险**：与旧版 `3.9.30/3.9.31` 连接时不会触发 `ULG1` 日志互发；跨流剪贴板到达顺序与快速粘贴竞态待实测；复测 SK 前需对齐两端版本；编译存在 `log_bundle.rs` 未使用 `bail` 导入及既有工程警告。详见 [docs/交接-20261222.md](docs/交接-20261222.md)。
> - **无头覆盖安装（SSH 批量）**：可使用 `tools/install-silent.ps1` 静默覆盖安装（默认沿用原目录与 `config.json` 并强制 `!resetconfig`，可选 `-Headless` / `-AllowBg` / `-AutoStart` / `-InstallerUrl` / `-Sha256` / `-DryRun`）。
> - **服务端自动接收全量日志（可选）**：`uu-relay-server` 新增默认关闭的 `POST /api/debug-logs`（需传 `--allow-debug-logs` 或 `UU_ALLOW_DEBUG_LOGS=1` 开启，可选 `--debug-logs-dir` 默认 `./debug-logs`，**按设备仅保留最新 1 份**）。开启后客户端注册成功及日志增量 ≥ 1 KiB（间隔 ≥ 120 秒）会自动上传未脱敏当前日志（不再传 `.log.old`）；`ULG1` 延后 5 秒再互发以避免握手期抢带宽。
> - **自动更新通道（仅 `test` 分支）**：本分支新增 `test-latest` pre-release 自动构建工作流（`.github/workflows/test-prerelease.yml`），客户端「关于」弹窗支持切换 `test` / `main` 通道；**处于 `test` 通道时，后台服务启动 20 秒后及每 15 分钟会自动检测 `test-latest`，在无活跃会话时经 SHA-256 校验后立即后台静默覆盖安装（保留 `config.json`）**。`main` 分支保持不变。

<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/banner-dark.png" />
  <source media="(prefers-color-scheme: light)" srcset="docs/banner-light.png" />
  <img alt="UU Lite v3 — Pure-Rust Ultra-Low-Latency Open-Source Remote Desktop" src="docs/banner-light.png" width="100%" />
</picture>

<br />

<p>
  <a href="https://github.com/ZJK20520/uulite-remote/releases/latest">
    <img src="https://img.shields.io/github/v/release/ZJK20520/uulite-remote?style=flat-square&logo=github&color=2563EB&label=Release" alt="Latest Release" />
  </a>
  <a href="https://github.com/ZJK20520/uulite-remote/actions/workflows/release.yml">
    <img src="https://img.shields.io/github/actions/workflow/status/ZJK20520/uulite-remote/release.yml?style=flat-square&logo=githubactions&label=Build" alt="Build Status" />
  </a>
  <a href="https://github.com/ZJK20520/uulite-remote/stargazers">
    <img src="https://img.shields.io/github/stars/ZJK20520/uulite-remote?style=flat-square&color=EAB308&label=STARS" alt="Stars" />
  </a>
  <a href="https://github.com/ZJK20520/uulite-remote/network/members">
    <img src="https://img.shields.io/github/forks/ZJK20520/uulite-remote?style=flat-square&color=22C55E&label=FORKS" alt="Forks" />
  </a>
  <a href="https://github.com/ZJK20520/uulite-remote/issues">
    <img src="https://img.shields.io/github/issues/ZJK20520/uulite-remote?style=flat-square&color=0EA5E9&label=ISSUES" alt="Issues" />
  </a>
  <a href="LICENSE">
    <img src="https://img.shields.io/github/license/ZJK20520/uulite-remote?style=flat-square&color=E11D48&label=LICENSE" alt="MIT License" />
  </a>
</p>

<p>
  <img src="https://img.shields.io/badge/Rust-2021-orange?style=flat-square&logo=rust" alt="Rust" />
  <img src="https://img.shields.io/badge/Windows-10%20%2F%2011%20x64-0078D4?style=flat-square&logo=windows" alt="Windows" />
  <img src="https://img.shields.io/badge/Android-arm64%20Controller-3DDC84?style=flat-square&logo=android&logoColor=white" alt="Android" />
  <img src="https://img.shields.io/badge/Server-Linux%20%2F%20Docker-2496ED?style=flat-square&logo=docker&logoColor=white" alt="Docker" />
</p>

<p>
  <a href="#-声明--declarations">📌 声明</a> ·
  <a href="#-核心特性--features">✨ 核心特性</a> ·
  <a href="#-技术架构--architecture">📐 技术架构</a> ·
  <a href="#-快速上手--quick-start">🚀 快速上手</a> ·
  <a href="#-自建服务端--self-hosted-server">🖥️ 自建服务端</a> ·
  <a href="#-从源码构建--build-from-source">🛠️ 源码构建</a>
</p>

</div>

---

## 👋 Here is UU Lite v3 — 一款纯粹的开源低延迟远控

**UU Lite v3** 是一款轻量、可自建、零会员费、无广告的开源远程桌面套件（支持 **Windows 主控/被控** 与 **Android 手机主控**），完全基于 **纯 Rust + DXGI + D3D11 + Media Foundation + QUIC（RealtimeVideoCc + 自适应 RS-FEC）** 从底层原生构建。

> 无论是局域网 `<1ms` 丝滑直连、公网 IPv6 / P2P 跨地区高帧率游戏远控，还是自建 1 核 1G VPS 全程纯 P2P 零流量中继，UU Lite 都把控制权与隐私彻底交还给你自己。

---

**[v3.9.31 更新日志](docs/releases/v3.9.31.md)** · [Windows x64 安装包](https://github.com/ZJK20520/uulite-remote/releases/download/v3.9.31/UULite-v3.9.31-Setup.exe) · [Android arm64 安装包](https://github.com/ZJK20520/uulite-remote/releases/download/v3.9.31/UULite-v3.9.31-Android.apk)

Android 首次从旧版临时签名迁移前，请先保存连接配置。[固定签名与升级说明](docs/android-signing.md)

## 📌 声明 | Declarations

**一切开发旨在技术学习与个人自建交流，请勿用于任何非法或未经授权的用途。**

- **ATRI 角色形象与版权声明**：本项目程序图标与顶部 Banner 的二次元线稿灵感来自 [ANIPLEX](https://www.aniplex.co.jp/) 发行、Frontwing × 枕（Makura）制作的 [**《ATRI -My Dear Moments-》**](https://atri-mdm.com/)。本项目中所使用的任何有关 **ATRI（亚托莉）** 的角色形象、图标、解释权与著作权均归 **ANIPLEX / Frontwing / 枕** 原版权方所有，仅用于非商业个人爱好与技术学习交流，严禁用于任何商业用途；如权利人提出要求，作者将第一时间移除并替换为纯几何图标。
- **非官方与无关联声明**：本项目为完全独立的个人开源学习与实验项目，**与网易（NetEase）及其旗下「网易 UU 远程」「UU 加速器」无任何隶属、合作、赞助、授权或官方关联关系**。
- **独立编写与零逆向承诺**：项目仅借鉴远程桌面领域的常规交互体验思路，**不含任何第三方商业闭源软件的代码、私有协议或服务器接口**——全部客户端、服务端、编解码与传输协议均基于纯 Rust 从零编写。相关商业产品名称及商标之所有权均归其各自权利人所有；若存在任何名称、商标或权益疑虑，请通过 GitHub Issue 联系，作者将在第一时间配合更名或处理。

> [!IMPORTANT]
> **安全与隐私保护默认策略**
> - **开源无绑定承诺**：公开版安装包（`UULite-v*-Setup.exe` / `UULite-v*-Android.apk`）**不含任何写死的私人服务器、远控后门或默认密码**，零服务器即可在局域网 / IPv6 / Tailscale 下直接使用。
> - **空凭据拦截保护**：若房间共享密钥与访问 PIN 均为空，客户端将自动静默局域网广播并拒绝一切外部连接、壁纸与硬件探测，避免公共 Wi-Fi / 宿舍局域网误连。
> - **退出防静默被控保护**：默认情况下，彻底退出托盘客户端后后台服务会自动拒绝所有外部连接并同步离线状态；仅当你在「偏好与安全设置」中主动开启「无人值守」时才允许后台常驻被控。
> - 第三方开源组件声明（含 EasyTier `LGPL-3.0` 独立进程调用与 Microsoft Edge WebView2 Runtime）详见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。

---

## ✨ 核心特性 | Features

<table>
  <tr>
    <td width="50%" valign="top">
      <h3>⚡ 零拷贝 GPU 硬件管线</h3>
      <ul>
        <li><b>全链路 VRAM 零拷贝</b>：<code>DXGI Desktop Duplication → D3D11VideoProcessor (BGRA→NV12) → Media Foundation 硬件异步编码</code>（支持 <b>NVIDIA NVENC / AMD AMF / Intel QSV</b>），优先 <b>H.265 (HEVC)</b> 与 H.264，无独显自动回退多核脏区 TileJpeg。</li>
        <li><b>双显卡笔记本自动桥接</b>：针对核显输出 + 独显编码的 Optimus 笔记本内置 <code>CrossGpuBridge</code>，无缝稳定跨卡硬编。</li>
        <li><b>跨分辨率清晰锐化</b>：远控端 D3D11 <code>ALLOW_TEARING</code> 零缓冲直出，内置 <b>Lanczos + AMD CAS</b> 锐化着色器，1080p ↔ 2K 缩放不发糊。</li>
      </ul>
    </td>
    <td width="50%" valign="top">
      <h3>🌐 为公网与高动态优化的传输层</h3>
      <ul>
        <li><b><code>RealtimeVideoCc</code> 实时视频拥塞控制</b>：专为桌面与游戏视频流设计，避免高丢包/波动下的队列堆积与慢动作卡死。</li>
        <li><b>自适应 RS-FEC 前向纠错</b>：仅在持续高丢包场景动态开启纠错冗余，平衡弱网抗丢包与带宽开销。</li>
        <li><b>多通道隔离零队头阻塞</b>：高频鼠标走 <code>QUIC Datagram</code>，长按拖拽走独立 <code>UDRG</code> 通道，剪贴板传文件（<code>CF_HDROP</code>）与拖拽传文件走限速低优 <code>UFC3</code> 流，传大文件不卡画面。</li>
      </ul>
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <h3>🎮 游戏、多屏与协作体验</h3>
      <ul>
        <li><b>多屏实时热切</b>：顶栏标签页一键切换远端多块显示器，支持异形/负坐标多屏精确映射。</li>
        <li><b>主控互斥 + 多人观看 + 观看画笔</b>：防呆防双控（至多 1 台主控 + 多台同时观看），观看模式支持实时画笔标注并可自由切换画质/帧率。</li>
        <li><b>沉浸操控与输入法防冲突</b>：默认原生分辨率防游戏崩溃、FPS 相对鼠标锁（<code>Ctrl+Alt+G</code>）、<code>Win/Alt+Tab</code> 透传、ViGEmBus 虚拟手柄、WASAPI 低延迟音频（音量记忆）、聚焦自动抑制本机 IME 弹窗。</li>
      </ul>
    </td>
    <td width="50%" valign="top">
      <h3>🎨 现代原生 UI & Android 主控端</h3>
      <ul>
        <li><b>Windows 现代双主题界面</b>：浅色 / 黑曜深色一键切换、自定义液态玻璃/普通壁纸、自动抓取远端真实壁纸（支持原生壁纸与 Wallpaper Engine 静态/场景/视频壁纸）、完整远端硬件与链路面板、中英文切换、系统托盘常驻。</li>
        <li><b>防窥与安全</b>：自定义隐私屏壁纸、独立访问 PIN、被控端可收起悬浮控制条（随时一键断开）、局域网 Wake-on-LAN、<code>uulite://</code> 一键导入导出配置。</li>
        <li><b>Android 手机主控端</b>：Rust QUIC JNI + Kotlin MediaCodec 硬解、触控/鼠标模式、实体 PC 虚拟键盘、观看画笔、竖屏主页 + 横屏远控自适应。</li>
      </ul>
    </td>
  </tr>
</table>

---

## 📐 技术架构 | Architecture

```mermaid
flowchart LR
    subgraph Client["主控端 · Windows (D3D11) / Android (MediaCodec)"]
        UI["主界面 & 远控窗口<br/>Lanczos+CAS / 虚拟键盘 / 画笔"]
        QCli["QUIC 传输引擎<br/>RealtimeVideoCc + RS-FEC"]
        UI <--> QCli
    end

    subgraph Net["仅直连 · 纯 P2P"]
        LAN["局域网物理网卡直连 (&lt;1ms)"]
        V6["公网 IPv6 UDP 直连"]
        ET["EasyTier NAT 打洞直连"]
        SIG["uu-relay-server<br/>轻量 Rust 信令与房间鉴权"]
    end

    subgraph Host["被控端 · Windows 10/11"]
        QSrv["UULiteService<br/>Session-1 托盘在线守护"]
        Pipe["DXGI 抓屏 → CrossGpuBridge<br/>→ NVENC / AMF / QSV 硬编"]
        IO["键鼠 / UDRG / IME / WASAPI<br/>UFC3 文件流 / 隐私屏"]
        QSrv <--> Pipe
        QSrv <--> IO
    end

    QCli <--> LAN <--> QSrv
    QCli <--> V6 <--> QSrv
    QCli <--> ET <--> QSrv
    QCli -. 信令发现 .-> SIG
    QSrv -. 心跳注册 .-> SIG
```

---

## 🚀 快速上手 | Quick Start

前往 [**GitHub Releases**](https://github.com/ZJK20520/uulite-remote/releases/latest) 下载最新版 **`UULite-v*-Setup.exe`**，按需选择任意一种组网方式：

### 方式 1：纯局域网（零服务器，开箱即用）
1. 在两台 Windows 电脑上安装公开版安装包。
2. 进入 **偏好与安全设置 → 网络与本机**，保持「中心服务器地址」留空，将**房间号**与**房间共享密钥**设为一致并保存。
3. 同局域网设备会在数秒内自动出现在「我的设备」列表中，自动绕过代理/TUN 虚拟网卡，直享 `<1ms` 物理网卡直连。

### 方式 2：公网 IPv6 / Tailscale / ZeroTier 点对点直连（零服务器）
1. 两台设备保持「中心服务器地址」留空，填入相同的**房间共享密钥**。
2. 在左侧 **远程协助 / 直连** 输入对方地址（如 `100.64.0.10:48200` 或 `[2001:db8::1]:48200`）即可建立 TLS 1.3 加密 QUIC 远控。

### 方式 3：自建私有信令与 P2P 节点（跨公网 NAT 打洞）
有一台任意 1 核 1G 的 Linux VPS，即可让所有 Windows 电脑与 Android 手机随时跨公网自动上线、自动优先 IPv6/UDP P2P 打洞；配置 `UU_ALLOW_RELAY=false` 更可实现**全程纯 P2P、零服务器视频转发流量**。

---

## 🖥️ 自建服务端 | Self-Hosted Server

服务端由两个轻量组件组成（部署前请在云服务器安全组放行 **`8090/tcp`** 与 **`11010/tcp+udp`**）：
- **`uu-relay-server`**（纯 Rust，~850 KB 压缩包）：设备注册、房间密钥鉴权、公网 IPv6 与虚拟 IP 协调。
- **`EasyTier`**（独立进程）：公网 NAT 打洞。UDP 优先，TCP 也只允许点对点连接。

### 3.9.30 直连策略与旧版升级

Windows 两端升级后，文件通过独立低优先级 QUIC 流分块上传和下载。点击“停止传输”会清空等待队列并保留未完成的分块。重新选择同名、同大小文件可续传，前缀不一致时从头开始。保存前校验 SHA-256。超过 24 MiB 的上传只保存在远端共享目录，避免重复占用桌面磁盘。旧版对端单文件上限 24 MiB。

Windows 客户端使用带 `uulite-nat3.2` 后缀的 EasyTier 2.6.4 核心。它保留迟到 STUN 回包的处理修复，并在冷启动时提前检查可直连的对端。构建脚本从固定源码编译[补丁](tools/easytier/nat3-windows.patch)。首次构建需要 Git、Rust GNU 工具链和 MinGW-w64。

Windows 下运行 `python tools/test-direct-only.py dist-v3` 可验证协调节点无法转发业务包、UDP 和 TCP 直连在协调节点关闭后仍能传输。双击 `tools/test-nat3.cmd` 可以在单机模拟两侧的端口受限型 NAT。见[双 NAT3 验收与版本对照](docs/NAT3-验收.md)。


- 服务器负责注册、发现、心跳和协商。会话期间仍有控制信令，桌面、音频、输入、剪贴板和文件只经两端直连。旧的 UU_ALLOW_RELAY=true 和 Android 强制中继偏好不再生效。直连失败会提示重试。
- 升级两端客户端。服务器也要更新协调节点配置。Docker 部署从 deploy 目录执行 `docker compose up -d --build --force-recreate`。systemd 部署使用新版模板或脚本重新部署，重启会中断当前连接。手动编译中心服时还要配置 EasyTier，见 `deploy/uulite-et.service`。
- 协调节点使用独立网络名、无业务虚拟 IP、空转发白名单，只放行对等节点 RPC。仅修改中心服返回值无法更改旧的 EasyTier 节点配置。检查 /health 中的 allow_relay=false，并核对协调节点参数。
- “在线”表示注册成功。未建立直连时，即使能看到对端，也不会通过服务器发送画面。两端网络均无法建立直连时仍可能连接失败。

### 方案 A：Docker Compose 一键部署（推荐）
```bash
git clone https://github.com/ZJK20520/uulite-remote.git
cd uulite-remote/deploy
cp .env.example .env
# 编辑 .env，填写 PUBLIC_IP、UU_ROOM、UU_SECRET（可用 openssl rand -hex 12 生成强密钥）
# 如需全程纯 P2P 禁止服务器转发视频流量，将 UU_ALLOW_RELAY 设为 false
nano .env
docker compose up -d

# 验证健康检查
curl http://127.0.0.1:8090/health
```

### 方案 B：Linux VPS 一键脚本（自动拉取 GitHub Releases 预编译服务端）
在 Linux 服务器以 `root` 运行：
```bash
bash deploy/deploy_server.sh "<房间号>" "<强密钥>" "<服务器公网IP>"
```
> 脚本会自动配置 `systemd` 托管、以 `chmod 640` 将密钥独立写入 `/etc/uulite/server.env`，并在结束时直接生成 **`uulite://...` 一键导入配置码**，粘贴进 PC / Android 客户端即可完成配置。

<details>
<summary><b>方案 C：手动从源码编译服务端（Linux / Windows）</b></summary>

```bash
cargo build --release -p uu-relay-server

UU_ADDR=0.0.0.0:8090 \
UU_ROOM=my-home-room \
UU_SECRET=your-strong-secret \
UU_ET_PEER=tcp://YOUR_PUBLIC_IP:11010 \
UU_ALLOW_RELAY=false \
./target/release/uu-relay-server
```

</details>

---

## 🛠️ 从源码构建 | Build from Source

### Windows 客户端与公开安装包
环境要求：Windows 10/11 x64（脚本会自动检测并引导 Rust `x86_64-pc-windows-gnu`、MinGW、WebView2 Bootstrapper、EasyTier sidecar 与 Inno Setup 6.7+）：

```powershell
# 全量单测 + Release 编译 + 打包公开通用安装包（零写死服务器/密钥）
powershell -ExecutionPolicy Bypass -File tools\package-v3.ps1 -Mode public
# 产物：out\UULite-v3.9.31-Setup.exe
```

<details>
<summary><b>批量静默部署 / 个人私有预配安装包 / Android APK 构建</b></summary>

#### 1. 静默命令行预配安装
```powershell
.\UULite-v3.9.31-Setup.exe /VERYSILENT /SERVER=http://your-vps:8090 /ROOM=my-room /SECRET=your-secret
```

#### 2. 打包个人私有预配安装包（自用双击即连）
```powershell
Copy-Item deploy\params.iss.example deploy\params.iss
# 编辑 deploy\params.iss 填入自己的服务器/房间/密钥（已在 .gitignore 中忽略）
powershell -ExecutionPolicy Bypass -File tools\package-v3.ps1 -Mode private
```

#### 3. 构建 Android 主控端 APK（arm64-v8a）

以下命令生成开发调试包。正式版使用固定签名，构建时去掉 `-DebugApk`，并按[正式签名与升级说明](docs/android-signing.md)配置凭据。

需准备 JDK 17、Android SDK/NDK（API 26+）、Gradle、Rust `aarch64-linux-android` target 及 EasyTier arm64 静态二进制：
```powershell
powershell -ExecutionPolicy Bypass -File tools\build-android.ps1 -DebugApk
```

</details>

---

## 📂 仓库结构 | Repository Layout

```text
uulite-remote/
├── crates/
│   ├── proto/          # QUIC 帧协议、设备码、信令/控制/文件(UFC3)/画笔/外设消息定义
│   ├── net/            # QUIC (Quinn + Rustls)、RealtimeVideoCc、RS-FEC、物理网卡隔离、WoL
│   ├── media/          # DXGI 零拷贝、CrossGpuBridge、MF H.265/H.264、TileJpeg、WASAPI、D3D11 Lanczos+CAS、壁纸抓取、剪贴板/隐私屏
│   ├── app/            # Windows 服务 (UULiteService)、Session-1 抓屏代理、LAN 发现、EasyTier 托管、WebView2 UI & 远控窗口
│   ├── relay-server/   # 纯 Rust 中心信令、房间鉴权与虚拟 IP 协调服务端
│   └── android-core/   # Android 端 Rust QUIC + JNI 核心库
├── android/            # Kotlin Android 主控端源码（MediaCodec 硬解 + 虚拟键盘 + 观看画笔）
├── deploy/             # Dockerfile、docker-compose.yml、.env.example、Linux 一键脚本、systemd 模板
├── installer/          # Inno Setup 6.7+ 现代化深浅色安装向导素材与中文用户协议
├── tools/              # Windows 全自动编译打包脚本与 Android 构建脚本
├── docs/               # README 双主题视觉素材
└── .github/workflows/  # GitHub Actions 自动编译与 Release 发布流水线
```

---

## 📜 开源协议与致谢 | License & Credits

- 本项目源码基于 [**MIT License**](LICENSE) 开源，欢迎 Star、Fork 与 PR。
- 第三方开源组件与运行库许可清单请见 [**THIRD_PARTY_NOTICES.md**](THIRD_PARTY_NOTICES.md)。

<div align="center">
  <br />
  <sub>Made with Rust &amp; ❤️ by <a href="https://github.com/ZJK20520">ZJK20520</a> &amp; UU Lite Contributors</sub>
</div>
