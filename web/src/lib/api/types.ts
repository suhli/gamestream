// Strictly typed API models matching crates/web-console JSON responses.

export type MetricProvenance = 'measured' | 'estimated' | 'unavailable';

export interface MetricDatum<T> {
  value: T | null;
  provenance: MetricProvenance;
  unit?: string;
  note?: string;
}

export interface AuthStatus {
  initialized: boolean;
  authenticated: boolean;
  username: string | null;
  csrf_token: string | null;
  session_ttl_secs: number;
}

export interface HealthResponse {
  ok: boolean;
  version: string;
  uptime_secs: number;
  initialized: boolean;
  has_web_bundle: boolean;
}

export interface PendingPinRequestInfo {
  unique_id: string;
  device_name: string;
  client_ip: string | null;
  requested_at_unix: number;
  timeout_secs: number;
  remaining_secs: number;
}

export interface PendingHandshake {
  unique_id: string;
  device_name: string;
  phase: number;
  elapsed_secs: number;
  remaining_secs: number;
}

export interface NegotiatedSessionSummary {
  width: number;
  height: number;
  fps: number;
  codec: string;
  bitrate_kbps: number;
  packet_size: number;
  fec_enabled: boolean;
  fec_percentage: number;
  encryption_flags: number;
  video_encrypted: boolean;
  audio_encrypted: boolean;
  control_encrypted: boolean;
  audio_packet_duration_ms: number;
}

export interface ActiveSessionDetails {
  session_id: string;
  phase: 'Idle' | 'Launched' | 'Negotiated' | 'Streaming';
  app_id: number;
  client_unique_id: string;
  client_fingerprint: string;
  client_ip: string | null;
  started_at_unix: number;
  elapsed_secs: number;
  requested_width: number;
  requested_height: number;
  requested_fps: number;
  negotiated: NegotiatedSessionSummary | null;
}

export interface PairedClientItem {
  unique_id: string;
  name: string;
  cert_fingerprint: string;
  status: 'paired' | 'connected' | 'streaming';
  paired_at_unix: number | null;
  last_connected_at_unix: number | null;
}

export interface ConnectionEndpoints {
  hostname: string;
  lan_ip: string;
  tailscale_ip: string | null;
  wan_ip: string | null;
  port_offset: number;
  mdns_enabled: boolean;
  ports: {
    http: number;
    https: number;
    rtsp: number;
    rtsp_udp: number | null;
    video: number;
    control: number;
    audio: number;
    web_console: number;
  };
}

export interface ClientsResponse {
  clients: PairedClientItem[];
  pending_pin_request: PendingPinRequestInfo | null;
  pending_handshakes: PendingHandshake[];
  active_session: ActiveSessionDetails | null;
  static_pin_configured: boolean;
  pairing_timeout_secs: number;
  connection: ConnectionEndpoints;
}

export type Esp32OnlineState = 'online' | 'offline' | 'discovering' | 'unpaired' | 'unavailable';
export type WakeVerifyState =
  | 'idle'
  | 'sending'
  | 'sent_verifying_hdmi'
  | 'verified_hdmi_active'
  | 'sent_hdmi_unconfirmed'
  | 'failed';

export interface WakeAttemptSummary {
  state: WakeVerifyState;
  started_at_unix: number | null;
  finished_at_unix: number | null;
  attempts: number;
  message: string;
  error: string | null;
  hdmi_verified: boolean;
}

export interface Esp32StatusSnapshot {
  state: Esp32OnlineState;
  paired: boolean;
  device_id: string | null;
  ip: string | null;
  port: number | null;
  ssid: string | null;
  rssi_dbm: number | null;
  firmware_version: string | null;
  uptime_secs: number | null;
  ble_state: string;
  learned: boolean;
  learning: boolean;
  waking: boolean;
  controller_mac: string | null;
  bt_mac_active: string | null;
  reset_reason: string | null;
  brownout_count: number | null;
  power_warning: string | null;
  reboot_supported: boolean | null;
  last_heartbeat_unix: number | null;
  stale: boolean;
  last_error: string | null;
  wake_post_tap: 'none' | 'once' | 'triple';
  wake_claim_extra_tap: boolean;
  wake_status: WakeAttemptSummary;
}

export interface DiscoveredBeacon {
  id: string;
  ip: string;
  port: number;
  paired: boolean;
  learned: boolean;
}

