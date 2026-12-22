# 实现状态与实机验证记录

本文档严格区分 **已实现并经自动化测试验证**、**已交叉编译链接验证（待板端运行）**、**尚未经外部客户端/实机验证** 以及 **后续硬件阶段预留模块**。

## 一、已实现并经自动化测试验证的功能

- **CI 与工具链基线**
  - 修复 `socket2` `all` feature、`crypto.rs` MSRV 1.87 Clippy 告警及 workspace manifest 警告。
  - 通过 `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace`、release 构建、feature 组合检查与脚本语法检查。
- **设备发现、配对、RTSP 与媒体/控制协议 (`gamestream-protocol` + `gamestream-server`)**
  - mDNS `_nvstream._tcp.local.`、`/serverinfo` XML、自签名 RSA-2048 X.509/mTLS、5 阶段 Gen 7 PIN 配对、`HDMI Input` 应用入口、单客户端互斥与重连。
  - RTSP `OPTIONS`/`DESCRIBE`/`SETUP`/`ANNOUNCE`/`PLAY`/`TEARDOWN` 与宿主能力裁剪。
  - H.264/H.265 Annex-B 解析与参数集注入、视频/音频 RTP + RS-FEC + AES-GCM/CBC、纯 Rust ENet 控制通道与断线强制 `InputSink::reset_all()`。
- **RV1106 双进程后端与二进制 IPC (`backend-rv1106` + `gamestream-server` + `streamd`)**
  - 版本化二进制 Unix Domain Socket 协议（独立 `ctrl.sock` / `data.sock`，`SOCK_STREAM` + 16 字节帧头 + 48 字节视频元数据，控制帧上限 `4 KiB`、数据帧上限 `4 MiB`，严禁 JSON/Base64 视频封装）。
  - `StreamBackendFactory` 正式工厂支持 `rv1106`、`test-file`、`test-synthetic`；选择 `rv1106` 失败时明确报错，绝不自动降级测试画面。
  - `Rv1106VideoSource` 完整实现子进程监督、动态 IDR/码率下发、有限次数指数退避崩溃恢复（仅持续健康后才重置预算）、超时与取消清理。
  - `streamd` 根据 CPU 核心数在单核设备自动采用 Tokio `current_thread` 运行时降低线程与内存开销，并支持后台无 stdin 运行与 `SIGTERM` 优雅退出。
  - **自动化测试覆盖范围（明确区分层次）**：
    - *内存 / Cursor 编解码层*：C `test_ipc_proto` 与 Rust `backend-rv1106::ipc` 单元测试覆盖帧头/元数据字节序、512 KiB 大尺寸 IDR 往返（`Cursor`）、畸形长度拒绝、32 位溢出边界（`u32::MAX`），以及视频 RTP/FEC 大尺寸 IDR（512 KiB / 1 MiB）与小帧线协议一致性的无 panic 回归测试。
    - *真实 Unix Socket 传输层*：C `test_ipc_proto` 基于真实 `socketpair(AF_UNIX, SOCK_STREAM)` 验证 100 组并发控制写不交错、2 MiB 阻塞对端发送截止时间、`stop_fd` 取消发送以及并发阻塞收/发失败安全 `shutdown`；Rust `backend-rv1106` 测试覆盖分片/超时短读恢复与非阻塞 `WouldBlock` 续读。
    - *模拟子进程与服务端生命周期层*：`backend-rv1106`、`gamestream-server` 与 `streamd` 集成测试使用模拟 `stream-capture` 进程验证 Annex-B 码流传输、动态 IDR/码率控制、重启预算上限（含卡死 `RECOVERING` 耗尽预算自动拆会话）、退避期间取消（不重复启动子进程）、并发超时停服无死锁、旧会话回滚不误删新会话、硬件失败不降级测试画面，以及 `streamd` 关闭 stdin 与保持打开空闲 stdin 两种场景下的 `SIGTERM` 优雅退出。

## 二、已实现并完成真实 SDK 交叉编译与打包验证（待实机运行）

