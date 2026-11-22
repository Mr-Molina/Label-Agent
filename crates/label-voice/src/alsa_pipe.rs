//! Headless ALSA pipe audio endpoint for `bluealsa` SCO capture and playback.

use std::io::ErrorKind;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;

use crate::error::VoiceError;

/// Default path to the ALSA capture binary.
pub const DEFAULT_ARECORD_BIN: &str = "/usr/bin/arecord";

/// Default path to the ALSA playback binary.
pub const DEFAULT_APLAY_BIN: &str = "/usr/bin/aplay";

/// Capture sample rate expected by the voice pipeline (`16 kHz`).
pub const CAPTURE_SAMPLE_RATE_HZ: u32 = 16_000;

/// Playback sample rate expected by the voice pipeline (`24 kHz`).
pub const PLAYBACK_SAMPLE_RATE_HZ: u32 = 24_000;

/// Bidirectional PCM audio endpoint for voice capture and TTS/earcon playback.
pub trait AudioEndpoint: Send {
    /// Ensures capture and playback streams are spawned and ready.
    ///
    /// # Errors
    /// Returns [`VoiceError::AudioCapture`] if spawning a stream fails.
    fn ensure_warm(&mut self) -> Result<(), VoiceError>;

    /// Reads signed 16-bit mono capture samples at `16 kHz` into `buf`.
    ///
    /// Returns the number of samples written (`0` on clean EOF).
    ///
    /// # Errors
    /// Returns [`VoiceError::AudioCapture`] on stream read or spawn errors.
    fn read_capture_chunk(&mut self, buf: &mut [i16]) -> Result<usize, VoiceError>;

    /// Writes signed 16-bit mono playback samples at `24 kHz`.
    ///
    /// # Errors
    /// Returns [`VoiceError::AudioCapture`] on stream write or spawn errors.
    fn write_playback_pcm(&mut self, samples_24k: &[i16]) -> Result<(), VoiceError>;

    /// Drops queued playback audio immediately by killing and restarting
    /// the playback child process.
    fn flush_playback(&mut self);

    /// Terminates both capture and playback child processes cleanly.
    fn release_idle(&mut self);
}

/// Headless ALSA pipe endpoint backed by `arecord` and `aplay` subprocesses.
#[non_exhaustive]
#[derive(Debug)]
pub struct AlsaPipeEndpoint {
    capture_device: String,
    playback_device: String,
    arecord_bin: PathBuf,
    aplay_bin: PathBuf,
    custom_arecord_args: Option<Vec<String>>,
    custom_aplay_args: Option<Vec<String>>,
    capture_child: Option<Child>,
    playback_child: Option<Child>,
}

impl AlsaPipeEndpoint {
    /// Creates a new [`AlsaPipeEndpoint`] targeting the given ALSA devices.
    ///
    /// # Errors
    /// Returns [`VoiceError::AudioCapture`] if either device name is empty.
    pub fn new(
        capture_device: impl Into<String>,
        playback_device: impl Into<String>,
    ) -> Result<Self, VoiceError> {
        let capture_device = capture_device.into();
        let playback_device = playback_device.into();
        if capture_device.trim().is_empty() || playback_device.trim().is_empty() {
            return Err(VoiceError::AudioCapture {
                message: "ALSA device string must not be empty".to_owned(),
            });
        }
        Ok(Self {
            capture_device,
            playback_device,
            arecord_bin: PathBuf::from(DEFAULT_ARECORD_BIN),
            aplay_bin: PathBuf::from(DEFAULT_APLAY_BIN),
            custom_arecord_args: None,
            custom_aplay_args: None,
            capture_child: None,
            playback_child: None,
        })
    }

    /// Overrides the `arecord` and `aplay` binary paths.
    #[must_use]
    pub fn with_binaries(
        mut self,
        arecord_bin: impl Into<PathBuf>,
        aplay_bin: impl Into<PathBuf>,
    ) -> Self {
        self.arecord_bin = arecord_bin.into();
        self.aplay_bin = aplay_bin.into();
        self
    }

    /// Overrides the CLI arguments passed to the capture and playback commands.
    #[must_use]
    pub fn with_custom_args(mut self, arecord_args: Vec<String>, aplay_args: Vec<String>) -> Self {
        self.custom_arecord_args = Some(arecord_args);
        self.custom_aplay_args = Some(aplay_args);
        self
    }

    /// Returns the configured capture ALSA device string.
    #[must_use]
    pub fn capture_device(&self) -> &str {
        &self.capture_device
    }

    /// Returns the configured playback ALSA device string.
    #[must_use]
    pub fn playback_device(&self) -> &str {
        &self.playback_device
    }

    /// Returns the configured `arecord` binary path.
    #[must_use]
    pub fn arecord_bin(&self) -> &Path {
        &self.arecord_bin
    }

    /// Returns the configured `aplay` binary path.
    #[must_use]
    pub fn aplay_bin(&self) -> &Path {
        &self.aplay_bin
    }