export type HdmiSignalState = 'active' | 'no_signal' | 'capture_error' | 'unknown';

export interface HdmiStatusSnapshot {
  signal_state: HdmiSignalState;
  signal_note: string;
  width: number | null;
  height: number | null;
  fps: number | null;
  audio_signal: string;
  capture_state: string;
  active_codec: string | null;
  source_mode: 'idle' | 'shared_gamestream' | 'standalone_preview';
  preview_viewers: number;
  preview_max_viewers: number;
  preview_dropped_frames: number;
  last_change_unix: number;
  last_error: string | null;
}

export interface HardwareSensorsSnapshot {
  soc_temp_c: MetricDatum<number>;
  voltage_v: MetricDatum<number>;
  current_a: MetricDatum<number>;
  power_w: MetricDatum<number>;
  provider: string;
}

export interface ProcessMetric {
  name: string;
  pid: number | null;
  running: boolean;
  cpu_pct: MetricDatum<number>;
  rss_kib: MetricDatum<number>;
}

export interface StorageMetric {
  mount: string;
  total_bytes: number;
  used_bytes: number;
  available_bytes: number;
  used_pct: number;
}

export interface NetIfaceMetric {
  name: string;
  operstate: string;
  is_virtual: boolean;
  rx_bytes: number;
  tx_bytes: number;
  rx_kbps: number;
  tx_kbps: number;
}

export interface SystemMetricsSnapshot {
  cpu_usage_pct: MetricDatum<number>;
  cpu_freq_mhz: MetricDatum<number>;
  load_avg: MetricDatum<[number, number, number]>;
  mem_total_kib: MetricDatum<number>;
  mem_used_kib: MetricDatum<number>;
  mem_available_kib: MetricDatum<number>;
  swap_total_kib: MetricDatum<number>;
  swap_used_kib: MetricDatum<number>;
  cma_total_kib: MetricDatum<number>;
  cma_free_kib: MetricDatum<number>;
  system_uptime_secs: MetricDatum<number>;
  storage: StorageMetric[];
  processes: ProcessMetric[];
}

export interface PipelineMetricsSnapshot {
  streaming: boolean;
  codec: string | null;
  width: number | null;
  height: number | null;
  target_fps: number | null;
  capture_fps: number;
  encode_fps: number;
  bitrate_kbps: number;
  capture_latency_ms: number;
  encode_latency_ms: number;
  packetize_fec_latency_ms: number;
  send_latency_ms: number;
  server_pipeline_latency_note: string;
  video_queue_depth: number;
  audio_queue_depth: number;
  video_frames_in: number;
  video_frames_out: number;
  video_frames_dropped: number;
  audio_packets_sent: number;
  audio_packets_dropped: number;
  idr_requests_total: number;
  client_reported_loss_total: number;
  session_errors_total: number;
  session_reconnects_total: number;
  fec_enabled: boolean;
  fec_percentage: number;
  client_rtt_ms: MetricDatum<number>;
  client_loss_rate_pct: MetricDatum<number>;
}

export interface MetricsSample {
  ts_ms: number;
  system: SystemMetricsSnapshot;
  pipeline: PipelineMetricsSnapshot;
  network: NetIfaceMetric[];
  total_rx_kbps: number;
  total_tx_kbps: number;
  hardware: HardwareSensorsSnapshot;
}

export interface HistoryPoint {
  ts_s: number;
  cpu_pct: number | null;
  mem_used_mb: number | null;
  soc_temp_c: number | null;
  capture_fps: number;
  encode_fps: number;
  bitrate_kbps: number;
  capture_ms: number;
  encode_ms: number;
  send_ms: number;
  dropped_delta: number;
  rx_kbps: number;
  tx_kbps: number;
}

export interface HistoryResponse {
  range: string;
  interval_secs: number;
  points: HistoryPoint[];
}

export interface OverlayPeer {
  id: string;
  hostname: string;
  dns_name: string | null;
  ips: string[];
  online: boolean;
  active: boolean;
  connection_mode: 'direct' | 'relay' | 'idle' | string;
  relay: string | null;
  cur_addr: string | null;
  rx_bytes: number;
  tx_bytes: number;
  last_seen: string | null;
}

