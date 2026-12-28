# GameStream Web 管理控制台文档

本文档涵盖面向 **Luckfox PicoKVM Base (RV1106G3 / 单核 Cortex-A7 / 256MB DDR3L / 8GB eMMC)** 的内置轻量级 Web 管理控制台的使用说明、架构设计、API 定义、安全模型、HDMI 实时预览方案评估、指标口径及验证记录。

---

## 一、架构与模块划分

Web 管理控制台采用 **纯客户端 SPA（Svelte 5 Runes + Vite + TypeScript strict + Tailwind CSS + uPlot）+ 编译期预压缩静态资源嵌入 Rust `streamd`** 的单进程零外部运行时架构：

```text
浏览器（桌面 / 手机 / 平板）
   │  HTTP/HTTPS (独立管理端口，默认 :8080；绝不加入 UPnP 映射)
   │  ├─ REST JSON (/api/v1/*)
   │  ├─ SSE 状态流 (/api/v1/events/state) & 日志流 (/api/v1/events/logs)
   │  ├─ WebRTC HDMI 实时预览 (/api/v1/hdmi/preview/webrtc/offer, ICE-lite H.264+Opus+DataChannel)
   │  └─ WebSocket HDMI 回退预览 (/api/v1/hdmi/preview/ws, fMP4/MSE)
   ▼
crates/web-console (可选 Cargo feature `web-console`)
   ├─ http.rs        HTTP/1.1 + 可选 TLS + SSE + RFC6455 WebSocket + CIDR 访问控制
   ├─ assets.rs      build.rs 编译期嵌入 web/dist 预压缩 .gz 静态资源（零板端压缩）
   ├─ auth.rs        独立管理员认证（首次初始化、PBKDF2-HMAC-SHA256、HttpOnly Cookie + CSRF、限流）
   ├─ api.rs         统一版本化 JSON API 与错误模型
   ├─ metrics.rs     惰性 1Hz 采集器 + 3600 点有界内存环缓冲 + 降采样 + HardwareSensorProvider
   ├─ esp32.rs       原生复用 ESP32 BLE Waker 协议（UDP 47995 / HTTP / waker.conf / HDMI 唤醒验证）
   ├─ network.rs     可扩展 NetworkProvider 抽象（首期 Tailscale，预留 EasyTier / ZeroTier）
   ├─ preview/       内置 Sans-IO `str0m` WebRTC (H.264+Opus+DataChannel) + 纯 Rust fMP4/MSE 回退封装与有界分发
   ├─ input.rs       HDMI 预览按键输入桥接（直连现有 InputSink/USB Gadget，活跃串流自动锁定防冲突）
   ├─ logs.rs        tracing_subscriber 有界内存日志层 + 敏感信息脱敏 + 诊断报告导出
   └─ system.rs      白名单服务控制状态机 + USB Gadget 状态 + 校验原子保存 TOML 配置
```

### 低开销隔离原则

- **空闲近零开销**：无浏览器 SSE 订阅时，`MetricsCollector` 暂停 `/proc` 轮询；无预览客户端时，`ServerState.preview_tap` 在串流热路径上仅执行一次 `AtomicUsize::load(Ordering::Relaxed)`，不复制任何视频帧。
- **串流绝对优先**：若无 Moonlight/VoidLink 会话时打开了独立 HDMI 预览，一旦 GameStream 客户端发起 `PLAY`，`PreviewTap::notify_gamestream_starting()` 会立即抢占并停止独立预览采集，将 RV1106 硬件编码器完整交还给 GameStream，并将浏览器平滑切换至共享该会话的编码流。
- **无高频 eMMC 写入**：历史性能指标（默认 3600 点 = 1 小时）与实时日志（默认 2000 条）均保存在有界内存环形缓冲区中。

---

## 二、快速使用指南

### 1. 启用与访问

在 `streamd.toml` 中配置 `[web_console]`（PicoKVM 部署包默认已启用）：

```toml
[web_console]
enabled = true
bind_addr = "0.0.0.0"
port = 8080
allowed_cidrs = [
  "127.0.0.0/8",
  "10.0.0.0/8",
  "172.16.0.0/12",
  "192.168.0.0/16",
  "100.64.0.0/10",
  "::1/128",
  "fc00::/7",
  "fe80::/10",
]
tls_enabled = false
```

