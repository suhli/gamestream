<script lang="ts">
  import { onDestroy, onMount } from 'svelte';
  import { api, ApiError } from '../lib/api/client';
  import type { HdmiStatusSnapshot } from '../lib/api/types';
  import { appStore, formatTimestamp } from '../lib/stores/app.svelte';
  import Card from '../lib/components/ui/Card.svelte';
  import Badge from '../lib/components/ui/Badge.svelte';
  import Button from '../lib/components/ui/Button.svelte';
  import SwitchPad, {
    type SwitchButton,
    type SwitchPadState,
  } from '../lib/components/SwitchPad.svelte';
  import {
    Play,
    Square,
    Pause,
    Maximize2,
    Minimize2,
    Volume2,
    VolumeX,
    RotateCw,
    AlertTriangle,
    Gamepad2,
  } from 'lucide-svelte';

  const PKT_VIDEO_INIT = 0x01;
  const PKT_VIDEO_SEG = 0x02;
  const PKT_AUDIO_INIT = 0x03;
  const PKT_AUDIO_SEG = 0x04;

  let hdmi = $state<HdmiStatusSnapshot | null>(null);
  let active = $state(false);
  let paused = $state(false);
  let audioEnabled = $state(false);
  let showController = $state(true);
  let keyboardEnabled = $state(false);
  let wsConnected = $state(false);
  let dcConnected = $state(false);
  let transportMode = $state<'idle' | 'webrtc' | 'mse'>('idle');
  let isFullscreen = $state(false);
  let pseudoFullscreen = $state(false);
  let needsManualPlay = $state(false);
  let playerState = $state<'idle' | 'connecting' | 'playing' | 'error' | 'unsupported'>('idle');
  let errorText = $state<string | null>(null);
  let noticeText = $state<string | null>(null);

  // Real measurable preview telemetry
  let previewMime = $state<string | null>(null);
  let previewFps = $state(0);
  let previewBitrateKbps = $state(0);
  let stageCapEncMs = $state(0);
  let webrtcRttMs = $state<number | null>(null);
  let bufferDelayMs = $state(0);
  let localDropped = $state(0);
  let webrtcDroppedFrames = $state(0);

  let videoEl = $state<HTMLVideoElement | null>(null);
  let audioEl = $state<HTMLAudioElement | null>(null);
  let playerContainer = $state<HTMLDivElement | null>(null);

  let ws: WebSocket | null = null;
  let pc: RTCPeerConnection | null = null;
  let dc: RTCDataChannel | null = null;
  let inputDc: RTCDataChannel | null = null;
  let inputSeq = 0;
  let releaseBurstTimers: number[] = [];
  let webrtcSessionId: string | null = null;
  let webrtcFallbackTimer: number | null = null;
  let lastWebRtcBytes = 0;
  let lastWebRtcTsMs = 0;
  let lastJitterDelaySum = 0;
  let lastJitterEmitted = 0;
  let disposed = false;
  let videoMs: MediaSource | null = null;
  let videoSb: SourceBuffer | null = null;
  let videoQueue: Uint8Array[] = [];
  let audioMs: MediaSource | null = null;
  let audioSb: SourceBuffer | null = null;
  let audioQueue: Uint8Array[] = [];
  let videoObjUrl: string | null = null;
  let audioObjUrl: string | null = null;
  let statsTimer: number | null = null;
  let reconnectTimer: number | null = null;
  let hiddenStopTimer: number | null = null;
  let frameCountWindow = 0;
  let byteCountWindow = 0;
  let reconnectAttempts = 0;

  const liveHdmi = $derived(appStore.liveState?.hdmi ?? hdmi);
  const inputLockedByStream = $derived(liveHdmi?.source_mode === 'shared_gamestream');
  const liveControlConnected = $derived(wsConnected || dcConnected);

  async function refreshStatus() {
    try {
      hdmi = await api.hdmiStatus();
    } catch (e) {
      appStore.toast(e instanceof ApiError ? e.message : String(e), 'error');
    }
  }

  function resolveMediaSource(): { ctor: typeof MediaSource; managed: boolean } | null {
    const w = window as unknown as {
      ManagedMediaSource?: typeof MediaSource;
      MediaSource?: typeof MediaSource;
    };
    if (w.MediaSource) return { ctor: w.MediaSource, managed: false };
    if (w.ManagedMediaSource) return { ctor: w.ManagedMediaSource, managed: true };
    return null;
  }

  function tryPlayVideo() {
    if (!videoEl || paused || disposed || !active) return;
    const p = videoEl.play();
    if (p && typeof p.then === 'function') {
      p.then(() => {
        needsManualPlay = false;
      }).catch(() => {
        if (!paused && active && !disposed) {
          needsManualPlay = true;
        }
      });
    }
  }

  function clearReleaseBursts() {
    for (const id of releaseBurstTimers) {
      window.clearTimeout(id);
    }
    releaseBurstTimers = [];
  }

  function teardownWebRtc(useKeepalive = false) {
    dcConnected = false;
    clearReleaseBursts();
    if (webrtcFallbackTimer !== null) {
      window.clearTimeout(webrtcFallbackTimer);
      webrtcFallbackTimer = null;
    }
    if (inputDc) {
      const ch = inputDc;
      inputDc = null;
      ch.onopen = null;
      ch.onclose = null;
      ch.onerror = null;
      if (ch.readyState === 'open') {
        try {
          ch.send(
            JSON.stringify({
              input: { buttons: [], lx: 0, ly: 0, rx: 0, ry: 0 },
              seq: ++inputSeq,
            })
          );
        } catch {
          // ignore
        }
      }
      try {
        ch.close();
      } catch {
        // ignore
      }
    }
    if (dc) {
      const channel = dc;
      dc = null;
      channel.onopen = null;
      channel.onclose = null;
      channel.onerror = null;
      channel.onmessage = null;
      if (channel.readyState === 'open') {
        try {
          channel.send(JSON.stringify({ input_reset: true, stop: true }));
        } catch {
          // ignore
        }
      }
      try {
        channel.close();
      } catch {
        // ignore
      }
    }
    if (pc) {
      const conn = pc;
      pc = null;
      conn.ontrack = null;
      conn.oniceconnectionstatechange = null;
      conn.onconnectionstatechange = null;
      try {
        conn.close();
      } catch {
        // ignore
      }
    }
    if (webrtcSessionId) {
      const sid = webrtcSessionId;
      webrtcSessionId = null;
      void api.hdmiWebRtcStop(sid, useKeepalive).catch(() => {});
    }
    lastWebRtcBytes = 0;
    lastWebRtcTsMs = 0;
    lastJitterDelaySum = 0;
    lastJitterEmitted = 0;
    webrtcRttMs = null;
  }

  function cleanupMedia(useKeepalive = false) {
    active = false;
    wsConnected = false;
    transportMode = 'idle';
    if (statsTimer !== null) {
      window.clearInterval(statsTimer);
      statsTimer = null;
    }
    if (reconnectTimer !== null) {
      window.clearTimeout(reconnectTimer);
      reconnectTimer = null;
    }
    if (hiddenStopTimer !== null) {
      window.clearTimeout(hiddenStopTimer);
      hiddenStopTimer = null;
    }
    teardownWebRtc(useKeepalive);
    if (ws) {
      const sock = ws;
      ws = null;
      sock.onopen = null;
      sock.onclose = null;
      sock.onerror = null;
      sock.onmessage = null;
      if (sock.readyState === WebSocket.OPEN) {
        try {
          sock.send(JSON.stringify({ input_reset: true, stop: true }));
        } catch {
          // ignore
        }
      }
      try {
        sock.close(1000, 'page_leave');
      } catch {
        // ignore
      }
    }
    videoQueue = [];
    audioQueue = [];
    if (videoMs && videoMs.readyState === 'open') {
      try {
        videoMs.endOfStream();
      } catch {
        // ignore
      }
    }
    if (audioMs && audioMs.readyState === 'open') {
      try {
        audioMs.endOfStream();
      } catch {
        // ignore
      }
    }
    videoSb = null;
    audioSb = null;
    videoMs = null;
    audioMs = null;
    if (videoEl) {
      videoEl.muted = true;
      videoEl.pause();
      videoEl.srcObject = null;
      videoEl.removeAttribute('src');
      videoEl.load();
    }
    if (audioEl) {
      audioEl.muted = true;
      audioEl.pause();
      audioEl.srcObject = null;
      audioEl.removeAttribute('src');
      audioEl.load();
    }
    needsManualPlay = false;
    if (videoObjUrl) {
      URL.revokeObjectURL(videoObjUrl);
      videoObjUrl = null;
    }
    if (audioObjUrl) {
      URL.revokeObjectURL(audioObjUrl);
      audioObjUrl = null;
    }
  }

  function stopPreview() {
    paused = false;
    playerState = 'idle';
    errorText = null;
    noticeText = null;
    cleanupMedia();
    if (!disposed) {
      void refreshStatus();
    }
  }

  function waitForIceGathering(conn: RTCPeerConnection, timeoutMs: number): Promise<void> {
    if (conn.iceGatheringState === 'complete') {
      return Promise.resolve();
    }
    return new Promise((resolve) => {
      let done = false;
      const finish = () => {
        if (done) return;
        done = true;
        conn.removeEventListener('icegatheringstatechange', onState);
        window.clearTimeout(timer);
        resolve();
      };
      const onState = () => {
        if (conn.iceGatheringState === 'complete') finish();
      };
      const timer = window.setTimeout(finish, timeoutMs);
      conn.addEventListener('icegatheringstatechange', onState);
    });
  }

  async function pollWebRtcStats() {
    const conn = pc;
    if (!conn || disposed || !active || transportMode !== 'webrtc') return;
    try {
      const reportMap = await conn.getStats();
      const nowMs = performance.now();
      reportMap.forEach((raw) => {
        const stat = raw as Record<string, unknown>;
        if (stat.type === 'inbound-rtp' && stat.kind === 'video') {
          if (typeof stat.framesPerSecond === 'number') {
            previewFps = Math.round(stat.framesPerSecond);
          }
          if (typeof stat.bytesReceived === 'number') {
            if (lastWebRtcTsMs > 0 && stat.bytesReceived >= lastWebRtcBytes) {
              const dtSec = Math.max(0.1, (nowMs - lastWebRtcTsMs) / 1000);
              previewBitrateKbps = ((stat.bytesReceived - lastWebRtcBytes) * 8) / dtSec / 1000;
            }
            lastWebRtcBytes = stat.bytesReceived;
            lastWebRtcTsMs = nowMs;
          }
          if (
            typeof stat.jitterBufferDelay === 'number' &&
            typeof stat.jitterBufferEmittedCount === 'number'
          ) {
            const dDelay = stat.jitterBufferDelay - lastJitterDelaySum;
            const dEmitted = stat.jitterBufferEmittedCount - lastJitterEmitted;
            if (dEmitted > 0 && dDelay >= 0) {
              bufferDelayMs = Math.round((dDelay / dEmitted) * 1000);
            }
            lastJitterDelaySum = stat.jitterBufferDelay;
            lastJitterEmitted = stat.jitterBufferEmittedCount;
          }
          if (typeof stat.framesDropped === 'number') {
            webrtcDroppedFrames = stat.framesDropped;
          }
        } else if (
          stat.type === 'candidate-pair' &&
          stat.state === 'succeeded' &&
          (stat.nominated === true || stat.selected === true) &&
          typeof stat.currentRoundTripTime === 'number'
        ) {
          webrtcRttMs = Math.round(stat.currentRoundTripTime * 1000 * 10) / 10;
        }
      });
    } catch {
      // ignore transient getStats errors during teardown
    }
  }

  function switchToMseFallback(reason?: string) {
    if (disposed || !active) return;
    teardownWebRtc(false);
    if (videoEl) {
      videoEl.srcObject = null;
      videoEl.removeAttribute('src');
    }
    transportMode = 'mse';
    playerState = 'connecting';
    errorText = null;
    if (reason) {
      noticeText = reason;
    }
    reconnectAttempts = 0;
    connectWs();
  }

  async function startWebRtc() {
    if (disposed || !active) return;
    transportMode = 'webrtc';
    playerState = 'connecting';
    errorText = null;
    previewMime = 'H.264 (WebRTC)';

    let conn: RTCPeerConnection;
    try {
      conn = new RTCPeerConnection({ iceServers: [] });
    } catch {
      switchToMseFallback('WebRTC unavailable — using MSE fallback');
      return;
    }
    pc = conn;

    const channel = conn.createDataChannel('control', { ordered: true });
    dc = channel;
    // Unreliable/unordered UDP DataChannel for real-time gamepad input:
    // avoids 1000ms SCTP RTO stalls when a release packet drops over Tailscale/Wi-Fi.
    const fastInput = conn.createDataChannel('input', { ordered: false, maxRetransmits: 0 });
    inputDc = fastInput;
    inputSeq = 0;
    fastInput.onopen = () => {
      if (disposed || !active || inputDc !== fastInput) return;
      dcConnected = true;
    };
    fastInput.onclose = () => {
      if (inputDc === fastInput && (!dc || dc.readyState !== 'open')) {
        dcConnected = false;
      }
    };

    conn.addTransceiver('video', { direction: 'recvonly' });
    conn.addTransceiver('audio', { direction: 'recvonly' });

    const remoteStream = new MediaStream();

    conn.ontrack = (ev) => {
      if (disposed || !active || pc !== conn) return;
      const recv = ev.receiver as RTCRtpReceiver & {
        playoutDelayHint?: number;
        jitterBufferTarget?: number | null;
      };
      try {
        if ('jitterBufferTarget' in recv) recv.jitterBufferTarget = 0;
        if ('playoutDelayHint' in recv) recv.playoutDelayHint = 0;
      } catch {
        // ignore browser-specific constraints
      }
      remoteStream.addTrack(ev.track);
      if (videoEl && videoEl.srcObject !== remoteStream) {
        videoEl.srcObject = remoteStream;
      }
      if (videoEl) {
        videoEl.muted = !audioEnabled;
      }
      if (ev.track.kind === 'video') {
        if (webrtcFallbackTimer !== null) {
          window.clearTimeout(webrtcFallbackTimer);
          webrtcFallbackTimer = null;
        }
        playerState = 'playing';
        errorText = null;
        tryPlayVideo();
      }
    };

    channel.onopen = () => {
      if (disposed || !active || dc !== channel) return;
      dcConnected = true;
      try {
        channel.send(JSON.stringify({ audio: audioEnabled }));
      } catch {
        // ignore
      }
    };

    channel.onclose = () => {
      if (dc === channel) {
        dcConnected = false;
      }
    };

    channel.onmessage = (ev) => {
      if (disposed || !active || dc !== channel || typeof ev.data !== 'string') return;
      try {
        const msg = JSON.parse(ev.data) as {
          type?: string;
          message?: string;
          hdmi?: HdmiStatusSnapshot;
        };
        if (msg.hdmi) hdmi = msg.hdmi;
        if (msg.type === 'notice' && msg.message) noticeText = msg.message;
        if (msg.type === 'input_error' && msg.message) appStore.toast(msg.message, 'warn');
        if (msg.type === 'fallback_mse') {
          switchToMseFallback(msg.message ?? 'Switching to MSE preview');
        }
      } catch {
        // ignore
      }
    };

    conn.oniceconnectionstatechange = () => {
      if (disposed || !active || pc !== conn) return;
      const st = conn.iceConnectionState;
      if (st === 'connected' || st === 'completed') {
        if (webrtcFallbackTimer !== null) {
          window.clearTimeout(webrtcFallbackTimer);
          webrtcFallbackTimer = null;
        }
        errorText = null;
      } else if (st === 'failed') {
        if (playerState !== 'playing') {
          switchToMseFallback('WebRTC UDP unreachable — switched to MSE fallback');
        } else {
          playerState = 'error';
          errorText = 'WebRTC UDP stream disconnected';
          teardownWebRtc(false);
        }
      } else if (st === 'closed' && active && !disposed) {
        dcConnected = false;
      }
    };

    try {
      const offer = await conn.createOffer();
      await conn.setLocalDescription(offer);
      await waitForIceGathering(conn, 250);
      if (disposed || !active || pc !== conn) return;
      const offerSdp = conn.localDescription?.sdp ?? offer.sdp ?? '';
      const res = await api.hdmiWebRtcOffer(offerSdp, audioEnabled);
      if (disposed || !active || pc !== conn) {
        void api.hdmiWebRtcStop(res.session_id, false).catch(() => {});
        return;
      }
      webrtcSessionId = res.session_id;
      await conn.setRemoteDescription({ type: 'answer', sdp: res.sdp });

      // Automatic fallback to MSE if UDP media doesn't arrive within 6s
      webrtcFallbackTimer = window.setTimeout(() => {
        webrtcFallbackTimer = null;
        if (!disposed && active && pc === conn && playerState !== 'playing') {
          switchToMseFallback('WebRTC handshake timed out — switched to MSE fallback');
        }
      }, 6000);
    } catch (err) {
      if (disposed || !active || pc !== conn) return;
      if (err instanceof ApiError && err.code === 'webrtc_hevc_fallback') {
        switchToMseFallback(err.message);
      } else if (err instanceof ApiError && err.status === 429) {
        teardownWebRtc(false);
        playerState = 'error';
        errorText = err.message;
      } else {
        switchToMseFallback(
          err instanceof ApiError
            ? `${err.message} — switched to MSE fallback`
            : 'WebRTC unavailable — switched to MSE fallback'
        );
      }
    }
  }

  function startPreview() {
    if (disposed) return;
    cleanupMedia();
    active = true;
    paused = false;
    playerState = 'connecting';
    errorText = null;
    noticeText = null;
    reconnectAttempts = 0;
    localDropped = 0;
    webrtcDroppedFrames = 0;
    previewFps = 0;
    previewBitrateKbps = 0;
    bufferDelayMs = 0;

    const canTryWebRtc =
      typeof window.RTCPeerConnection === 'function' &&
      liveHdmi?.active_codec !== 'h265' &&
      liveHdmi?.active_codec !== 'hevc';
    if (canTryWebRtc) {
      void startWebRtc();
    } else {
      transportMode = 'mse';
      connectWs();
    }

    statsTimer = window.setInterval(() => {
      if (disposed || !active) return;
      if (transportMode === 'webrtc') {
        void pollWebRtcStats();
        return;
      }
      previewFps = frameCountWindow;
      previewBitrateKbps = (byteCountWindow * 8) / 1000;
      frameCountWindow = 0;
      byteCountWindow = 0;

      if (videoEl && videoEl.buffered.length > 0 && !paused) {
        const end = videoEl.buffered.end(videoEl.buffered.length - 1);
        const lag = Math.max(0, end - videoEl.currentTime);
        bufferDelayMs = Math.round(lag * 1000);
        // Low-latency live-edge chase
        if (lag > 0.35) {
          videoEl.currentTime = Math.max(0, end - 0.06);
        }
      }
    }, 1000);
  }

  function connectWs() {
    if (disposed || !active) return;
    const proto = window.location.protocol === 'https:' ? 'wss:' : 'ws:';
    const url = `${proto}//${window.location.host}/api/v1/hdmi/preview/ws?audio=${audioEnabled ? '1' : '0'}`;
    const socket = new WebSocket(url);
    socket.binaryType = 'arraybuffer';
    ws = socket;

    socket.onopen = () => {
      if (disposed || !active || ws !== socket) {
        try {
          socket.send(JSON.stringify({ stop: true }));
          socket.close(1000, 'stale');
        } catch {
          // ignore
        }
        return;
      }
      reconnectAttempts = 0;
      wsConnected = true;
      playerState = 'playing';
      errorText = null;
    };

    socket.onmessage = (ev) => {
      if (disposed || !active || ws !== socket) return;
      if (typeof ev.data === 'string') {
        try {
          const msg = JSON.parse(ev.data) as { type?: string; message?: string; hdmi?: HdmiStatusSnapshot };
          if (msg.hdmi) hdmi = msg.hdmi;
          if (msg.type === 'notice' && msg.message) noticeText = msg.message;
          if (msg.type === 'input_error' && msg.message) appStore.toast(msg.message, 'warn');
        } catch {
          // ignore
        }
        return;
      }
      if (!(ev.data instanceof ArrayBuffer)) return;
      handleBinaryPacket(new Uint8Array(ev.data));
    };

    socket.onerror = () => {
      if (ws !== socket) return;
      wsConnected = false;
      errorText = 'WebSocket preview connection error';
    };

    socket.onclose = () => {
      if (ws !== socket) return;
      wsConnected = false;
      if (disposed || !active) return;
      if (reconnectAttempts < 5) {
        reconnectAttempts++;
        playerState = 'connecting';
        reconnectTimer = window.setTimeout(connectWs, 1500 * reconnectAttempts);
      } else {
        playerState = 'error';
        errorText = 'Preview stream disconnected after retry limit';
      }
    };
  }

  function handleBinaryPacket(bytes: Uint8Array) {
    if (bytes.length < 2) return;
    const kind = bytes[0];
    if (kind === PKT_VIDEO_INIT) {
      const mimeLen = (bytes[1] << 8) | bytes[2];
      const mime = new TextDecoder().decode(bytes.subarray(3, 3 + mimeLen));
      const initData = bytes.slice(3 + mimeLen);
      previewMime = mime;
      setupVideoMse(mime, initData);
    } else if (kind === PKT_VIDEO_SEG) {
      if (bytes.length < 26) return;
      const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
      const captureUs = view.getUint32(18, false);
      const encodeUs = view.getUint32(22, false);
      stageCapEncMs = (captureUs + encodeUs) / 1000;
      const seg = bytes.slice(26);
      frameCountWindow++;
      byteCountWindow += seg.length;
      if (!paused) {
        enqueueVideoSegment(seg);
      }
    } else if (kind === PKT_AUDIO_INIT) {
      const mimeLen = (bytes[1] << 8) | bytes[2];
      const mime = new TextDecoder().decode(bytes.subarray(3, 3 + mimeLen));
      const initData = bytes.slice(3 + mimeLen);
      setupAudioMse(mime, initData);
    } else if (kind === PKT_AUDIO_SEG) {
      if (!paused && audioEnabled) {
        enqueueAudioSegment(bytes.slice(1));
      }
    }
  }

  function setupVideoMse(mime: string, initData: Uint8Array) {
    const resolved = resolveMediaSource();
    if (!resolved || !resolved.ctor.isTypeSupported(mime)) {
      playerState = 'unsupported';
      errorText = mime.includes('hvc1')
        ? appStore.t.hdmi.hevcUnsupported
        : `Browser MSE does not support ${mime}`;
      return;
    }
    if (!videoEl) return;
    if (videoObjUrl) {
      URL.revokeObjectURL(videoObjUrl);
      videoObjUrl = null;
    }
    videoEl.srcObject = null;
    videoEl.removeAttribute('src');
    videoQueue = [initData];
    videoSb = null;
    videoMs = new resolved.ctor();

    videoMs.addEventListener(
      'sourceopen',
      () => {
        if (disposed || !active || !videoMs || videoMs.readyState !== 'open') return;
        try {
          videoSb = videoMs.addSourceBuffer(mime);
          try {
            videoSb.mode = 'segments';
          } catch {
            // Some mobile browsers expose read-only mode defaulting to segments
          }
          videoSb.addEventListener('updateend', () => {
            if (videoEl && videoSb && videoSb.buffered.length > 0 && !paused) {
              const start = videoSb.buffered.start(0);
              const end = videoSb.buffered.end(videoSb.buffered.length - 1);
              if (videoEl.currentTime < start) {
                videoEl.currentTime = Math.max(start, end - 0.05);
              }
              if (videoEl.paused) {
                tryPlayVideo();
              }
            }
            flushVideoQueue();
          });
          flushVideoQueue();
          tryPlayVideo();
        } catch (err) {
          playerState = 'error';
          errorText = String(err);
        }
      },
      { once: true }
    );

    if (resolved.managed) {
      // iOS 17.1+ ManagedMediaSource requires disableRemotePlayback=true and srcObject assignment
      videoEl.disableRemotePlayback = true;
      videoEl.srcObject = videoMs as unknown as MediaProvider;
    } else {
      videoObjUrl = URL.createObjectURL(videoMs);
      videoEl.src = videoObjUrl;
    }
  }

  function enqueueVideoSegment(seg: Uint8Array) {
    if (videoQueue.length >= 6) {
      // Bound browser memory and stay close to live edge
      videoQueue.shift();
      localDropped++;
    }
    videoQueue.push(seg);
    flushVideoQueue();
  }

  function flushVideoQueue() {
    if (!videoSb || videoSb.updating || videoQueue.length === 0) return;
    try {
      // Trim old buffered range > 4s behind current time
      if (videoEl && videoSb.buffered.length > 0) {
        const start = videoSb.buffered.start(0);
        const end = videoSb.buffered.end(videoSb.buffered.length - 1);
        if (end - start > 6 && videoEl.currentTime - start > 3) {
          videoSb.remove(start, videoEl.currentTime - 1.5);
          return;
        }
      }
      const next = videoQueue.shift()!;
      videoSb.appendBuffer(next.buffer.slice(next.byteOffset, next.byteOffset + next.byteLength) as ArrayBuffer);
    } catch {
      videoQueue = [];
    }
  }

  function setupAudioMse(mime: string, initData: Uint8Array) {
    const resolved = resolveMediaSource();
    if (!resolved || !resolved.ctor.isTypeSupported(mime) || !audioEl) return;
    if (audioObjUrl) {
      URL.revokeObjectURL(audioObjUrl);
      audioObjUrl = null;
    }
    audioEl.srcObject = null;
    audioEl.removeAttribute('src');
    audioQueue = [initData];
    audioSb = null;
    audioMs = new resolved.ctor();
    audioMs.addEventListener(
      'sourceopen',
      () => {
        if (disposed || !active || !audioMs || audioMs.readyState !== 'open') return;
        try {
          audioSb = audioMs.addSourceBuffer(mime);
          audioSb.addEventListener('updateend', flushAudioQueue);
          flushAudioQueue();
          void audioEl?.play().catch(() => {});
        } catch {
          // Audio optional — never break video
        }
      },
      { once: true }
    );
    if (resolved.managed) {
      audioEl.disableRemotePlayback = true;
      audioEl.srcObject = audioMs as unknown as MediaProvider;
    } else {
      audioObjUrl = URL.createObjectURL(audioMs);
      audioEl.src = audioObjUrl;
    }
  }

  function enqueueAudioSegment(seg: Uint8Array) {
    if (audioQueue.length >= 8) audioQueue.shift();
    audioQueue.push(seg);
    flushAudioQueue();
  }

  function flushAudioQueue() {
    if (!audioSb || audioSb.updating || audioQueue.length === 0) return;
    try {
      const next = audioQueue.shift()!;
      audioSb.appendBuffer(next.buffer.slice(next.byteOffset, next.byteOffset + next.byteLength) as ArrayBuffer);
    } catch {
      audioQueue = [];
    }
  }

  function togglePause() {
    paused = !paused;
    if (videoEl) {
      if (paused) videoEl.pause();
      else void videoEl.play().catch(() => {});
    }
  }

  function toggleAudio() {
    audioEnabled = !audioEnabled;
    if (transportMode === 'webrtc') {
      if (dc && dc.readyState === 'open') {
        dc.send(JSON.stringify({ audio: audioEnabled }));
      }
      if (videoEl) {
        videoEl.muted = !audioEnabled;
        if (audioEnabled && !paused) void videoEl.play().catch(() => {});
      }
      return;
    }
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify({ audio: audioEnabled }));
    }
    if (audioEl) {
      audioEl.muted = !audioEnabled;
      if (audioEnabled) void audioEl.play().catch(() => {});
    }
  }

  function toggleFullscreen() {
    if (!playerContainer) return;
    const doc = document as Document & {
      webkitFullscreenElement?: Element | null;
      webkitExitFullscreen?: () => Promise<void> | void;
    };
    const el = playerContainer as HTMLDivElement & {
      webkitRequestFullscreen?: () => Promise<void> | void;
    };

    if (pseudoFullscreen) {
      pseudoFullscreen = false;
      isFullscreen = false;
      return;
    }
    if (doc.fullscreenElement || doc.webkitFullscreenElement) {
      if (typeof doc.exitFullscreen === 'function') {
        void doc.exitFullscreen().catch(() => {});
      } else if (typeof doc.webkitExitFullscreen === 'function') {
        void doc.webkitExitFullscreen();
      }
      return;
    }

    // Native Fullscreen API (Desktop / Android Chrome / iPadOS) with viewport fullscreen fallback for iPhone Safari
    const req =
      typeof el.requestFullscreen === 'function'
        ? () => el.requestFullscreen()
        : typeof el.webkitRequestFullscreen === 'function'
          ? () => Promise.resolve(el.webkitRequestFullscreen!())
          : null;

    if (!req) {
      pseudoFullscreen = true;
      isFullscreen = true;
      return;
    }
    Promise.resolve(req()).catch(() => {
      pseudoFullscreen = true;
      isFullscreen = true;
    });
  }

  function handleFullscreenChange() {
    const doc = document as Document & { webkitFullscreenElement?: Element | null };
    isFullscreen = Boolean(doc.fullscreenElement || doc.webkitFullscreenElement) || pseudoFullscreen;
  }

  function handleGlobalKeyDown(e: KeyboardEvent) {
    if (e.key === 'Escape' && pseudoFullscreen) {
      pseudoFullscreen = false;
      isFullscreen = false;
    }
  }

  function handlePadStateChange(state: SwitchPadState) {
    if (inputLockedByStream) return;
    clearReleaseBursts();
    const isNeutral =
      state.buttons.length === 0 &&
      state.lx === 0 &&
      state.ly === 0 &&
      state.rx === 0 &&
      state.ry === 0;
    if (inputDc && inputDc.readyState === 'open') {
      const seq = ++inputSeq;
      const payload = JSON.stringify({ input: state, seq });
      try {
        inputDc.send(payload);
      } catch {
        // ignore
      }
      if (isNeutral) {
        // Redundant neutral releases eliminate any chance of a lost UDP release causing Switch stick drift or auto-repeat
        for (const delayMs of [25, 60]) {
          const tid = window.setTimeout(() => {
            if (inputDc && inputDc.readyState === 'open' && inputSeq === seq) {
              try {
                inputDc.send(payload);
              } catch {
                // ignore
              }
            }
          }, delayMs);
          releaseBurstTimers.push(tid);
        }
      }
      return;
    }
    if (dc && dc.readyState === 'open') {
      const seq = ++inputSeq;
      dc.send(JSON.stringify({ input: state, seq }));
      return;
    }
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify({ input: state }));
    }
  }

  async function handlePadTap(button: SwitchButton | 'unlock') {
    if (inputLockedByStream) return;
    if (dc && dc.readyState === 'open') {
      dc.send(JSON.stringify({ input_tap: button, duration_ms: 90 }));
      return;
    }
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify({ input_tap: button, duration_ms: 90 }));
      return;
    }
    try {
      await api.hdmiInputTap(button, 90);
    } catch (e) {
      appStore.toast(e instanceof ApiError ? e.message : String(e), 'error');
    }
  }

  async function reinitCapture() {
    try {
      const res = await api.hdmiReinit();
      appStore.toast(res.message, 'info');
      await refreshStatus();
    } catch (e) {
      appStore.toast(e instanceof ApiError ? e.message : String(e), 'error');
    }
  }

  function handlePageHide() {
    if (active || ws || pc || webrtcSessionId) {
      cleanupMedia(true);
    }
  }

  function handleVisibilityChange() {
    if (document.hidden) {
      if ((active || ws || pc) && hiddenStopTimer === null) {
        // Release hardware preview automatically if tab stays hidden / screen locked for >10s
        hiddenStopTimer = window.setTimeout(() => {
          hiddenStopTimer = null;
          if (document.hidden && (active || ws || pc)) {
            stopPreview();
          }
        }, 10_000);
      }
    } else if (hiddenStopTimer !== null) {
      window.clearTimeout(hiddenStopTimer);
      hiddenStopTimer = null;
    }
  }

  $effect(() => {
    if (appStore.page !== 'hdmi' && (active || ws || pc)) {
      cleanupMedia();
    }
  });

  onMount(() => {
    videoEl?.setAttribute('webkit-playsinline', 'true');
    void refreshStatus();
    window.addEventListener('pagehide', handlePageHide);
    window.addEventListener('beforeunload', handlePageHide);
    window.addEventListener('keydown', handleGlobalKeyDown);
    document.addEventListener('visibilitychange', handleVisibilityChange);
    document.addEventListener('fullscreenchange', handleFullscreenChange);
    document.addEventListener('webkitfullscreenchange', handleFullscreenChange);
  });

  // Guaranteed resource cleanup when leaving HDMI Preview page!
  onDestroy(() => {
    disposed = true;
    pseudoFullscreen = false;
    isFullscreen = false;
    window.removeEventListener('pagehide', handlePageHide);
    window.removeEventListener('beforeunload', handlePageHide);
    window.removeEventListener('keydown', handleGlobalKeyDown);
    document.removeEventListener('visibilitychange', handleVisibilityChange);
    document.removeEventListener('fullscreenchange', handleFullscreenChange);
    document.removeEventListener('webkitfullscreenchange', handleFullscreenChange);
    cleanupMedia();
  });
