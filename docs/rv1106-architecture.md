# Rockchip RV1106 双进程硬件架构设计

本文档描述 Luckfox PicoKVM Base（Rockchip RV1106G3 / 单核 ARMv7-A Cortex-A7 1.2GHz / 256MB DDR3L / Buildroot Linux）的正式原生硬件采集与编码架构。

## 一、双进程解耦架构

```text
HDMI-IN (/dev/v4l-subdev2 + /dev/video0)
   │  V4L2 MPLANE (YUYV) + DMA-BUF fd (RKMPI MB Pool)
   ▼
┌──────────────────────────────────────────────────────────┐
│  stream-capture (native/rv1106-capture/, ARMv7 uClibc C) │
│  ├─ HDMI DV Timings / SOURCE_CHANGE 事件监听与热插拔恢复   │
│  ├─ DMA-BUF 所有权与 RK_MPI_MB_InquireUserCnt 引用计数保护 │
│  ├─ (直通主路径) V4L2 YUYV DMA-BUF ──▶ RKMPI VENC (H264/H265)
│  └─ (可选硬缩放) V4L2 YUYV DMA-BUF ──▶ RGA2 NV12 ──▶ VENC │
└──────────────────┬────────────────────┬──────────────────┘
                   │ ctrl.sock (binary) │ data.sock (binary, Annex-B only)
                   ▼                    ▼
┌──────────────────────────────────────────────────────────┐
│  streamd (Rust, 静态 ARMv7 musl, 单核 current_thread)     │
│  ├─ backend-rv1106: 子进程监督 / 指数退避重启 / IPC 收发   │
│  ├─ BoundedFrameQueue (默认 2 帧有界低延迟丢帧策略)        │
│  ├─ GameStream nvhttp / mTLS / RTSP / ENet Control V2    │
│  └─ Video/Audio RTP + GF(2^8) RS-FEC + AES-GCM/CBC       │
└──────────────────────────────────────────────────────────┘
```

### 为何采用双进程（静态 musl Rust + uClibc 原生 C）

1. **ABI 隔离**：PicoKVM 原厂 Buildroot rootfs 使用 uClibc（`/lib/ld-uClibc.so.0`、`libc.so.0`），厂商预编译媒体库 `librockit.so`、`librockchip_mpp.so.1`、`librga.so` 均针对 `arm-rockchip830-linux-uclibcgnueabihf` 构建。将 Rust `streamd` 构建为全静态 `armv7-unknown-linux-musleabihf` 二进制，并将所有 RKMPI/V4L2/RGA 调用隔离在仅 ~46KB 的原生 uClibc C 进程 `stream-capture` 中，彻底避免 Rust musl 进程加载 uClibc 动态库导致的符号与 TLS 冲突。
2. **故障隔离与快速恢复**：V4L2 驱动异常、HDMI 瞬断或 VENC 卡死均限制在 `stream-capture` 子进程内，`streamd` 可检测退出并以有限次指数退避重建采集进程，且不中断已配对状态。
3. **绝对独立链路**：两个进程均由本项目独立实现，不依赖原厂 `kvm_app` 或 `kvm_video`，不使用 HTTP 视频中转或 WebRTC 转发。

## 二、零拷贝 DMA-BUF 与所有权保护

- `stream-capture` 打开 `/dev/video0` 时先通过 `VIDIOC_QUERYCAP` 与 `VIDIOC_ENUM_FMT` 验证 `V4L2_CAP_VIDEO_CAPTURE_MPLANE`、`V4L2_CAP_STREAMING` 与 `V4L2_PIX_FMT_YUYV`，并通过 `VIDIOC_S_FMT` + `VIDIOC_REQBUFS(V4L2_MEMORY_DMABUF)` + `VIDIOC_QUERYBUF` 读取驱动真实返回的 `width`、`height`、`bytesperline`、`sizeimage`、`num_planes` 与缓冲区数量。
- 优先通过 `RK_MPI_MB_CreatePool(MB_ALLOC_TYPE_DMA, bPreAlloc=RK_TRUE)` 分配 DMA-BUF 内存池，池容量为 `actual_v4l2_bufs + 2`（受限于 256MB DDR3L 上限保护）。
- **严格所有权与引用计数同步**：每次 `VIDIOC_DQBUF` 取出帧提交 `RK_MPI_VENC_SendFrame` 后，该块标记为 `GS_BUF_IN_VENC`；重新提交给 V4L2 (`VIDIOC_QBUF`) 前通过 `RK_MPI_MB_InquireUserCnt(mb_blk) == 1` 确认 VENC 已释放引用（仅剩本进程自身 1 份持有；若出现 `<= 0` 的异常引用计数则立即失败并重建管线，绝不将其当作空闲块复用），再轮换空闲块回队。若所有块均仍在编码且超过超时窗口，返回 `-EBUSY` 计入丢帧并重建管线，绝不提前覆盖编码器正在读取的 DMA-BUF。
- **原始视频帧严禁经过 Rust IPC**：仅压缩后的 H.264/H.265 Annex-B 码流跨越 Unix Domain Socket。

## 三、硬件编码与缩放策略