也可通过 CLI 启动：`./streamd --config ./streamd.toml --web-console --web-port 8080`。
通过配置 `enabled = false` 可完全关闭 Web 控制台；若需极限体积，可在编译时关闭 `web-console` feature（见第四节）。

### 2. 首次初始化与安全认证

- 打开 `http://<PicoKVM_LAN_IP>:8080`（或 Tailscale IP `http://<100.x.y.z>:8080`）。
- 首次访问会进入 **管理员初始化向导**（无任何硬编码默认密码），设置管理员用户名与至少 8 位强密码。
- 凭据使用 `ring::pbkdf2`（PBKDF2-HMAC-SHA256，100,000 次迭代 + 16 字节随机盐）原子写入 `<data_dir>/web_auth.json`（Unix 权限 `0600`）。
- 认证与 GameStream 客户端证书配对完全独立；所有状态变更接口均强制校验 `HttpOnly + SameSite=Strict` 会话 Cookie 与 `X-CSRF-Token`。

### 3. 页面功能概览

1. **概览**：服务状态/版本/运行时间、Luckfox CPU/内存/温度/存储、NS2 HDMI 信号、ESP32 状态、活跃串流会话、实时速率、Tailscale 状态、近期告警及快捷操作（概览页绝不默认开启视频预览）。
2. **配对与串流客户端**：展示已配对/连接/串流客户端、实时待处理 Moonlight/VoidLink PIN 请求与倒计时、Web 端输入 4 位 PIN 或取消、撤销单个/清除全部配对、查看加密状态/编码参数/动态调码率/主动结束会话。
3. **设备与 BLE 唤醒**：ESP32 在线/失联/发现中/未配对状态（失联时明确标示历史缓存过期）、Wi-Fi RSSI、BLE 学习状态、UDP 47995 重新发现、配对/解绑、学习 HOME 广播、**唤醒 NS2**（带防重冷却、有限次重试与 **HDMI 信号二次验证**）以及 USB HID Gadget 状态。
4. **HDMI 实时预览**：显示信号状态与分辨率/刷新率/音频状态；用户主动点击后启动零转码低延迟 fMP4/MSE 预览，离开页面自动断开释放资源。
5. **性能监控**：uPlot Canvas 趋势图（`1m` / `5m` / `15m` / `1h` 降采样）、页面隐藏自动降低 UI 刷新、CMA 内存、关键进程（`streamd` / `stream-capture` / `tailscaled`）CPU/RSS、串流阶段耗时、网卡速率及可扩展硬件传感器槽位。
6. **网络与异地组网**：Tailscale 状态/虚拟 IP/MagicDNS/节点直连或 DERP 中继/受控启停重连与登录授权 URL（不保存或展示 Auth Key；若通过 Tailscale 远程访问并尝试停用 Tailscale，强制触发高风险断链二次确认）；局域网端口、UPnP 状态及管理访问边界。
7. **日志中心**：实时 SSE 日志跟随、暂停/跳转底部、按模块/级别/时间/关键词筛选、虚拟滚动渲染、复制与**脱敏日志/脱敏诊断报告导出**。
8. **系统设置与管理**：核心服务状态、受控重启 GameStream / 重初始化 HDMI 采集 / 重启开发板（全部二次确认，操作后自动轮询 `/api/v1/health` 恢复连接）、白名单串流参数校验与原子 TOML 保存、修改管理员密码。

---

## 三、API 与状态定义

统一错误响应格式：

```json
{
  "error": {
    "code": "invalid_csrf",
    "message": "Missing or invalid X-CSRF-Token header"
  }
}
```

### 核心端点列表

