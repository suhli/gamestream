# Luckfox PicoKVM 实机验证清单与操作步骤

本文档明确区分当前**已完成（代码实现/交叉编译/自动化测试）**与**待实机验证**项，并提供今晚拿到开发板后的最短实机验证步骤。详细的分阶段手动部署、排障与 Moonlight 测试操作见 [PicoKVM 上板部署与手动测试操作手册](manual-testing-guide.md)。

## 一、验证状态分层

### 1. 已实现且完成编译 / 自动化验证（不依赖实机）

- **CI 与 Rust Workspace**：`socket2` `all` feature、`crypto.rs` MSRV 1.87 Clippy 告警、manifest 警告全部修复；`cargo fmt`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 全部通过。
- **原生 C 采集与编码进程 (`native/rv1106-capture`)**：
  - 完整实现 V4L2 MPLANE+DMABUF 采集、HDMI DV Timings / `V4L2_EVENT_SOURCE_CHANGE` 监听、RKMPI MB Pool 引用计数保护、H.264/H.265 VENC 硬件编码、动态 IDR/码率调整、可选 RGA2 硬件缩放、二进制 IPC 客户端及 `--probe` / `--capture-test` / `--benchmark` 独立诊断工具。
  - 宿主机 C 单元测试（`make host-test`）通过。
  - 已使用真实外部 Luckfox RV1106 uClibc 工具链与真实 `librockit.so` / `librockchip_mpp.so.1` / `librga.so` 零告警编译链接并通过 `file` / `readelf` ABI 校验。
- **双进程二进制 IPC 与 Rust 后端 (`backend-rv1106` + `gamestream-server` + `streamd`)**：
  - 内存/Cursor 编解码测试覆盖 512 KiB 大尺寸 IDR 帧往返、畸形长度拒绝与 `u32::MAX` 边界；真实 Unix `socketpair` 测试覆盖并发控制写不交错、2 MiB 阻塞对端发送截止时间与 `stop_fd` 取消；模拟子进程集成测试覆盖 Annex-B 码流传输、动态 IDR/码率控制、退避期间取消（不重复拉起子进程）、卡死状态重启预算耗尽自动拆会话、并发超时停服无死锁、旧会话回滚不误删新会话，以及硬件失败不降级测试画面。
  - 已完成 `armv7-unknown-linux-musleabihf` 静态二进制与 `armv7-unknown-linux-gnueabihf` 动态二进制交叉编译及完整 `dist/gamestream-picokvm-armv7.tar.gz` 打包校验。
- **脚本语法校验**：全部板端 POSIX `sh` 脚本（`sh -n`）与宿主机 `bash` 脚本（`bash -n`）语法通过。

### 2. 待实机验证项（今晚连接 PicoKVM 硬件后执行）

- 原厂系统实际的 `/etc/init.d/` 脚本名称、`/dev/watchdog` 释放行为与 `takeover.sh` / `restore.sh` 完整往返。
- 真实 HDMI 信号源（Nintendo Switch 2 / PC）下的 `VIDIOC_QUERY_DV_TIMINGS`、`V4L2_PIX_FMT_YUYV` 实测 stride/sizeimage 与 DMA-BUF 零拷贝直通 VENC。
- 真实 H.264 / H.265 硬件编码产出码流经 `ffprobe` / `ffmpeg` 解码检验，以及 1080p60 / 720p60 实测 FPS、码率、CPU 占用、RSS 与延迟分位（P50/P95/P99）。
- HDMI 热插拔、NS2 休眠唤醒、动态分辨率/帧率切换恢复。
- 真实 Moonlight 客户端配对、1080p60 串流播放、动态码率与 IDR 恢复、异常断线清理。

## 二、今晚实机最短验证步骤（建议 10-15 分钟完成）

> 前置条件：开发板已通电接入局域网并连接 HDMI 信号源（如 NS2 或 PC），开发机可通过 SSH 访问开发板。

