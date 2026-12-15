# ARMv7 Linux 交叉编译指南（Luckfox PicoKVM Base / RV1106G3）

## 目标平台规格

- **SoC**：Rockchip RV1106G3（单核 ARMv7-A Cortex-A7，NEON/VFPv4 硬浮点）
- **内存 / 存储**：256MB DDR3L / 8GB eMMC
- **系统**：Buildroot Linux（无 systemd、无 X11/Wayland、无桌面环境）
- **依赖策略**：本项目纯 Rust + `ring`（零 OpenSSL、零 FFmpeg、零 GStreamer、零 libenet），交叉编译无需额外 C 运行时库（仅未来启用 `backend-rv1106/rkmpi-ffi` 时才需链接厂商 `librockit.so`）。

## 目标三元组选择

在拿到实际设备的 Buildroot SDK 后，根据设备 rootfs 的 libc 与动态库环境选择对应目标：

1. **`armv7-unknown-linux-musleabihf`**（纯协议/测试后端阶段推荐，全静态单二进制）：
   - 无需担心设备 rootfs 是 uClibc 还是旧版 glibc。
   - 适用于无 C FFI 依赖的独立部署。
2. **`armv7-unknown-linux-gnueabihf`**（Ubuntu/Debian CI 及 glibc Buildroot）：
   - GitHub Actions `cross-armv7` 任务已自动验证此目标编译。
3. **Luckfox 官方 Buildroot uClibc 工具链**（接入 RKMPI `librockit.so` 后）：
   - 若设备 rootfs 使用 `arm-rockchip830-linux-uclibcgnueabihf` 且必须动态链接 `librockit.so`，需在最终硬件接入阶段依据 SDK 的 sysroot 与浮点 ABI 配置对应 linker 或采用独立 C 采集进程 + Unix Domain Socket / 共享内存与静态 Rust `streamd` 解耦通信（后者可彻底规避 Rust 与 uClibc 动态链接兼容问题，建议硬件到手后实测评估）。

## 构建命令（Linux 宿主 / WSL / CI）

```bash
# 安装 ARMv7 工具链（Debian/Ubuntu）
sudo apt-get install -y gcc-arm-linux-gnueabihf

# 使用仓库脚本构建 release 二进制（已启用 opt-level="z", lto="thin", strip=true）
./scripts/cross-build-armv7.sh gnueabihf
```

## Buildroot 部署示例

1. 将编译产物 `streamd` 拷贝至设备 `/usr/bin/streamd`。
2. 拷贝 [deploy/streamd.example.toml](../deploy/streamd.example.toml) 至 `/etc/streamd.toml` 并修改 `hostname`、`data_dir = "/var/lib/streamd"` 等配置。
3. 拷贝 [deploy/S99streamd](../deploy/S99streamd) 至 `/etc/init.d/S99streamd` 并赋予执行权限（BusyBox SysVinit，不依赖 systemd）。
