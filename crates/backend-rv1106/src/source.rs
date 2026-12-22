//! Unix Domain Socket supervised RV1106 video source (`stream-capture` child process).

#[cfg(unix)]
mod unix_impl {
    use std::collections::hash_map::RandomState;
    use std::fs;
    use std::hash::{BuildHasher, Hasher};
    use std::io;
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use media_core::{VideoConfig, VideoError, VideoFrame, VideoPayload, VideoSource};
    use tracing::{debug, info, warn};

    use crate::ipc::{
        decode_video_frame_message, write_ipc_message, AckPayload, CaptureStatus, ConfigurePayload,
        ErrorEvent, MsgType, SignalEvent, StreamFrameReader, IPC_MAX_CTRL_PAYLOAD,
        IPC_MAX_DATA_PAYLOAD, RC_CBR, RC_VBR, STATE_WAITING_SIGNAL,
    };
    use crate::Rv1106Config;

    static INSTANCE_COUNTER: AtomicU64 = AtomicU64::new(1);

    /// RAII guard for an exclusively-created private `0700` IPC socket directory.
    struct PrivateSockDir {
        path: PathBuf,
    }

    impl PrivateSockDir {
        fn create_exclusive() -> Result<Self, VideoError> {
            let base = std::env::temp_dir();
            let pid = std::process::id();
            for _ in 0..32 {
                let seq = INSTANCE_COUNTER.fetch_add(1, Ordering::Relaxed);
                let mut hasher = RandomState::new().build_hasher();
                hasher.write_u64(seq);
                hasher.write_u32(pid);
                let rand_hex = hasher.finish();
                let path = base.join(format!("gs-rv1106-{pid}-{seq}-{rand_hex:016x}"));
                let mut builder = fs::DirBuilder::new();
                builder.mode(0o700);
                match builder.create(&path) {
                    Ok(()) => return Ok(Self { path }),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => {
                        return Err(VideoError::Io(format!(
                            "failed to create exclusive socket dir {}: {e}",
                            path.display()
                        )))
                    }
                }
            }
            Err(VideoError::Io(
                "exhausted attempts to create exclusive private socket directory".into(),
            ))
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for PrivateSockDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    struct ActiveChild {
        child: Child,
        ctrl: UnixStream,
        data: UnixStream,
        ctrl_reader: StreamFrameReader,
        data_reader: StreamFrameReader,
        _sock_dir: PrivateSockDir,
        ctrl_seq: u32,
        spawned_at: Instant,
        frames_since_spawn: u64,
        consecutive_idle_timeouts: u32,
    }

    impl ActiveChild {
        fn next_seq(&mut self) -> u32 {
            self.ctrl_seq = self.ctrl_seq.wrapping_add(1).max(1);
            self.ctrl_seq
        }

        fn handle_async_ctrl_msg(&self, hdr_type: u16, body: &[u8]) -> Result<(), VideoError> {
            match MsgType::from_u16(hdr_type) {
                Some(MsgType::EvtSignal) => {
                    if let Ok(sig) = SignalEvent::decode(body) {
                        info!(
                            locked = sig.locked,
                            width = sig.width,
                            height = sig.height,
                            fps_milli = sig.fps_milli,
                            reason = sig.reason,
                            "stream-capture HDMI signal event"
                        );
                    }
                }
                Some(MsgType::EvtError) => {
                    if let Ok(ev) = ErrorEvent::decode(body) {
                        warn!(
                            code = ev.error_code,
                            fatal = ev.fatal,
                            msg = %ev.message,
                            "stream-capture error event"
                        );
                        if ev.fatal {
                            return Err(VideoError::HardwareUnavailable(ev.message));
                        }
                    }
                }
                _ => {}
            }
            Ok(())
        }

        fn send_cmd_expect_ack(
            &mut self,
            msg_type: MsgType,
            payload: &[u8],
            timeout: Duration,
            cancel: Option<&AtomicBool>,
        ) -> Result<AckPayload, VideoError> {
            if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                return Err(VideoError::Disconnected);
            }
            let seq = self.next_seq();
            self.ctrl
                .set_nonblocking(false)
                .map_err(|e| VideoError::Io(e.to_string()))?;
            self.ctrl
                .set_write_timeout(Some(timeout))
                .map_err(|e| VideoError::Io(e.to_string()))?;
            write_ipc_message(&mut self.ctrl, msg_type, seq, payload)
                .map_err(|e| VideoError::Io(format!("IPC ctrl write failed: {e}")))?;

            let deadline = Instant::now() + timeout;
            loop {
                if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                    return Err(VideoError::Disconnected);
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(VideoError::Io(format!(
                        "timed out waiting for ACK to {msg_type:?}"
                    )));
                }
                self.ctrl
                    .set_read_timeout(Some(remaining.min(Duration::from_millis(50))))
                    .map_err(|e| VideoError::Io(e.to_string()))?;
                match self.ctrl_reader.poll_next(&mut self.ctrl, remaining) {
                    Ok(Some((hdr, body))) => {
                        if hdr.msg_type == MsgType::Ack as u16 && hdr.seq == seq {
                            return AckPayload::decode(&body)
                                .map_err(|e| VideoError::Io(format!("invalid ACK payload: {e}")));
                        }
                        self.handle_async_ctrl_msg(hdr.msg_type, &body)?;
                    }
                    Ok(None) => continue,
                    Err(e) => {
                        return Err(VideoError::Io(format!("IPC ctrl read failed: {e}")));
                    }
                }
            }
        }

