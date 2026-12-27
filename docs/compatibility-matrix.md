# 参考项目调研与 GameStream 协议兼容性矩阵

## 一、参考项目调研

所有协议行为均以 `LizardByte/Sunshine` 和 `moonlight-stream/moonlight-common-c` 的实际线协议实现为准。本项目采用 **Clean-Room（净室）Rust 实现**，不直接 fork Sunshine，也不拷贝 GPL 源码到 Rust crate 中，避免许可证污染与无关桌面依赖。

| 项目 | 仓库地址 | 可访问性 | 许可证 | 实现完整度 | 可复用范围与处理策略 |
|---|---|---|---|---|---|
| **Sunshine** | `https://github.com/LizardByte/Sunshine` | 公开可访问 | GPL-3.0 | 完整 GameStream 服务端参考（`nvhttp.cpp`、`rtsp.cpp`、`stream.cpp`、`crypto.cpp`、`input.cpp`） | 仅作为协议行为与兼容性规范参考；不直接复制代码，不引入桌面捕获/虚拟显示器/应用管理模块 |
| **moonlight-common-c** | `https://github.com/moonlight-stream/moonlight-common-c` | 公开可访问 | GPL-3.0（第三方 `enet` MIT、`reedsolomon` BSD/MIT） | 权威 Moonlight 客户端协议核心库（`RtspConnection.c`、`SdpGenerator.c`、`VideoStream.c`、`RtpVideoQueue.c`、`VideoDepacketizer.c`、`AudioStream.c`、`ControlStream.c`、`Input.h`） | 仅作为客户端解析行为、头部字节序、加密 IV、FEC 矩阵及控制报文格式的兼容性依据；不直接链接或拷贝源码 |
| **cube-moonlight** | `https://github.com/KCMOStealthRT/cube-moonlight` | 调研时未在公开索引中检索到（可能为私有、已更名或已删除） | 未确认 | 未验证 | 暂不依赖；若后续可访问再补充对比 |
| **LuckfoxTECH/kvm** | `https://github.com/LuckfoxTECH/kvm` | 公开可访问（基于 JetKVM 适配） | GPL-2.0 | Luckfox PicoKVM 完整 IP-KVM 应用（RV1106G3 + V4L2 HDMI-IN + RKMPI + USB Gadget + WebRTC） | 仅参考进程托管、`nativeipc` 监督与 `/dev/watchdog` 关闭行为；不拷贝 GPL-2.0 源码 |
| **luckfox-eng29/kvm_video** | `https://github.com/luckfox-eng29/kvm_video` | 公开可访问（已在外部缓存目录完成实码调研） | GPL-2.0 | 原厂 V4L2 MPLANE+DMABUF + RKMPI VENC 采集进程 | 仅参考设备节点、V4L2 与 RKMPI 调用约定；本项目在 `native/rv1106-capture/` 独立实现，不拷贝 GPL-2.0 源码 |
| **jetkvm/rv1106-system** | `https://github.com/jetkvm/rv1106-system` | 公开可访问 | 混合（Buildroot/Linux GPL-2.0 + Rockchip 专有 RKMPI 二进制库） | RV1106 Buildroot 固件构建系统、内核、工具链与 RKMPI 运行库 | 仅作为 ARMv7 Cortex-A7 目标平台 ABI、浮点约定（`eabihf`）与 Buildroot 集成参考 |

> **许可证策略**：本项目 Rust 核心代码与 `native/rv1106-capture/` 原生 C 采集进程均为独立净室编写（`MIT OR Apache-2.0`），不混入 GPL-2.0 / GPL-3.0 源码。Rockchip RKMPI 头文件与预编译库位于仓库外部缓存（`LUCKFOX_SDK_PATH`），通过独立 uClibc 子进程 `stream-capture` 与静态 musl Rust 进程 `streamd` 解耦通信（详见 [docs/rv1106-architecture.md](rv1106-architecture.md)）。

---