export interface OverlayNetworkStatus {
  provider_id: string;
  display_name: string;
  installed: boolean;
  running: boolean;
  backend_state: string;
  version: string | null;
  virtual_ips: string[];
  magic_dns_name: string | null;
  tailnet_name: string | null;
  self_hostname: string | null;
  self_relay: string | null;
  auth_url: string | null;
  peers: OverlayPeer[];
  last_error: string | null;
}

export interface UpnpStatusSnapshot {
  enabled: boolean;
  state: string;
  gateway_control_url: string | null;
  service_type: string | null;
  lan_ip: string | null;
  wan_ip: string | null;
  wan_ip_kind: string | null;
  permanent_lease_fallback: boolean;
  lease_duration_secs: number | null;
  active_mappings: Array<{
    protocol: string;
    port: number;
    purpose: string;
    description: string;
  }>;
  last_error: string | null;
}

export interface NetworkStatusResponse {
  lan: {
    advertise_ip: string;
    bind_addr: string;
    mdns_enabled: boolean;
    port_offset: number;
    ports: {
      http: number;
      https: number;
      rtsp: number;
      rtsp_udp: number | null;
      video: number;
      control: number;
      audio: number;
    };
    interfaces: NetIfaceMetric[];
  };
  upnp: UpnpStatusSnapshot;
  management_access: {
    port: number;
    bind_addr: string;
    tls_enabled: boolean;
    allowed_cidrs: string[];
    allowed_interfaces: string[];
    upnp_mapped: boolean;
    caller_ip: string;
    caller_via_tailscale: boolean;
  };
  overlay: OverlayNetworkStatus;
  supported_providers: Array<{ id: string; name: string; implemented: boolean }>;
}

export interface LogEntry {
  id: number;
  ts_ms: number;
  level: string;
  source: string;
  target: string;
  message: string;
}

export interface UsbGadgetStatus {
  configured_sink: string;
  device_path: string;
  device_present: boolean;
  udc_name: string | null;
  udc_state: string;
  udc_speed: string | null;
  nintendo_button_layout: boolean;
}

export interface OperationStatus {
  operation_id: string | null;
  action: string | null;
  phase: 'idle' | 'running' | 'succeeded' | 'failed';
  message: string;
  started_at_unix: number | null;
  finished_at_unix: number | null;
  error: string | null;
}

export interface SystemStatusResponse {
  version: string;
  hostname: string;
  server_uuid: string;
  uptime_secs: number;
  config_path: string | null;
  config_writable: boolean;
  usb_gadget: UsbGadgetStatus;
  services: Array<{
    id: string;
    name: string;
    status: string;
    detail: string;
    controllable: boolean;
  }>;
  operation: OperationStatus;
}

export interface EditableConfigDto {
  hostname: string;
  port_offset: number;
  upnp: boolean;
  mdns_enabled: boolean;
  pairing_timeout_secs: number;
  session_timeout_secs: number;
  video_codec: string;
  enable_h265: boolean;
  encrypt_video: boolean;
  video_width: number;
  video_height: number;
  video_fps: number;
  video_bitrate_kbps: number;
  video_fec_percentage: number;
  audio_enabled: boolean;
  audio_fec_enabled: boolean;
  nintendo_button_layout: boolean;
  log_level: string;
  web_console_port: number;
  web_console_bind_addr: string;
  web_console_allowed_cidrs: string[];
  web_console_allowed_interfaces: string[];
  wake_post_tap: 'none' | 'once' | 'triple';
  wake_claim_extra_tap: boolean;
}

export interface OverviewResponse {
  service: {
    status: string;
    version: string;
    hostname: string;
    server_uuid: string;
    advertise_ip: string;
    uptime_secs: number;
    port_offset: number;
    video_source: string;
    audio_source: string;
    input_sink: string;
  };
  paired_clients_count: number;
  pending_pin_request: PendingPinRequestInfo | null;
  active_session: ActiveSessionDetails | null;
  hdmi: HdmiStatusSnapshot;
  esp32: Esp32StatusSnapshot;
  tailscale: OverlayNetworkStatus | null;
  upnp: UpnpStatusSnapshot;
  metrics: MetricsSample;
  alerts: LogEntry[];
}

export interface StateSsePayload {
  metrics: MetricsSample;
  active_session: ActiveSessionDetails | null;
  pending_pin_request: PendingPinRequestInfo | null;
  hdmi: HdmiStatusSnapshot;
  esp32: Esp32StatusSnapshot;
}