        fn query_status(
            &mut self,
            timeout: Duration,
            cancel: Option<&AtomicBool>,
        ) -> Result<CaptureStatus, VideoError> {
            if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                return Err(VideoError::Disconnected);
            }
            let seq = self.next_seq();
            self.ctrl
                .set_nonblocking(false)
                .map_err(|e| VideoError::Io(e.to_string()))?;
            self.ctrl
                .set_write_timeout(Some(timeout))
                .map_err(|e| VideoError::Io(e.to_string()))?;
            write_ipc_message(&mut self.ctrl, MsgType::CmdQueryStatus, seq, &[])
                .map_err(|e| VideoError::Io(format!("IPC query status write failed: {e}")))?;

            let deadline = Instant::now() + timeout;
            loop {
                if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                    return Err(VideoError::Disconnected);
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(VideoError::Io("timed out waiting for status reply".into()));
                }
                self.ctrl
                    .set_read_timeout(Some(remaining.min(Duration::from_millis(50))))
                    .map_err(|e| VideoError::Io(e.to_string()))?;
                match self.ctrl_reader.poll_next(&mut self.ctrl, remaining) {
                    Ok(Some((hdr, body))) => {
                        if hdr.msg_type == MsgType::Status as u16 && hdr.seq == seq {
                            return CaptureStatus::decode(&body).map_err(|e| {
                                VideoError::Io(format!("invalid status payload: {e}"))
                            });
                        }
                        self.handle_async_ctrl_msg(hdr.msg_type, &body)?;
                    }
                    Ok(None) => continue,
                    Err(e) => {
                        return Err(VideoError::Io(format!("IPC status read failed: {e}")));
                    }
                }
            }
        }

        /// Drain complete async control messages without losing fragmented partial bytes.
        fn drain_ctrl_events_nonblocking(
            &mut self,
            partial_deadline: Duration,
        ) -> Result<(), VideoError> {
            let _ = self.ctrl.set_nonblocking(true);
            let res = loop {
                match self.ctrl_reader.poll_next(&mut self.ctrl, partial_deadline) {
                    Ok(Some((hdr, body))) => {
                        if let Err(e) = self.handle_async_ctrl_msg(hdr.msg_type, &body) {
                            break Err(e);
                        }
                    }
                    Ok(None) => break Ok(()),
                    Err(e) => {
                        warn!(error = %e, "control IPC disconnected or stalled mid-message");
                        break Err(VideoError::Disconnected);
                    }
                }
            };
            let _ = self.ctrl.set_nonblocking(false);
            res
        }

        fn shutdown_cleanly(mut self) {
            let seq = self.next_seq();
            let _ = self.ctrl.set_nonblocking(false);
            let _ = self
                .ctrl
                .set_write_timeout(Some(Duration::from_millis(200)));
            let _ = self.ctrl.set_read_timeout(Some(Duration::from_millis(150)));
            if write_ipc_message(&mut self.ctrl, MsgType::CmdShutdown, seq, &[]).is_ok() {
                let _ = self
                    .ctrl_reader
                    .poll_next(&mut self.ctrl, Duration::from_millis(150));
            }
            drop(self.ctrl);
            drop(self.data);

            let wait_deadline = Instant::now() + Duration::from_millis(800);
            loop {
                match self.child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < wait_deadline => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    _ => {
                        let _ = self.child.kill();
                        let _ = self.child.wait();
                        break;
                    }
                }
            }
            // `_sock_dir` Drop cleans up the exclusive directory automatically.
        }
    }

    fn accept_with_timeout(
        listener: &UnixListener,
        child: &mut Child,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
        label: &str,
    ) -> Result<UnixStream, VideoError> {
        listener
            .set_nonblocking(true)
            .map_err(|e| VideoError::Io(e.to_string()))?;
        let deadline = Instant::now() + timeout;
        loop {
            if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                return Err(VideoError::Disconnected);
            }
            match listener.accept() {
                Ok((stream, _)) => {
                    stream
                        .set_nonblocking(false)
                        .map_err(|e| VideoError::Io(e.to_string()))?;
                    return Ok(stream);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if let Ok(Some(status)) = child.try_wait() {
                        return Err(VideoError::HardwareUnavailable(format!(
                            "stream-capture exited early ({status}) before connecting {label} socket"
                        )));
                    }
                    if Instant::now() >= deadline {
                        return Err(VideoError::Io(format!(
                            "timed out waiting for stream-capture to connect {label} socket"
                        )));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => {
                    return Err(VideoError::Io(format!(
                        "accept on {label} socket failed: {e}"
                    )))
                }
            }
        }
    }

    /// Production RV1106 video source supervising the native `stream-capture` child process.
    pub struct Rv1106VideoSource {
        config: Rv1106Config,
        video_cfg: VideoConfig,
        active: Option<ActiveChild>,
        consecutive_restarts: u32,
        cancel_flag: Option<Arc<AtomicBool>>,
    }

    impl Rv1106VideoSource {
        pub fn new(config: Rv1106Config) -> Result<Self, VideoError> {
            let bin = Path::new(&config.capture_binary);
            if !bin.exists() {
                return Err(VideoError::HardwareUnavailable(format!(
                    "RV1106 capture binary not found at `{}` (build native/rv1106-capture or set [rv1106].capture_binary)",
                    config.capture_binary
                )));
            }
            Ok(Self {
                config,
                video_cfg: VideoConfig::default(),
                active: None,
                consecutive_restarts: 0,
                cancel_flag: None,
            })
        }

        /// Attach an external cancellation flag so blocking startup and recovery backoff exit promptly.
        pub fn with_cancel_flag(mut self, cancel: Arc<AtomicBool>) -> Self {
            self.cancel_flag = Some(cancel);
            self
        }

        fn is_cancelled(&self) -> bool {
            self.cancel_flag
                .as_ref()
                .is_some_and(|c| c.load(Ordering::Acquire))
        }

        pub fn query_status(&mut self) -> Result<CaptureStatus, VideoError> {
            let timeout = Duration::from_millis(self.config.ipc_timeout_ms.max(200));
            let cancel_ref = self.cancel_flag.as_deref();
            let active = self.active.as_mut().ok_or(VideoError::Disconnected)?;
            active.query_status(timeout, cancel_ref)
        }

        fn spawn_and_start(&mut self) -> Result<(), VideoError> {
            self.stop_child();
            if self.is_cancelled() {
                return Err(VideoError::Disconnected);
            }

            let sock_dir = PrivateSockDir::create_exclusive()?;
            let ctrl_path = sock_dir.path().join("ctrl.sock");
            let data_path = sock_dir.path().join("data.sock");
            let ctrl_listener = UnixListener::bind(&ctrl_path)
                .map_err(|e| VideoError::Io(format!("bind ctrl socket: {e}")))?;
            let data_listener = UnixListener::bind(&data_path)
                .map_err(|e| VideoError::Io(format!("bind data socket: {e}")))?;

            let mut cmd = Command::new(&self.config.capture_binary);
            cmd.arg("--daemon")
                .arg("--ctrl-sock")
                .arg(&ctrl_path)
                .arg("--data-sock")
                .arg(&data_path)
                .arg("--video-dev")
                .arg(&self.config.video_device)
                .arg("--subdev")
                .arg(&self.config.subdev_device)
                .arg("--hdmi-status-file")
                .arg(&self.config.hdmi_status_file)
                .stdin(Stdio::null())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit());

            let mut child = cmd.spawn().map_err(|e| {
                VideoError::HardwareUnavailable(format!(
                    "failed to spawn capture binary `{}`: {e}",
                    self.config.capture_binary
                ))
            })?;

            let timeout = Duration::from_millis(self.config.ipc_timeout_ms.max(500));
            let cancel_ref = self.cancel_flag.as_deref();
            let ctrl = match accept_with_timeout(
                &ctrl_listener,
                &mut child,
                timeout,
                cancel_ref,
                "ctrl",
            ) {
                Ok(s) => s,
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(e);
                }
            };
            let data = match accept_with_timeout(
                &data_listener,
                &mut child,
                timeout,
                cancel_ref,
                "data",
            ) {
                Ok(s) => s,
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(e);
                }
            };
            let _ = data.set_read_timeout(Some(Duration::from_millis(
                self.config.frame_read_timeout_ms.max(100),
            )));

            drop(ctrl_listener);
            drop(data_listener);

            let mut active = ActiveChild {
                child,
                ctrl,
                data,
                ctrl_reader: StreamFrameReader::new(IPC_MAX_CTRL_PAYLOAD),
                data_reader: StreamFrameReader::new(IPC_MAX_DATA_PAYLOAD),
                _sock_dir: sock_dir,
                ctrl_seq: 0,
                spawned_at: Instant::now(),
                frames_since_spawn: 0,
                consecutive_idle_timeouts: 0,
            };

            let rc_mode = if self.config.rc_mode.eq_ignore_ascii_case("vbr") {
                RC_VBR
            } else {
                RC_CBR
            };
            let target_w = if self.config.allow_hw_scale {
                self.video_cfg.width
            } else {
                0
            };
            let target_h = if self.config.allow_hw_scale {
                self.video_cfg.height
            } else {
                0
            };
            let clamped_br = self.video_cfg.bitrate_kbps.clamp(100, 200_000);
            let max_br = clamped_br.saturating_mul(5).saturating_div(4).min(200_000);
            let cfg_payload = ConfigurePayload {
                codec: self.video_cfg.codec,
                rc_mode,
                low_latency: self.config.low_latency,
                allow_hw_scale: self.config.allow_hw_scale,
                width: target_w,
                height: target_h,
                fps: self.video_cfg.fps,
                bitrate_kbps: clamped_br,
                max_bitrate_kbps: max_br,
                gop: self.config.gop,
                capture_buffers: self.config.capture_buffers,
                encoder_buffers: self.config.encoder_buffers,
                venc_channel: self.config.venc_channel,
            };

            let ack = match active.send_cmd_expect_ack(
                MsgType::CmdConfigure,
                &cfg_payload.encode(),
                timeout,
                self.cancel_flag.as_deref(),
            ) {
                Ok(a) => a,
                Err(e) => {
                    active.shutdown_cleanly();
                    return Err(e);
                }
            };
            if ack.status_code != 0 {
                let msg = format!(
                    "stream-capture configure rejected ({}): {}",
                    ack.status_code, ack.detail
                );
                active.shutdown_cleanly();
                return Err(VideoError::Unsupported(msg));
            }

            let start_ack = match active.send_cmd_expect_ack(
                MsgType::CmdStart,
                &[],
                timeout,
                self.cancel_flag.as_deref(),
            ) {
                Ok(a) => a,
                Err(e) => {
                    active.shutdown_cleanly();
                    return Err(e);
                }
            };
            if start_ack.status_code != 0 {
                let msg = format!(
                    "stream-capture start rejected ({}): {}",
                    start_ack.status_code, start_ack.detail
                );
                active.shutdown_cleanly();
                return Err(VideoError::HardwareUnavailable(msg));
            }

            info!(
                binary = %self.config.capture_binary,
                video_dev = %self.config.video_device,
                codec = self.video_cfg.codec.as_str(),
                bitrate_kbps = clamped_br,
                "RV1106 stream-capture process started"
            );
            self.active = Some(active);
            Ok(())
        }

        fn stop_child(&mut self) {
            if let Some(active) = self.active.take() {
                active.shutdown_cleanly();
            }
        }
    }

    impl Drop for Rv1106VideoSource {
        fn drop(&mut self) {
            self.stop_child();
        }
    }

    impl VideoSource for Rv1106VideoSource {
        fn name(&self) -> &'static str {
            "rv1106-capture-ipc"
        }

        fn configure(&mut self, config: &VideoConfig) -> Result<(), VideoError> {
            self.video_cfg = *config;
            self.consecutive_restarts = 0;
            self.spawn_and_start()
        }

        fn request_idr(&mut self) {
            let timeout = Duration::from_millis(self.config.ipc_timeout_ms.clamp(100, 500));
            let cancel_ref = self.cancel_flag.as_deref();
            if let Some(active) = self.active.as_mut() {
                let payload = [1u8, 0, 0, 0];
                match active.send_cmd_expect_ack(
                    MsgType::CmdRequestIdr,
                    &payload,
                    timeout,
                    cancel_ref,
                ) {
                    Ok(ack) if ack.status_code != 0 => {
                        warn!(
                            status = ack.status_code,
                            detail = %ack.detail,
                            "stream-capture rejected IDR request"
                        );
                    }
                    Err(e) => {
                        debug!(error = %e, "request_idr IPC failed");
                    }
                    Ok(_) => {}
                }
            }
        }

        fn set_bitrate_kbps(&mut self, bitrate_kbps: u32) -> Result<(), VideoError> {
            if !(100..=200_000).contains(&bitrate_kbps) {
                return Err(VideoError::Unsupported(format!(
                    "bitrate {bitrate_kbps} kbps out of supported range 100..=200000"
                )));
            }
            self.video_cfg.bitrate_kbps = bitrate_kbps;
            let timeout = Duration::from_millis(self.config.ipc_timeout_ms.clamp(100, 500));
            let cancel_ref = self.cancel_flag.as_deref();
            let Some(active) = self.active.as_mut() else {
                return Ok(());
            };
            let max_br = bitrate_kbps
                .saturating_mul(5)
                .saturating_div(4)
                .min(200_000);
            let mut payload = [0u8; 8];
            payload[0..4].copy_from_slice(&bitrate_kbps.to_le_bytes());
            payload[4..8].copy_from_slice(&max_br.to_le_bytes());
            let ack = active.send_cmd_expect_ack(
                MsgType::CmdSetBitrate,
                &payload,
                timeout,
                cancel_ref,
            )?;
            if ack.status_code != 0 {
                return Err(VideoError::Encoder(format!(
                    "stream-capture bitrate update error ({}): {}",
                    ack.status_code, ack.detail
                )));
            }
            Ok(())
        }

        fn next_frame(&mut self) -> Result<VideoFrame, VideoError> {
            if self.is_cancelled() {
                return Err(VideoError::Disconnected);
            }
            let partial_deadline = Duration::from_millis(self.config.ipc_timeout_ms.max(500));
            let healthy_secs = Duration::from_secs(self.config.healthy_reset_secs.max(1));
            let healthy_frames = self.config.healthy_reset_frames.max(1) as u64;
            let stall_threshold = self.config.streaming_stall_timeouts.max(2);
            let ipc_timeout = Duration::from_millis(self.config.ipc_timeout_ms.clamp(200, 2000));

            let active = self.active.as_mut().ok_or(VideoError::Disconnected)?;

            // Drain any pending async control events (preserving partial bytes cleanly!)
            active.drain_ctrl_events_nonblocking(partial_deadline)?;

            if let Ok(Some(status)) = active.child.try_wait() {
                warn!(%status, "stream-capture child process exited unexpectedly");
                self.stop_child();
                return Err(VideoError::Disconnected);
            }

            match active
                .data_reader
                .poll_next(&mut active.data, partial_deadline)
            {
                Ok(Some((hdr, body))) => {
                    let (meta, data) = decode_video_frame_message(&hdr, body).map_err(|e| {
                        warn!(error = %e, "malformed video frame over IPC");
                        VideoError::Disconnected
                    })?;
                    active.frames_since_spawn += 1;
                    active.consecutive_idle_timeouts = 0;

                    // Only reset restart budget after sustained healthy streaming
                    if self.consecutive_restarts > 0
                        && active.frames_since_spawn >= healthy_frames
                        && active.spawned_at.elapsed() >= healthy_secs
                    {
                        self.consecutive_restarts = 0;
                    }

                    Ok(VideoFrame {
                        frame_index: meta.frame_seq,
                        capture_pts_us: meta.pts_us,
                        capture_duration_us: meta.capture_us,
                        encode_duration_us: meta.encode_us,
                        frame_type: meta.frame_type,
                        payload: VideoPayload::Encoded {
                            codec: meta.codec,
                            data,
                        },
                    })
                }
                Ok(None) => {
                    if let Ok(Some(status)) = active.child.try_wait() {
                        warn!(%status, "stream-capture exited during frame wait");
                        self.stop_child();
                        return Err(VideoError::Disconnected);
                    }
                    active.consecutive_idle_timeouts =
                        active.consecutive_idle_timeouts.saturating_add(1);

                    // H6: Reserve indefinite waiting STRICTLY for positively identified HDMI sleep
                    // or no-lock (`STATE_WAITING_SIGNAL && !signal_locked`). Any other stalled state
                    // (STREAMING, RECOVERING, ERROR, IDLE, or locked with zero frames) triggers
                    // bounded recovery so permanent hardware faults cannot produce an endless blank session.
                    if active.consecutive_idle_timeouts >= stall_threshold {
                        active.consecutive_idle_timeouts = 0;
                        let cancel_ref = self.cancel_flag.as_deref();
                        match active.query_status(ipc_timeout, cancel_ref) {
                            Ok(st) if st.state == STATE_WAITING_SIGNAL && !st.signal_locked => {
                                debug!("HDMI signal unlocked/sleeping (WAITING_SIGNAL); continuing wait");
                            }
                            Ok(st) => {
                                warn!(
                                    state = st.state,
                                    signal_locked = st.signal_locked,
                                    last_error = st.last_error_code,
                                    frames = st.frames_encoded,
                                    "stream-capture produced no frames in non-sleep state; escalating to bounded recovery"
                                );
                                self.stop_child();
                                return Err(VideoError::Disconnected);
                            }
                            Err(e) => {
                                warn!(error = %e, "stream-capture failed liveness status check; triggering recovery");
                                self.stop_child();
                                return Err(VideoError::Disconnected);
                            }
                        }
                    }

                    Err(VideoError::Io(
                        "frame wait timeout (no HDMI frame yet)".into(),
                    ))
                }
                Err(e) => {
                    warn!(error = %e, "RV1106 data IPC read failed");
                    self.stop_child();
                    Err(VideoError::Disconnected)
                }
            }
        }

        fn recover(&mut self) -> Result<(), VideoError> {
            self.stop_child();

            if self.is_cancelled() {
                return Err(VideoError::Disconnected);
            }

            if self.consecutive_restarts >= self.config.max_restart_attempts {
                return Err(VideoError::HardwareUnavailable(format!(
                    "stream-capture exceeded max restart attempts ({}); refusing fallback to test video",
                    self.config.max_restart_attempts
                )));
            }

            let shift = self.consecutive_restarts.min(10);
            let backoff_ms = self
                .config
                .restart_base_backoff_ms
                .saturating_mul(1u64 << shift)
                .min(self.config.restart_max_backoff_ms);
            self.consecutive_restarts += 1;

            warn!(
                attempt = self.consecutive_restarts,
                max = self.config.max_restart_attempts,
                backoff_ms,
                "restarting RV1106 stream-capture after crash/disconnect"
            );

            // Interruptible backoff sleep so session stop/shutdown cancels immediately
            let deadline = Instant::now() + Duration::from_millis(backoff_ms);
            while Instant::now() < deadline {
                if self.is_cancelled() {
                    return Err(VideoError::Disconnected);
                }
                let step = deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(25));
                std::thread::sleep(step);
            }

            if self.is_cancelled() {
                return Err(VideoError::Disconnected);
            }
            self.spawn_and_start()
        }
    }
}