## 二、Moonlight / GameStream 协议兼容性矩阵

目标兼容协议代际：**GameStream Gen 7 / Sunshine 现代协议**（`appversion = 7.1.431.-1`，`GfeVersion = 3.23.0.74`）。

### 1. 设备发现与配对（`nvhttp` + mDNS）

| 能力项 | 协议规范细节 | 阶段 | 状态 |
|---|---|---|---|
| mDNS 服务广播 | `_nvstream._tcp.local.`（UDP `224.0.0.251:5353`），广播 SRV/A/PTR/TXT（空 TXT），端口为最终生效 HTTP 端口（`http_port + port_offset`，默认 `47989`） | Phase 1 | 实现并单元测试（支持非默认 `port_offset` SRV 广播） |
| HTTP `/serverinfo` | XML 响应，含 `hostname`、`appversion`、`GfeVersion`、`uniqueid`、`HttpsPort`、`ExternalPort`、`LocalIP`、可选公网 `ExternalIP`（仅当 UPnP 获知可路由公网 IPv4 时返回）、`ServerCodecModeSupport`、`SupportedDisplayMode`、`PairStatus`、`currentgame`、`state` | Phase 1 | 实现并测试（支持 `port_offset` 自定义端口） |
| 全局端口偏移与 UPnP IGD | 顶层 `port_offset`（默认 `0`）一次性偏移 6 个 GameStream 端口（不含 mDNS/管理口/SSDP）；`upnp = true` 时异步 SSDP 发现 `WANIPConnection`/`WANPPPConnection`、检查归属不抢占冲突端口、支持有限/永久租期续租、路由器重启恢复与退出清理 | Phase 2 | 实现并通过全套 Mock IGD 集成测试（真实路由器公网穿透待实机验证） |
| HTTPS mTLS（端口 `47984`） | 自签名 RSA-2048 X.509 服务端证书；接受自签名客户端证书并在应用层校验客户端证书指纹与配对库匹配 | Phase 1 | 实现并测试 |
| 5 阶段 PIN 配对 | Phase 1 `getservercert` -> Phase 2 `clientchallenge` -> Phase 3 `serverchallengeresp` -> Phase 4 `clientpairingsecret` -> Phase 5 HTTPS `pairchallenge`；`SHA-256` 派生 `AES-128-ECB` 密钥 + `RSASSA-PKCS1-v1_5 SHA-256` 签名/验签 + X.509 证书原始签名位参与哈希 | Phase 1 | 实现并端到端加密测试 |
| 配对持久化与撤销 | JSON/文件持久化客户端 `uniqueid`、证书 PEM 与指纹；支持 `/unpair` 及撤销授权 | Phase 1 | 实现并测试 |
| 手动 IP 连接 | 不依赖 mDNS，直接响应 HTTP/HTTPS 请求 | Phase 1 | 实现并测试 |

### 2. 应用列表与会话管理

| 能力项 | 协议规范细节 | 阶段 | 状态 |
|---|---|---|---|
| 固定单应用 `/applist` | 仅暴露 `ID=1`, `AppTitle=HDMI Input`, `IsHdrSupported=0` | Phase 1 | 实现并测试 |
| 应用封面 `/appasset` | 返回内置轻量 PNG 图标避免客户端请求失败 | Phase 1 | 实现并测试 |
| `/launch` 与 `/resume` | 解析 `appid`、`mode`（`WxHxFPS`）、`rikey`（16B AES 密钥）、`rikeyid`、音频参数；返回 `sessionUrl0=rtsp://<ip>:<port>` | Phase 1 | 实现并测试 |
| `/cancel` 与服务端主动终止 | 清理活动会话、复位手柄状态、停止媒体任务 | Phase 1 | 实现并测试 |
| 单客户端限制、超时、断线清理、重连 | 同时仅允许 1 个活跃会话；心跳/RTSP 超时自动清理并允许重新连接 | Phase 1 | 实现并测试 |

