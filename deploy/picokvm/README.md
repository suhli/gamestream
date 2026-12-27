# GameStream PicoKVM Deployment Bundle (`gamestream-picokvm-armv7`)

本部署包面向 **Luckfox PicoKVM Base (Rockchip RV1106G3 / ARMv7-A Cortex-A7 / 256MB DDR3L / Buildroot Linux)**，包含双进程硬件采集与串流服务：

- `streamd`：静态 ARMv7 musl Rust GameStream 守护进程（零 glibc/uClibc 运行时依赖）
- `stream-capture`：原生 ARMv7 uClibc C 采集与 RKMPI 硬件编码进程（直连 V4L2 MPLANE DMA-BUF 与 `librockit.so` / `librockchip_mpp.so.1` / `librga.so`）
- `streamd.toml`：RV1106 生产默认配置（H.264/H.265 1080p60、HDMI 48kHz Opus 音频、USB HID 手柄）
- `probe.sh`：只读硬件、设备占用、watchdog 风险与动态库探测脚本
- `takeover.sh`：安全、可逆地释放原厂 `kvm_app`/`kvm_video`（仅优雅停止经身份校验的原厂主服务、不修改启动项；实际看门狗解除需在板端实测验证）
- `usb-gamepad.sh`：纯内存 ConfigFS 可逆切换脚本（将 OTG 设备切换为 Switch/Switch 2 兼容的 HORI Pokken USB HID 手柄并暴露 `/run/gamestream/hidg-gamepad`，`restore` 恢复原厂 `kvm` gadget）
- `autostart.sh`：独立可逆开机自启管理脚本（`install` 安装 `/etc/init.d/S99gamestream`、不改任何原厂脚本，开机后第一时间切换 USB HID 止住 125 Hz uevent 风暴、优雅接管看门狗并等待 `eth0` DHCP 就绪后拉起 `streamd`；支持 `disable`/`enable`/`uninstall`）
- `start.sh` / `stop.sh`：启动（自动调用 `usb-gamepad.sh enable`）与停止 `streamd`
- `restore.sh`：停止 GameStream、恢复原厂 USB gadget 并重启原厂 PicoKVM 服务
- `SHA256SUMS`：二进制与脚本校验和

## 板端最短验证流程

```sh
cd /userdata/gamestream
sha256sum -c SHA256SUMS

# 1. 只读探测
./probe.sh

# 2. 安全接管原厂视频服务
./takeover.sh

# 3. 独立硬件探测与 10 秒 H.264 采集测试
./stream-capture --probe
./stream-capture --capture-test --codec h264 --duration 10 --output /tmp/capture.h264

# 4. 启动 GameStream 服务端（首次配对建议前台运行以输入 PIN；已完成配对可直接 ./start.sh 后台运行）
# 前台首次配对：./streamd --config ./streamd.toml  (输入 pin <4位PIN>)
./start.sh
tail -f /run/gamestream/streamd.log

# 5. 测试完成后停止并恢复原厂服务
./stop.sh
./restore.sh
```
