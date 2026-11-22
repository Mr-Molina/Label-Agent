//! Gemini 3.8 Live (`BidiGenerateContent`) WebSocket JSON protocol codec.
//!
//! Provides pure JSON message builders and server frame parsers for manual
//! push-to-talk VAD (`activityStart` / `activityEnd`), `s16le` PCM Base64
//! streaming, non-blocking tool declarations, and session resumption.

use serde_json::json;
use serde_json::Map;
use serde_json::Value;

use crate::error::VoiceError;
use crate::stt_client::encode_base64;

/// Default Gemini Live model resource name.
pub const DEFAULT_GEMINI_LIVE_MODEL: &str = "models/gemini-3.8-live";

/// Operating mode selected by the physical Enence hardware button.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClerkButtonMode {
    /// Short push-to-talk label intake and printing mode.
    LabelIntake,
    /// Full inventory clerk lookup, audit, and update mode.
    InventoryClerk,
}

/// Function call invocation requested by the Gemini Live server.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveToolCall {
    id: String,
    name: String,
    args: Value,
}

impl LiveToolCall {
    /// Constructs a new [`LiveToolCall`].
    #[must_use]
    pub fn new(id: impl Into<String>, name: impl Into<String>, args: Value) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            args,
        }
    }

    /// Returns the server-assigned tool call identifier.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Returns the declared tool function name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the JSON arguments object for the tool invocation.
    #[must_use]
    pub fn args(&self) -> &Value {
        &self.args
    }
}

/// Parsed event emitted by a Gemini Live `BidiGenerateContent` server frame.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveServerEvent {
    /// Server acknowledged the initial `setup` message.
    SetupComplete,
    /// Decoded 24 kHz mono `s16le` PCM audio chunk from the model.
    AudioPcm24k(Vec<i16>),
    /// Incremental input speech transcript from the user's audio.
    InputTranscript(String),
    /// Incremental output speech transcript from the model's audio.
    OutputTranscript(String),
    /// Batch of function calls requested by the model.
    ToolCalls(Vec<LiveToolCall>),
    /// Updated opaque session resumption handle for reconnects.
    SessionResumptionHandle(String),
    /// Model generation was interrupted by new client input.
    Interrupted,
    /// Model completed its current response turn.
    TurnComplete,
    /// Server is preparing to close the connection; reconnect recommended.
    GoAway,
}

/// Decodes a standard RFC 4648 Base64 string into raw bytes.
///
/// # Errors
///
/// Returns [`VoiceError::AudioCapture`] if `input` has invalid Base64 length,
/// padding, or characters outside the RFC 4648 alphabet.
pub fn decode_base64(input: &str) -> Result<Vec<u8>, VoiceError> {
    let cleaned: Vec<u8> = input
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    if cleaned.is_empty() {
        return Ok(Vec::new());
    }
    if cleaned.len() % 4 != 0 {
        return Err(VoiceError::AudioCapture {
            message: format!("invalid base64 length: {}", cleaned.len()),
        });
    }

    let mut out = Vec::with_capacity((cleaned.len() / 4) * 3);
    let total_chunks = cleaned.len() / 4;
    for (idx, chunk) in cleaned.chunks_exact(4).enumerate() {
        let is_last = idx + 1 == total_chunks;
        let v0 = decode_b64_digit(chunk[0])?;
        let v1 = decode_b64_digit(chunk[1])?;

        let pad2 = chunk[2] == b'=';
        let pad3 = chunk[3] == b'=';
        if (pad2 && !pad3) || (pad3 && !is_last) {
            return Err(VoiceError::AudioCapture {
                message: "invalid base64 padding placement".to_owned(),
            });
        }

        let v2 = if pad2 { 0 } else { decode_b64_digit(chunk[2])? };
        let v3 = if pad3 { 0 } else { decode_b64_digit(chunk[3])? };

        out.push((v0 << 2) | (v1 >> 4));
        if !pad2 {
            out.push((v1 << 4) | (v2 >> 2));
        }
        if !pad3 {
            out.push((v2 << 6) | v3);
        }
    }
    Ok(out)
}

