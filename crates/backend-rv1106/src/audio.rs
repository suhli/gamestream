//! Unix Domain Socket supervised RV1106 HDMI I2S ALSA -> Opus audio source.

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
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use media_core::{AudioConfig, AudioError, AudioFrame, AudioPayload, AudioSource};
    use tracing::{info, warn};

    use crate::ipc::{decode_audio_frame_message, StreamFrameReader};
    use crate::Rv1106Config;

    static AUDIO_INSTANCE_COUNTER: AtomicU64 = AtomicU64::new(1);

    struct AudioSockDir {
        path: PathBuf,
    }

    impl AudioSockDir {
        fn create_exclusive() -> Result<Self, AudioError> {
            let base = std::env::temp_dir();
            let pid = std::process::id();
            for _ in 0..32 {
                let seq = AUDIO_INSTANCE_COUNTER.fetch_add(1, Ordering::Relaxed);
                let mut hasher = RandomState::new().build_hasher();
                hasher.write_u64(seq);
                hasher.write_u32(pid);
                let rand_hex = hasher.finish();
                let path = base.join(format!("gs-rv1106-aud-{pid}-{seq}-{rand_hex:016x}"));
                let mut builder = fs::DirBuilder::new();
                builder.mode(0o700);
                match builder.create(&path) {
                    Ok(()) => return Ok(Self { path }),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => {
                        return Err(AudioError::Io(format!(
                            "failed to create audio socket dir {}: {e}",
                            path.display()
                        )))
                    }
                }
            }
            Err(AudioError::Io(
                "exhausted attempts to create exclusive audio socket directory".into(),
            ))
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for AudioSockDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    struct ActiveAudioChild {
        child: Child,
        stream: UnixStream,
        reader: StreamFrameReader,
        _sock_dir: AudioSockDir,
    }

    impl ActiveAudioChild {
        fn shutdown(mut self) {
            drop(self.stream);
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// Real RV1106 HDMI I2S ALSA -> Opus audio capture source.
    ///
    /// Supervises `stream-capture --audio-daemon` over a dedicated private Unix domain socket
    /// so HDMI audio capture runs on the native uClibc ALSA + `libopus` stack with zero
    /// coupling to the video pipeline.
    pub struct Rv1106AudioSource {
        config: Rv1106Config,
        active: Option<ActiveAudioChild>,
    }

    impl Rv1106AudioSource {
        pub fn new(config: Rv1106Config) -> Result<Self, AudioError> {
            let bin = Path::new(&config.capture_binary);
            if !bin.exists() {
                return Err(AudioError::Io(format!(
                    "RV1106 capture binary not found at `{}`",
                    config.capture_binary
                )));
            }
            Ok(Self {
                config,
                active: None,
            })
        }

        fn stop_child(&mut self) {
            if let Some(active) = self.active.take() {
                active.shutdown();
            }
        }
    }

    impl Drop for Rv1106AudioSource {
        fn drop(&mut self) {
            self.stop_child();
        }
    }

    impl AudioSource for Rv1106AudioSource {
        fn name(&self) -> &'static str {
            "rv1106-hdmi-audio"
        }

        fn configure(&mut self, config: &AudioConfig) -> Result<(), AudioError> {
            self.stop_child();

            let sock_dir = AudioSockDir::create_exclusive()?;
            let sock_path = sock_dir.path().join("audio.sock");
            let listener = UnixListener::bind(&sock_path)
                .map_err(|e| AudioError::Io(format!("bind audio socket: {e}")))?;
            listener
                .set_nonblocking(true)
                .map_err(|e| AudioError::Io(e.to_string()))?;

            let mut cmd = Command::new(&self.config.capture_binary);
            cmd.arg("--audio-daemon")
                .arg("--audio-dev")
                .arg(&self.config.hdmi_audio_device)
                .arg("--audio-sock")
                .arg(&sock_path)
                .arg("--audio-bitrate")
                .arg(config.bitrate_bps.clamp(32_000, 384_000).to_string())
                .arg("--audio-frame-ms")
                .arg(config.frame_duration_ms.clamp(5, 20).to_string())
                .stdin(Stdio::null())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit());

            let mut child = cmd
                .spawn()
                .map_err(|e| AudioError::Io(format!("spawn audio daemon failed: {e}")))?;

            let deadline = Instant::now() + Duration::from_millis(2_500);
            let stream = loop {
                match listener.accept() {
                    Ok((s, _)) => {
                        s.set_nonblocking(false)
                            .map_err(|e| AudioError::Io(e.to_string()))?;
                        s.set_read_timeout(Some(Duration::from_millis(30)))
                            .map_err(|e| AudioError::Io(e.to_string()))?;
                        break s;
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        if let Ok(Some(st)) = child.try_wait() {
                            return Err(AudioError::Io(format!(
                                "stream-capture --audio-daemon exited early ({st})"
                            )));
                        }
                        if Instant::now() >= deadline {
                            let _ = child.kill();
                            let _ = child.wait();
                            return Err(AudioError::Io(
                                "timed out waiting for stream-capture audio daemon".into(),
                            ));
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(AudioError::Io(format!("accept audio socket failed: {e}")));
                    }
                }
            };
            drop(listener);

            info!(
                binary = %self.config.capture_binary,
                audio_dev = %self.config.hdmi_audio_device,
                frame_ms = config.frame_duration_ms,
                bitrate_bps = config.bitrate_bps,
                "RV1106 HDMI ALSA->Opus audio daemon started"
            );

            self.active = Some(ActiveAudioChild {
                child,
                stream,
                reader: StreamFrameReader::new(4096),
                _sock_dir: sock_dir,
            });
            Ok(())
        }

        fn next_frame(&mut self) -> Result<AudioFrame, AudioError> {
            let active = self.active.as_mut().ok_or(AudioError::Unavailable)?;
            match active
                .reader
                .poll_next(&mut active.stream, Duration::from_millis(200))
            {
                Ok(Some((hdr, body))) => {
                    let (meta, opus) = decode_audio_frame_message(&hdr, body).map_err(|e| {
                        warn!(error = %e, "malformed audio frame over IPC");
                        AudioError::Io(e.to_string())
                    })?;
                    Ok(AudioFrame {
                        capture_pts_us: meta.pts_us,
                        samples_per_channel: meta.samples_per_ch,
                        payload: AudioPayload::Opus(opus),
                    })
                }
                Ok(None) => {
                    if let Ok(Some(st)) = active.child.try_wait() {
                        warn!(%st, "RV1106 audio daemon exited unexpectedly");
                        self.stop_child();
                        return Err(AudioError::Unavailable);
                    }
                    Err(AudioError::Io("audio read timeout".into()))
                }
                Err(e) => {
                    warn!(error = %e, "RV1106 audio IPC read failed");
                    self.stop_child();
                    Err(AudioError::Unavailable)
                }
            }
        }
    }
}

#[cfg(unix)]
pub use unix_impl::Rv1106AudioSource;

#[cfg(not(unix))]
mod non_unix_impl {
    use media_core::{AudioConfig, AudioError, AudioFrame, AudioSource};

    use crate::Rv1106Config;

    pub struct Rv1106AudioSource;

    impl Rv1106AudioSource {
        pub fn new(_config: Rv1106Config) -> Result<Self, AudioError> {
            Err(AudioError::Unavailable)
        }
    }

    impl AudioSource for Rv1106AudioSource {
        fn name(&self) -> &'static str {
            "rv1106-hdmi-audio"
        }

        fn configure(&mut self, _config: &AudioConfig) -> Result<(), AudioError> {
            Err(AudioError::Unavailable)
        }

        fn next_frame(&mut self) -> Result<AudioFrame, AudioError> {
            Err(AudioError::Unavailable)
        }
    }
}

#[cfg(not(unix))]
pub use non_unix_impl::Rv1106AudioSource;
