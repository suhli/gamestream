import type {
  AuthStatus,
  ClientsResponse,
  DiscoveredBeacon,
  EditableConfigDto,
  Esp32StatusSnapshot,
  HdmiStatusSnapshot,
  HealthResponse,
  HistoryResponse,
  LogEntry,
  MetricsSample,
  NetworkStatusResponse,
  OperationStatus,
  OverviewResponse,
  SystemStatusResponse,
  WakeAttemptSummary,
} from './types';

export class ApiError extends Error {
  status: number;
  code: string;

  constructor(status: number, code: string, message: string) {
    super(message);
    this.status = status;
    this.code = code;
  }
}

let csrfToken: string | null = null;
let onUnauthorized: (() => void) | null = null;

export function setCsrfToken(token: string | null): void {
  csrfToken = token;
}

export function setUnauthorizedHandler(fn: () => void): void {
  onUnauthorized = fn;
}

async function request<T>(
  path: string,
  options: { method?: string; body?: unknown; skipAuthRedirect?: boolean; keepalive?: boolean } = {}
): Promise<T> {
  const method = options.method ?? 'GET';
  const headers: Record<string, string> = {
    Accept: 'application/json',
  };
  if (options.body !== undefined) {
    headers['Content-Type'] = 'application/json';
  }
  if (csrfToken && method !== 'GET' && method !== 'HEAD') {
    headers['X-CSRF-Token'] = csrfToken;
  }

  const res = await fetch(path, {
    method,
    headers,
    credentials: 'same-origin',
    keepalive: options.keepalive,
    body: options.body !== undefined ? JSON.stringify(options.body) : undefined,
  });

  if (res.status === 401 && !options.skipAuthRedirect && onUnauthorized) {
    onUnauthorized();
  }

  const text = await res.text();
  let parsed: unknown = null;
  try {
    parsed = text ? JSON.parse(text) : null;
  } catch {
    parsed = null;
  }

  if (!res.ok) {
    const errObj = (parsed as { error?: { code?: string; message?: string } } | null)?.error;
    throw new ApiError(
      res.status,
      errObj?.code ?? `http_${res.status}`,
      errObj?.message ?? (text || res.statusText)
    );
  }
  return parsed as T;
}