### 3. RTSP 协商（端口 `48010`）

| 能力项 | 协议规范细节 | 阶段 | 状态 |
|---|---|---|---|
| TCP RTSP (`rtsp://`) | 处理 `OPTIONS`、`DESCRIBE`、`SETUP`、`ANNOUNCE`、`PLAY`、`TEARDOWN` | Phase 1 | 实现并测试 |
| `DESCRIBE` SDP 响应 | 返回 `sprop-parameter-sets=AAAAAU`、`a=fmtp:97 surround-params=21101`、`x-ss-general.featureFlags`、`x-ss-general.encryptionSupported`（仅声明实际支持能力） | Phase 1 | 实现并测试 |
| `SETUP` 轨道端口协商 | 支持 `streamid=audio/0/0`、`streamid=video/0/0`、`streamid=control/13/0`，返回 `Transport: server_port=...`、`Session`、`X-SS-Ping-Payload`、`X-SS-Connect-Data` | Phase 1 | 实现并测试 |
| `ANNOUNCE` SDP 参数解析 | 解析 `x-nv-video[0].*`、`x-nv-vqos[0].*`、`x-nv-audio.*`、`x-nv-general.*`、`x-ss-general.encryptionEnabled`，并按服务端实际能力校验/裁剪 | Phase 1 | 实现并测试 |

### 4. 视频传输（UDP 端口 `47998`）

| 能力项 | 协议规范细节 | 阶段 | 状态 |
|---|---|---|---|
| H.264 SDR (720p30/60, 1080p30/60) | Annex-B 起始码解析、NALU/AU 边界识别、SPS/PPS 提取并在 IDR 前注入、IDR 请求响应 | Phase 1 | 实现并测试 |
| H.265 (HEVC) SDR | Annex-B VPS/SPS/PPS + IDR/CRA/TRAIL 解析与封包（按配置决定是否在 `ServerCodecModeSupport` 中声明 `0x100`） | Phase 2 | 实现协议层与测试源，真机硬编待硬件接入 |
| RTP + `NV_VIDEO_PACKET` + `video_short_frame_header` | 标准 12B RTP 头 + 16B `NV_VIDEO_PACKET`（`streamPacketIndex << 8`、`frameIndex`、`flags`、`multiFecFlags`、`multiFecBlocks`、`fecInfo`）+ 8B `video_short_frame_header` | Phase 1 | 实现并单元测试 |
| Reed-Solomon FEC | GF(2^8) 多项式 `0x11D` 系统范德蒙德矩阵，兼容 `moonlight-common-c` `rs.c`；支持单块/多块 FEC 及可配置冗余比例 | Phase 1 | 实现编解码丢包恢复单元测试 |
| 视频加密 (`SS_ENC_VIDEO`) | AES-128-GCM（12B IV: `frameIndex_le || 0..0 || 'H' || 'V'`），按 RTSP 协商启用 | Phase 1 | 实现并测试 |
| 有界队列、发送节奏与过期帧丢弃 | 固定容量有界队列（默认 2~4 帧），拥塞时丢弃过期非关键帧并在恢复时触发 IDR，禁止无限缓冲 | Phase 1 | 实现并测试 |
| 参考帧失效 / 丢包反馈 | 处理控制通道 `PTYPE_IDR_FRAME`、`PTYPE_INVALIDATE_REF_FRAMES`、`PTYPE_LOSS_STATS`，触发编码器 IDR | Phase 1 | 实现并测试 |

### 5. 音频传输（UDP 端口 `48000`）