| 方法 | 路径 | 认证 | 说明 |
|---|---|---|---|
| `GET` | `/api/v1/health` | 公开 | 最小化存活探针（版本、运行时间、是否已初始化，供重启后自动重连） |
| `GET` | `/api/v1/auth/status` | 公开 | 查询初始化状态、登录态与当前会话 CSRF Token |
| `POST` | `/api/v1/auth/setup` | 公开（仅未初始化时） | 首次初始化管理员账户 |
| `POST` | `/api/v1/auth/login` | 公开（限流） | 登录并下发 `HttpOnly` 会话 Cookie |
| `POST` | `/api/v1/auth/logout` | Cookie + CSRF | 登出并清除会话 |
| `POST` | `/api/v1/auth/password` | Cookie + CSRF（限流） | 修改密码并吊销其他会话 |
| `GET` | `/api/v1/overview` | Cookie | 概览聚合视图 |
| `GET` | `/api/v1/clients` | Cookie | 已配对客户端、待处理 PIN 请求与活跃会话 |
| `POST` | `/api/v1/clients/pin` | Cookie + CSRF | 提交 4 位 Moonlight/VoidLink 配对 PIN |
| `POST` | `/api/v1/clients/pin/cancel` | Cookie + CSRF | 取消待处理配对请求 |
| `DELETE` | `/api/v1/clients/{id}` | Cookie + CSRF | 撤销指定客户端并停止其活跃会话 |
| `POST` | `/api/v1/clients/clear` | Cookie + CSRF（限流） | 清除全部配对（需 `confirm: true`） |
| `POST` | `/api/v1/session/{terminate,idr,bitrate}` | Cookie + CSRF | 结束会话 / 请求 IDR / 动态调整码率 |
| `GET` | `/api/v1/esp32/status` | Cookie | 查询 ESP32 实时或缓存状态 |
| `POST` | `/api/v1/esp32/{discover,pair,unpair,learn,wake,reboot,hid-action}` | Cookie + CSRF | ESP32 发现、配对、学习、唤醒（含 HDMI 验证）、受控重启与 USB HID 按键（`a`/`unlock`/`home`） |
| `PUT` | `/api/v1/esp32/wake-config` | Cookie + CSRF | 配置并持久化唤醒后自动 USB 按 A 键策略（`wake_post_tap`: `none`/`once`/`triple` 与 `wake_claim_extra_tap`: 新连接认领额外 +1 下 A） |
| `GET` | `/api/v1/hdmi/status` | Cookie | HDMI 输入信号与预览状态 |
| `POST` | `/api/v1/hdmi/reinit` | Cookie + CSRF | 受控重初始化采集（活跃串流时仅发 IDR） |
| `POST` | `/api/v1/hdmi/input/tap` | Cookie + CSRF | 预览空闲时发送单次 Switch USB HID 按键（`a`/`b`/`x`/`y`/十字键/`l`/`r`/`zl`/`zr`/`minus`/`plus`/`home`/`capture`/`unlock`）；预览 WebSocket 连接后支持实时长按与多键组合 |
| `POST` | `/api/v1/hdmi/preview/webrtc/offer` | Cookie + CSRF | 协商轻量级 ICE-lite WebRTC 预览（H.264 + Opus + `control` DataChannel）；活跃 H.265 会话时返回 409 触发前端自动切换 MSE |
| `POST` / `DELETE` | `/api/v1/hdmi/preview/webrtc/{id}/stop` | Cookie + CSRF | 主动终止指定 WebRTC 预览会话并立即释放硬件采集（支持页面关闭 `keepalive: true`） |
| `GET` | `/api/v1/hdmi/preview/ws` | Cookie（WS 升级） | 二进制 fMP4/MSE 回退预览流（`0x01` VideoInit, `0x02` VideoSeg, `0x03` AudioInit, `0x04` AudioSeg） |
| `GET` | `/api/v1/metrics/{current,history}` | Cookie | 当前指标与历史趋势（`range=1m|5m|15m|1h`） |
| `GET` | `/api/v1/network/status` | Cookie | LAN、UPnP、管理边界与 Tailscale 节点状态 |
| `POST` | `/api/v1/network/tailscale/action` | Cookie + CSRF（限流） | `start` / `stop` / `reconnect` / `login`（含远程断链保护） |
| `GET` | `/api/v1/logs` | Cookie | 筛选查询日志缓冲 |
| `GET` | `/api/v1/logs/export` | Cookie | 下载脱敏文本日志 |
| `GET` | `/api/v1/diagnostics/export` | Cookie | 下载脱敏 JSON 诊断报告 |
| `GET` | `/api/v1/system/{status,config}` | Cookie | 服务状态、USB Gadget 与可编辑配置 |
| `POST` | `/api/v1/system/action` | Cookie + CSRF（限流） | `restart_gamestream` / `reinit_hdmi` / `reboot_device`（需 `confirm: true`） |
| `PUT` | `/api/v1/system/config` | Cookie + CSRF（限流） | 校验并原子保存 `streamd.toml` |
| `GET` | `/api/v1/events/{state,logs}` | Cookie | SSE 实时状态流（1Hz 共享采样）与按需日志流 |