### Step 0：设置环境变量

```bash
export KVM_HOST="<PicoKVM_IP>"
export KVM_USER="root"
# 如需指定密钥：export KVM_SSH_KEY="$HOME/.ssh/id_ed25519"
```

### Step 1：一键完成探测 -> 部署 -> 安全接管 -> H.264 10秒硬件抓流与解码校验 -> 自动恢复原厂

```bash
./scripts/e2e-board-validate.sh h264 10
```

观察确认：
1. `probe-board.sh` 正常打印内核、剩余空间、原厂 `kvm_app`/`kvm_video`、`/dev/watchdog` 持有者与 `librockit.so` 等共享库路径。
2. `takeover.sh` 优雅停止原厂服务且**未触发板子重启**，`/dev/video0` 与 `/dev/v4l-subdev2` 持有者均为 `none`。
3. `stream-capture --probe` 显示 `HDMI signal: locked=yes`、`DMA-BUF pool: OK`、`VENC (h264): OK`。
4. `stream-capture --capture-test` 输出实测 FPS、平均/峰值码率、P50/P95/P99 本地采集与编码耗时、丢帧数与 CPU/RSS。
5. 本机 `ffprobe` 与 `ffmpeg -v error -i dist/capture_h264_*.h264 -f null -` 零报错通过。
6. 退出时 `restore.sh` 自动恢复原厂 PicoKVM Web/KVM 服务。

### Step 2：验证 H.265 与 60 秒稳定性基准（可选）

```bash
./scripts/takeover.sh
./scripts/test-hdmi.sh h265 10 12000
ssh root@"$KVM_HOST" "/userdata/gamestream/stream-capture --benchmark --codec h264 --bitrate 15000 --duration 60"
```

### Step 3：启动完整 `streamd` 并使用 Moonlight 实测串流

```bash
# 首次与 Moonlight 配对时在前台运行 streamd 以输入 PIN（也可在 streamd.toml 启用 127.0.0.1:47991 通过 SSH 转发调用 POST /api/pin）：
ssh -t root@"$KVM_HOST" "cd /userdata/gamestream && ./streamd --config ./streamd.toml"
```

1. 在 Moonlight 客户端添加开发板 IP（或通过 mDNS 自动发现 `PicoKVM-GameStream`）。
2. 发起配对，在 SSH 终端输入 `pin <4位PIN>`。
3. 启动 `HDMI Input`，观察画面、延迟、动态码率（在终端输入 `bitrate 10000` / `idr` / `metrics`）。
4. 测试 HDMI 拔插 / NS2 休眠唤醒后画面是否自动恢复。
5. 按 `quit` 或 `Ctrl-C` 退出 `streamd`，然后恢复原厂服务：

```bash
./scripts/restore.sh
```

## 三、指标延迟边界声明

`stream-capture` 与 `streamd` 的所有延迟统计严格区分阶段边界，**不将硬件编码耗时描述为端到端（Glass-to-Glass）延迟**：

- `capture_submit_us`：宿主机侧 `VIDIOC_DQBUF` 返回至 `RK_MPI_VENC_SendFrame` 返回耗时（若启用 RGA2 硬件缩放则包含 RGA 缩放耗时；不含 HDMI 物理链路与 V4L2 等待采帧耗时）。
- `host_encode_us`：宿主机观测的 `RK_MPI_VENC_SendFrame` 返回至 `RK_MPI_VENC_GetStream` 返回耗时（包含驱动/硬件排队与线程调度开销，不宣称为纯硬件硅片耗时）。
- `local_capture_encode_us`：同一帧从 `VIDIOC_DQBUF` 返回到 Annex-B 拷贝、NAL 扫描与参数集补全完成时的直接实测总耗时（按 PTS 匹配，未命中 PTS 的样本单独计入 `misses` 而不向分位数注入 `0`；仅板端本地采集+编码耗时，不含 RTP/FEC、网络传输、Moonlight 解码与显示刷新）。
