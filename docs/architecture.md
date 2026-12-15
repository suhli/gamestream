# 轻量级嵌入式 GameStream 服务端架构设计

## 一、设计目标与约束

- **目标硬件**：Luckfox PicoKVM Base（Rockchip RV1106G3 单核 Cortex-A7，256MB DDR3L，8GB eMMC，Buildroot Linux，100Mbps 以太网，HDMI IN + RKMPI + USB OTG Gadget）。
- **核心原则**：
  - 协议层与媒体/输入硬件后端**完全解耦**。
  - **零重型依赖**：不依赖 FFmpeg、GStreamer、X11、Wayland、OpenSSL、Docker、systemd。
  - **低延迟与有界内存**：所有音视频通道采用有界队列与缓冲区复用；拥塞时丢弃过期非关键帧，禁止无限缓冲堆积。
  - **单核友好**：低锁竞争、紧凑热路径内存分配、默认关闭高频调试日志与采样。

## 二、Workspace 模块划分与依赖方向

```text
                ┌──────────────────────┐
                │       streamd        │  CLI / TOML 配置 / 生命周期 / 信号处理
                └──────────┬───────────┘
                           │
         ┌─────────────────┼─────────────────┐
         ▼                 ▼                 ▼
┌─────────────────┐ ┌─────────────┐ ┌────────────────────┐
│gamestream-server│ │backend-test │ │backend-rv1106 /    │
│                 │ │             │ │backend-usb-gadget  │
│ - nvhttp/mTLS   │ │ - H264/H265 │ │ (feature-gated     │
│ - mDNS          │ │ - WAV/Opus  │ │  hardware stubs)   │
│ - RTSP/SDP      │ │ - Fault Inj │ │                    │
│ - Session Mgr   │ │ - Log/Assert│ │                    │
│ - Pipelines     │ └──────┬──────┘ └─────────┬──────────┘
│ - Metrics/Mgmt  │        │                  │
└────────┬────────┘        │                  │
         │                 ▼                  ▼
         ├───────────►┌──────────┐      ┌──────────┐
         │            │media-core│      │input-core│
         │            └──────────┘      └──────────┘
         ▼
┌───────────────────┐
│gamestream-protocol│  纯协议层：无硬件依赖、无全局状态
│ - XML / Pairing   │
│ - RSA / AES / TLS │
│ - mDNS wire       │
│ - RTSP / SDP      │
│ - Video RTP / FEC │
│ - Audio RTP / FEC │
│ - ENet / Control  │
└───────────────────┘
```

### 依赖规则

1. `gamestream-protocol`、`media-core`、`input-core` 互不依赖具体服务器或硬件实现。
2. `gamestream-server` 仅依赖 trait 接口（`VideoSource`、`VideoEncoder`、`AudioSource`、`InputSink`）与 `gamestream-protocol`。
3. `backend-test`、`backend-rv1106`、`backend-usb-gadget` 仅实现 `media-core` 与 `input-core` trait，并通过 Cargo features 控制是否编译进 `streamd`。

## 三、核心数据流与背压策略

1. **视频管线**：
   - `VideoSource` 产出 `VideoFrame`（`Raw` 或 `Encoded` Annex-B 字节流，支持零重编码直通）。
   - 若为 `Raw` 则经 `VideoEncoder` 编码；若为 `Encoded` 则直接透传，同时通过 `VideoEncoder::request_idr()` 传递关键帧请求。
   - Annex-B 解析器校验/拆分 Access Unit，并在每个 IDR 帧前确保附带最新 SPS/PPS（H.265 附带 VPS/SPS/PPS）。
   - 视频发送器使用有界队列（默认容量 3 帧）：若下游网络拥塞导致队列满，优先丢弃旧的 P 帧并置位 `pending_idr`，下一帧待 IDR 到来时恢复发送。
   - 每帧切分为 `<= negotiated_packet_size` 载荷分片，写入 `RTP` + `NV_VIDEO_PACKET` + `video_short_frame_header`，按需执行 AES-128-GCM 加密与 Reed-Solomon FEC 冗余分片生成，按帧内均匀节奏发送。

2. **音频管线**：
   - `AudioSource` 支持直接输出预编码 48kHz Stereo Opus 包（直通模式）或 48kHz Stereo PCM（通过 `OpusEncoder` 编码或无源时静音帧降级）。
   - 使用与视频共享的单调会话时钟生成 48kHz RTP 时间戳。
   - 执行 AES-128-CBC 加密（当协商启用 `SS_ENC_AUDIO`），每 4 个音频包生成 2 个 RS(4,2) 冗余包（`pt=0xC7`）。
   - 有界发送队列（默认 8 包，约 40ms），超限时丢弃最旧音频包以防止延迟漂移。

3. **控制与输入管线**：
   - 纯 Rust ENet UDP 服务端管理单客户端 peer、可靠/不可靠/无序传输及心跳超时检测。
   - 解密 Control V2 (`SS_ENC_CONTROL_V2`) AES-128-GCM 报文并校验递增序列号防重放。
   - 分发：
     - `PTYPE_IDR_FRAME` / `PTYPE_INVALIDATE_REF_FRAMES` -> 触发 `VideoEncoder::request_idr()`。
     - `PTYPE_LOSS_STATS` -> 更新可观测性统计并在高丢包时建议触发 IDR。
     - `PTYPE_INPUT_DATA` -> 解析手柄状态（单手柄索引 0）、热插拔及预留键鼠事件，推送至 `InputSink`。
   - **安全复位保证**：当 ENet 断开、心跳超时、`/cancel` 或会话销毁时，立即调用 `InputSink::reset_all()`，确保所有按键、扳机与双摇杆归零。

## 四、目标性能预算（优化目标，待实机实测）

| 指标 | 目标值 | 测量口径 |
|---|---|---|
| 视频规格 | 1080p60 H.264 SDR，单客户端 | 硬件 RKMPI 编码直通 |
| 服务端额外单帧处理耗时 | `< 5 ms` | 仅包含分包 + FEC + 加密 + 发送耗时，**不包含**硬件采集、编码及网络 RTT |
| 常驻内存（RSS） | `< 32 MB` | 256MB DDR3L 环境下为内核、CMA/DMA-BUF 与 RKMPI 留足空间 |
| 长时间稳定性 | 无持续内存增长 | 有界队列 + 预分配复用缓冲区 |
| 异常恢复 | HDMI 中断/网络抖动/客户端断线后自动恢复 | 自动重连、IDR 恢复与手柄状态清零 |
