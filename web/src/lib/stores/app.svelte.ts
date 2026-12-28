import { api, setCsrfToken, setUnauthorizedHandler } from '../api/client';
import type { AuthStatus, OverviewResponse, StateSsePayload } from '../api/types';
import { dictionaries, type Locale, type Messages } from '../i18n';

export type PageId =
  | 'overview'
  | 'clients'
  | 'devices'
  | 'hdmi'
  | 'metrics'
  | 'network'
  | 'logs'
  | 'system';

export type ThemeMode = 'light' | 'dark' | 'system';

export interface ToastItem {
  id: number;
  kind: 'info' | 'success' | 'warn' | 'error';
  message: string;
}

class AppStore {
  page = $state<PageId>('overview');
  sidebarCollapsed = $state<boolean>(false);
  mobileNavOpen = $state<boolean>(false);
  theme = $state<ThemeMode>('system');
  locale = $state<Locale>('zh-CN');

  auth = $state<AuthStatus | null>(null);
  authLoading = $state<boolean>(true);
  backendOffline = $state<boolean>(false);
  reconnectingNote = $state<string | null>(null);

  liveState = $state<StateSsePayload | null>(null);
  overviewCache = $state<OverviewResponse | null>(null);
  toasts = $state<ToastItem[]>([]);

  private sse: EventSource | null = null;
  private reconnectTimer: number | null = null;
  private toastSeq = 1;

  constructor() {
    if (typeof window !== 'undefined') {
      const savedTheme = localStorage.getItem('gs_theme') as ThemeMode | null;
      if (savedTheme === 'light' || savedTheme === 'dark' || savedTheme === 'system') {
        this.theme = savedTheme;
      }
      const savedLocale = localStorage.getItem('gs_locale') as Locale | null;
      if (savedLocale === 'zh-CN' || savedLocale === 'en') {
        this.locale = savedLocale;
      }
      this.applyTheme();
      const mq = window.matchMedia('(prefers-color-scheme: dark)');
      mq.addEventListener('change', () => {
        if (this.theme === 'system') this.applyTheme();
      });

      const initialPage = this.pageFromPath(window.location.pathname);
      this.page = initialPage;
      window.addEventListener('popstate', () => {
        this.page = this.pageFromPath(window.location.pathname);
      });

      setUnauthorizedHandler(() => {
        this.stopStateStream();
        if (this.auth) {
          this.auth = { ...this.auth, authenticated: false, csrf_token: null };
        }
        setCsrfToken(null);
      });
    }
  }

  get t(): Messages {
    return dictionaries[this.locale];
  }

  navigate(p: PageId): void {
    this.page = p;
    this.mobileNavOpen = false;
    if (typeof window !== 'undefined') {
      const target = p === 'overview' ? '/' : `/${p}`;
      if (window.location.pathname !== target) {
        window.history.pushState({}, '', target);
      }
    }
  }

  private pageFromPath(pathname: string): PageId {
    const clean = pathname.replace(/^\/+|\/+$/g, '') as PageId;
    const valid: PageId[] = [
      'overview',
      'clients',
      'devices',
      'hdmi',
      'metrics',
      'network',
      'logs',
      'system',
    ];
    return valid.includes(clean) ? clean : 'overview';
  }

  setTheme(mode: ThemeMode): void {
    this.theme = mode;
    if (typeof window !== 'undefined') {
      localStorage.setItem('gs_theme', mode);
      this.applyTheme();
    }
  }

  applyTheme(): void {
    if (typeof document === 'undefined') return;
    const preferDark = window.matchMedia('(prefers-color-scheme: dark)').matches;
    const dark = this.theme === 'dark' || (this.theme === 'system' && preferDark);
    document.documentElement.classList.toggle('dark', dark);
  }

  setLocale(loc: Locale): void {
    this.locale = loc;
    if (typeof window !== 'undefined') {
      localStorage.setItem('gs_locale', loc);
    }
  }

  toast(message: string, kind: ToastItem['kind'] = 'info'): void {
    const id = this.toastSeq++;
    this.toasts = [...this.toasts.slice(-4), { id, kind, message }];
    window.setTimeout(() => {
      this.toasts = this.toasts.filter((item) => item.id !== id);
    }, 4500);
  }

  dismissToast(id: number): void {
    this.toasts = this.toasts.filter((item) => item.id !== id);
  }