    /// Returns the active capture child PID, if spawned.
    #[must_use]
    pub fn capture_pid(&self) -> Option<u32> {
        self.capture_child.as_ref().map(Child::id)
    }

    /// Returns the active playback child PID, if spawned.
    #[must_use]
    pub fn playback_pid(&self) -> Option<u32> {
        self.playback_child.as_ref().map(Child::id)
    }

    /// Returns the exact CLI arguments used to spawn `arecord`.
    #[must_use]
    pub fn arecord_args(&self) -> Vec<String> {
        if let Some(custom) = &self.custom_arecord_args {
            return custom.clone();
        }
        build_alsa_args(&self.capture_device, CAPTURE_SAMPLE_RATE_HZ)
    }

    /// Returns the exact CLI arguments used to spawn `aplay`.
    #[must_use]
    pub fn aplay_args(&self) -> Vec<String> {
        if let Some(custom) = &self.custom_aplay_args {
            return custom.clone();
        }
        build_alsa_args(&self.playback_device, PLAYBACK_SAMPLE_RATE_HZ)
    }

    fn ensure_capture(&mut self) -> Result<(), VoiceError> {
        if child_exited(&mut self.capture_child) {
            reap_child(&mut self.capture_child);
        }
        if self.capture_child.is_none() {
            let args = self.arecord_args();
            let child = Command::new(&self.arecord_bin)
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|err| VoiceError::AudioCapture {
                    message: format!(
                        "failed to spawn capture '{}': {err}",
                        self.arecord_bin.display()
                    ),
                })?;
            self.capture_child = Some(child);
        }
        Ok(())
    }

    fn ensure_playback(&mut self) -> Result<(), VoiceError> {
        if child_exited(&mut self.playback_child) {
            reap_child(&mut self.playback_child);
        }
        if self.playback_child.is_none() {
            let args = self.aplay_args();
            let child = Command::new(&self.aplay_bin)
                .args(&args)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|err| VoiceError::AudioCapture {
                    message: format!(
                        "failed to spawn playback '{}': {err}",
                        self.aplay_bin.display()
                    ),
                })?;
            self.playback_child = Some(child);
        }
        Ok(())
    }
}

impl AudioEndpoint for AlsaPipeEndpoint {
    fn ensure_warm(&mut self) -> Result<(), VoiceError> {
        self.ensure_capture()?;
        if let Err(err) = self.ensure_playback() {
            reap_child(&mut self.capture_child);
            return Err(err);
        }
        Ok(())
    }

    fn read_capture_chunk(&mut self, buf: &mut [i16]) -> Result<usize, VoiceError> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.capture_child.is_none() {
            self.ensure_capture()?;
        }
        let byte_cap = buf.len() * 2;
        let mut raw = vec![0_u8; byte_cap];
        let mut total = 0_usize;

        let read_result = {
            let Some(child) = self.capture_child.as_mut() else {
                return Err(VoiceError::AudioCapture {
                    message: "capture child missing after spawn".to_owned(),
                });
            };
            let Some(stdout) = child.stdout.as_mut() else {
                return Err(VoiceError::AudioCapture {
                    message: "capture child stdout pipe unavailable".to_owned(),
                });
            };
            read_until_full_or_eof(stdout, &mut raw, &mut total)
        };

        if let Err(err) = read_result {
            reap_child(&mut self.capture_child);
            return Err(err);
        }
        if total < byte_cap {
            reap_child(&mut self.capture_child);
        }

        let samples = total / 2;
        for (dst, pair) in buf[..samples]
            .iter_mut()
            .zip(raw[..samples * 2].chunks_exact(2))
        {
            *dst = i16::from_le_bytes([pair[0], pair[1]]);
        }
        Ok(samples)
    }

    fn write_playback_pcm(&mut self, samples_24k: &[i16]) -> Result<(), VoiceError> {
        if samples_24k.is_empty() {
            return Ok(());
        }
        self.ensure_playback()?;
        let mut raw = Vec::with_capacity(samples_24k.len() * 2);
        for &sample in samples_24k {
            raw.extend_from_slice(&sample.to_le_bytes());
        }

        let write_result = {
            let Some(child) = self.playback_child.as_mut() else {
                return Err(VoiceError::AudioCapture {
                    message: "playback child missing after spawn".to_owned(),
                });
            };
            let Some(stdin) = child.stdin.as_mut() else {
                return Err(VoiceError::AudioCapture {
                    message: "playback child stdin pipe unavailable".to_owned(),
                });
            };
            stdin
                .write_all(&raw)
                .and_then(|()| stdin.flush())
                .map_err(|err| VoiceError::AudioCapture {
                    message: format!("playback pipe write failed: {err}"),
                })
        };

        if let Err(err) = write_result {
            reap_child(&mut self.playback_child);
            return Err(err);
        }
        Ok(())
    }

    fn flush_playback(&mut self) {
        if self.playback_child.is_some() {
            reap_child(&mut self.playback_child);
            let _ = self.ensure_playback();
        }
    }

    fn release_idle(&mut self) {
        reap_child(&mut self.capture_child);
        reap_child(&mut self.playback_child);
    }
}

