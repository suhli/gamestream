# AGENTS.md — GameStream RV1106 / PicoKVM 开发与环境初始化指南

本仓库为面向 **Luckfox PicoKVM Base (Rockchip RV1106G3 / 单核 ARMv7-A Cortex-A7 / 256MB DDR3L / Buildroot uClibc Linux)** 的低延迟 GameStream / Moonlight 服务端实现，采用双进程硬件采集与编码架构：
- `streamd`（Rust，静态 `armv7-unknown-linux-musleabihf`）
- `stream-capture`（`native/rv1106-capture/`，原生 ARMv7 uClibc C，直连 V4L2 MPLANE DMA-BUF 与 RKMPI `librockit.so` / `librockchip_mpp.so.1` / `librga.so`）

## 核心约束（所有 Agent 必须遵守）

- **许可证边界**：本仓库（Rust 与 `native/rv1106-capture/`）为 `MIT OR Apache-2.0` 独立净室实现，严禁复制 `luckfox-eng29/kvm_video` 或 `LuckfoxTECH/kvm` 的 GPLv2 源码。
- **外部 SDK 与缓存**：Luckfox SDK 与交叉工具链严禁提交进本仓库，必须放置在仓库外部缓存目录并通过 `LUCKFOX_SDK_PATH` / `CROSS_CC` / `CARGO_TARGET_DIR` 指定。
- **质量与安全底线**：
  - 禁止关闭全局 lint、移除 `-D warnings` 或删除失败测试；保持 Rust MSRV `1.87`（`cargo +1.87.0 check --workspace --all-targets --locked`）。
  - `video.source = "rv1106"` 失败时绝不静默降级为测试画面。
  - 板端操作绝不永久修改原厂程序、`/etc/init.d/*`、`/etc/inittab`、EDID、驱动、DTB 或固件；**严禁对 `kvm_app` 或任何 `/dev/watchdog*` 持有者发送 `SIGKILL` (`kill -9`)**。
  - 未经用户明确授权，不要执行 `git commit` 或 `git push`。

---

## 一键初始化：macOS 构建与实机测试环境

当用户要求“初始化 macOS 构建/测试环境”或“在 macOS 上构建 PicoKVM 部署包”时，直接按以下标准流程执行：

### 1. 环境检查（宿主机）

1. 先阅读 [docs/rv1106-sdk.md](docs/rv1106-sdk.md) 与 [docs/manual-testing-guide.md](docs/manual-testing-guide.md)。
2. 确认当前仓库位于最新 `origin/main`。
3. 检查容器运行时（**Docker Desktop / OrbStack / Colima** 任意其一可用）：
   - Luckfox 官方 uClibc 工具链（`arm-rockchip830-linux-uclibcgnueabihf-gcc`）与 Bootlin `armv7-eabihf--musl` 工具链均为 **Linux x86_64 ELF** 二进制，在 macOS（含 Apple Silicon）上必须通过 `--platform linux/amd64` 的 Linux 容器构建。
4. 检查宿主机是否已安装 `ffmpeg` 与 `ffprobe`（用于后续拉回板端裸流做严格解码校验；若缺失则提示用户或经用户同意后通过 `brew install ffmpeg` 安装）。

### 2. 建立外部持久化缓存目录（仓库外）

```bash
mkdir -p "$HOME/cache/gamestream-build"/{luckfox-pico,toolchains,cargo-target,cargo-home,rustup-home}
```

### 3. 在 `linux/amd64` 容器中准备 SDK、工具链并构建部署包

使用 `ubuntu:22.04`（`--platform linux/amd64`）挂载当前仓库到 `/work`、挂载 `$HOME/cache/gamestream-build` 到 `/cache`，在容器内完成：

1. 安装基础构建工具：
   ```bash
   apt-get update && apt-get install -y --no-install-recommends \
     curl git ca-certificates build-essential binutils file tar xz-utils python3
   ```
2. 安装 Rust `stable` 到 `/cache/rustup-home` 与 `/cache/cargo-home`，并添加 `armv7-unknown-linux-musleabihf` target（若已缓存则复用）。
3. 下载 Bootlin ARMv7 musl 交叉编译器 `armv7-eabihf--musl--stable-2024.05-1` 至 `/cache/toolchains/`（若已存在则跳过）：
   ```bash
   curl -sSL "https://toolchains.bootlin.com/downloads/releases/toolchains/armv7-eabihf/tarballs/armv7-eabihf--musl--stable-2024.05-1.tar.xz" \
     | tar -xJ -C /cache/toolchains
   ```
4. 准备外部 Luckfox RV1106 SDK（固定提交 `824b817f889c2cbff1d48fcdb18ab494a68f69d1`）：
   ```bash
   LUCKFOX_SDK_PATH=/cache/luckfox-pico bash /work/scripts/prepare-luckfox-sdk.sh
   ```
5. 执行全量打包与 ELF/ABI 严格校验：
   ```bash
   cd /work
   CARGO_HOME=/cache/cargo-home \
   RUSTUP_HOME=/cache/rustup-home \
   CARGO_TARGET_DIR=/cache/cargo-target \
   LUCKFOX_SDK_PATH=/cache/luckfox-pico \
   CROSS_CC=/cache/toolchains/armv7-eabihf--musl--stable-2024.05-1/bin/arm-linux-gcc \
     bash scripts/build-package.sh
   ```
6. 确认宿主机仓库内已生成 `dist/gamestream-picokvm-armv7.tar.gz`（含 `streamd`、`stream-capture`、`streamd.toml`、全部板端脚本、`README.md` 与 `SHA256SUMS`），且 `git status` 不包含任何 SDK 或构建缓存文件。

### 4. 构建完成后等待实机指令

生成 `dist/gamestream-picokvm-armv7.tar.gz` 后向用户汇报构建结果，等待用户提供开发板 IP（`KVM_HOST`）后，严格按 [docs/manual-testing-guide.md](docs/manual-testing-guide.md) 分阶段协助执行：
1. `bash scripts/probe-board.sh`（只读探测）
2. `bash scripts/deploy.sh`（校验并部署至 `/userdata/gamestream`）
3. `bash scripts/takeover.sh`（单步安全接管 + 静等 30~60 秒确认无硬件 watchdog 重启）
4. `bash scripts/test-hdmi.sh h264 10 15000`（硬件抓流 + 拉回本机 `ffprobe`/`ffmpeg` 真解码检验）
5. 前台启动 `streamd` 完成首次 Moonlight PIN 配对与串流测试
6. `bash scripts/restore.sh`（测试结束恢复原厂 PicoKVM 服务）

---

## 常用文档索引

- 上板与手动测试手册：[docs/manual-testing-guide.md](docs/manual-testing-guide.md)
- SDK 与交叉编译指南：[docs/rv1106-sdk.md](docs/rv1106-sdk.md)
- RV1106 双进程架构与 IPC 协议：[docs/rv1106-architecture.md](docs/rv1106-architecture.md)
- 原厂服务接管与恢复原理：[docs/picokvm-deployment.md](docs/picokvm-deployment.md)
- 验证边界与实机记录：[docs/hardware-validation.md](docs/hardware-validation.md) / [docs/verification-status.md](docs/verification-status.md)