  async initAuth(): Promise<void> {
    this.authLoading = true;
    try {
      const st = await api.authStatus();
      this.auth = st;
      setCsrfToken(st.csrf_token);
      this.backendOffline = false;
      if (st.authenticated) {
        this.startStateStream();
      }
    } catch {
      this.backendOffline = true;
      this.startReconnectProbe();
    } finally {
      this.authLoading = false;
    }
  }

  onAuthenticated(st: AuthStatus): void {
    this.auth = st;
    setCsrfToken(st.csrf_token);
    this.backendOffline = false;
    this.startStateStream();
  }

  async logout(): Promise<void> {
    try {
      await api.authLogout();
    } catch {
      // ignore
    }
    this.stopStateStream();
    setCsrfToken(null);
    if (this.auth) {
      this.auth = { ...this.auth, authenticated: false, username: null, csrf_token: null };
    }
  }

  startStateStream(): void {
    if (this.sse || typeof window === 'undefined') return;
    const es = new EventSource('/api/v1/events/state', { withCredentials: true });
    this.sse = es;

    es.addEventListener('state', (ev) => {
      try {
        // Reduce UI churn when tab is hidden
        if (document.hidden) return;
        const payload = JSON.parse((ev as MessageEvent).data) as StateSsePayload;
        this.liveState = payload;
        this.backendOffline = false;
        this.reconnectingNote = null;
      } catch {
        // ignore malformed frame
      }
    });

    es.onerror = () => {
      if (this.sse === es) {
        es.close();
        this.sse = null;
        this.backendOffline = true;
        this.startReconnectProbe();
      }
    };
  }

  stopStateStream(): void {
    if (this.sse) {
      this.sse.close();
      this.sse = null;
    }
    if (this.reconnectTimer !== null) {
      window.clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
  }

  /** Poll `/api/v1/health` after service restart or device reboot until backend returns. */
  waitForRestart(note: string): void {
    this.reconnectingNote = note;
    this.backendOffline = true;
    this.stopStateStream();
    this.startReconnectProbe(2000);
  }

  private startReconnectProbe(delayMs = 2500): void {
    if (this.reconnectTimer !== null || typeof window === 'undefined') return;
    this.reconnectTimer = window.setTimeout(async () => {
      this.reconnectTimer = null;
      try {
        const h = await api.health();
        if (h.ok) {
          const st = await api.authStatus();
          this.auth = st;
          setCsrfToken(st.csrf_token);
          this.backendOffline = false;
          if (this.reconnectingNote) {
            this.toast(this.t.common.online, 'success');
            this.reconnectingNote = null;
          }
          if (st.authenticated) {
            this.startStateStream();
          }
          return;
        }
      } catch {
        // still offline
      }
      this.startReconnectProbe(Math.min(delayMs + 500, 5000));
    }, delayMs);
  }
}

export const appStore = new AppStore();

export function formatUptime(secs: number | null | undefined): string {
  if (secs === null || secs === undefined || !Number.isFinite(secs)) return '—';
  const d = Math.floor(secs / 86400);
  const h = Math.floor((secs % 86400) / 3600);
  const m = Math.floor((secs % 3600) / 60);
  const s = Math.floor(secs % 60);
  if (d > 0) return `${d}d ${h}h ${m}m`;
  if (h > 0) return `${h}h ${m}m`;
  if (m > 0) return `${m}m ${s}s`;
  return `${s}s`;
}

export function formatBytes(bytes: number | null | undefined): string {
  if (bytes === null || bytes === undefined || !Number.isFinite(bytes)) return '—';
  if (bytes < 1024) return `${bytes.toFixed(0)} B`;
  const units = ['KiB', 'MiB', 'GiB', 'TiB'];
  let val = bytes / 1024;
  let i = 0;
  while (val >= 1024 && i < units.length - 1) {
    val /= 1024;
    i++;
  }
  return `${val.toFixed(val >= 100 ? 0 : 1)} ${units[i]}`;
}

export function formatRateKbps(kbps: number | null | undefined): string {
  if (kbps === null || kbps === undefined || !Number.isFinite(kbps)) return '—';
  if (kbps >= 1000) return `${(kbps / 1000).toFixed(2)} Mbps`;
  return `${kbps.toFixed(1)} kbps`;
}

export function formatTimestamp(unixSecs: number | null | undefined): string {
  if (!unixSecs) return '—';
  return new Date(unixSecs * 1000).toLocaleString();
}