| 模块 / 产物 | 验证内容 | 当前状态 |
|---|---|---|
| `native/rv1106-capture` (`stream-capture`) | 独立实现 V4L2 MPLANE+DMABUF、HDMI DV_TIMINGS/`SOURCE_CHANGE`、RKMPI MB Pool 引用计数保护、H.264/H.265 VENC、可选 RGA2 硬缩放及 `--probe`/`--capture-test`/`--benchmark`；已使用真实 Luckfox uClibc GCC 8.3.0 与真实 `librockit.so`/`librockchip_mpp.so.1`/`librga.so` 零告警编译链接并通过 `file`/`readelf` ABI 校验 | **已实现、已真实 SDK 编译链接；待 PicoKVM 实机运行** |
| `streamd` (`armv7-unknown-linux-musleabihf`) | 全静态 ARMv7-A hard-float 二进制（零动态 `NEEDED` 依赖） | **已交叉编译并校验静态 ELF；待 PicoKVM 实机运行** |
| `streamd` (`armv7-unknown-linux-gnueabihf`) | 动态 ARMv7-A GNU hard-float 二进制 | **已交叉编译并校验 ELF** |
| `dist/gamestream-picokvm-armv7.tar.gz` | 完整部署包（含 `streamd`、`stream-capture`、`streamd.toml`、5 个板端脚本、`README.md`、`SHA256SUMS`） | **已生成并校验；待上传开发板实测** |
| 原厂接管/恢复与宿主机部署脚本 | 依据 `LuckfoxTECH/kvm` 实码分析实现 watchdog-safe 优雅停服（绝不 `kill -9`）、设备占用检测与可逆恢复；`sh -n` / `bash -n` 语法通过 | **已实现并语法检查；待 PicoKVM 实机验证** |

## 三、待实机与外部客户端验证项

| 验证项 | 当前状态 | 验证方法 |
|---|---|---|
| **PicoKVM 实机 `probe` / `takeover` / `restore`（不触发 watchdog 重启）** | **待实机验证** | `KVM_HOST=<IP> ./scripts/probe-board.sh` 与 `./scripts/e2e-board-validate.sh` |
| **真实 HDMI-IN + RKMPI VENC 采集与 `ffprobe`/`ffmpeg` 真解码** | **待实机验证** | `KVM_HOST=<IP> ./scripts/test-hdmi.sh h264 10` 及 `h265 10` |
| **HDMI 热插拔 / NS2 休眠唤醒 / 动态分辨率切换** | **待实机验证** | 见 [docs/hardware-validation.md](hardware-validation.md) |
| **1080p60 实测 FPS、码率、P50/P95/P99 本地延迟、CPU 与 RSS** | **待实机验证** | `stream-capture --benchmark --duration 60` |
| **真实 Moonlight 客户端连接与播放（PC / Android / iOS / Switch）** | **待实机验证** | 连接板端 `streamd` 验证配对、画面、IDR/码率控制与断线清理 |

### 真实 Moonlight 客户端验证记录表（待实测填写）

| 客户端版本 / 平台 | mDNS 发现 | 手动 IP | PIN 配对 | H.264 播放 | H.265 播放 | 音频 | 手柄输入与断线复位 | 备注 |
|---|---|---|---|---|---|---|---|---|
| Moonlight PC (Qt) | 待测 | 待测 | 待测 | 待测 | 待测 | 待测 | 待测 | 连接板端 `streamd` 实测 |
| Moonlight Android | 待测 | 待测 | 待测 | 待测 | 待测 | 待测 | 待测 | 验证 RSA-2048 `SHA256withRSA` 兼容性 |

## 四、后续阶段预留模块

- **HDMI 真实音频采集**：当前使用静音音频后端（`test-silence`），保留 `AudioSource` 与 `Rv1106AudioSource` 接口供后续接入 HDMI I2S ALSA + `libopus`。
- **USB Gadget 真实手柄输出 (`backend-usb-gadget`)**：当前使用日志输入后端（`log`），保留 `InputSink` 与 HID 映射供后续接入 Linux configfs `/dev/hidg*` / USB Raw Gadget。