---

## 四、前端开发、构建与部署

### 独立前端开发（带 API/WS Proxy）

```bash
# 终端 1：启动本地测试后端（使用 synthetic 视频源，无需硬件）
cargo run -p streamd -- --web-console --web-port 8080 --video-source test-synthetic

# 终端 2：启动 Vite 热更新开发服务器（自动代理 /api 与 WebSocket 至 127.0.0.1:8080）
cd web
npm ci
npm run dev
```

### 生产构建与 ARMv7 交叉打包

- 单独构建前端并输出 gzip 体积审计：`bash scripts/build-web.sh`
- 全量 ARMv7 PicoKVM 打包（自动先构建 `web/dist` 再嵌入静态 musl `streamd`）：`bash scripts/build-package.sh`
- **最小化无 Web 控制台构建**（不含前端资源与 `web-console` crate）：
  ```bash
  NO_WEB_CONSOLE=1 bash scripts/cross-build-armv7.sh musleabihf
  # 或本机：
  cargo build --release -p streamd --no-default-features --features "backend-test,backend-rv1106,backend-usb-gadget"
  ```

### 实测构建产物体积（2026-12 实测）

| 指标 | Raw 大小 | Gzip (L9) 大小 | 目标要求 | 达标情况 |
|---|---:|---:|---:|---|
| 首屏核心外壳 (`index.html` + `index.js` + `index.css`) | 161.78 KiB | **47.51 KiB** | <= 100 KiB | **达标**（含 Overview 分片约 52.0 KiB） |
| 全部静态资源（8 个按需分片页面 + uPlot + Lucide + CSS） | 344.22 KiB | **116.37 KiB** | <= 500 KiB | **达标** |

---

## 五、安全配置与 Tailscale 接入说明

1. **网络边界**：Web 控制台默认仅放行 `allowed_cidrs` 中的本地回环、RFC1918 局域网与 Tailscale `100.64.0.0/10` / `fc00::/7` 网段，直接拒绝公网来源 IP，且**绝不自动向路由器添加管理端口 UPnP 映射**。
2. **HTTPS 与安全上下文**：
   - 局域网 HTTP 可直接运行 fMP4/MSE 视频预览与控制台管理；
   - 经由 Tailscale 远程访问时，推荐在板端使用 `tailscale serve --https=8443 http://127.0.0.1:8080` 获取受浏览器信任的合法 Tailscale HTTPS 证书（同时满足 Web 安全上下文与剪贴板/全屏 API），或在 `streamd.toml` 设置 `web_console.tls_enabled = true` 启用内置 TLS。
3. **敏感信息脱敏**：日志采集层与诊断导出统一脱敏 PEM 私钥、`WAKER_TOKEN`、`tskey-*`、会话 Cookie、CSRF Token、`rikey`、PIN 及密码字段。

---

## 六、HDMI 实时预览技术选型、兼容性与排障

### 浏览器播放协议双栈架构（WebRTC 优先 + MSE 自动无缝回退）

| 传输模式 | 延迟 | 单核 RV1106 开销与特性 | 适用场景 |
|---|---|---|---|
| **内置 Sans-IO WebRTC (`str0m` ICE-lite)** | **~50–120 ms**（UDP 无队头阻塞 + `playout-delay=0ms` + RTCP PLI 秒出关键帧） | 零外部进程、空闲 0 开销；直接打包现有 H.264 Annex-B (STAP-A/FU-A) 与 48kHz Opus RTP，并复用 `control` DataChannel 传输手柄输入；同时绑定 LAN 与 Tailscale IP 宿主候选，HTTP 与移动端 Safari/Chrome 免证书直连 | **默认首选**（独立预览或 H.264 共享会话，显著消除 iOS `ManagedMediaSource` 1~2 秒缓冲延迟） |
| **纯 Rust fMP4 over WebSocket -> 浏览器 MSE** | ~100–250 ms（桌面）/ ~1–2 s（iOS MMS） | 单条已认证管理端口即可穿越受限网络，支持 H.264 与 H.265 | **自动回退**（活跃 GameStream 使用 H.265/HEVC，或 UDP/ICE 受防火墙阻断超时时 6 秒内无感切换） |

