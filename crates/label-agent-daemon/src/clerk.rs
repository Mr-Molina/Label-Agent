//! Enence two-button Gemini 3.8 Live clerk coordinator state machine and
//! local `print_box_label` tool execution.

use std::fmt;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use label_core::BoxLabelSpec;
use label_core::LabelFormat;
use label_inventory::DestructiveToolPolicy;
use label_inventory::InventoryRepository;
use label_inventory::McpBridge;
use label_inventory::DEFAULT_INVENTORY_URL;
use label_print::PrintJob;
use label_print::PrintTransport;
use label_render::compile_bt320_tspl;
use label_render::SpoolManager;
use label_voice::apply_gain_s16le;
use label_voice::build_activity_end_json;
use label_voice::build_activity_start_json;
use label_voice::build_mode_context_json;
use label_voice::build_pcm_16k_json;
use label_voice::build_setup_json;
use label_voice::build_tool_response_json;
use label_voice::synthesize_earcon_pcm;
use label_voice::AudioEndpoint;
use label_voice::ClerkButtonMode;
use label_voice::EarconKind;
use label_voice::EnenceButtonEvent;
use label_voice::LiveServerEvent;
use label_voice::LiveSession;
use label_voice::LiveToolCall;
use label_voice::TungsteniteLiveSession;
use label_voice::VoiceError;
use label_voice::DEFAULT_GEMINI_LIVE_MODEL;
use label_voice::PLAYBACK_SAMPLE_RATE_HZ;
use serde_json::json;
use serde_json::Value;

const VOLUME_STEP: f32 = 0.15;
const GAIN_MIN: f32 = 0.2;
const GAIN_MAX: f32 = 1.5;
const DEFAULT_CAPTURE_CHUNK_SAMPLES: usize = 640;
const PRINT_BOX_LABEL_TOOL: &str = "print_box_label";

/// System instructions governing the Enence Snipe-IT voice clerk behavior.
pub(crate) const CLERK_SYSTEM_INSTRUCTIONS: &str = concat!(
    "You are the Label-Agent voice inventory and thermal label printing clerk. ",
    "Snipe-IT organizes physical storage using nested Locations down to each ",
    "ContainerBox (Building -> Floor -> Room -> Furniture -> SubDivision -> ",
    "BOX-code), with physical Assets checked out inside each Box location. ",
    "On Button A (LabelIntake), prioritize box intake and thermal printing; ",
    "if required Location or Asset Model fields are missing, ask ONE concise ",
    "spoken question at a time before mutating Snipe-IT. Call ",
    "print_box_label whenever printing or reprinting a box label. ",
    "On Button B (InventoryClerk), handle inventory lookups, audits, checkouts, ",
    "and box relocations via Snipe-IT tools; whenever a box's contents change, ",
    "offer to reprint its box label. Always confirm briefly before ambiguous ",
    "edits. Destructive delete_* actions are disabled. Keep spoken answers ",
    "concise and clear for narrowband Bluetooth speakerphone playback."
);

/// Resolves the Gemini API key from `GEMINI_API_KEY` or fallback `STT_API_KEY`.
///
/// # Errors
/// Returns a descriptive error without secret values if neither env var is set.
pub(crate) fn resolve_gemini_api_key() -> Result<String, String> {
    let gemini = std::env::var("GEMINI_API_KEY").ok();
    let stt = std::env::var("STT_API_KEY").ok();
    resolve_gemini_api_key_from(gemini.as_deref(), stt.as_deref())
}

/// Pure helper resolving the Gemini API key from optional raw string values.
///
/// # Errors
/// Returns an error if both optional values are missing or whitespace-only.
pub(crate) fn resolve_gemini_api_key_from(
    gemini_key: Option<&str>,
    stt_key: Option<&str>,
) -> Result<String, String> {
    if let Some(key) = gemini_key.map(str::trim).filter(|k| !k.is_empty()) {
        return Ok(key.to_owned());
    }
    if let Some(key) = stt_key.map(str::trim).filter(|k| !k.is_empty()) {
        return Ok(key.to_owned());
    }
    Err("Missing GEMINI_API_KEY (and fallback STT_API_KEY) for Gemini Live".to_owned())
}

/// Runtime status telemetry for the Enence clerk exposed on `GET /healthz`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct ClerkRuntimeStatus {
    enence_connected: bool,
    mcp_healthy: bool,
    live_session_warm: bool,
}

impl ClerkRuntimeStatus {
    /// Creates a new [`ClerkRuntimeStatus`] snapshot.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn new(
        enence_connected: bool,
        mcp_healthy: bool,
        live_session_warm: bool,
    ) -> Self {
        Self {
            enence_connected,
            mcp_healthy,
            live_session_warm,
        }
    }

    /// Returns whether the Enence Bluetooth RFCOMM stream is connected.
    #[must_use]
    pub(crate) const fn enence_connected(&self) -> bool {
        self.enence_connected
    }

    /// Returns whether the Snipe-IT MCP endpoint passed its latest health check.
    #[must_use]
    pub(crate) const fn mcp_healthy(&self) -> bool {
        self.mcp_healthy
    }

    /// Returns whether the Gemini Live session and audio endpoint are warm.
    #[must_use]
    pub(crate) const fn live_session_warm(&self) -> bool {
        self.live_session_warm
    }
}

/// Thread-safe handle sharing [`ClerkRuntimeStatus`] with the HTTP server.
#[derive(Debug, Clone, Default)]
pub(crate) struct SharedClerkStatus {
    inner: Arc<Mutex<ClerkRuntimeStatus>>,
}

impl SharedClerkStatus {
    /// Creates a new shared status wrapper initialized with `initial`.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn new(initial: ClerkRuntimeStatus) -> Self {
        Self {
            inner: Arc::new(Mutex::new(initial)),
        }
    }

    /// Executes a read-only closure against the current status snapshot.
    ///
    /// # Panics
    /// Panics if the internal mutex is poisoned.
    pub(crate) fn with_status<R>(&self, f: impl FnOnce(&ClerkRuntimeStatus) -> R) -> R {
        let guard = self
            .inner
            .lock()
            .expect("clerk status mutex is never poisoned");
        f(&guard)
    }

    /// Executes a mutable closure against the current status snapshot.
    ///
    /// # Panics
    /// Panics if the internal mutex is poisoned.
    pub(crate) fn with_mut_status<R>(&self, f: impl FnOnce(&mut ClerkRuntimeStatus) -> R) -> R {
        let mut guard = self
            .inner
            .lock()
            .expect("clerk status mutex is never poisoned");
        f(&mut guard)
    }

    /// Atomically replaces the status snapshot and returns the previous value.
    #[cfg(test)]
    pub(crate) fn replace_status(&self, next: ClerkRuntimeStatus) -> ClerkRuntimeStatus {
        self.with_mut_status(|curr| std::mem::replace(curr, next))
    }

    /// Updates only the Enence RFCOMM connectivity flag in the shared status.
    pub(crate) fn mark_enence_connected(&self, connected: bool) {
        self.with_mut_status(|curr| curr.enence_connected = connected);
    }

    /// Returns a copied [`ClerkRuntimeStatus`] snapshot.
    #[must_use]
    pub(crate) fn snapshot(&self) -> ClerkRuntimeStatus {
        self.with_status(|s| *s)
    }
}

/// Factory trait for opening Gemini Live WebSocket sessions on demand.
pub(crate) trait LiveSessionFactory {
    /// Concrete [`LiveSession`] produced by this factory.
    type Session: LiveSession;

    /// Opens a fresh Gemini Live session.
    ///
    /// # Errors
    /// Returns [`VoiceError`] if the connection handshake fails.
    fn connect(&mut self) -> Result<Self::Session, VoiceError>;
}

/// Production [`LiveSessionFactory`] backed by [`TungsteniteLiveSession`].
#[derive(Clone)]
pub(crate) struct TungsteniteLiveSessionFactory {
    api_key: Option<String>,
}

impl fmt::Debug for TungsteniteLiveSessionFactory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted = if self.api_key.is_some() {
            Some("[REDACTED]")
        } else {
            None
        };
        f.debug_struct("TungsteniteLiveSessionFactory")
            .field("api_key", &redacted)
            .finish()
    }
}

