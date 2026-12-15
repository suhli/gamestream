# GameStream Embedded Server (`streamd`)

面向嵌入式设备（目标平台：**Luckfox PicoKVM Base / Rockchip RV1106G3 / 256MB DDR3L / Buildroot Linux**）的轻量级 Rust GameStream 服务端，面向 **Moonlight** 客户端与 Nintendo Switch 2 等游戏主机远程串流场景。

> **当前状态**：协议层、会话管理、RTSP/SDP、视频/音频 RTP + RS-FEC + AES-GCM/CBC、纯 Rust ENet 控制通道、测试后端、TOML/CLI 与可观测性均已完成并通过本地自动化测试；**真实 Moonlight 客户端实机验证**与 **RV1106 / USB Gadget 硬件后端**状态请见 [docs/verification-status.md](docs/verification-status.md)。

## 工程结构

```text
crates/
  gamestream-protocol/   # 纯协议层：RSA-2048/X.509、配对、XML、mDNS、RTSP/SDP、RTP/FEC、ENet、控制/输入
  media-core/            # 硬件无关音视频 trait、H.264/H.265 Annex-B 解析器、有界低延迟队列
  input-core/            # 硬件无关统一手柄状态、InputSink trait 与强制断线复位接口
  gamestream-server/     # nvhttp/mTLS、RTSP 服务、单客户端会话管理、串流管线、指标、预留管理 API
  backend-test/          # 通用开发测试后端：循环 H.264/H.265 文件/合成源、测试音频、日志/断言输入、故障注入
  backend-rv1106/        # feature-gated RV1106 RKMPI 硬件后端接口边界（等待硬件/SDK）
  backend-usb-gadget/    # feature-gated Linux USB Gadget / Switch HID 输入边界（等待硬件）
  streamd/               # 独立命令行守护进程（TOML 配置 + CLI + stdin 交互）
docs/
  compatibility-matrix.md
  architecture.md
  cross-compile.md
  verification-status.md
deploy/
  streamd.example.toml
  S99streamd             # Buildroot SysVinit 启动脚本（无 systemd 依赖）
scripts/
  generate-fixtures.sh   # 可选 FFmpeg 测试码流生成脚本（非运行依赖）
  cross-build-armv7.sh   # ARMv7 Linux 交叉编译脚本
```

## 快速开始（通用开发环境测试）

### 1. 运行测试

```bash
cargo test --workspace
```

### 2. 启动测试服务端

```bash
# 查看默认 TOML 配置
cargo run -p streamd -- --print-default-config

# 使用合成测试源启动（或通过 --video-file 指定 FFmpeg 生成的真实 Annex-B .h264 文件）
cargo run -p streamd -- --hostname PicoKVM-Dev --data-dir ./data --mgmt-port 47991
```

当 Moonlight 客户端发起配对并在界面显示 4 位 PIN 后，在 `streamd` 标准输入中键入：

```text
pin 1234
```

或调用预留管理 API：

```bash
curl -X POST http://127.0.0.1:47991/api/pin -H "Content-Type: application/json" -d '{"pin":"1234"}'
```

### 3. 生成真实 H.264/H.265 测试码流用于 Moonlight 画面实测

```bash
./scripts/generate-fixtures.sh
cargo run --release -p streamd -- --video-file tests/fixtures/test_720p60.h264
```

## 文档索引

- [参考项目调研与兼容性矩阵](docs/compatibility-matrix.md)
- [架构设计与背压/性能预算](docs/architecture.md)
- [ARMv7 Linux 交叉编译与 Buildroot 部署](docs/cross-compile.md)
- [实现状态与真实 Moonlight / 硬件验证记录](docs/verification-status.md)