| 能力项 | 协议规范细节 | 阶段 | 状态 |
|---|---|---|---|
| 48kHz 双声道音频管线 | 支持预编码 Opus 直通（零重复编码）及 PCM 48kHz Stereo 输入（内置 RFC 6716 帧封包/静音降级 + 可选 `opus-ffi` 编码扩展接口） | Phase 1 | 实现并测试 |
| 音频 RTP + `SS_ENC_AUDIO` | 12B RTP 头（`pt=97`）+ AES-128-CBC 加密（IV = `be32(rikeyid + seq) || 0x00*12`，PKCS#7 填充） | Phase 1 | 实现并测试 |
| 音频 RS-FEC | 每 4 个数据分片生成 2 个冗余分片（RS(4,2)），RTP `pt=0xC7`，携带 12B `AUDIO_FEC_HEADER` | Phase 1 | 实现并编解码恢复测试 |
| 音视频同步与无音频源降级 | 共享单调会话时钟计算 90kHz 视频 / 48kHz 音频时间戳；无音频源时支持自动静音帧降级或按配置关闭 | Phase 1 | 实现并测试 |

### 6. 控制通道（UDP 端口 `47999`，ENet）

| 能力项 | 协议规范细节 | 阶段 | 状态 |
|---|---|---|---|
| 纯 Rust ENet 协议服务端 | 支持 `CONNECT`/`VERIFY_CONNECT`、`PING`、`ACKNOWLEDGE`、`SEND_RELIABLE`、`SEND_UNRELIABLE`、`SEND_UNSEQUENCED`、`DISCONNECT`、多通道（Generic/Urgent/Input） | Phase 1 | 实现并测试 |
| Control V2 加密 (`SS_ENC_CONTROL_V2`) | `NVCTL_ENCRYPTED_PACKET_HEADER`（`0x0001` + len + seq + 16B tag）+ AES-128-GCM（IV: `seq_le || 0..0 || 'C'/'H' || 'C'`），防重放序号检查 | Phase 1 | 实现并测试 |
| 控制指令与心跳 | `PTYPE_START_B`、`PTYPE_PERIODIC_PING`、`PTYPE_IDR_FRAME`、`PTYPE_LOSS_STATS`、`PTYPE_INVALIDATE_REF_FRAMES`、`PTYPE_INPUT_DATA`、`PTYPE_TERMINATION` | Phase 1 | 实现并测试 |
| 单手柄输入解析 | 解析 `NV_MULTI_CONTROLLER_PACKET`（按键位掩码、双摇杆 `i16`、模拟扳机 `u8`、`activeGamepadMask` 热插拔状态）；断线/异常终止强制归零 | Phase 1 | 实现并测试 |
| 震动/键鼠接口预留 | 预留 `RumbleCommand` 发送编码与 `KeyboardEvent`/`MouseEvent` 解析接口及 trait 回调 | Phase 1 | 实现协议解析与接口预留 |

---

## 三、真实硬件与 Moonlight 验证边界声明

- **已在本开发环境通过自动化测试验证**：所有协议序列化/反序列化、5 阶段配对加密握手、mTLS 证书校验、RTSP/SDP 协商、H.264/H.265 NALU/AU 解析、RTP 分片、Video/Audio RS-FEC 丢包恢复、AES-128-GCM/CBC 加解密、纯 Rust ENet 握手与控制输入、手柄断线复位、故障注入（丢包/延迟/抖动/视频源断开恢复/客户端异常断线）、会话生命周期与长时间稳定性测试。
- **尚未验证（需外部条件）**：
  1. **真实 Moonlight 客户端（PC/Android/iOS/Switch）实机连接与画面播放**：当前无 GUI/Moonlight 客户端环境，需在局域网中使用真实 Moonlight 客户端连接 `streamd` 并单独记录实测结果（见 `docs/verification-status.md`）。
  2. **Luckfox PicoKVM Base (RV1106G3) 实机运行**：`native/rv1106-capture`（已使用真实外部 Luckfox SDK 交叉编译链接）与 `backend-rv1106` 已完整实现并通过模拟子进程集成测试，但仍待连接实体 PicoKVM 开发板完成真实 HDMI/VENC/watchdog 验证（详见 [docs/hardware-validation.md](hardware-validation.md)）。`backend-usb-gadget` 仍作为后续硬件手柄输出阶段的预留扩展。
