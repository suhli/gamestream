# 实现状态与实机验证记录

本文档严格区分 **已实现并经自动化测试验证**、**尚未经外部客户端/平台验证** 以及 **等待物理硬件接入** 的模块，不使用空实现或模拟结果宣称外部兼容已完成。

## 一、已实现并经本机自动化测试验证的功能

- **设备发现与配对 (`gamestream-protocol` + `gamestream-server`)**
  - mDNS `_nvstream._tcp.local.` 报文构造、查询匹配、防指针循环解析与异步广播任务。
  - `/serverinfo` XML 响应（仅声明真实支持的 H.264/H.265 能力与 720p/1080p 30/60 模式）。
  - 自签名 RSA-2048 X.509 证书与 PKCS#8 密钥生成/持久化（纯 Rust + `ring`，零 OpenSSL）。
  - HTTPS mTLS（`rustls` 0.23）与客户端证书 SHA-256 指纹校验。
  - 完整 5 阶段 Gen 7 PIN 配对（`getservercert` -> `clientchallenge` -> `serverchallengeresp` -> `clientpairingsecret` -> HTTPS `pairchallenge`），含错误 PIN 拒绝与持久化配对库、`unpair` 撤销授权。
- **应用列表与会话管理**
  - 固定单一入口：`HDMI Input`（`ID=1`、`IsHdrSupported=0`）及内置 PNG 封面。
  - `/launch`、`/resume`、`/cancel`、单客户端互斥、会话超时、异常断线清理、重连及服务端主动终止。
- **RTSP 协商**
  - TCP RTSP `OPTIONS`、`DESCRIBE`、`SETUP`（audio/video/control）、`ANNOUNCE`（`a=x-nv-*` / `a=x-ss-*` 参数解析与宿主能力裁剪）、`PLAY`、`TEARDOWN`。
- **视频传输**
  - H.264 / H.265 Annex-B NAL 与 Access Unit 解析、SPS/PPS/VPS 缓存与 IDR 前自动注入。
  - RTP + `NV_VIDEO_PACKET` + `video_short_frame_header` 封包、单/多块 GF(2^8) Reed-Solomon FEC 编解码与丢包恢复、`SS_ENC_VIDEO` AES-128-GCM 加密。
  - 有界发送队列（默认 3 帧）、拥塞过期 P 帧丢弃 + IDR 恢复、帧内发送节奏控制。
- **音频传输**
  - 48kHz 双声道音频管线，支持预编码 Opus 直通（免重复编码）与 PCM 输入降级静音帧。
  - Audio RTP (`pt=97`) + `SS_ENC_AUDIO` AES-128-CBC 加密 + RS(4,2) 音频 FEC (`pt=0xC7`)，与视频共享单调会话时钟。
- **控制通道与手柄输入**
  - 纯 Rust ENet UDP 服务端（握手、ACK、可靠/不可靠/无序传输、心跳超时、断线检测）。
  - `SS_ENC_CONTROL_V2` AES-128-GCM 加密与递增序号防重放。
  - `PTYPE_IDR_FRAME`、`PTYPE_INVALIDATE_REF_FRAMES`、`PTYPE_LOSS_STATS`、`PTYPE_INPUT_DATA`（`NV_MULTI_CONTROLLER_PACKET` 单手柄解析、键鼠解析预留、震动发送预留）。
  - 正常 `/cancel`、ENet 断开及客户端异常失联超时后**强制调用 `InputSink::reset_all()` 清零手柄状态**。
- **配置、测试后端、可观测性与管理 API**
  - `streamd` CLI + TOML 配置 + 交互式 stdin `pin` / `status` / `clients` / `unpair` / `cancel` / `metrics`。
  - 测试后端（循环预编码 H.264/H.265 文件源、合成 H.264/H.265 源、测试音频源、日志与断言输入后端、视频源断开恢复模拟、网络丢包/延迟/抖动模拟）。
  - 分阶段无锁统计指标（采集/编码/封包+FEC/发送分离计量，默认关闭高频日志）及预留 JSON 管理 HTTP API（`/api/status`, `/api/metrics`, `/api/clients`, `/api/pin`, `/api/session/terminate`）。

## 二、尚未验证项（需外部客户端或目标平台）

| 验证项 | 当前状态 | 说明 |
|---|---|---|
| **真实 Moonlight 客户端连接与播放（PC / Android / iOS / Switch）** | **未验证（待人工实测）** | 当前沙箱开发环境无 GUI 与真实 Moonlight 客户端；所有端到端测试均基于自建协议客户端完成。需使用真实 Moonlight 连接 `streamd --video-file <real.h264>` 实测配对、画面播放、音频与手柄输入，并将结果补充至下方表格。 |
| **Linux / macOS 宿主实测** | **Windows 已实测；Linux 通过 CI 验证；macOS 未验证** | 本机为 Windows 11 + Rust 1.97.1 MSVC；Linux 宿主与 ARMv7 交叉编译由 `.github/workflows/ci.yml` 覆盖；macOS 暂未验证。 |
| **ARMv7 32 位交叉编译产物运行** | **已配置 CI 与脚本；本机未安装 ARMv7 linker** | 本机 Windows 环境未安装 `arm-linux-gnueabihf-gcc`，交叉编译检查配置在 GitHub Actions `cross-armv7` 任务与 `scripts/cross-build-armv7.sh`。 |
| **256MB 嵌入式实机性能与 RSS (<32MB, <5ms/帧)** | **未测量（优化目标，待实机测试）** | 仅在目标 PicoKVM 硬件上测量后再填写实测数据。 |

### 真实 Moonlight 客户端验证记录表（待实测填写）

| 客户端版本 / 平台 | mDNS 发现 | 手动 IP | PIN 配对 | H.264 播放 | H.265 播放 | 音频 | 手柄输入与断线复位 | 备注 |
|---|---|---|---|---|---|---|---|---|
| Moonlight PC (Qt) | 待测 | 待测 | 待测 | 待测 | 待测 | 待测 | 待测 | 使用 `scripts/generate-fixtures.sh` 生成真实 H.264 后实测 |
| Moonlight Android | 待测 | 待测 | 待测 | 待测 | 待测 | 待测 | 待测 | 验证 RSA-2048 `SHA256withRSA` 兼容性 |

## 三、等待物理硬件接入的功能

- **`backend-rv1106`**：等待 Luckfox PicoKVM Base 硬件与官方 RV1106 RKMPI SDK 到手后，接入 VI（TC358743 HDMI-IN）、VPSS、VENC（H.264/H.265 硬编）、DMA-BUF 及 HDMI I2S ALSA 音频采集。当前明确返回 `VideoError::HardwareUnavailable`。
- **`backend-usb-gadget`**：等待硬件 OTG 线缆与 Nintendo Switch / Switch 2 实机对接后，接入 Linux configfs `/dev/hidg*` 或 USB Raw Gadget（NS2 Pro 手柄协议）。当前 HID 报告映射逻辑已完成单元测试，硬件 I/O 接口明确返回 `InputError::Unsupported` / `NotReady`。
- **真 PCM -> Opus 编码器（`libopus` FFI）**：当前支持预编码 Opus 零拷贝直通以及无音频/无 `libopus` 时的 RFC 6716 静音降级；待目标 Buildroot 确认 `libopus` 库后通过可选 Cargo feature 接入实时 PCM 编码。
