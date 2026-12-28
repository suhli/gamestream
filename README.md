# GameStream Embedded Server (`streamd` + `stream-capture`)

面向嵌入式设备（目标平台：**Luckfox PicoKVM Base / Rockchip RV1106G3 / ARMv7-A Cortex-A7 / 256MB DDR3L / Buildroot Linux**）的轻量级原生 HDMI GameStream 服务端，面向 **Moonlight** 客户端与 Nintendo Switch 2 等主机低延迟串流场景。

> **架构与当前状态**：正式采用 **双进程原生硬件架构**（静态 ARMv7 musl `streamd` + 原生 uClibc RKMPI `stream-capture`，通过本地二进制 Unix Domain Socket 通信，原始视频帧全程走 DMA-BUF 零拷贝直通 VENC，不依赖原厂 `kvm_app`/`kvm_video`）。CI、Rust workspace、原生 C 采集进程（已链接真实 Luckfox RV1106 SDK）、部署包构建及模拟子进程自动化测试均已完成；实机硬件与 Moonlight 客户端验证状态详见 [docs/verification-status.md](docs/verification-status.md) 与 [docs/hardware-validation.md](docs/hardware-validation.md)。

## 工程结构

```text
crates/
  gamestream-protocol/   # 纯协议层：RSA-2048/X.509、配对、XML、mDNS、RTSP/SDP、RTP/FEC、ENet、控制/输入
  media-core/            # 硬件无关音视频 trait、H.264/H.265 Annex-B 解析器、有界低延迟队列
  input-core/            # 硬件无关统一手柄状态、InputSink trait 与强制断线复位接口
  gamestream-server/     # nvhttp/mTLS、RTSP 服务、单客户端会话、串流管线、StreamBackendFactory、指标与管理 API
  backend-rv1106/        # RV1106 双进程正式后端：二进制 IPC v1、子进程生命周期监督与指数退避崩溃恢复
  backend-test/          # 通用开发测试后端：循环 H.264/H.265 文件/合成源、测试音频、日志/断言输入、故障注入
  backend-usb-gadget/    # feature-gated Linux USB Gadget / Switch HID 输入边界
  web-console/           # 可选内置轻量 Web 管理控制台后端（HTTP/HTTPS、独立认证、SSE/WS、fMP4 预览、指标、日志、ESP32/Tailscale）
  streamd/               # 独立命令行守护进程（TOML + CLI + 单核 Cortex-A7 Tokio 运行时优化）
web/                     # Svelte 5 + Vite + TypeScript + Tailwind CSS + uPlot 静态管理控制台前端（编译期预压缩嵌入）
native/
  rv1106-capture/        # 独立 MIT/Apache-2.0 原生 C 采集进程：V4L2 MPLANE+DMABUF、RKMPI VENC、RGA 硬件缩放、诊断 CLI
deploy/
  picokvm/               # 板端 BusyBox 脚本与生产配置（streamd.toml, probe/takeover/start/stop/restore.sh）
  streamd.example.toml   # 完整配置示例
  S99streamd             # Buildroot SysVinit 启动脚本（无 systemd 依赖）
scripts/
  prepare-luckfox-sdk.sh # 外部缓存拉取固定版本 Luckfox RV1106 SDK（工具链 + RKMPI/MPP/RGA/libdrm）
  cross-build-armv7.sh   # ARMv7 musl（静态）/ GNU 交叉编译 + ELF/ABI 校验
  build-web.sh           # 构建并预压缩 Svelte 5 Web 管理控制台静态产物（输出 gzip 体积审计）
  build-package.sh       # 构建并校验完整 dist/gamestream-picokvm-armv7.tar.gz 部署包
  probe-board.sh         # 远程只读硬件/服务/watchdog 探测
  deploy.sh              # 预检空间与动态库，通过 scp -O 部署并校验 SHA256SUMS
  takeover.sh            # 安全可逆地释放原厂 kvm_app/kvm_video（保护 /dev/watchdog）
  test-hdmi.sh           # 远端独立抓流 + 下载 + 本机 ffprobe/ffmpeg 解码验证
  start.sh / logs.sh / stop.sh / restore.sh
  e2e-board-validate.sh  # 一键探测 -> 部署 -> 接管 -> 硬件抓流验证 -> 自动恢复原厂
docs/
  rv1106-architecture.md # RV1106 双进程、DMA-BUF、VENC 与二进制 IPC 架构
  rv1106-sdk.md          # 外部 Luckfox SDK、交叉编译与 ABI 校验指南
  picokvm-deployment.md  # 原厂服务接管/恢复、Watchdog 安全机制与部署脚本指南
  hardware-validation.md # 实机验证清单与最短实机验证步骤
  compatibility-matrix.md
  architecture.md
  cross-compile.md
  web-console.md         # Web 管理控制台使用指南、架构、API、安全模型、HDMI 预览选型与指标口径
  verification-status.md
```

## 快速开始

### 1. 本机测试（含 IPC 协议、模拟采集进程与原生 C 单元测试）

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
make -C native/rv1106-capture host-test
```

### 2. 构建 PicoKVM 完整 ARMv7 部署包（Linux / WSL2）

```bash
export LUCKFOX_SDK_PATH="$HOME/cache/luckfox-pico"
bash scripts/prepare-luckfox-sdk.sh
bash scripts/build-package.sh
# 产出：dist/gamestream-picokvm-armv7.tar.gz
```

### 3. 开发板一键硬件验证（连接 PicoKVM 后）

```bash
export KVM_HOST="192.168.1.50"
bash scripts/e2e-board-validate.sh h264 10
```

### 4. 多设备共存（`port_offset`）与外网 UPnP IGD 映射

当家庭局域网内同时运行 Windows Sunshine（默认端口）与 PicoKVM `streamd` 时，可在 `streamd.toml` 顶层配置全局端口偏移与 UPnP 自动端口映射（默认 `port_offset = 0`、`upnp = false`）：

```toml
port_offset = 1000
upnp = true
```

生效端口组：`HTTPS 48984/TCP`、`HTTP 48989/TCP`、`Video 48998/UDP`、`Control 48999/UDP`、`Audio 49000/UDP`、`RTSP 49010/TCP+UDP`（mDNS `5353`、本地 Management API、SSDP `1900` 不受偏移影响）。

- **Moonlight 局域网连接**：自动 mDNS 发现，或手动添加 `192.168.1.100:48989`
- **Moonlight 外网连接**：手动添加 `home.example.com:48989`（与默认端口的 Windows PC `home.example.com:47989` 互不冲突）
- 详见 [docs/manual-testing-guide.md](docs/manual-testing-guide.md) 中的 UPnP、手动映射、双重 NAT / CGNAT 及公网视频加密安全说明。

## 文档索引

- [PicoKVM 上板部署与手动测试操作手册](docs/manual-testing-guide.md)
- [RV1106 双进程原生硬件架构与 IPC 设计](docs/rv1106-architecture.md)
- [Luckfox RV1106 SDK 与交叉编译指南](docs/rv1106-sdk.md)
- [PicoKVM 部署与原厂服务安全接管/恢复指南](docs/picokvm-deployment.md)
- [PicoKVM 实机验证清单与最短步骤](docs/hardware-validation.md)
- [实现状态与验证分层记录](docs/verification-status.md)
- [参考项目调研与兼容性矩阵](docs/compatibility-matrix.md)
- [通用协议架构与性能预算](docs/architecture.md)
- [ARMv7 Linux 交叉编译说明](docs/cross-compile.md)
