# ARMv7 Linux 交叉编译指南（Luckfox PicoKVM Base / RV1106G3）

## 目标平台规格

- **SoC**：Rockchip RV1106G3（单核 ARMv7-A Cortex-A7，NEON/VFPv4 硬浮点）
- **内存 / 存储**：256MB DDR3L / 8GB eMMC
- **系统**：Buildroot Linux（无 systemd、无 X11/Wayland、无桌面环境）
- **依赖策略**：Rust `streamd` 为纯 Rust + `ring`（零 OpenSSL、零 FFmpeg、零 GStreamer、零 libenet），采用静态 ARMv7 musl 链接；原生硬件采集与 RKMPI 硬件编码通过独立 uClibc C 子进程 `stream-capture`（`native/rv1106-capture/`）动态链接厂商 `librockit.so` / `librockchip_mpp.so.1` / `librga.so`，彻底避免 Rust musl 与 uClibc ABI 冲突（详见 [docs/rv1106-architecture.md](rv1106-architecture.md) 与 [docs/rv1106-sdk.md](rv1106-sdk.md)）。

## 目标三元组选择

1. **`armv7-unknown-linux-musleabihf`**（PicoKVM 正式部署包**唯一**目标，全静态单二进制 `streamd`）：
   - 零 glibc/uClibc 运行时依赖，可直接运行于 PicoKVM 原厂 Buildroot uClibc rootfs。
2. **`armv7-unknown-linux-gnueabihf`**（Ubuntu/Debian CI 及 glibc Buildroot 兼容性校验）：
   - CI 额外校验此目标交叉编译，但不用于 PicoKVM uClibc 部署包。
3. **Luckfox 官方 Buildroot uClibc 工具链**（`arm-rockchip830-linux-uclibcgnueabihf`，用于原生 C 进程 `stream-capture`）：
   - 通过外部缓存目录 `LUCKFOX_SDK_PATH` 提供工具链、RKMPI 头文件与动态库，详见 [docs/rv1106-sdk.md](rv1106-sdk.md)。

## 构建命令（Linux 宿主 / WSL / CI）

```bash
# 1. 准备外部 Luckfox SDK（放在仓库外部缓存目录，通过环境变量指定）
export LUCKFOX_SDK_PATH="$HOME/cache/luckfox-pico"
bash scripts/prepare-luckfox-sdk.sh

# 2. 构建完整 PicoKVM 部署包（静态 musl streamd + 真实 SDK uClibc stream-capture）
bash scripts/build-package.sh

# 可选：单独验证 ARMv7 GNU 交叉编译
bash scripts/cross-build-armv7.sh gnueabihf
```

## Buildroot 部署方式

生产部署请直接使用打包生成的 `dist/gamestream-picokvm-armv7.tar.gz` 与宿主机自动化脚本（默认部署至 `/userdata/gamestream`，不永久修改 `/etc/init.d/` 或原厂固件），详见 [docs/picokvm-deployment.md](picokvm-deployment.md)。
