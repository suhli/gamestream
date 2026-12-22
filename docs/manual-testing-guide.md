# Luckfox PicoKVM 上板部署与手动测试操作手册

本手册面向 **Luckfox PicoKVM Base (Rockchip RV1106G3)**，提供完整的**上传部署、安全接管原厂服务、硬件独立诊断、Moonlight 实机串流、异常恢复与原厂服务还原**手动操作步骤，可直接复制执行。

> **安全边界**：本流程不永久修改原厂程序、`/etc/init.d/*`、`/etc/inittab`、EDID、内核参数、设备树或固件；测试结束后执行 `./restore.sh` 即可恢复原厂 PicoKVM 服务。

---

## 一、前置准备

1. **硬件连接**：
   - 开发板通电并接入局域网（记录开发板 IP，下文以 `192.168.1.50` 为例，请替换为你的实际 IP）。
   - HDMI 输入口连接正常输出的信号源（如 Nintendo Switch 2 或 PC，并保持亮屏输出）。
2. **部署包准备**：
   - 使用本地构建生成的 `dist/gamestream-picokvm-armv7.tar.gz`，或从 GitHub Actions Workflow Artifact 下载 `gamestream-picokvm-armv7.tar.gz`。
3. **宿主机工具（可选，用于本机解码检验）**：
   - 安装 `ffmpeg` / `ffprobe`（用于严格验证硬编裸流可解码性）及 VLC / mpv / PotPlayer（用于肉眼查看画面）。

---

## 二、将部署包放到开发板上

### 方式 A：使用宿主机自动化脚本部署（WSL / Linux / macOS 推荐）

```bash
export KVM_HOST="192.168.1.50"
export KVM_USER="root"
# 如使用 SSH 公钥可指定：export KVM_SSH_KEY="$HOME/.ssh/id_ed25519"

# 自动检查板端剩余空间与 RKMPI 动态库，经 scp -O 上传并在临时目录校验 SHA256SUMS 后部署至 /userdata/gamestream
bash scripts/deploy.sh
```

> 说明：`deploy.sh` 重复部署时默认保留板端已有的 `/userdata/gamestream/streamd.toml`（新默认配置另存为 `streamd.toml.default`）；如需覆盖配置，可设置 `OVERWRITE_CONFIG=1`。

### 方式 B：手动上传部署（Windows PowerShell / 任意终端通用）

PicoKVM 原厂 Buildroot / Dropbear 环境通常未安装 `sftp-server`，**`scp` 必须显式加 `-O` 参数**：

```powershell
# 1. 在开发电脑上传部署包
scp -O dist\gamestream-picokvm-armv7.tar.gz root@192.168.1.50:/tmp/

# 2. SSH 登录开发板
ssh root@192.168.1.50
```

登录开发板后执行解包与完整性校验：

```sh
mkdir -p /userdata/gamestream
tar -xzf /tmp/gamestream-picokvm-armv7.tar.gz -C /userdata/gamestream
rm -f /tmp/gamestream-picokvm-armv7.tar.gz
cd /userdata/gamestream
chmod 0755 streamd stream-capture probe.sh takeover.sh start.sh stop.sh restore.sh
sha256sum -c SHA256SUMS
```

确认所有文件校验均输出 `OK`。

---

## 三、分阶段手动测试流程（板端 SSH 执行）

以下步骤均在开发板 `/userdata/gamestream` 目录下按顺序执行。

### 第 1 步：只读环境探测（零风险，不改变系统状态）

```sh
cd /userdata/gamestream
./probe.sh
```

**核对要点**：
- **磁盘空间**：`/userdata` 剩余空间充足。
- **视频设备节点**：确认 `/dev/video0` 与 `/dev/v4l-subdev2` 存在（若节点路径不同，请修改 `streamd.toml` 中 `[rv1106]` 的 `video_device` / `subdev_device`）。
- **HDMI 辅助状态**：确认 `/sys/kernel/debug/4-0050/hdmirx/status` 是否存在可读。
- **原厂服务与启动脚本**：记录原厂 `/etc/init.d/S*` 脚本名及 `kvm_app` / `kvm_video` 进程 PID。
- **Watchdog 持有者**：确认 `/dev/watchdog` 或 `/dev/watchdog0` 的持有进程。
- **厂商动态库**：确认 `librockit.so`、`librockchip_mpp.so.1`、`librga.so`、`libc.so.0` 均可检索到。