#[cfg(unix)]
pub use unix_impl::Rv1106VideoSource;

#[cfg(not(unix))]
mod non_unix_impl {
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    use media_core::{VideoConfig, VideoError, VideoFrame, VideoSource};

    use crate::Rv1106Config;

    /// Stub on non-Unix hosts (RV1106 capture requires Linux Unix Domain Sockets & V4L2/RKMPI).
    pub struct Rv1106VideoSource {
        _config: Rv1106Config,
    }

    impl Rv1106VideoSource {
        pub fn new(_config: Rv1106Config) -> Result<Self, VideoError> {
            Err(VideoError::HardwareUnavailable(
                "RV1106 backend requires Linux (Unix Domain Socket + V4L2 + RKMPI)".into(),
            ))
        }

        pub fn with_cancel_flag(self, _cancel: Arc<AtomicBool>) -> Self {
            self
        }
    }

    impl VideoSource for Rv1106VideoSource {
        fn name(&self) -> &'static str {
            "rv1106-capture-ipc"
        }

        fn configure(&mut self, _config: &VideoConfig) -> Result<(), VideoError> {
            Err(VideoError::HardwareUnavailable(
                "RV1106 backend requires Linux".into(),
            ))
        }

        fn next_frame(&mut self) -> Result<VideoFrame, VideoError> {
            Err(VideoError::HardwareUnavailable(
                "RV1106 backend requires Linux".into(),
            ))
        }
    }
}

#[cfg(not(unix))]
pub use non_unix_impl::Rv1106VideoSource;