- **直通主路径（默认）**：输入分辨率 == 输出分辨率时，V4L2 YUYV DMA-BUF 直接送入 RKMPI VENC（`RK_FMT_YUV422_YUYV` -> `RK_VIDEO_ID_AVC` / `RK_VIDEO_ID_HEVC`），零拷贝、无色空间转换、最低延迟。
- **可选 RGA2 硬件缩放**：当 `allow_hw_scale = true` 且请求分辨率与 HDMI 输入不同时，通过 Rockchip `librga.so` (`wrapbuffer_fd_t` + `imresize_t`, `INTER_LINEAR`, `sync=1`) 在 DMA-BUF 间直接完成硬件缩放与 YUYV -> NV12 (`RK_FMT_YUV420SP`) 转换后送入 VENC。
- **禁止 CPU 软件缩放**：当 `allow_hw_scale = false` 或硬件缩放不可用时，按原生 HDMI 分辨率编码或明确返回错误，绝不做软件缩放或伪造成功。
- **低延迟编码参数**：默认 H.264 1080p60 15Mbps、GOP 60、NormalP 无 B 帧（`u32MaxLtrCount = 0`）、`u32StreamBufCnt = 3`、`bByFrame = RK_TRUE`、`VENC_CHN_REF_BUF_SHARE_S` 开启参考帧缓冲共享；支持 `RK_MPI_VENC_RequestIDR` 主动关键帧与 `RK_MPI_VENC_GetChnAttr`/`SetChnAttr` 动态码率更新；内置 VPS/SPS/PPS 缓存并在缺失时自动注入 IDR 之前。

## 四、二进制 IPC v1 协议（`SOCK_STREAM` 双通道）

为避免大尺寸 1080p IDR 帧超出默认 `SOCK_SEQPACKET` 单报文限制，采用两条独立 `AF_UNIX` `SOCK_STREAM` 通道（`ctrl.sock` 与 `data.sock`）：

- **统一 16 字节小端帧头**：`magic = 0x56525347 ('G','S','R','V')`、`version = 1`、`msg_type (u16)`、`seq (u32)`、`payload_len (u32)`。
- **严格大小限制**：控制通道最大 `4 KiB`，视频数据通道最大 `4 MiB`。
- **控制指令**：`CMD_START`、`CMD_STOP`、`CMD_CONFIGURE`、`CMD_REQUEST_IDR`、`CMD_SET_BITRATE`、`CMD_QUERY_STATUS`、`CMD_SHUTDOWN`；回复 `MSG_ACK`、`MSG_STATUS`；异步事件 `EVT_SIGNAL`、`EVT_ERROR`（`EVT_STATS` 为协议枚举保留位，当前按需通过 `CMD_QUERY_STATUS` / `MSG_STATUS` 查询统计）。
- **视频数据帧 (`MSG_VIDEO_FRAME`)**：48 字节固定小端元数据头（`frame_seq`、`codec`、`is_keyframe`、`flags`、`width`、`height`、`fps_milli`、`pts_us`、`capture_us`、`encode_us`、`data_len`）+ 紧随其后的原始 Annex-B 字节，发送端在非阻塞套接字上使用 `sendmsg` 向量化写入并受单一单调截止时间约束（可由 `wakeup_fd` 取消），背压时在帧边界丢弃过期帧，避免阻塞 VENC 输出缓冲释放。

## 五、单核 Cortex-A7 与 256MB 内存优化

- `streamd` 启动时检测 `available_parallelism()`：单核环境自动使用 Tokio `Builder::new_current_thread()` + `max_blocking_threads(4)`，消除多线程 work-stealing 调度与栈内存开销。
- 所有队列严格有界（视频默认 `max_queue_frames = 2`），高频统计日志默认关闭（`stats_log_interval_secs = 0`），所有阻塞等待均带超时与 `wakeup_pipe` 唤醒，无忙轮询。
- `stream-capture` 启用 `PR_SET_PDEATHSIG(SIGTERM)`，父进程异常崩溃时子进程立即释放 V4L2 与 RKMPI 资源。

## 六、外部参考来源与许可证边界

本仓库（含 `native/rv1106-capture/` 与全部 Rust crates）统一采用 `MIT OR Apache-2.0` 独立实现，**未复制**任何受 GPLv2 约束的原厂源码：

| 参考项目 / SDK | 上游许可证 | 本项目使用方式 |
|---|---|---|
| `luckfox-eng29/kvm_video` | GPL-2.0 | 仅调研设备节点路径、V4L2 MPLANE/DMABUF/DV_TIMINGS 硬件流程及 RKMPI 调用约定；未复制任何源码 |
| `LuckfoxTECH/kvm` | GPL-2.0 | 仅调研 `kvm_app` 守护进程模型、子进程重启机制与 `/dev/watchdog` `'V'` 魔术字安全退出行为；未复制任何源码 |
| `LuckfoxTECH/luckfox-pico` (RKMPI headers) | `GPL-2.0 WITH Linux-syscall-note OR Apache-2.0` | 外部缓存目录（`LUCKFOX_SDK_PATH`）提供头文件、预编译动态库与交叉编译工具链，不提交进本仓库 |
| `LuckfoxTECH/luckfox_pico_rkmpi_example` | Apache-2.0 / 厂商示例 | 仅调研 RKMPI API 惯用法 |
