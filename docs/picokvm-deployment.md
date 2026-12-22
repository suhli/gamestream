# Luckfox PicoKVM 部署与原厂服务安全接管指南

本文档覆盖 Luckfox PicoKVM Base 开发板的只读探测、部署、原厂视频服务接管（`takeover`）、启动运行、日志查看与原厂服务恢复（`restore`）。

## 一、原厂服务与硬件 Watchdog 机制调研结论

通过阅读 `LuckfoxTECH/kvm` 源码（`main.go`、`native.go`、`internal/nativeipc/nativeipc.go`、`internal/nativeipc/launch_linux.go`、`internal/hw/hw.go`），确认以下关键约束：

1. **原厂进程托管关系**：
   - 主守护进程 `kvm_app` 通过 `nativeipc` 拉起并监督 `/userdata/picokvm/bin/kvm_video`（及 `kvm_audio`、`kvm_display`、`kvm_vpn`）。
   - 子进程配置了 `Pdeathsig: SIGKILL`；当 `kvm_app` 正常退出时，其子进程会随父进程退出并释放 `/dev/video0`。
   - **仅杀死 `kvm_video` 无效**：`nativeipc.Service.Supervise` 会在 `RestartDelay = 10s` 后自动重新拉起 `kvm_video`，导致设备再次被占。
2. **硬件 Watchdog 风险（高危）**：
   - `kvm_app` 在 `hwBox.StartWatchdog()` 中以 `O_WRONLY` 打开 `/dev/watchdog`，每 10 秒喂狗一次。
   - 当 `kvm_app` 收到 **优雅 `SIGTERM` / `SIGINT`** 时，其 `appCtx` 取消并向后台 goroutine 发出关闭信号，尝试向 `/dev/watchdog` 写入 Linux Watchdog 魔术关闭字符 `'V'` 并关闭文件。需要注意的是，`kvm_app` 源码中的 `defer cancel()` 取消流程与进程退出并非强同步，因此实际板端是否每次都成功解除看门狗**必须通过实机 `takeover.sh` 验证确认**。
   - **严禁对 `kvm_app` 执行 `kill -9`（`SIGKILL`）**：强制杀死必然跳过 `'V'` 魔术字写入，导致硬件看门狗在超时后强行重启开发板。

## 二、安全接管与恢复原则

`deploy/picokvm/takeover.sh` 与 `restore.sh` 严格遵守以下边界：

- **绝不永久修改**原厂程序、`/etc/init.d/*`、`/etc/inittab`、EDID、内核参数、驱动、设备树或固件。
- **绝不触碰** SSH（`dropbear`/`sshd`）与网络配置。
- **只读探测优先**：检查 `/etc/inittab` 是否存在 `respawn` 条目、按精确进程名（`kvm_app` / `picokvm` / `jetkvm`）定位主守护进程及经过校验的 `/etc/init.d/S*` 脚本、扫描 `/proc/*/fd` 确认 `/dev/watchdog`、`/dev/watchdog0` 及配置的视频/subdev 节点实际持有者与父进程关系。
- **拒绝盲停**：若无法唯一识别原厂主守护进程、无法确认启动脚本、发现其他未知进程占用了视频设备或看门狗，或原厂主进程在优雅停止超时后仍存活，则输出完整诊断信息并直接报错退出。
- **可逆状态记录**：接管前将恢复所需元数据写入私有 root 目录（`0700`）`/run/gamestream/takeover.state`（若 `/run` 不可写则回退 `/var/run/gamestream/takeover.state`）；`restore.sh` 停止 `streamd`/`stream-capture` 后按校验后的原启动方式拉起原厂服务，并确认主进程已恢复后再清理状态文件。

## 三、宿主机自动化脚本（Mac / Linux / WSL）

全部脚本位于 `scripts/`，通过环境变量配置（**严禁硬编码密码**，推荐使用 SSH 公钥或交互式登录）：

```bash
export KVM_HOST="192.168.1.50"
export KVM_USER="root"                  # 默认 root
export KVM_PORT="22"                    # 默认 22
export KVM_DEPLOY_DIR="/userdata/gamestream"
# export KVM_SSH_KEY="$HOME/.ssh/id_ed25519"
```

### 常用命令

| 脚本 | 作用 |
|---|---|
| `./scripts/probe-board.sh` | 只读探测硬件、剩余空间、进程、watchdog 与动态库（无需先部署） |
| `./scripts/deploy.sh` | 校验板端空间与 RKMPI 动态库，使用 `scp -O` 上传并校验 `SHA256SUMS` |
| `./scripts/takeover.sh` | 优雅停止原厂 `kvm_app`/`kvm_video` 并确认 `/dev/video0` 释放 |
| `./scripts/test-hdmi.sh [h264\|h265] [秒数] [码率kbps]` | 独立硬件抓流 + 下载至本机 + `ffprobe`/`ffmpeg` 真解码校验 |
| `./scripts/start.sh` | 启动板端 `streamd`（读取 `/userdata/gamestream/streamd.toml`） |
| `./scripts/logs.sh [-f]` | 查看或实时跟踪 `/run/gamestream/streamd.log`（或 `/var/run/gamestream/streamd.log`） |
| `./scripts/stop.sh` | 优雅停止 `streamd` 与 `stream-capture` |
| `./scripts/restore.sh` | 停止 GameStream 并恢复原厂 PicoKVM 服务 |
| `./scripts/e2e-board-validate.sh [h264\|h265] [秒数]` | 一键串联：探测 -> 部署 -> 接管 -> 抓流与解码验证 -> 自动恢复原厂 |

> 注：所有上传下载命令均显式传递 `scp -O`（传统 SCP 协议），以兼容 Buildroot / BusyBox / Dropbear 环境（通常未安装 `sftp-server`）。

## 四、首次 Moonlight 配对方式

`start.sh` 以后台模式启动 `streamd`（关闭标准输入，进程不会因 stdin EOF 退出）。首次与新的 Moonlight 客户端配对时，需要输入 4 位 PIN，推荐以下两种方式之一：

1. **前台交互模式（最简）**：
   ```bash
   ssh -t root@"$KVM_HOST" "cd /userdata/gamestream && ./streamd --config ./streamd.toml"
   # 在 Moonlight 发起配对后，在终端输入：pin <4位PIN>
   ```
   配对信息会持久化到 `data_dir`（`/userdata/gamestream/data`），后续即可直接使用 `./scripts/start.sh` 后台运行。
2. **后台模式 + 本地回环 Management API（仅绑定 `127.0.0.1`）**：
   在 `streamd.toml` 中取消注释 `management_bind_addr = "127.0.0.1"` 与 `management_port = 47991`，通过 SSH 端口转发提交 PIN：
   ```bash
   ssh -L 47991:127.0.0.1:47991 root@"$KVM_HOST"
   curl -X POST http://127.0.0.1:47991/api/pin -H 'Content-Type: application/json' -d '{"pin":"1234"}'
   ```