impl Drop for AlsaPipeEndpoint {
    fn drop(&mut self) {
        self.release_idle();
    }
}

fn build_alsa_args(device: &str, rate_hz: u32) -> Vec<String> {
    vec![
        "-q".to_owned(),
        "-D".to_owned(),
        device.to_owned(),
        "-f".to_owned(),
        "S16_LE".to_owned(),
        "-r".to_owned(),
        rate_hz.to_string(),
        "-c".to_owned(),
        "1".to_owned(),
        "-t".to_owned(),
        "raw".to_owned(),
    ]
}

fn read_until_full_or_eof(
    reader: &mut dyn Read,
    raw: &mut [u8],
    total: &mut usize,
) -> Result<(), VoiceError> {
    while *total < raw.len() {
        match reader.read(&mut raw[*total..]) {
            Ok(0) => break,
            Ok(n) => *total += n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err(VoiceError::AudioCapture {
                    message: format!("capture pipe read failed: {err}"),
                });
            }
        }
    }
    Ok(())
}

fn child_exited(slot: &mut Option<Child>) -> bool {
    let Some(child) = slot.as_mut() else {
        return false;
    };
    matches!(child.try_wait(), Ok(Some(_)) | Err(_))
}

fn reap_child(slot: &mut Option<Child>) {
    if let Some(mut child) = slot.take() {
        drop(child.stdin.take());
        drop(child.stdout.take());
        drop(child.stderr.take());
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_args_match_bluealsa_spec() {
        let dev = "bluealsa:DEV=84:82:51:0D:10:0A,PROFILE=sco";
        let ep = AlsaPipeEndpoint::new(dev, dev).expect("valid device strings");
        assert_eq!(ep.arecord_bin(), Path::new("/usr/bin/arecord"));
        assert_eq!(ep.aplay_bin(), Path::new("/usr/bin/aplay"));
        assert_eq!(
            ep.arecord_args(),
            vec!["-q", "-D", dev, "-f", "S16_LE", "-r", "16000", "-c", "1", "-t", "raw",]
        );
        assert_eq!(
            ep.aplay_args(),
            vec!["-q", "-D", dev, "-f", "S16_LE", "-r", "24000", "-c", "1", "-t", "raw",]
        );
    }

    #[test]
    fn test_empty_device_rejected() {
        assert!(AlsaPipeEndpoint::new("", "default").is_err());
        assert!(AlsaPipeEndpoint::new("default", "   ").is_err());
    }

    #[test]
    fn test_mock_pipe_lifecycle_capture_playback_flush_and_release() {
        // Capture emits 16 zero bytes (8 i16 samples) via /bin/dd;
        // playback consumes via /bin/cat.
        let mut ep = AlsaPipeEndpoint::new("mock-cap", "mock-play")
            .expect("valid mock devices")
            .with_binaries("/bin/dd", "/bin/cat")
            .with_custom_args(
                vec![
                    "if=/dev/zero".to_owned(),
                    "bs=16".to_owned(),
                    "count=1".to_owned(),
                    "status=none".to_owned(),
                ],
                Vec::new(),
            );

        ep.ensure_warm().expect("mock children spawn");
        let cap_pid = ep.capture_pid().expect("capture pid active");
        let play_pid_1 = ep.playback_pid().expect("playback pid active");

        let mut buf = [1_i16; 8];
        let count = ep.read_capture_chunk(&mut buf).expect("capture read");
        assert_eq!(count, 8);
        assert_eq!(buf, [0_i16; 8]);

        ep.write_playback_pcm(&[100_i16, -200_i16, 300_i16])
            .expect("playback write");

        ep.flush_playback();
        let play_pid_2 = ep.playback_pid().expect("playback restarted");
        assert_ne!(play_pid_1, play_pid_2);
        assert_eq!(ep.capture_pid(), Some(cap_pid));

        ep.release_idle();
        assert_eq!(ep.capture_pid(), None);
        assert_eq!(ep.playback_pid(), None);
    }

    #[test]
    fn test_capture_eof_reaps_child_and_drop_is_clean() {
        let mut ep = AlsaPipeEndpoint::new("mock-cap", "mock-play")
            .expect("valid mock devices")
            .with_binaries("/bin/true", "/bin/cat")
            .with_custom_args(Vec::new(), Vec::new());

        let mut buf = [7_i16; 4];
        let count = ep.read_capture_chunk(&mut buf).expect("eof returns zero");
        assert_eq!(count, 0);
        assert_eq!(ep.capture_pid(), None);

        ep.ensure_warm().expect("respawns cleanly");
        assert!(ep.capture_pid().is_some());
        assert!(ep.playback_pid().is_some());
        drop(ep);
    }
}