fn decode_b64_digit(byte: u8) -> Result<u8, VoiceError> {
    match byte {
        b'A'..=b'Z' => Ok(byte - b'A'),
        b'a'..=b'z' => Ok(byte - b'a' + 26),
        b'0'..=b'9' => Ok(byte - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err(VoiceError::AudioCapture {
            message: format!("invalid base64 byte: 0x{byte:02X}"),
        }),
    }
}

/// Builds the initial `BidiGenerateContentSetup` payload with manual VAD,
/// transcription, sliding-window context compression, session resumption, and
/// `NON_BLOCKING` function declarations.
#[must_use]
pub fn build_setup_json(
    model: &str,
    system_prompt: &str,
    function_declarations: &[Value],
    resume_handle: Option<&str>,
) -> Value {
    let mut non_blocking_decls = Vec::with_capacity(function_declarations.len());
    for decl in function_declarations {
        let mut cloned = decl.clone();
        if let Some(obj) = cloned.as_object_mut() {
            obj.insert(
                "behavior".to_owned(),
                Value::String("NON_BLOCKING".to_owned()),
            );
        }
        non_blocking_decls.push(cloned);
    }

    let resumption = match resume_handle {
        Some(handle) if !handle.trim().is_empty() => json!({ "handle": handle }),
        _ => json!({}),
    };

    let mut setup_map = Map::new();
    setup_map.insert("model".to_owned(), Value::String(model.to_owned()));
    setup_map.insert(
        "generationConfig".to_owned(),
        json!({ "responseModalities": ["AUDIO"] }),
    );
    setup_map.insert(
        "systemInstruction".to_owned(),
        json!({ "parts": [{ "text": system_prompt }] }),
    );
    setup_map.insert(
        "realtimeInputConfig".to_owned(),
        json!({ "automaticActivityDetection": { "disabled": true } }),
    );
    setup_map.insert("inputAudioTranscription".to_owned(), json!({}));
    setup_map.insert("outputAudioTranscription".to_owned(), json!({}));
    setup_map.insert(
        "contextWindowCompression".to_owned(),
        json!({ "slidingWindow": {} }),
    );
    setup_map.insert("sessionResumption".to_owned(), resumption);
    if !non_blocking_decls.is_empty() {
        setup_map.insert(
            "tools".to_owned(),
            json!([{ "functionDeclarations": non_blocking_decls }]),
        );
    }

    json!({ "setup": Value::Object(setup_map) })
}

/// Builds a `clientContent` mode-context message (`turnComplete: false`) to
/// inform the model which Enence hardware button mode is active.
#[must_use]
pub fn build_mode_context_json(mode: ClerkButtonMode) -> Value {
    let mode_text = match mode {
        ClerkButtonMode::LabelIntake => {
            "Active hardware button mode: LabelIntake. Prioritize label printing and intake."
        }
        ClerkButtonMode::InventoryClerk => {
            "Active hardware button mode: InventoryClerk. Prioritize inventory lookups and audits."
        }
    };
    json!({
        "clientContent": {
            "turns": [{
                "role": "user",
                "parts": [{ "text": mode_text }]
            }],
            "turnComplete": false
        }
    })
}

/// Builds the manual-VAD `activityStart` message for push-to-talk start.
#[must_use]
pub fn build_activity_start_json() -> Value {
    json!({
        "realtimeInput": {
            "activityStart": {}
        }
    })
}

/// Builds a 16 kHz mono `s16le` PCM realtime audio chunk message.
#[must_use]
pub fn build_pcm_16k_json(pcm_s16le: &[i16]) -> Value {
    let mut bytes = Vec::with_capacity(pcm_s16le.len() * 2);
    for sample in pcm_s16le {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    let encoded = encode_base64(&bytes);
    json!({
        "realtimeInput": {
            "audio": {
                "mimeType": "audio/pcm;rate=16000",
                "data": encoded
            }
        }
    })
}

/// Builds the manual-VAD `activityEnd` message for push-to-talk release.
#[must_use]
pub fn build_activity_end_json() -> Value {
    json!({
        "realtimeInput": {
            "activityEnd": {}
        }
    })
}

/// Builds a `toolResponse` message returning a single function call result.
#[must_use]
pub fn build_tool_response_json(id: &str, name: &str, result: &Value) -> Value {
    json!({
        "toolResponse": {
            "functionResponses": [{
                "id": id,
                "name": name,
                "response": result
            }]
        }
    })
}

/// Parses a JSON server frame from `BidiGenerateContent` into ordered events.
///
/// # Errors
///
/// Returns [`VoiceError::AudioCapture`] if `json_text` is not valid JSON or if
/// an embedded PCM Base64 payload is malformed or has an odd byte count.
pub fn parse_server_message(json_text: &str) -> Result<Vec<LiveServerEvent>, VoiceError> {
    let root: Value = serde_json::from_str(json_text).map_err(|err| VoiceError::AudioCapture {
        message: format!("invalid Gemini Live server JSON: {err}"),
    })?;

    let mut events = Vec::new();
    if root.get("setupComplete").is_some_and(|val| !val.is_null()) {
        events.push(LiveServerEvent::SetupComplete);
    }

    if let Some(server_content) = root.get("serverContent") {
        parse_server_content(server_content, &mut events)?;
    }

    if let Some(calls) = root
        .pointer("/toolCall/functionCalls")
        .and_then(Value::as_array)
    {
        let mut parsed_calls = Vec::with_capacity(calls.len());
        for call in calls {
            let Some(name) = call.get("name").and_then(Value::as_str) else {
                continue;
            };
            let id = call
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
            parsed_calls.push(LiveToolCall::new(id, name, args));
        }
        if !parsed_calls.is_empty() {
            events.push(LiveServerEvent::ToolCalls(parsed_calls));
        }
    }

    if let Some(handle) = root
        .pointer("/sessionResumptionUpdate/newHandle")
        .and_then(Value::as_str)
    {
        if !handle.is_empty() {
            events.push(LiveServerEvent::SessionResumptionHandle(handle.to_owned()));
        }
    }

    if root.get("goAway").is_some_and(|val| !val.is_null()) {
        events.push(LiveServerEvent::GoAway);
    }

    Ok(events)
}

fn parse_server_content(
    server_content: &Value,
    events: &mut Vec<LiveServerEvent>,
) -> Result<(), VoiceError> {
    if let Some(parts) = server_content
        .pointer("/modelTurn/parts")
        .and_then(Value::as_array)
    {
        for part in parts {
            let Some(inline) = part.get("inlineData") else {
                continue;
            };
            let Some(mime) = inline.get("mimeType").and_then(Value::as_str) else {
                continue;
            };
            if !mime.starts_with("audio/pcm") {
                continue;
            }
            let Some(data) = inline.get("data").and_then(Value::as_str) else {
                continue;
            };
            let raw_bytes = decode_base64(data)?;
            if raw_bytes.len() % 2 != 0 {
                return Err(VoiceError::AudioCapture {
                    message: format!("odd s16le PCM byte length: {}", raw_bytes.len()),
                });
            }
            let mut samples = Vec::with_capacity(raw_bytes.len() / 2);
            for pair in raw_bytes.chunks_exact(2) {
                samples.push(i16::from_le_bytes([pair[0], pair[1]]));
            }
            events.push(LiveServerEvent::AudioPcm24k(samples));
        }
    }

    if let Some(text) = server_content
        .pointer("/inputTranscription/text")
        .and_then(Value::as_str)
    {
        if !text.is_empty() {
            events.push(LiveServerEvent::InputTranscript(text.to_owned()));
        }
    }

    if let Some(text) = server_content
        .pointer("/outputTranscription/text")
        .and_then(Value::as_str)
    {
        if !text.is_empty() {
            events.push(LiveServerEvent::OutputTranscript(text.to_owned()));
        }
    }

    if server_content.get("interrupted").and_then(Value::as_bool) == Some(true) {
        events.push(LiveServerEvent::Interrupted);
    }

    if server_content.get("turnComplete").and_then(Value::as_bool) == Some(true) {
        events.push(LiveServerEvent::TurnComplete);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decode_base64_rfc4648_vectors_and_errors() {
        assert_eq!(decode_base64("").expect("empty"), b"");
        assert_eq!(decode_base64("Zg==").expect("f"), b"f");
        assert_eq!(decode_base64("Zm8=").expect("fo"), b"fo");
        assert_eq!(decode_base64("Zm9v").expect("foo"), b"foo");
        assert_eq!(decode_base64("Zm9vYmFy").expect("foobar"), b"foobar");
        assert!(decode_base64("abc").is_err(), "unaligned base64 must fail");
        assert!(
            decode_base64("ab$d").is_err(),
            "non-alphabet byte must fail"
        );
        assert!(
            decode_base64("Zg==Zg==").is_err(),
            "mid-stream pad must fail"
        );
    }

    #[test]
    fn test_parse_server_message_lifecycle_events() {
        let setup = parse_server_message(r#"{"setupComplete":{}}"#).expect("setupComplete");
        assert_eq!(setup, vec![LiveServerEvent::SetupComplete]);

        let lifecycle = parse_server_message(
            r#"{
                "serverContent": {
                    "inputTranscription": { "text": "hello" },
                    "interrupted": true,
                    "turnComplete": true
                },
                "sessionResumptionUpdate": { "newHandle": "tok-99", "resumable": true },
                "goAway": { "timeLeft": "30s" }
            }"#,
        )
        .expect("lifecycle events");
        assert_eq!(
            lifecycle,
            vec![
                LiveServerEvent::InputTranscript("hello".to_owned()),
                LiveServerEvent::Interrupted,
                LiveServerEvent::TurnComplete,
                LiveServerEvent::SessionResumptionHandle("tok-99".to_owned()),
                LiveServerEvent::GoAway,
            ]
        );
    }
}