impl TungsteniteLiveSessionFactory {
    /// Creates a new WebSocket factory with an optional Gemini API key.
    #[must_use]
    pub(crate) fn new(api_key: Option<String>) -> Self {
        Self { api_key }
    }

    fn connect_with_env(
        &self,
        gemini_key: Option<&str>,
        stt_key: Option<&str>,
    ) -> Result<TungsteniteLiveSession, VoiceError> {
        let resolved = match self.api_key.as_deref() {
            Some(key) if !key.trim().is_empty() => key.to_owned(),
            _ => resolve_gemini_api_key_from(gemini_key, stt_key)
                .map_err(|message| VoiceError::AudioCapture { message })?,
        };
        TungsteniteLiveSession::connect(&resolved)
    }
}

impl LiveSessionFactory for TungsteniteLiveSessionFactory {
    type Session = TungsteniteLiveSession;

    fn connect(&mut self) -> Result<Self::Session, VoiceError> {
        let gemini = std::env::var("GEMINI_API_KEY").ok();
        let stt = std::env::var("STT_API_KEY").ok();
        self.connect_with_env(gemini.as_deref(), stt.as_deref())
    }
}

/// Runtime configuration for [`ClerkCoordinator`].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ClerkConfig {
    pub(crate) live_model: String,
    pub(crate) printer_queue: String,
    pub(crate) inventory_base_url: String,
    pub(crate) use_location_qr_url: bool,
    pub(crate) idle_timeout: Duration,
    pub(crate) short_tap_threshold: Duration,
    pub(crate) earcon_gain: f32,
    pub(crate) capture_chunk_samples: usize,
}