export const api = {
  health: () => request<HealthResponse>('/api/v1/health', { skipAuthRedirect: true }),
  authStatus: () => request<AuthStatus>('/api/v1/auth/status', { skipAuthRedirect: true }),
  authSetup: (username: string, password: string) =>
    request<AuthStatus>('/api/v1/auth/setup', {
      method: 'POST',
      body: { username, password },
      skipAuthRedirect: true,
    }),
  authLogin: (username: string, password: string) =>
    request<AuthStatus>('/api/v1/auth/login', {
      method: 'POST',
      body: { username, password },
      skipAuthRedirect: true,
    }),
  authLogout: () => request<{ ok: boolean }>('/api/v1/auth/logout', { method: 'POST' }),
  authChangePassword: (current_password: string, new_password: string) =>
    request<{ ok: boolean }>('/api/v1/auth/password', {
      method: 'POST',
      body: { current_password, new_password },
    }),

  overview: () => request<OverviewResponse>('/api/v1/overview'),

  clients: () => request<ClientsResponse>('/api/v1/clients'),
  submitPin: (pin: string) =>
    request<{ ok: boolean }>('/api/v1/clients/pin', { method: 'POST', body: { pin } }),
  cancelPin: () =>
    request<{ cancelled: boolean }>('/api/v1/clients/pin/cancel', { method: 'POST' }),
  revokeClient: (id: string) =>
    request<{ removed: boolean; session_stopped: boolean }>(
      `/api/v1/clients/${encodeURIComponent(id)}`,
      { method: 'DELETE' }
    ),
  clearClients: () =>
    request<{ ok: boolean }>('/api/v1/clients/clear', { method: 'POST', body: { confirm: true } }),
  terminateSession: () =>
    request<{ terminated: boolean }>('/api/v1/session/terminate', { method: 'POST' }),
  requestIdr: () => request<{ queued: boolean }>('/api/v1/session/idr', { method: 'POST' }),
  setSessionBitrate: (bitrate_kbps: number) =>
    request<{ queued: boolean; bitrate_kbps: number }>('/api/v1/session/bitrate', {
      method: 'POST',
      body: { bitrate_kbps },
    }),

  esp32Status: (refresh = true) =>
    request<Esp32StatusSnapshot>(`/api/v1/esp32/status?refresh=${refresh ? '1' : '0'}`),
  esp32Discover: () =>
    request<{ beacons: DiscoveredBeacon[]; status: Esp32StatusSnapshot }>('/api/v1/esp32/discover', {
      method: 'POST',
    }),
  esp32Pair: (host: string, port = 80) =>
    request<Esp32StatusSnapshot>('/api/v1/esp32/pair', { method: 'POST', body: { host, port } }),
  esp32Unpair: () => request<Esp32StatusSnapshot>('/api/v1/esp32/unpair', { method: 'POST' }),
  esp32Learn: (seconds = 30) =>
    request<{ ok: boolean; seconds: number; message: string }>('/api/v1/esp32/learn', {
      method: 'POST',
      body: { seconds },
    }),
  esp32Wake: () => request<WakeAttemptSummary>('/api/v1/esp32/wake', { method: 'POST' }),
  esp32Reboot: () =>
    request<{ ok: boolean; message: string }>('/api/v1/esp32/reboot', { method: 'POST' }),
  esp32SetWakeConfig: (payload: {
    wake_post_tap?: 'none' | 'once' | 'triple';
    wake_claim_extra_tap?: boolean;
  }) =>
    request<{
      ok: boolean;
      wake_post_tap: 'none' | 'once' | 'triple';
      wake_claim_extra_tap: boolean;
      persisted: boolean;
    }>('/api/v1/esp32/wake-config', { method: 'PUT', body: payload }),
  esp32HidAction: (action: 'a' | 'unlock' | 'home') =>
    request<{ ok: boolean; message: string }>('/api/v1/esp32/hid-action', {
      method: 'POST',
      body: { action },
    }),

  hdmiStatus: () => request<HdmiStatusSnapshot>('/api/v1/hdmi/status'),
  hdmiReinit: () =>
    request<{ ok: boolean; message: string }>('/api/v1/hdmi/reinit', { method: 'POST' }),
  hdmiInputTap: (button: string, duration_ms = 90) =>
    request<{ ok: boolean; message: string; sink: string }>('/api/v1/hdmi/input/tap', {
      method: 'POST',
      body: { button, duration_ms },
    }),
  hdmiWebRtcOffer: (sdp: string, audio = false) =>
    request<{
      session_id: string;
      sdp: string;
      type: 'answer';
      codec: string;
      candidates: string[];
    }>('/api/v1/hdmi/preview/webrtc/offer', {
      method: 'POST',
      body: { sdp, audio },
    }),
  hdmiWebRtcStop: (sessionId: string, keepalive = false) =>
    request<{ ok: boolean; stopped: boolean }>(
      `/api/v1/hdmi/preview/webrtc/${encodeURIComponent(sessionId)}/stop`,
      { method: 'POST', keepalive }
    ),

  metricsCurrent: () => request<MetricsSample>('/api/v1/metrics/current'),
  metricsHistory: (range: '1m' | '5m' | '15m' | '1h') =>
    request<HistoryResponse>(`/api/v1/metrics/history?range=${range}`),

  networkStatus: () => request<NetworkStatusResponse>('/api/v1/network/status'),
  tailscaleAction: (
    action: 'start' | 'stop' | 'reconnect' | 'login',
    force_confirm_remote_disconnect = false
  ) =>
    request<{
      ok: boolean;
      action: string;
      message: string;
      auth_url: string | null;
      status: NetworkStatusResponse['overlay'];
    }>('/api/v1/network/tailscale/action', {
      method: 'POST',
      body: { action, force_confirm_remote_disconnect },
    }),

  logs: (params: { source?: string; level?: string; q?: string; since?: number; limit?: number }) => {
    const q = new URLSearchParams();
    if (params.source && params.source !== 'all') q.set('source', params.source);
    if (params.level && params.level !== 'all') q.set('level', params.level);
    if (params.q) q.set('q', params.q);
    if (params.since) q.set('since', String(params.since));
    if (params.limit) q.set('limit', String(params.limit));
    return request<{ entries: LogEntry[]; sources: string[] }>(`/api/v1/logs?${q.toString()}`);
  },

  systemStatus: () => request<SystemStatusResponse>('/api/v1/system/status'),
  systemAction: (action: 'restart_gamestream' | 'reinit_hdmi' | 'reboot_device') =>
    request<OperationStatus>('/api/v1/system/action', {
      method: 'POST',
      body: { action, confirm: true },
    }),
  systemConfig: () =>
    request<{ config: EditableConfigDto; config_path: string | null; writable: boolean }>(
      '/api/v1/system/config'
    ),
  saveSystemConfig: (config: EditableConfigDto) =>
    request<{
      ok: boolean;
      config: EditableConfigDto;
      restart_required: boolean;
      message: string;
    }>('/api/v1/system/config', { method: 'PUT', body: config }),
};