---

### 第 2 步：安全接管原厂服务与 Watchdog 专项验证（首次必做）

```sh
./takeover.sh
```

**预期输出**：
- 识别到唯一绑定的 `/etc/init.d/S*` 脚本并执行优雅 `stop`，最终输出：
  `Takeover complete: supervisor exited cleanly and /dev/video0 / /dev/v4l-subdev2 / watchdog* are free.`
- **关键观测**：接管成功后**原地静等 30~60 秒**，再执行 `uptime` 确认 SSH 连接正常且开发板**未因硬件看门狗超时重启**。

**若 `takeover.sh` 报错拒绝执行（Fail-Closed 安全保护）**：
- **严禁对 `kvm_app` 执行 `kill -9`**（会跳过看门狗魔术关闭字符 `'V'` 导致硬件重启）。
- 保留完整报错输出，并检查 `ls -l /etc/init.d/`、`ps`、`cat /etc/inittab`，确认原厂固件实际启动脚本与进程名后再调整。

---

### 第 3 步：独立硬件诊断与抓流解码验证（脱离 `streamd`）

#### 3.1 硬件能力探测

```sh
./stream-capture --probe
# 可选：输出 JSON 便于脚本解析
./stream-capture --probe --json
```

**预期结果**：
- `Video device : /dev/video0 (OK)`，且 `mplane=yes streaming=yes yuyv=yes`
- `Subdev device : /dev/v4l-subdev2 (OK)`
- `HDMI signal : locked=yes 1920x1080 @ 60.00 fps`（以实际接入信号为准）
- `RKMPI SYS : OK`、`DMA-BUF pool : OK`、`VENC (h264) : OK`

#### 3.2 抓取 10 秒 H.264 硬件编码裸流

```sh
./stream-capture --capture-test \
  --codec h264 \
  --duration 10 \
  --bitrate 15000 \
  --output /tmp/test.h264
```

**核对统计报告**：
- `Encoded frames` 与 `actual FPS`（1080p60 应接近 60 fps，`dropped=0`）
- `Bitrate`（平均码率接近 15000 kbps）
- 三段非重叠本地耗时统计（均不含 HDMI 物理链路、网络传输与客户端解码）：
  - `capture_submit_us`：`VIDIOC_DQBUF` 返回 -> `RK_MPI_VENC_SendFrame` 返回
  - `host_encode_us`：宿主机观测 `RK_MPI_VENC_SendFrame` 返回 -> `RK_MPI_VENC_GetStream` 返回
  - `local_capture_encode_us`：`VIDIOC_DQBUF` 返回 -> Annex-B 拷贝/NAL 扫描完成（未命中 PTS 计入 `misses`，不注入 0）
- `Process resources`：记录单核 Cortex-A7 下的 CPU% 与 RSS 内存占用。

#### 3.3 拉回开发电脑验证真实可解码

在**开发电脑**执行：

```bash
scp -O root@192.168.1.50:/tmp/test.h264 ./test.h264

# 校验视频流参数与真实解码帧数
ffprobe -v error -count_frames -show_streams ./test.h264

# 严格全帧软解，零报错即码流完全合规
ffmpeg -v error -xerror -err_detect explode -i ./test.h264 -f null -
```

也可使用 VLC / mpv / PotPlayer 直接播放 `./test.h264`，确认画面清晰、无花屏或绿屏。完成后可在板端清理临时文件：`rm -f /tmp/test.h264`。

#### 3.4 可选：H.265 测试、60 秒压测与 HDMI 热插拔测试

```sh
# H.265 10 秒抓取
./stream-capture --capture-test --codec h265 --duration 10 --bitrate 12000 --output /tmp/test.h265

# 60 秒稳定性基准（不落盘，观测长稳 FPS / CPU / RSS / 延迟分位）
./stream-capture --benchmark --codec h264 --bitrate 15000 --duration 60
```