impl Default for ClerkConfig {
    fn default() -> Self {
        Self {
            live_model: DEFAULT_GEMINI_LIVE_MODEL.to_owned(),
            printer_queue: "BT320_Printer".to_owned(),
            inventory_base_url: DEFAULT_INVENTORY_URL.to_owned(),
            use_location_qr_url: true,
            idle_timeout: Duration::from_secs(180),
            short_tap_threshold: Duration::from_millis(250),
            earcon_gain: 1.0,
            capture_chunk_samples: DEFAULT_CAPTURE_CHUNK_SAMPLES,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveButton {
    ButtonA,
    ButtonB,
}

impl ActiveButton {
    const fn mode(self) -> ClerkButtonMode {
        match self {
            Self::ButtonA => ClerkButtonMode::LabelIntake,
            Self::ButtonB => ClerkButtonMode::InventoryClerk,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveButtonPress {
    button: ActiveButton,
    pressed_at: Instant,
    turn_started: bool,
}

/// Coordinates Enence button events, ALSA audio SCO, Gemini Live sessions,
/// Snipe-IT MCP tool routing, and local `print_box_label` printing.
pub(crate) struct ClerkCoordinator<
    A: AudioEndpoint,
    L: LiveSessionFactory,
    M: McpBridge,
    R: InventoryRepository,
    P: PrintTransport,
> {
    audio: A,
    live_factory: L,
    mcp: M,
    repo: R,
    spooler: SpoolManager,
    transport: P,
    config: ClerkConfig,
    status: SharedClerkStatus,
    session: Option<L::Session>,
    resume_handle: Option<String>,
    active_button: Option<ActiveButtonPress>,
    audio_warm: bool,
    mcp_healthy: bool,
    model_streaming_audio: bool,
    playback_active_until: Option<Instant>,
    last_activity_at: Option<Instant>,
}

impl<
        A: AudioEndpoint,
        L: LiveSessionFactory,
        M: McpBridge,
        R: InventoryRepository,
        P: PrintTransport,
    > ClerkCoordinator<A, L, M, R, P>
{
    /// Constructs a new [`ClerkCoordinator`].
    #[must_use]
    pub(crate) fn new(
        audio: A,
        live_factory: L,
        mcp: M,
        repo: R,
        spooler: SpoolManager,
        transport: P,
        config: ClerkConfig,
    ) -> Self {
        Self {
            audio,
            live_factory,
            mcp,
            repo,
            spooler,
            transport,
            config,
            status: SharedClerkStatus::default(),
            session: None,
            resume_handle: None,
            active_button: None,
            audio_warm: false,
            mcp_healthy: false,
            model_streaming_audio: false,
            playback_active_until: None,
            last_activity_at: None,
        }
    }

    /// Attaches a shared [`SharedClerkStatus`] instance for `/healthz` updates.
    #[must_use]
    pub(crate) fn with_status(mut self, status: SharedClerkStatus) -> Self {
        self.status = status;
        self
    }

    /// Returns `true` when an active Gemini Live session is currently open.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn is_session_warm(&self) -> bool {
        self.session.is_some()
    }

    /// Returns `true` when a speech turn is actively capturing microphone PCM.
    #[must_use]
    pub(crate) fn is_capturing(&self) -> bool {
        self.active_button.is_some_and(|press| press.turn_started)
    }

    /// Returns the active session resumption handle, if any.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn resume_handle(&self) -> Option<&str> {
        self.resume_handle.as_deref()
    }

    /// Returns `true` when model playback audio is currently active.
    #[must_use]
    pub(crate) fn is_playing(&self, now: Instant) -> bool {
        self.model_streaming_audio || self.playback_active_until.is_some_and(|until| now < until)
    }

    /// Updates MCP health status from `mcp.health_check()` and syncs `/healthz`.
    pub(crate) fn refresh_mcp_health(&mut self) {
        self.mcp_healthy = self.mcp.health_check();
        self.sync_status();
    }

    /// Handles Bluetooth RFCOMM link loss without leaving open button state.
    pub(crate) fn on_bluetooth_disconnected(&mut self, now: Instant) {
        if let Some(press) = self.active_button.take() {
            if press.turn_started {
                if let Some(sess) = self.session.as_mut() {
                    let _ = sess.send_json(&build_activity_end_json());
                }
            }
        }
        self.audio.release_idle();
        self.audio_warm = false;
        self.model_streaming_audio = false;
        self.playback_active_until = None;
        self.last_activity_at = Some(now);
        self.status.with_mut_status(|s| {
            s.enence_connected = false;
            s.mcp_healthy = self.mcp_healthy;
            s.live_session_warm = self.session.is_some();
        });
    }

    /// Handles a physical Enence button event at timestamp `now`.
    ///
    /// # Errors
    /// Returns a descriptive error string if warming audio, connecting Gemini
    /// Live, or transmitting frames fails.
    pub(crate) fn handle_button_event(
        &mut self,
        event: EnenceButtonEvent,
        now: Instant,
    ) -> Result<(), String> {
        match event {
            EnenceButtonEvent::ButtonADown => self.handle_button_down(ActiveButton::ButtonA, now),
            EnenceButtonEvent::ButtonBDown => self.handle_button_down(ActiveButton::ButtonB, now),
            EnenceButtonEvent::ButtonAUp => self.handle_button_up(ActiveButton::ButtonA, now),
            EnenceButtonEvent::ButtonBUp => self.handle_button_up(ActiveButton::ButtonB, now),
            EnenceButtonEvent::VolumeUp => self.adjust_volume(VOLUME_STEP, now),
            EnenceButtonEvent::VolumeDown => self.adjust_volume(-VOLUME_STEP, now),
            EnenceButtonEvent::Unknown(_) => Ok(()),
            _ => Ok(()),
        }
    }

    /// Advances capture streaming, live event polling, and idle timeout checks.
    ///
    /// # Errors
    /// Returns a descriptive error string if capture, WebSocket I/O, or tool
    /// execution fails.
    pub(crate) fn step(&mut self, poll_timeout: Duration, now: Instant) -> Result<(), String> {
        if let Some(press) = self.active_button {
            let held = now.saturating_duration_since(press.pressed_at);
            if !press.turn_started && held >= self.config.short_tap_threshold {
                self.active_button = None;
                self.begin_turn_for_press(press.button, press.pressed_at, now)?;
            }
            if self.is_capturing() {
                self.pump_capture_chunk(now)?;
            }
        }

        if self.session.is_some() {
            self.poll_live_session(poll_timeout, now)?;
        }

        self.check_idle_timeout(now);
        Ok(())
    }

    fn handle_button_down(&mut self, button: ActiveButton, now: Instant) -> Result<(), String> {
        if self.active_button.is_some() {
            return Ok(());
        }
        self.last_activity_at = Some(now);

        if self.is_playing(now) {
            self.audio.flush_playback();
            self.model_streaming_audio = false;
            self.playback_active_until = None;
            self.active_button = Some(ActiveButtonPress {
                button,
                pressed_at: now,
                turn_started: false,
            });
            return Ok(());
        }

        self.begin_turn_for_press(button, now, now)
    }

    fn begin_turn_for_press(
        &mut self,
        button: ActiveButton,
        pressed_at: Instant,
        now: Instant,
    ) -> Result<(), String> {
        if let Err(err) = self.ensure_audio_and_live_session(now) {
            self.play_error_tone_best_effort();
            return Err(err);
        }

        if let Err(err) = self.play_earcon(EarconKind::ReadyToSpeak) {
            self.play_error_tone_best_effort();
            return Err(err);
        }

        let mode_msg = build_mode_context_json(button.mode());
        let start_msg = build_activity_start_json();
        if let Some(sess) = self.session.as_mut() {
            if let Err(err) = sess
                .send_json(&mode_msg)
                .and_then(|()| sess.send_json(&start_msg))
            {
                self.drop_broken_session();
                self.play_error_tone_best_effort();
                return Err(err.to_string());
            }
        }

        self.active_button = Some(ActiveButtonPress {
            button,
            pressed_at,
            turn_started: true,
        });
        self.last_activity_at = Some(now);
        Ok(())
    }

    fn handle_button_up(&mut self, button: ActiveButton, now: Instant) -> Result<(), String> {
        let Some(press) = self.active_button else {
            return Ok(());
        };
        if press.button != button {
            return Ok(());
        }
        self.active_button = None;
        self.last_activity_at = Some(now);

        if !press.turn_started {
            return Ok(());
        }

        if let Some(sess) = self.session.as_mut() {
            if let Err(err) = sess.send_json(&build_activity_end_json()) {
                self.drop_broken_session();
                self.play_error_tone_best_effort();
                return Err(err.to_string());
            }
        }
        self.play_earcon(EarconKind::StopCapture)?;
        Ok(())
    }

    fn adjust_volume(&mut self, delta: f32, now: Instant) -> Result<(), String> {
        self.config.earcon_gain = (self.config.earcon_gain + delta).clamp(GAIN_MIN, GAIN_MAX);
        if self.audio_warm || self.session.is_some() {
            self.last_activity_at = Some(now);
            self.play_earcon(EarconKind::VolumeTick)?;
        }
        Ok(())
    }

    fn ensure_audio_and_live_session(&mut self, now: Instant) -> Result<(), String> {
        self.audio.ensure_warm().map_err(|e| e.to_string())?;
        self.audio_warm = true;

        if self.session.is_none() {
            let decls = self.collect_gemini_tool_declarations();
            let setup = build_setup_json(
                &self.config.live_model,
                CLERK_SYSTEM_INSTRUCTIONS,
                &decls,
                self.resume_handle.as_deref(),
            );
            let mut sess = self.live_factory.connect().map_err(|e| e.to_string())?;
            if let Err(err) = sess.send_json(&setup) {
                sess.close();
                return Err(err.to_string());
            }
            self.session = Some(sess);
            self.sync_status();
        }
        self.last_activity_at = Some(now);
        Ok(())
    }

    fn collect_gemini_tool_declarations(&mut self) -> Vec<Value> {
        let mcp_tools = match self
            .mcp
            .list_gemini_tools(DestructiveToolPolicy::ExcludeDeletes)
        {
            Ok(tools) => {
                self.mcp_healthy = true;
                tools
            }
            Err(err) => {
                eprintln!("label-agent warning: failed to list snipeit-mcp tools: {err}");
                self.mcp_healthy = false;
                Vec::new()
            }
        };
        self.sync_status();

        let mut decls = Vec::with_capacity(mcp_tools.len() + 1);
        for tool in mcp_tools {
            if tool.name() == PRINT_BOX_LABEL_TOOL || tool.name().starts_with("delete_") {
                continue;
            }
            decls.push(json!({
                "name": tool.name(),
                "description": tool.description(),
                "parameters": tool.gemini_parameters(),
            }));
        }
        decls.push(print_box_label_declaration());
        decls
    }

    fn pump_capture_chunk(&mut self, now: Instant) -> Result<(), String> {
        let cap = self.config.capture_chunk_samples.max(1);
        let mut buf = vec![0_i16; cap];
        let count = self
            .audio
            .read_capture_chunk(&mut buf)
            .map_err(|e| e.to_string())?;
        if count == 0 {
            return Ok(());
        }
        self.last_activity_at = Some(now);
        let msg = build_pcm_16k_json(&buf[..count]);
        if let Some(sess) = self.session.as_mut() {
            if let Err(err) = sess.send_json(&msg) {
                self.drop_broken_session();
                self.play_error_tone_best_effort();
                return Err(err.to_string());
            }
        }
        Ok(())
    }

    fn poll_live_session(&mut self, ws_poll_timeout: Duration, now: Instant) -> Result<(), String> {
        let mut first_err: Option<String> = None;
        for pass in 0..16 {
            let timeout = if pass == 0 {
                ws_poll_timeout
            } else {
                Duration::from_millis(1)
            };
            let events = {
                let Some(sess) = self.session.as_mut() else {
                    break;
                };
                match sess.try_recv_events(timeout) {
                    Ok(evts) => evts,
                    Err(err) => {
                        self.drop_broken_session();
                        self.play_error_tone_best_effort();
                        first_err.get_or_insert_with(|| err.to_string());
                        break;
                    }
                }
            };
            if events.is_empty() {
                break;
            }
            for event in events {
                if let Err(err) = self.handle_server_event(event, now) {
                    first_err.get_or_insert(err);
                }
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(())
    }

    fn handle_server_event(&mut self, event: LiveServerEvent, now: Instant) -> Result<(), String> {
        match event {
            LiveServerEvent::SetupComplete
            | LiveServerEvent::InputTranscript(_)
            | LiveServerEvent::OutputTranscript(_) => {
                self.last_activity_at = Some(now);
            }
            LiveServerEvent::AudioPcm24k(samples) => {
                if !samples.is_empty() {
                    if let Err(err) = self.audio.write_playback_pcm(&samples) {
                        self.model_streaming_audio = false;
                        self.playback_active_until = None;
                        return Err(err.to_string());
                    }
                    self.model_streaming_audio = true;
                    let chunk_dur = sample_duration(samples.len(), PLAYBACK_SAMPLE_RATE_HZ);
                    let base = self
                        .playback_active_until
                        .filter(|&end| end > now)
                        .unwrap_or(now);
                    self.playback_active_until = Some(base + chunk_dur);
                    self.last_activity_at = Some(now);
                }
            }
            LiveServerEvent::SessionResumptionHandle(handle) => {
                self.resume_handle = Some(handle);
                self.last_activity_at = Some(now);
            }
            LiveServerEvent::ToolCalls(calls) => {
                self.last_activity_at = Some(now);
                for call in calls {
                    let response_val = self.execute_tool_call(&call);
                    let reply = build_tool_response_json(call.id(), call.name(), &response_val);
                    if let Some(sess) = self.session.as_mut() {
                        if let Err(err) = sess.send_json(&reply) {
                            self.drop_broken_session();
                            self.play_error_tone_best_effort();
                            return Err(err.to_string());
                        }
                    }
                }
            }
            LiveServerEvent::Interrupted => {
                self.audio.flush_playback();
                self.model_streaming_audio = false;
                self.playback_active_until = None;
                self.last_activity_at = Some(now);
            }
            LiveServerEvent::TurnComplete => {
                self.model_streaming_audio = false;
                self.last_activity_at = Some(now);
            }
            LiveServerEvent::GoAway => {
                // Keep `resume_handle` so the next connection resumes cleanly.
                if let Some(mut sess) = self.session.take() {
                    sess.close();
                }
                self.model_streaming_audio = false;
                self.sync_status();
            }
            _ => {}
        }
        Ok(())
    }

    fn execute_tool_call(&mut self, call: &LiveToolCall) -> Value {
        if call.name() == PRINT_BOX_LABEL_TOOL {
            return self.execute_print_box_label(call.args());
        }
        if call.name().starts_with("delete_") {
            self.play_error_tone_best_effort();
            return json!({
                "ok": false,
                "error": "destructive delete_* tools are disabled by policy"
            });
        }
        match self.mcp.call_tool(call.name(), call.args()) {
            Ok(val) => {
                self.mcp_healthy = true;
                self.sync_status();
                if val.is_object() {
                    val
                } else {
                    json!({ "result": val })
                }
            }
            Err(err) => {
                self.mcp_healthy = self.mcp.health_check();
                self.sync_status();
                self.play_error_tone_best_effort();
                json!({
                    "ok": false,
                    "error": err.to_string()
                })
            }
        }
    }

    fn execute_print_box_label(&mut self, args: &Value) -> Value {
        match self.try_print_box_label(args) {
            Ok(val) => {
                let _ = self.play_earcon(EarconKind::PrintDispatched);
                val
            }
            Err(err) => {
                self.play_error_tone_best_effort();
                json!({
                    "ok": false,
                    "error": err
                })
            }
        }
    }

    fn try_print_box_label(&self, args: &Value) -> Result<Value, String> {
        let box_code = args
            .get("box_code")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "missing required 'box_code' string".to_owned())?;

        let copies = parse_print_copies(args.get("copies"))?;

        let loc = self
            .repo
            .find_location_by_code(box_code)
            .map_err(|e| format!("Location lookup error: {e}"))?;
        let lineage = self
            .repo
            .resolve_container_lineage(box_code)
            .map_err(|e| format!("Location resolution error: {e}"))?;
        let assets = self
            .repo
            .list_assets_in_location(loc.id())
            .map_err(|e| format!("Asset lookup error: {e}"))?;

        let mut items = Vec::with_capacity(assets.len());
        for asset in &assets {
            items.push(asset.name().to_owned());
        }

        let breadcrumb = lineage.breadcrumb();
        let mut spec = BoxLabelSpec::new(
            box_code,
            &self.config.inventory_base_url,
            "box",
            lineage,
            items,
        )
        .map_err(|e| format!("Label specification error: {e}"))?;
        if self.config.use_location_qr_url {
            spec = spec.with_location_id(loc.id());
        }

        let tspl_bytes =
            compile_bt320_tspl(&spec).map_err(|e| format!("TSPL2 rendering failed: {e}"))?;
        let artifact_path = self
            .spooler
            .write_artifact(box_code, "tspl", &tspl_bytes)
            .map_err(|e| format!("Spool artifact error: {e}"))?;
        let job = PrintJob::new(
            &self.config.printer_queue,
            artifact_path,
            LabelFormat::Bt320Tspl,
            copies,
        )
        .map_err(|e| format!("Print job creation error: {e}"))?;
        let receipt = self
            .transport
            .dispatch(&job)
            .map_err(|e| format!("Print dispatch error: {e}"))?;

        Ok(json!({
            "ok": true,
            "box_code": box_code,
            "location_id": loc.id(),
            "breadcrumb": breadcrumb,
            "item_count": assets.len(),
            "copies": copies,
            "job_id": receipt.job_id(),
            "queue": receipt.queue_name(),
        }))
    }

    /// Checks idle timeout and releases warm audio and Live session if elapsed.
    pub(crate) fn check_idle_timeout(&mut self, now: Instant) {
        if self.active_button.is_some() || self.is_playing(now) {
            return;
        }
        let Some(last) = self.last_activity_at else {
            return;
        };
        if now.saturating_duration_since(last) >= self.config.idle_timeout {
            self.release_idle();
        }
    }

    fn release_idle(&mut self) {
        self.audio.release_idle();
        self.audio_warm = false;
        if let Some(mut sess) = self.session.take() {
            sess.close();
        }
        self.resume_handle = None;
        self.model_streaming_audio = false;
        self.playback_active_until = None;
        self.last_activity_at = None;
        self.sync_status();
    }

    fn drop_broken_session(&mut self) {
        if let Some(mut sess) = self.session.take() {
            sess.close();
        }
        self.model_streaming_audio = false;
        self.sync_status();
    }

    fn play_earcon(&mut self, kind: EarconKind) -> Result<(), String> {
        let mut pcm = synthesize_earcon_pcm(kind, PLAYBACK_SAMPLE_RATE_HZ);
        apply_gain_s16le(&mut pcm, self.config.earcon_gain);
        self.audio
            .write_playback_pcm(&pcm)
            .map_err(|e| e.to_string())
    }

    fn play_error_tone_best_effort(&mut self) {
        let _ = self.play_earcon(EarconKind::ErrorTone);
    }

    fn sync_status(&self) {
        let warm = self.session.is_some();
        let mcp = self.mcp_healthy;
        self.status.with_mut_status(|s| {
            s.mcp_healthy = mcp;
            s.live_session_warm = warm;
        });
    }
}

fn parse_print_copies(val: Option<&Value>) -> Result<u8, String> {
    match val {
        None | Some(Value::Null) => Ok(1),
        Some(num) => {
            if let Some(raw) = num.as_u64() {
                return u8::try_from(raw)
                    .ok()
                    .filter(|&n| n >= 1)
                    .ok_or_else(|| "'copies' must be between 1 and 255".to_owned());
            }
            if let Some(f) = num.as_f64() {
                if f.is_finite() && f.fract() == 0.0 && (1.0..=20.0).contains(&f) {
                    if let Some(n) = (1_u8..=20_u8).find(|&c| f64::from(c) == f) {
                        return Ok(n);
                    }
                }
            }
            Err("'copies' must be an integer between 1 and 255".to_owned())
        }
    }
}

fn sample_duration(sample_count: usize, sample_rate_hz: u32) -> Duration {
    if sample_count == 0 || sample_rate_hz == 0 {
        return Duration::ZERO;
    }
    let nanos = ((sample_count as u128) * 1_000_000_000) / u128::from(sample_rate_hz);
    let bounded = u64::try_from(nanos).unwrap_or(u64::MAX);
    Duration::from_nanos(bounded)
}

fn print_box_label_declaration() -> Value {
    json!({
        "name": PRINT_BOX_LABEL_TOOL,
        "description": concat!(
            "Compiles a 59x102mm BT320 TSPL2 box label from live Snipe-IT ",
            "box lineage and contents, and dispatches it to the printer."
        ),
        "parameters": {
            "type": "OBJECT",
            "properties": {
                "box_code": {
                    "type": "STRING",
                    "description": "Exact container box location code (e.g. BOX-042)."
                },
                "copies": {
                    "type": "INTEGER",
                    "description": "Number of copies to print (1..=255, defaults to 1)."
                }
            },
            "required": ["box_code"]
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::DemoInventoryRepository;
    use label_inventory::InventoryError;
    use label_inventory::McpToolDeclaration;
    use label_print::DryRunTransport;
    use std::collections::VecDeque;

    struct MockAudioEndpoint {
        warm_calls: usize,
        release_calls: usize,
        flush_calls: usize,
        fail_warm: bool,
        fail_playback_write: bool,
        capture_chunks: VecDeque<Vec<i16>>,
        playback_writes: Vec<Vec<i16>>,
    }

    impl MockAudioEndpoint {
        fn new() -> Self {
            Self {
                warm_calls: 0,
                release_calls: 0,
                flush_calls: 0,
                fail_warm: false,
                fail_playback_write: false,
                capture_chunks: VecDeque::new(),
                playback_writes: Vec::new(),
            }
        }
    }

    impl AudioEndpoint for MockAudioEndpoint {
        fn ensure_warm(&mut self) -> Result<(), VoiceError> {
            self.warm_calls += 1;
            if self.fail_warm {
                return Err(VoiceError::AudioCapture {
                    message: "simulated audio warm failure".to_owned(),
                });
            }
            Ok(())
        }

        fn read_capture_chunk(&mut self, buf: &mut [i16]) -> Result<usize, VoiceError> {
            let Some(chunk) = self.capture_chunks.pop_front() else {
                return Ok(0);
            };
            let count = chunk.len().min(buf.len());
            buf[..count].copy_from_slice(&chunk[..count]);
            Ok(count)
        }

        fn write_playback_pcm(&mut self, samples_24k: &[i16]) -> Result<(), VoiceError> {
            if self.fail_playback_write {
                return Err(VoiceError::AudioCapture {
                    message: "simulated playback write failure".to_owned(),
                });
            }
            self.playback_writes.push(samples_24k.to_vec());
            Ok(())
        }

        fn flush_playback(&mut self) {
            self.flush_calls += 1;
        }

        fn release_idle(&mut self) {
            self.release_calls += 1;
        }
    }

    #[derive(Clone, Default)]
    struct MockSessionStats {
        sent_messages: Vec<Value>,
        close_calls: usize,
        connect_calls: usize,
    }

    struct MockLiveSession {
        stats: Arc<Mutex<MockSessionStats>>,
        scripted_batches: Arc<Mutex<VecDeque<Vec<LiveServerEvent>>>>,
    }

    impl LiveSession for MockLiveSession {
        fn send_json(&mut self, msg: &Value) -> Result<(), VoiceError> {
            let mut guard = self.stats.lock().expect("mock stats mutex");
            guard.sent_messages.push(msg.clone());
            Ok(())
        }

        fn try_recv_events(
            &mut self,
            _timeout: Duration,
        ) -> Result<Vec<LiveServerEvent>, VoiceError> {
            let mut guard = self.scripted_batches.lock().expect("mock batches mutex");
            Ok(guard.pop_front().unwrap_or_default())
        }

        fn close(&mut self) {
            let mut guard = self.stats.lock().expect("mock stats mutex");
            guard.close_calls += 1;
        }
    }

    struct MockLiveSessionFactory {
        stats: Arc<Mutex<MockSessionStats>>,
        scripted_batches: Arc<Mutex<VecDeque<Vec<LiveServerEvent>>>>,
    }

    impl MockLiveSessionFactory {
        fn new() -> Self {
            Self {
                stats: Arc::new(Mutex::new(MockSessionStats::default())),
                scripted_batches: Arc::new(Mutex::new(VecDeque::new())),
            }
        }

        fn push_events(&self, events: Vec<LiveServerEvent>) {
            let mut guard = self.scripted_batches.lock().expect("mock batches mutex");
            guard.push_back(events);
        }

        fn snapshot(&self) -> MockSessionStats {
            self.stats.lock().expect("mock stats mutex").clone()
        }
    }

    impl LiveSessionFactory for MockLiveSessionFactory {
        type Session = MockLiveSession;

        fn connect(&mut self) -> Result<Self::Session, VoiceError> {
            let mut guard = self.stats.lock().expect("mock stats mutex");
            guard.connect_calls += 1;
            Ok(MockLiveSession {
                stats: Arc::clone(&self.stats),
                scripted_batches: Arc::clone(&self.scripted_batches),
            })
        }
    }

    struct MockMcpBridge {
        tools: Vec<McpToolDeclaration>,
        calls: Mutex<Vec<(String, Value)>>,
        healthy: bool,
        bypass_delete_filter: bool,
        fail_list_tools: bool,
    }

    impl MockMcpBridge {
        fn new() -> Self {
            Self {
                tools: vec![
                    McpToolDeclaration::new(
                        "search_assets",
                        "Searches Snipe-IT assets",
                        json!({
                            "type": "OBJECT",
                            "properties": {
                                "query": { "type": "STRING" }
                            }
                        }),
                    ),
                    McpToolDeclaration::new(
                        "delete_asset",
                        "Deletes an asset",
                        json!({ "type": "OBJECT", "properties": {} }),
                    ),
                ],
                calls: Mutex::new(Vec::new()),
                healthy: true,
                bypass_delete_filter: false,
                fail_list_tools: false,
            }
        }

        fn recorded_calls(&self) -> Vec<(String, Value)> {
            self.calls.lock().expect("mock mcp mutex").clone()
        }
    }

    impl McpBridge for MockMcpBridge {
        fn list_gemini_tools(
            &self,
            policy: DestructiveToolPolicy,
        ) -> Result<Vec<McpToolDeclaration>, InventoryError> {
            if self.fail_list_tools {
                return Err(InventoryError::HttpTransport {
                    message: "simulated tools/list failure".to_owned(),
                });
            }
            let mut out = Vec::new();
            for tool in &self.tools {
                if !self.bypass_delete_filter
                    && policy == DestructiveToolPolicy::ExcludeDeletes
                    && tool.name().starts_with("delete_")
                {
                    continue;
                }
                out.push(tool.clone());
            }
            Ok(out)
        }

        fn call_tool(&self, name: &str, arguments: &Value) -> Result<Value, InventoryError> {
            self.calls
                .lock()
                .expect("mock mcp mutex")
                .push((name.to_owned(), arguments.clone()));
            Ok(json!({
                "content": [{ "type": "text", "text": "Found BOX-042 with 3 assets." }]
            }))
        }

        fn health_check(&self) -> bool {
            self.healthy
        }
    }

    #[test]
    fn test_button_a_cold_wake_opens_audio_and_live_ws_plays_ready_earcon_and_prints_label() {
        let spool_dir = std::env::temp_dir().join("label_agent_task6_test_btn_a");
        let _ = std::fs::remove_dir_all(&spool_dir);

        let mut audio = MockAudioEndpoint::new();
        audio.capture_chunks.push_back(vec![500_i16; 320]);

        let factory = MockLiveSessionFactory::new();
        factory.push_events(vec![LiveServerEvent::SetupComplete]);

        let mcp = MockMcpBridge::new();
        let repo = DemoInventoryRepository::new();
        let spooler = SpoolManager::new(spool_dir.clone());
        let transport = DryRunTransport::new();

        let mut coord = ClerkCoordinator::new(
            audio,
            factory,
            mcp,
            repo,
            spooler,
            transport,
            ClerkConfig::default(),
        );
        let t0 = Instant::now();

        coord
            .handle_button_event(EnenceButtonEvent::ButtonADown, t0)
            .expect("ButtonADown cold wake succeeds");
        assert!(coord.is_session_warm());
        coord
            .step(Duration::from_millis(1), t0 + Duration::from_millis(20))
            .expect("capture PCM chunk streams");

        coord
            .handle_button_event(
                EnenceButtonEvent::ButtonAUp,
                t0 + Duration::from_millis(300),
            )
            .expect("ButtonAUp sends activityEnd");

        coord.live_factory.push_events(vec![
            LiveServerEvent::ToolCalls(vec![LiveToolCall::new(
                "call-1",
                "print_box_label",
                json!({ "box_code": "BOX-042", "copies": 1 }),
            )]),
            LiveServerEvent::SessionResumptionHandle("resume-handle-1".to_owned()),
        ]);
        coord
            .step(Duration::from_millis(1), t0 + Duration::from_millis(320))
            .expect("tool call executes");

        let reply_pcm = vec![1200_i16; 480];
        coord.live_factory.push_events(vec![
            LiveServerEvent::AudioPcm24k(reply_pcm.clone()),
            LiveServerEvent::TurnComplete,
        ]);
        coord
            .step(Duration::from_millis(1), t0 + Duration::from_millis(340))
            .expect("reply audio streams");

        let stats = coord.live_factory.snapshot();
        assert_eq!(stats.connect_calls, 1);
        assert_eq!(coord.audio.warm_calls, 1);
        let ready_earcon = synthesize_earcon_pcm(EarconKind::ReadyToSpeak, PLAYBACK_SAMPLE_RATE_HZ);
        assert_eq!(
            coord.audio.playback_writes.first(),
            Some(&ready_earcon),
            "first playback write must be ReadyToSpeak earcon"
        );
        assert_eq!(
            coord.audio.playback_writes.last(),
            Some(&reply_pcm),
            "reply 24 kHz audio must stream through AudioEndpoint"
        );

        let sent_json: Vec<String> = stats.sent_messages.iter().map(Value::to_string).collect();
        assert!(sent_json[0].contains("\"setup\""));
        assert!(sent_json[0].contains("print_box_label"));
        assert!(!sent_json[0].contains("delete_asset"));
        assert!(sent_json.iter().any(|s| s.contains("LabelIntake")));
        assert!(sent_json.iter().any(|s| s.contains("activityStart")));
        assert!(sent_json.iter().any(|s| s.contains("audio/pcm;rate=16000")));
        assert!(sent_json.iter().any(|s| s.contains("activityEnd")));
        assert!(sent_json.iter().any(|s| s.contains("toolResponse")));
        assert!(sent_json.iter().any(|s| s.contains("BOX-042")));

        coord.transport.with_jobs(|jobs| {
            assert_eq!(jobs.len(), 1);
            assert_eq!(jobs[0].copies(), 1);
            let tspl_bytes =
                std::fs::read(jobs[0].artifact_path()).expect("spooled TSPL artifact readable");
            let tspl_text = String::from_utf8_lossy(&tspl_bytes);
            assert!(
                tspl_text.contains("/locations/6"),
                "expected QR URL containing /locations/6 in TSPL2 payload, got: {tspl_text}"
            );
        });
        let _ = std::fs::remove_dir_all(&spool_dir);
    }

    #[test]
    fn test_button_b_routes_snipeit_mcp_tool_call_and_reuses_warm_session() {
        let spool_dir = std::env::temp_dir().join("label_agent_task6_test_btn_b");
        let _ = std::fs::remove_dir_all(&spool_dir);

        let audio = MockAudioEndpoint::new();
        let factory = MockLiveSessionFactory::new();
        let mcp = MockMcpBridge::new();
        let repo = DemoInventoryRepository::new();
        let spooler = SpoolManager::new(spool_dir.clone());
        let transport = DryRunTransport::new();

        let mut coord = ClerkCoordinator::new(
            audio,
            factory,
            mcp,
            repo,
            spooler,
            transport,
            ClerkConfig::default(),
        );
        let t0 = Instant::now();

        coord
            .handle_button_event(EnenceButtonEvent::ButtonADown, t0)
            .expect("initial warm via A");
        coord
            .handle_button_event(
                EnenceButtonEvent::ButtonAUp,
                t0 + Duration::from_millis(300),
            )
            .expect("release A");

        let t1 = t0 + Duration::from_secs(30);
        coord
            .handle_button_event(EnenceButtonEvent::ButtonBDown, t1)
            .expect("ButtonBDown within 180s reuses warm session");
        coord
            .handle_button_event(
                EnenceButtonEvent::ButtonBUp,
                t1 + Duration::from_millis(300),
            )
            .expect("ButtonBUp sends activityEnd");

        coord
            .live_factory
            .push_events(vec![LiveServerEvent::ToolCalls(vec![LiveToolCall::new(
                "call-2",
                "search_assets",
                json!({ "query": "BOX-042" }),
            )])]);
        coord
            .step(Duration::from_millis(1), t1 + Duration::from_millis(320))
            .expect("MCP tool call routes cleanly");

        let stats = coord.live_factory.snapshot();
        assert_eq!(
            stats.connect_calls, 1,
            "warm session must be reused with 0 reconnects"
        );
        let sent_json: Vec<String> = stats.sent_messages.iter().map(Value::to_string).collect();
        assert!(sent_json.iter().any(|s| s.contains("InventoryClerk")));
        assert!(sent_json.iter().any(|s| s.contains("toolResponse")));
        assert!(sent_json.iter().any(|s| s.contains("Found BOX-042")));

        let mcp_calls = coord.mcp.recorded_calls();
        assert_eq!(mcp_calls.len(), 1);
        assert_eq!(mcp_calls[0].0, "search_assets");
        let _ = std::fs::remove_dir_all(&spool_dir);
    }

    #[test]
    fn test_short_tap_during_playback_flushes_audio_without_sending_turn() {
        let spool_dir = std::env::temp_dir().join("label_agent_task6_test_barge_in");
        let _ = std::fs::remove_dir_all(&spool_dir);

        let audio = MockAudioEndpoint::new();
        let factory = MockLiveSessionFactory::new();
        let mcp = MockMcpBridge::new();
        let repo = DemoInventoryRepository::new();
        let spooler = SpoolManager::new(spool_dir.clone());
        let transport = DryRunTransport::new();

        let mut coord = ClerkCoordinator::new(
            audio,
            factory,
            mcp,
            repo,
            spooler,
            transport,
            ClerkConfig::default(),
        );
        let t0 = Instant::now();

        coord
            .handle_button_event(EnenceButtonEvent::ButtonADown, t0)
            .expect("initial wake");
        coord
            .handle_button_event(
                EnenceButtonEvent::ButtonAUp,
                t0 + Duration::from_millis(300),
            )
            .expect("initial release");

        let before_end_count = coord
            .live_factory
            .snapshot()
            .sent_messages
            .iter()
            .filter(|m| m.to_string().contains("activityEnd"))
            .count();

        coord
            .live_factory
            .push_events(vec![LiveServerEvent::AudioPcm24k(vec![100_i16; 24_000])]);
        coord
            .step(Duration::from_millis(1), t0 + Duration::from_millis(310))
            .expect("stream playback chunk");
        assert!(coord.is_playing(t0 + Duration::from_millis(320)));

        let t_tap = t0 + Duration::from_millis(350);
        coord
            .handle_button_event(EnenceButtonEvent::ButtonADown, t_tap)
            .expect("short tap down");
        coord
            .handle_button_event(
                EnenceButtonEvent::ButtonAUp,
                t_tap + Duration::from_millis(100),
            )
            .expect("short tap up");

        assert_eq!(coord.audio.flush_calls, 1);
        assert!(!coord.is_playing(t_tap + Duration::from_millis(100)));
        let after_end_count = coord
            .live_factory
            .snapshot()
            .sent_messages
            .iter()
            .filter(|m| m.to_string().contains("activityEnd"))
            .count();
        assert_eq!(
            after_end_count, before_end_count,
            "short tap during playback must send 0 new activityEnd turns"
        );
        let _ = std::fs::remove_dir_all(&spool_dir);
    }

    #[test]
    fn test_idle_timeout_180s_releases_audio_sco_and_closes_live_ws() {
        let spool_dir = std::env::temp_dir().join("label_agent_task6_test_idle");
        let _ = std::fs::remove_dir_all(&spool_dir);

        let audio = MockAudioEndpoint::new();
        let factory = MockLiveSessionFactory::new();
        let mcp = MockMcpBridge::new();
        let repo = DemoInventoryRepository::new();
        let spooler = SpoolManager::new(spool_dir.clone());
        let transport = DryRunTransport::new();
        let shared = SharedClerkStatus::default();

        let mut coord = ClerkCoordinator::new(
            audio,
            factory,
            mcp,
            repo,
            spooler,
            transport,
            ClerkConfig::default(),
        )
        .with_status(shared.clone());
        let prev = shared.replace_status(ClerkRuntimeStatus::default());
        assert_eq!(prev, ClerkRuntimeStatus::default());
        let t0 = Instant::now();

        coord
            .handle_button_event(EnenceButtonEvent::ButtonADown, t0)
            .expect("wake");
        assert!(shared.snapshot().live_session_warm());
        coord
            .handle_button_event(
                EnenceButtonEvent::ButtonAUp,
                t0 + Duration::from_millis(300),
            )
            .expect("release");

        coord
            .live_factory
            .push_events(vec![LiveServerEvent::SessionResumptionHandle(
                "tok-idle-test".to_owned(),
            )]);
        coord
            .step(Duration::from_millis(1), t0 + Duration::from_millis(320))
            .expect("record resumption handle");
        assert_eq!(coord.resume_handle(), Some("tok-idle-test"));

        coord
            .step(Duration::from_millis(1), t0 + Duration::from_secs(181))
            .expect("idle timeout tick");

        assert!(!coord.is_session_warm());
        assert!(!shared.snapshot().live_session_warm());
        assert_eq!(coord.resume_handle(), None);
        assert_eq!(coord.audio.release_calls, 1);
        assert_eq!(coord.live_factory.snapshot().close_calls, 1);
        let _ = std::fs::remove_dir_all(&spool_dir);
    }

    #[test]
    fn test_resolve_gemini_api_key_prefers_gemini_over_stt_fallback() {
        assert_eq!(
            resolve_gemini_api_key_from(Some("gem-key"), Some("stt-key")).expect("gem key"),
            "gem-key"
        );
        assert_eq!(
            resolve_gemini_api_key_from(Some("   "), Some("stt-key")).expect("stt fallback"),
            "stt-key"
        );
        assert_eq!(
            resolve_gemini_api_key_from(None, Some("stt-key")).expect("stt fallback"),
            "stt-key"
        );
        assert!(resolve_gemini_api_key_from(None, Some(" ")).is_err());
    }

    #[test]
    fn test_destructive_delete_tool_blocked_and_goaway_keeps_resume_handle() {
        let spool_dir = std::env::temp_dir().join("label_agent_task6_test_goaway");
        let _ = std::fs::remove_dir_all(&spool_dir);

        let audio = MockAudioEndpoint::new();
        let factory = MockLiveSessionFactory::new();
        let mcp = MockMcpBridge::new();
        let repo = DemoInventoryRepository::new();
        let spooler = SpoolManager::new(spool_dir.clone());
        let transport = DryRunTransport::new();

        let mut coord = ClerkCoordinator::new(
            audio,
            factory,
            mcp,
            repo,
            spooler,
            transport,
            ClerkConfig::default(),
        );
        let t0 = Instant::now();

        coord
            .handle_button_event(EnenceButtonEvent::ButtonBDown, t0)
            .expect("wake");
        coord.live_factory.push_events(vec![
            LiveServerEvent::SessionResumptionHandle("tok-goaway".to_owned()),
            LiveServerEvent::ToolCalls(vec![LiveToolCall::new(
                "call-del",
                "delete_asset",
                json!({ "id": 99 }),
            )]),
            LiveServerEvent::GoAway,
        ]);
        coord
            .step(Duration::from_millis(1), t0 + Duration::from_millis(50))
            .expect("process goAway and blocked delete");

        assert!(coord.mcp.recorded_calls().is_empty());
        assert!(!coord.is_session_warm());
        assert_eq!(coord.resume_handle(), Some("tok-goaway"));

        let stats = coord.live_factory.snapshot();
        assert!(stats
            .sent_messages
            .iter()
            .any(|m| m.to_string().contains("disabled by policy")));
        let _ = std::fs::remove_dir_all(&spool_dir);
    }

    #[test]
    fn test_short_tap_while_idle_sends_activity_start_and_end_vs_playback_barge_in() {
        let spool_dir = std::env::temp_dir().join("label_agent_task6_test_short_tap_idle");
        let _ = std::fs::remove_dir_all(&spool_dir);

        let mut mcp = MockMcpBridge::new();
        mcp.bypass_delete_filter = true;
        let mut coord = ClerkCoordinator::new(
            MockAudioEndpoint::new(),
            MockLiveSessionFactory::new(),
            mcp,
            DemoInventoryRepository::new(),
            SpoolManager::new(spool_dir.clone()),
            DryRunTransport::new(),
            ClerkConfig::default(),
        );
        let t0 = Instant::now();

        coord
            .handle_button_event(EnenceButtonEvent::ButtonADown, t0)
            .expect("idle short tap down");
        assert!(coord.is_capturing());
        coord
            .handle_button_event(
                EnenceButtonEvent::ButtonAUp,
                t0 + Duration::from_millis(100),
            )
            .expect("idle short tap up must close turn");
        assert!(!coord.is_capturing());
        assert_eq!(coord.audio.flush_calls, 0);

        let after_idle_tap = coord.live_factory.snapshot();
        assert!(!after_idle_tap.sent_messages[0]
            .to_string()
            .contains("delete_asset"));
        let start_count_1 = after_idle_tap
            .sent_messages
            .iter()
            .filter(|m| m.to_string().contains("activityStart"))
            .count();
        let end_count_1 = after_idle_tap
            .sent_messages
            .iter()
            .filter(|m| m.to_string().contains("activityEnd"))
            .count();
        assert_eq!(start_count_1, 1, "idle tap must send activityStart");
        assert_eq!(end_count_1, 1, "idle tap must send activityEnd");

        let stop_earcon = synthesize_earcon_pcm(EarconKind::StopCapture, PLAYBACK_SAMPLE_RATE_HZ);
        assert_eq!(coord.audio.playback_writes.last(), Some(&stop_earcon));

        coord
            .live_factory
            .push_events(vec![LiveServerEvent::AudioPcm24k(vec![100_i16; 24_000])]);
        coord
            .step(Duration::from_millis(1), t0 + Duration::from_millis(120))
            .expect("playback starts");
        let t_tap = t0 + Duration::from_millis(150);
        assert!(coord.is_playing(t_tap));

        let playback_writes_before = coord.audio.playback_writes.len();
        coord
            .handle_button_event(EnenceButtonEvent::ButtonBDown, t_tap)
            .expect("playing short tap down");
        coord
            .handle_button_event(
                EnenceButtonEvent::ButtonBUp,
                t_tap + Duration::from_millis(100),
            )
            .expect("playing short tap up");

        assert_eq!(coord.audio.flush_calls, 1);
        assert!(!coord.is_playing(t_tap + Duration::from_millis(100)));
        assert_eq!(coord.audio.playback_writes.len(), playback_writes_before);

        let after_barge_in = coord.live_factory.snapshot();
        let start_count_2 = after_barge_in
            .sent_messages
            .iter()
            .filter(|m| m.to_string().contains("activityStart"))
            .count();
        let end_count_2 = after_barge_in
            .sent_messages
            .iter()
            .filter(|m| m.to_string().contains("activityEnd"))
            .count();
        assert_eq!(
            start_count_2, start_count_1,
            "playing short tap must not send activityStart"
        );
        assert_eq!(
            end_count_2, end_count_1,
            "playing short tap must not send activityEnd"
        );
        let _ = std::fs::remove_dir_all(&spool_dir);
    }

    #[test]
    fn test_bluetooth_disconnect_releases_idle_audio_and_expires_session_at_180s() {
        let spool_dir = std::env::temp_dir().join("label_agent_task6_test_bt_disconnect");
        let _ = std::fs::remove_dir_all(&spool_dir);

        let shared = SharedClerkStatus::new(ClerkRuntimeStatus::new(true, true, false));
        let mut coord = ClerkCoordinator::new(
            MockAudioEndpoint::new(),
            MockLiveSessionFactory::new(),
            MockMcpBridge::new(),
            DemoInventoryRepository::new(),
            SpoolManager::new(spool_dir.clone()),
            DryRunTransport::new(),
            ClerkConfig::default(),
        )
        .with_status(shared.clone());
        let t0 = Instant::now();

        coord
            .handle_button_event(EnenceButtonEvent::ButtonADown, t0)
            .expect("wake");
        assert!(coord.is_capturing());
        assert!(coord.is_session_warm());
        assert!(shared.snapshot().live_session_warm());

        let t_disc = t0 + Duration::from_millis(50);
        coord.on_bluetooth_disconnected(t_disc);

        assert_eq!(coord.audio.release_calls, 1);
        assert_eq!(coord.audio.flush_calls, 0);
        assert!(!coord.audio_warm);
        assert!(!coord.is_capturing());
        assert!(!shared.snapshot().enence_connected());
        assert!(coord.is_session_warm());
        assert!(shared.snapshot().live_session_warm());
        assert!(coord
            .live_factory
            .snapshot()
            .sent_messages
            .iter()
            .any(|m| m.to_string().contains("activityEnd")));

        coord.check_idle_timeout(t_disc + Duration::from_secs(179));
        assert!(coord.is_session_warm());

        coord.check_idle_timeout(t_disc + Duration::from_secs(181));
        assert!(!coord.is_session_warm());
        assert!(!shared.snapshot().live_session_warm());
        assert_eq!(coord.audio.release_calls, 2);
        assert_eq!(coord.live_factory.snapshot().close_calls, 1);
        let _ = std::fs::remove_dir_all(&spool_dir);
    }

    #[test]
    fn test_poll_live_drains_batches_and_processes_lifecycle_after_playback_error() {
        let spool_dir = std::env::temp_dir().join("label_agent_task6_test_playback_err");
        let _ = std::fs::remove_dir_all(&spool_dir);

        let mut coord = ClerkCoordinator::new(
            MockAudioEndpoint::new(),
            MockLiveSessionFactory::new(),
            MockMcpBridge::new(),
            DemoInventoryRepository::new(),
            SpoolManager::new(spool_dir.clone()),
            DryRunTransport::new(),
            ClerkConfig::default(),
        );
        let t0 = Instant::now();

        coord
            .handle_button_event(EnenceButtonEvent::ButtonADown, t0)
            .expect("wake");
        coord
            .handle_button_event(
                EnenceButtonEvent::ButtonAUp,
                t0 + Duration::from_millis(300),
            )
            .expect("release");

        // Verify multiple queued WS batches drain in a single step().
        coord
            .live_factory
            .push_events(vec![LiveServerEvent::AudioPcm24k(vec![10_i16; 480])]);
        coord
            .live_factory
            .push_events(vec![LiveServerEvent::AudioPcm24k(vec![20_i16; 24_000])]);
        coord
            .step(Duration::from_millis(1), t0 + Duration::from_millis(320))
            .expect("multi-batch drain succeeds");
        assert!(coord.is_playing(t0 + Duration::from_millis(320)));

        // Fail playback write on the first event of a batch and ensure lifecycle
        // events in the same batch still execute cleanly.
        coord.audio.fail_playback_write = true;
        coord.live_factory.push_events(vec![
            LiveServerEvent::AudioPcm24k(vec![30_i16; 480]),
            LiveServerEvent::SessionResumptionHandle("tok-after-playback-err".to_owned()),
            LiveServerEvent::TurnComplete,
            LiveServerEvent::GoAway,
        ]);

        let err = coord
            .step(Duration::from_millis(1), t0 + Duration::from_millis(340))
            .expect_err("playback write failure must surface error");
        assert!(err.contains("simulated playback write failure"));
        assert!(!coord.is_playing(t0 + Duration::from_millis(340)));
        assert_eq!(coord.resume_handle(), Some("tok-after-playback-err"));
        assert!(!coord.is_session_warm());
        let _ = std::fs::remove_dir_all(&spool_dir);
    }

    #[test]
    fn test_delayed_hold_promotion_error_clears_active_button_without_retrying() {
        let spool_dir = std::env::temp_dir().join("label_agent_task6_test_hold_err");
        let _ = std::fs::remove_dir_all(&spool_dir);

        let mut coord = ClerkCoordinator::new(
            MockAudioEndpoint::new(),
            MockLiveSessionFactory::new(),
            MockMcpBridge::new(),
            DemoInventoryRepository::new(),
            SpoolManager::new(spool_dir.clone()),
            DryRunTransport::new(),
            ClerkConfig::default(),
        );
        let t0 = Instant::now();

        coord
            .handle_button_event(EnenceButtonEvent::ButtonADown, t0)
            .expect("wake");
        coord
            .handle_button_event(
                EnenceButtonEvent::ButtonAUp,
                t0 + Duration::from_millis(300),
            )
            .expect("release");
        coord
            .live_factory
            .push_events(vec![LiveServerEvent::AudioPcm24k(vec![100_i16; 24_000])]);
        coord
            .step(Duration::from_millis(1), t0 + Duration::from_millis(310))
            .expect("playback active");

        let t_press = t0 + Duration::from_millis(320);
        coord
            .handle_button_event(EnenceButtonEvent::ButtonADown, t_press)
            .expect("barge-in down sets pending hold");
        coord.audio.fail_warm = true;

        let err = coord
            .step(
                Duration::from_millis(1),
                t_press + Duration::from_millis(300),
            )
            .expect_err("delayed hold promotion failure returns Err");
        assert!(err.contains("simulated audio warm failure"));
        assert!(coord.active_button.is_none());

        let warm_calls_after_err = coord.audio.warm_calls;
        let writes_after_err = coord.audio.playback_writes.len();
        coord
            .step(
                Duration::from_millis(1),
                t_press + Duration::from_millis(350),
            )
            .expect("subsequent step must not retry failed hold promotion");
        assert_eq!(coord.audio.warm_calls, warm_calls_after_err);
        assert_eq!(coord.audio.playback_writes.len(), writes_after_err);
        let _ = std::fs::remove_dir_all(&spool_dir);
    }

    #[test]
    fn test_tungstenite_live_session_factory_defers_missing_api_key_until_connect() {
        let mut factory = TungsteniteLiveSessionFactory::new(None);
        let err = factory
            .connect_with_env(None, None)
            .expect_err("connect without env keys must fail");
        match &err {
            VoiceError::AudioCapture { message } => {
                assert!(
                    message.contains("Missing GEMINI_API_KEY"),
                    "unexpected missing-key message: {message}"
                );
            }
            other => panic!("unexpected error variant: {other:?}"),
        }

        if std::env::var_os("GEMINI_API_KEY").is_none() && std::env::var_os("STT_API_KEY").is_none()
        {
            let trait_err = factory
                .connect()
                .expect_err("trait connect without env keys must fail");
            assert!(trait_err.to_string().contains("Missing GEMINI_API_KEY"));
        }

        let redacted_dbg = format!(
            "{:?}",
            TungsteniteLiveSessionFactory::new(Some("super-secret-live-key".to_owned()))
        );
        assert!(redacted_dbg.contains("[REDACTED]"));
        assert!(!redacted_dbg.contains("super-secret-live-key"));
        let empty_dbg = format!("{factory:?}");
        assert!(empty_dbg.contains("None"));
    }

    #[test]
    fn test_list_gemini_tools_failure_marks_mcp_unhealthy_despite_health_check_true() {
        let spool_dir = std::env::temp_dir().join("label_agent_test_mcp_list_err");
        let _ = std::fs::remove_dir_all(&spool_dir);

        let mut mcp = MockMcpBridge::new();
        mcp.healthy = true;
        mcp.fail_list_tools = true;
        let shared = SharedClerkStatus::new(ClerkRuntimeStatus::new(true, true, false));

        let mut coord = ClerkCoordinator::new(
            MockAudioEndpoint::new(),
            MockLiveSessionFactory::new(),
            mcp,
            DemoInventoryRepository::new(),
            SpoolManager::new(spool_dir.clone()),
            DryRunTransport::new(),
            ClerkConfig::default(),
        )
        .with_status(shared.clone());

        let t0 = Instant::now();
        coord
            .handle_button_event(EnenceButtonEvent::ButtonADown, t0)
            .expect("wake succeeds with local print_box_label fallback");
        assert!(
            !shared.snapshot().mcp_healthy(),
            "mcp_healthy must become false when tools/list fails even if /healthz is true"
        );
        assert!(coord.live_factory.snapshot().sent_messages[0]
            .to_string()
            .contains("print_box_label"));

        coord
            .handle_button_event(
                EnenceButtonEvent::ButtonAUp,
                t0 + Duration::from_millis(200),
            )
            .expect("release");
        coord.check_idle_timeout(t0 + Duration::from_secs(200));
        coord.mcp.fail_list_tools = false;
        coord
            .handle_button_event(
                EnenceButtonEvent::ButtonADown,
                t0 + Duration::from_secs(201),
            )
            .expect("second wake succeeds");
        assert!(shared.snapshot().mcp_healthy());
        let _ = std::fs::remove_dir_all(&spool_dir);
    }

    #[test]
    fn test_parse_print_copies_accepts_integers_and_integral_floats() {
        assert_eq!(parse_print_copies(None).expect("default 1"), 1);
        assert_eq!(
            parse_print_copies(Some(&Value::Null)).expect("null -> 1"),
            1
        );
        assert_eq!(parse_print_copies(Some(&json!(3))).expect("int 3"), 3);
        assert_eq!(parse_print_copies(Some(&json!(255))).expect("int 255"), 255);
        assert_eq!(parse_print_copies(Some(&json!(1.0))).expect("float 1.0"), 1);
        assert_eq!(parse_print_copies(Some(&json!(2.0))).expect("float 2.0"), 2);
        assert_eq!(
            parse_print_copies(Some(&json!(20.0))).expect("float 20.0"),
            20
        );

        assert!(parse_print_copies(Some(&json!(1.5))).is_err());
        assert!(parse_print_copies(Some(&json!(0.0))).is_err());
        assert!(parse_print_copies(Some(&json!(-1.0))).is_err());
        assert!(parse_print_copies(Some(&json!(21.0))).is_err());
        assert!(parse_print_copies(Some(&json!(0))).is_err());
        assert!(parse_print_copies(Some(&json!(256))).is_err());
        assert!(parse_print_copies(Some(&json!("2"))).is_err());
    }
}