### H.265 兼容性与单编码器共享规则

- **无活跃 GameStream 会话**：独立预览默认以 H.264 启动，兼容全部现代桌面/移动浏览器硬件解码。
- **存在活跃 GameStream 会话**：预览共享已有编码流，**绝不擅自修改活跃会话的编码格式、分辨率或码率**。若活跃会话使用 H.265 (HEVC) 且当前浏览器不支持 `video/mp4; codecs="hvc1..."` MSE 解码，预览页将明确展示兼容性提示。
- **音频监听**：使用独立 MSE `audio/mp4; codecs="opus"` 缓冲通道，默认静音，点击切换时动态通知后端；即使部分浏览器不支持 Opus-in-fMP4，也绝不影响视频播放。

---

## 七、指标口径与硬件性能验证对照矩阵

### 指标来源与诚实口径

- **实测值 (`measured`)**：Linux `/proc/stat` CPU 使用率、`/sys/devices/system/cpu/cpu0/cpufreq` 频率、`/proc/meminfo` 内存与 `CmaTotal`/`CmaFree`、`/proc/<pid>/statm` 进程 RSS、`/sys/class/thermal` SoC 温度、`/proc/net/dev` 网卡流量、`RuntimeMetrics` 采集/编码/打包/发送单阶段耗时。
- **估算值 (`estimated`)**：客户端累计丢包率（`client_reported_loss_total / video_packets_sent`），若检测到电压与电流传感器但无直接功率寄存器时 `V * A` 估算功耗。
- **不可获取 (`unavailable`)**：当前 PicoKVM 主板未焊接 INA219/INA226 传感器时，电压/电流/功耗均明确显示为不可获取（已预留 `HardwareSensorProvider` Trait 供后续 PCB 集成）；当前 GameStream 控制通道不回报客户端 RTT，同样明确标记不可获取；**服务端单阶段处理耗时绝不冒充端到端显示延迟**。

### 1080p60 HEVC 基线对照验证矩阵

参考既有实机基线（`docs/verification-status.md`：1080p60 H.265 + `enc_flags=7` 全加密串流，`streamd` CPU 34.9% / 整机空闲 32.4% / RSS 4.2 MB）：

| 测试场景 | 预期指标与验证重点 | 当前状态 |
|---|---|---|
| 1. 禁用 Web 管理 (`enabled = false`) | 与原基线 CPU/RSS/FPS/延迟一致 | **待 PicoKVM 实机验证** |
| 2. 启用 Web 管理但无浏览器访问 | 惰性采样暂停、`preview_tap` 零订阅，开销接近 0 | 自动化逻辑已验证（`watcher_count == 0`）；**板端实测待验证** |
| 3. 仅打开 Dashboard | 1 Hz SSE 共享采样，CPU 增幅应 < 2~3% | **待 PicoKVM 实机验证** |
| 4. Moonlight/VoidLink 1080p60 HEVC + Dashboard | 串流帧率稳定 60fps、无新增丢帧 | **待 PicoKVM 实机验证** |
| 5. 仅 Web HDMI 预览 | 独立 H.264 硬件编码，离开页面后 `stream-capture` 立即退出 | 模拟后端 WS 集成测试已通过；**RV1106 实机待验证** |
| 6. Moonlight/VoidLink 串流 + Web 预览 | 共享现有编码流不改编码参数；慢速浏览器丢帧不阻塞串流 | 抢占与有界队列逻辑已实现；**RV1106 实机待验证** |
| 7. Tailscale 远程访问与串流 | CIDR 放行 `100.64.0.0/10`，远程断链二次确认有效 | 单元测试与 Mock 集成测试已通过；**实机待验证** |
| 8. 长时间持续运行与反复连接断开 | 环形缓冲区、SSE/WS 订阅、内存 RSS 无泄漏 | 边界上限已通过自动化测试；**板端长稳待验证** |