- **热插拔 / 休眠唤醒测试**：在运行 `--benchmark --duration 60` 期间拔出 HDMI 线 3 秒再插回（或让 Switch 2 休眠再唤醒），确认进程能够检测信号丢失并在信号恢复后自动重建采集与 VENC 管线。

---

### 第 4 步：启动 `streamd` 并使用 Moonlight 实机串流

#### 4.1 首次配对（推荐前台交互模式）

```sh
cd /userdata/gamestream
./streamd --config ./streamd.toml
```

1. 打开 PC / Android / iOS / Switch 上的 **Moonlight** 客户端。
2. 等待自动发现 `PicoKVM-GameStream`，或点击 `+` 手动输入板子 IP（如 `192.168.1.50`）。
3. 点击主机发起配对，Moonlight 会显示 4 位 PIN 码。
4. 在开发板 SSH 终端输入并回车（替换为实际 PIN）：
   ```text
   pin 1234
   ```
   配对信息会持久化至 `/userdata/gamestream/data/`，后续重连无需重复配对。
5. 在 Moonlight 中启动 **`HDMI Input`**，检查画面质量、帧率与体感延迟。
6. 串流过程中可在板端终端测试实时交互命令：
   ```text
   status          # 查看当前会话状态
   idr             # 主动强制请求一个硬件 IDR 关键帧
   bitrate 10000   # 动态调整硬件编码码率（范围 100..=200000 kbps）
   metrics         # 查看实时指标快照（FPS / 丢帧 / 队列 / 延迟）
   cancel          # 服务端主动终止当前串流会话
   quit            # 优雅退出 streamd 并释放全部硬件资源
   ```
7. **异常场景验证**：
   - 串流中拔插 HDMI 或让信号源休眠唤醒，验证画面自动恢复。
   - 强制关闭 Moonlight 客户端，确认 15 秒内服务端自动超时清理会话并释放设备，随后重新点击 `HDMI Input` 可正常重连。

#### 4.2 日常后台运行模式（配对完成后）

```sh
# 后台启动（日志位于 /run/gamestream/streamd.log，若 /run 不可用则在 /var/run/gamestream/streamd.log）
./start.sh
tail -f /run/gamestream/streamd.log

# 优雅停止（严格校验 PID/启动时间/路径与无 watchdog 持有）
./stop.sh
```

> 如需在后台模式下为新客户端提交 PIN，可编辑 `/userdata/gamestream/streamd.toml` 取消注释 `management_bind_addr = "127.0.0.1"` 与 `management_port = 47991`，然后通过 SSH 本地端口转发调用：
> ```bash
> ssh -L 47991:127.0.0.1:47991 root@192.168.1.50
> curl -X POST http://127.0.0.1:47991/api/pin -H 'Content-Type: application/json' -d '{"pin":"1234"}'
> ```

---

### 第 5 步：测试结束后恢复原厂 PicoKVM 服务

```sh
cd /userdata/gamestream
./stop.sh
./restore.sh
```

**预期结果**：
- 输出 `Vendor KVM service restored successfully (...)`。
- 使用浏览器访问原厂 PicoKVM Web 管理界面，确认原厂 KVM 画面与功能完全恢复正常。

---

## 四、后续一键回归快捷命令

在确认首次手动 `./takeover.sh` 无 watchdog 重启风险后，日常回归可在 WSL / Linux / macOS 宿主机直接一条命令串联执行「只读探测 -> 部署 -> 接管 -> 抓流下载与 `ffmpeg` 严格真解码 -> 按操作 ID 自动恢复原厂」：

```bash
export KVM_HOST="192.168.1.50"
bash scripts/e2e-board-validate.sh h264 10
```

相关参考文档：
- [PicoKVM 部署与原厂服务安全接管/恢复原理](picokvm-deployment.md)
- [实机验证清单与指标延迟边界声明](hardware-validation.md)
- [RV1106 双进程原生硬件架构与 IPC 设计](rv1106-architecture.md)