</script>

<div class="space-y-5">
  <div class="flex flex-wrap items-start justify-between gap-3">
    <div>
      <h1 class="text-xl font-bold tracking-tight">{appStore.t.hdmi.title}</h1>
      <p class="mt-0.5 text-xs text-[var(--fg-muted)]">{appStore.t.hdmi.subtitle}</p>
    </div>
    <div class="flex flex-wrap items-center gap-2">
      <Button variant="outline" size="sm" onclick={reinitCapture}>
        <RotateCw class="h-3.5 w-3.5" />
        {appStore.t.hdmi.reinitCapture}
      </Button>
      {#if !active}
        <Button variant="primary" size="sm" onclick={startPreview}>
          <Play class="h-3.5 w-3.5" />
          {appStore.t.hdmi.startPreview}
        </Button>
      {:else}
        <Button variant="danger" size="sm" onclick={stopPreview}>
          <Square class="h-3.5 w-3.5" />
          {appStore.t.hdmi.stopPreview}
        </Button>
      {/if}
    </div>
  </div>

  <!-- Signal Status Strip -->
  <Card>
    <div class="grid gap-3 sm:grid-cols-2 lg:grid-cols-5 text-xs">
      <div>
        <div class="text-[var(--fg-muted)]">HDMI Signal</div>
        <div class="mt-1">
          <Badge
            tone={liveHdmi?.signal_state === 'active'
              ? 'success'
              : liveHdmi?.signal_state === 'capture_error'
                ? 'danger'
                : 'neutral'}
            dot
          >
            {liveHdmi?.signal_state ?? 'unknown'}
          </Badge>
        </div>
      </div>
      <div>
        <div class="text-[var(--fg-muted)]">Input Mode</div>
        <div class="mt-1 font-mono font-semibold">
          {liveHdmi?.width && liveHdmi?.height
            ? `${liveHdmi.width}x${liveHdmi.height} @ ${liveHdmi.fps ?? '—'}Hz`
            : '—'}
        </div>
      </div>
      <div>
        <div class="text-[var(--fg-muted)]">Capture / Source Mode</div>
        <div class="mt-1 font-mono">{liveHdmi?.capture_state ?? 'idle'} · {liveHdmi?.source_mode ?? 'idle'}</div>
      </div>
      <div>
        <div class="text-[var(--fg-muted)]">Audio Signal</div>
        <div class="mt-1 font-mono">{liveHdmi?.audio_signal ?? 'unknown'}</div>
      </div>
      <div>
        <div class="text-[var(--fg-muted)]">Last State Change</div>
        <div class="mt-1 font-mono text-[11px]">{formatTimestamp(liveHdmi?.last_change_unix)}</div>
      </div>
    </div>
    {#if liveHdmi?.signal_state === 'no_signal'}
      <p class="mt-3 text-[11px] text-[var(--fg-muted)]">{appStore.t.hdmi.noSignalNote}</p>
    {/if}
    {#if liveHdmi?.source_mode === 'shared_gamestream'}
      <div class="mt-3 rounded-lg border border-sky-500/30 bg-sky-500/10 px-3 py-2 text-xs text-sky-700 dark:text-sky-300">
        {appStore.t.hdmi.sharedNotice}
      </div>
    {/if}
  </Card>

  <!-- Video Stage -->
  <div
    bind:this={playerContainer}
    class={pseudoFullscreen
      ? 'fixed inset-0 z-50 flex h-[100dvh] w-screen flex-col overflow-hidden bg-black'
      : 'overflow-hidden rounded-xl border border-[var(--border)] bg-black shadow-sm'}
  >
    <div
      class="relative w-full bg-slate-950 {pseudoFullscreen || isFullscreen
        ? 'flex-1 min-h-0'
        : 'aspect-video'}"
    >
      <!-- svelte-ignore a11y_media_has_caption -->
      <video
        bind:this={videoEl}
        muted
        playsinline
        autoplay
        disableRemotePlayback
        class="h-full w-full object-contain {active && playerState === 'playing' ? '' : 'opacity-20'}"
      ></video>
      <audio bind:this={audioEl} class="hidden"></audio>

      {#if !active}
        <div class="absolute inset-0 flex flex-col items-center justify-center p-6 text-center text-slate-200">
          <Button variant="primary" onclick={startPreview}>
            <Play class="h-4 w-4" />
            {appStore.t.hdmi.startPreview}
          </Button>
          <p class="mt-3 max-w-md text-xs text-slate-400">{appStore.t.hdmi.idleHint}</p>
        </div>
      {:else if playerState === 'unsupported' || playerState === 'error'}
        <div class="absolute inset-0 flex flex-col items-center justify-center bg-black/75 p-6 text-center text-slate-100">
          <AlertTriangle class="h-8 w-8 text-amber-400" />
          <p class="mt-3 max-w-lg text-sm leading-relaxed">{errorText}</p>
          <div class="mt-4 flex gap-2">
            <Button variant="primary" size="sm" onclick={startPreview}>{appStore.t.common.retry}</Button>
            <Button variant="outline" size="sm" onclick={stopPreview}>{appStore.t.hdmi.stopPreview}</Button>
          </div>
        </div>
      {:else if needsManualPlay}
        <div class="absolute inset-0 flex flex-col items-center justify-center bg-black/50 p-6 text-center text-slate-100">
          <Button variant="primary" onclick={tryPlayVideo}>
            <Play class="h-4 w-4" />
            {appStore.t.hdmi.tapToPlay}
          </Button>
        </div>
      {/if}

      {#if noticeText}
        <div class="absolute top-3 left-3 rounded-md bg-black/70 px-2.5 py-1 text-xs text-sky-300">
          {noticeText}
        </div>
      {/if}
    </div>

    <!-- Player control bar + live stats -->
    <div
      class="flex flex-wrap items-center justify-between gap-2 border-t border-slate-800 bg-slate-900 px-3 py-2 text-xs text-slate-200 {pseudoFullscreen
        ? 'pb-[max(0.5rem,env(safe-area-inset-bottom))]'
        : ''}"
    >
      <div class="flex items-center gap-2">
        {#if active}
          <Button variant="ghost" size="sm" onclick={togglePause}>
            {#if paused}
              <Play class="h-3.5 w-3.5" /> {appStore.t.hdmi.resume}
            {:else}
              <Pause class="h-3.5 w-3.5" /> {appStore.t.hdmi.pause}
            {/if}
          </Button>
          <Button variant="ghost" size="sm" onclick={toggleAudio}>
            {#if audioEnabled}
              <Volume2 class="h-3.5 w-3.5 text-emerald-400" /> {appStore.t.hdmi.audioOn}
            {:else}
              <VolumeX class="h-3.5 w-3.5" /> {appStore.t.hdmi.audioMuted}
            {/if}
          </Button>
          <Button variant="ghost" size="sm" onclick={toggleFullscreen}>
            {#if isFullscreen}
              <Minimize2 class="h-3.5 w-3.5" /> {appStore.t.hdmi.exitFullscreen}
            {:else}
              <Maximize2 class="h-3.5 w-3.5" /> {appStore.t.hdmi.fullscreen}
            {/if}
          </Button>
        {/if}
        <Button
          variant="ghost"
          size="sm"
          onclick={() => (showController = !showController)}
        >
          <Gamepad2 class="h-3.5 w-3.5 {showController ? 'text-sky-400' : ''}" />
          {appStore.t.hdmi.controllerToggle}
        </Button>
      </div>

      <div class="flex flex-wrap items-center gap-3 font-mono text-[11px] text-slate-300">
        {#if active && transportMode !== 'idle'}
          <span
            class="rounded px-1.5 py-0.5 text-[10px] font-semibold {transportMode === 'webrtc'
              ? 'bg-emerald-500/20 text-emerald-300'
              : 'bg-sky-500/20 text-sky-300'}"
          >
            {transportMode === 'webrtc' ? 'WebRTC · UDP' : 'MSE · WS'}
          </span>
        {/if}
        <span>Codec: {previewMime ?? liveHdmi?.active_codec?.toUpperCase() ?? '—'}</span>
        <span>FPS: {previewFps}</span>
        <span>Bitrate: {previewBitrateKbps.toFixed(0)} kbps</span>
        {#if transportMode === 'webrtc'}
          <span>RTT: {webrtcRttMs !== null ? `${webrtcRttMs.toFixed(1)} ms` : '—'}</span>
          <span>Jitter Buf: {bufferDelayMs} ms</span>
        {:else}
          <span>Host Stage: {stageCapEncMs.toFixed(1)} ms</span>
          <span>Buffer Lag: {bufferDelayMs} ms</span>
        {/if}
        <span>
          Dropped: {localDropped + webrtcDroppedFrames + (liveHdmi?.preview_dropped_frames ?? 0)}
        </span>
      </div>
    </div>
  </div>

  {#if showController}
    <SwitchPad
      disabled={inputLockedByStream}
      wsConnected={liveControlConnected}
      {keyboardEnabled}
      onStateChange={handlePadStateChange}
      onTap={handlePadTap}
      onToggleKeyboard={() => (keyboardEnabled = !keyboardEnabled)}
    />
  {/if}
</div>
