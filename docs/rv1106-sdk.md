# Luckfox RV1106 SDK 与交叉编译配置指南

本指南说明如何在仓库外部缓存配置 Luckfox RV1106 SDK、uClibc 交叉编译工具链与 ARMv7 Rust musl/GNU 工具链，并在 Linux x86_64（含 WSL2 与 GitHub Actions）完成完整构建与 ABI 验证。

## 一、外部 SDK 固定版本与准备

完整厂商 SDK 体积超过 1GB，**严禁提交进本仓库**。本项目通过 `scripts/prepare-luckfox-sdk.sh` 使用 Git partial clone + sparse-checkout，仅拉取并整理构建 `stream-capture` 所需的 RV1106 组件：

- 上游仓库：`https://github.com/LuckfoxTECH/luckfox-pico`
- 固定验证提交：`824b817f889c2cbff1d48fcdb18ab494a68f69d1`
- 拉取路径：
  - `tools/linux/toolchain/arm-rockchip830-linux-uclibcgnueabihf`（GCC 8.3.0 / uClibc / ARMv7-A VFPv4 hard-float）
  - `media/rockit`（RKMPI 头文件与 `lib32/librockit*.so`）
  - `media/mpp/release_mpp_rv1106_arm-rockchip830-linux-uclibcgnueabihf`（`librockchip_mpp.so*`）
  - `media/rga/release_rga_rv1106_arm-rockchip830-linux-uclibcgnueabihf`（RGA2 头文件与 `librga.so`）
  - `media/libdrm`（`libdrm-2.4.89-arm-rockchip830-linux-uclibcgnueabihf.tar`）

### 一键准备外部 SDK（Linux / WSL2）

```bash
export LUCKFOX_SDK_PATH="$HOME/cache/luckfox-pico"
./scripts/prepare-luckfox-sdk.sh
```

脚本会在 `$LUCKFOX_SDK_PATH/media/out/{include,lib}` 下整理标准头文件与动态库布局，兼容原厂 SDK 完整构建目录结构。

## 二、编译原生 C 采集进程 (`stream-capture`)

### Make 构建（默认）

```bash
# 运行宿主机 C 单元测试（IPC 协议编解码、边界限制与延迟分位统计）
make -C native/rv1106-capture host-test

# 交叉编译并链接真实 RV1106 RKMPI 动态库
LUCKFOX_SDK_PATH="$HOME/cache/luckfox-pico" make -C native/rv1106-capture
```

### CMake 构建（可选）

```bash
LUCKFOX_SDK_PATH="$HOME/cache/luckfox-pico" cmake -S native/rv1106-capture -B native/rv1106-capture/build-cmake
cmake --build native/rv1106-capture/build-cmake
```

### ABI 与动态库验证

```bash
file native/rv1106-capture/build/stream-capture
readelf -l native/rv1106-capture/build/stream-capture | grep interpreter
readelf -d native/rv1106-capture/build/stream-capture | grep NEEDED
readelf -A native/rv1106-capture/build/stream-capture
```

预期关键属性：
- `ELF 32-bit LSB executable, ARM, EABI5 version 1 (SYSV), dynamically linked`
- ELF interpreter: `/lib/ld-uClibc.so.0`
- `NEEDED`: `librockit.so`、`librockchip_mpp.so.1`、`librga.so`、`libc.so.0`
- `Tag_CPU_name: "7-A"`、`Tag_FP_arch: VFPv4`、`Tag_Advanced_SIMD_arch: NEONv1 with Fused-MAC`、`Tag_ABI_VFP_args: VFP registers`

## 三、交叉编译 Rust `streamd`

`.cargo/config.toml` 已分离 GNU 与 musl linker 配置，避免冲突：

1. **静态 musl（PicoKVM 推荐主产物）**：
   - 使用 Bootlin `armv7-eabihf--musl--stable-2024.05-1` 或系统 `arm-linux-musleabihf-gcc`。
   - 静态链接全部 Rust 标准库与 `ring`，零运行库依赖：
     ```bash
     CROSS_CC="$HOME/cache/toolchains/armv7-eabihf--musl--stable-2024.05-1/bin/arm-linux-gcc" \
       bash scripts/cross-build-armv7.sh musleabihf
     ```
2. **动态 GNU（CI 与标准 ARMv7 Debian/Ubuntu 验证）**：
   ```bash
   bash scripts/cross-build-armv7.sh gnueabihf
   ```

## 四、生成完整部署包

```bash
LUCKFOX_SDK_PATH="$HOME/cache/luckfox-pico" \
CROSS_CC="$HOME/cache/toolchains/armv7-eabihf--musl--stable-2024.05-1/bin/arm-linux-gcc" \
  bash scripts/build-package.sh
```

输出 `dist/gamestream-picokvm-armv7.tar.gz`，内含 `streamd`、`stream-capture`、`streamd.toml`、`probe.sh`、`takeover.sh`、`start.sh`、`stop.sh`、`restore.sh`、`README.md`、`SHA256SUMS`。脚本严格校验 `LUCKFOX_SDK_PATH`、静态 musl 链接及 uClibc RKMPI 依赖，缺 SDK 时直接报错退出，不会产出伪完整包。
