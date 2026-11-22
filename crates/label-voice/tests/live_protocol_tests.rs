//! Integration tests for Gemini 3.8 Live protocol builders and parser.

use label_voice::{
    build_activity_end_json, build_activity_start_json, build_mode_context_json,
    build_pcm_16k_json, build_setup_json, build_tool_response_json, decode_base64, encode_base64,
    parse_server_message, ClerkButtonMode, LiveServerEvent, DEFAULT_GEMINI_LIVE_MODEL,
};
use serde_json::json;
use serde_json::Value;

#[test]
fn test_build_setup_json_configures_manual_vad_and_non_blocking_tools() {
    let tools = vec![json!({
        "name": "print_box_label",
        "description": "Prints a box label",
        "parameters": { "type": "OBJECT", "properties": {} }
    })];
    let setup = build_setup_json(
        DEFAULT_GEMINI_LIVE_MODEL,
        "You are an inventory clerk.",
        &tools,
        Some("handle-123"),
    );

    assert_eq!(
        setup.pointer("/setup/model").and_then(Value::as_str),
        Some("models/gemini-3.8-live"),
        "setup.model mismatch: {setup}"
    );
    assert_eq!(
        setup
            .pointer("/setup/realtimeInputConfig/automaticActivityDetection/disabled")
            .and_then(Value::as_bool),
        Some(true),
        "manual VAD must disable automaticActivityDetection: {setup}"
    );
    assert_eq!(
        setup
            .pointer("/setup/tools/0/functionDeclarations/0/behavior")
            .and_then(Value::as_str),
        Some("NON_BLOCKING"),
        "tools must be marked NON_BLOCKING: {setup}"
    );
    assert_eq!(
        setup
            .pointer("/setup/sessionResumption/handle")
            .and_then(Value::as_str),
        Some("handle-123"),
        "resume handle mismatch: {setup}"
    );
}

#[test]
fn test_pcm_16k_base64_roundtrip() {
    let samples: Vec<i16> = vec![0, 1024, -1024, i16::MAX, i16::MIN, 42];
    let msg = build_pcm_16k_json(&samples);
    let b64 = msg
        .pointer("/realtimeInput/audio/data")
        .and_then(Value::as_str)
        .expect("realtimeInput.audio.data must be present");
    let bytes = decode_base64(b64).expect("valid base64");
    assert_eq!(bytes.len(), samples.len() * 2);

    let decoded: Vec<i16> = bytes
        .chunks_exact(2)
        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    assert_eq!(decoded, samples);
    assert_eq!(encode_base64(&bytes), b64);
}

#[test]
fn test_activity_and_mode_and_tool_response_builders() {
    let start = build_activity_start_json();
    assert!(start.pointer("/realtimeInput/activityStart").is_some());
    let end = build_activity_end_json();
    assert!(end.pointer("/realtimeInput/activityEnd").is_some());
    assert!(end.pointer("/realtimeInput/audioStreamEnd").is_none());

    let ctx = build_mode_context_json(ClerkButtonMode::LabelIntake);
    assert_eq!(
        ctx.pointer("/clientContent/turnComplete")
            .and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        ctx.pointer("/clientContent/turns/0/role")
            .and_then(Value::as_str),
        Some("user")
    );

    let tool_resp = build_tool_response_json("call-1", "print_box_label", &json!({"ok": true}));
    assert_eq!(
        tool_resp
            .pointer("/toolResponse/functionResponses/0/id")
            .and_then(Value::as_str),
        Some("call-1")
    );
}

#[test]
fn test_parse_server_event_extracts_multipart_audio_and_tool_calls() {
    let raw = json!({
        "serverContent": {
            "modelTurn": {
                "parts": [
                    { "inlineData": { "mimeType": "audio/pcm;rate=24000", "data": "AAECAw==" } },
                    { "inlineData": { "mimeType": "audio/pcm;rate=24000", "data": "BAUGBw==" } }
                ]
            },
            "outputTranscription": { "text": "Checking Box 42." }
        },
        "toolCall": {
            "functionCalls": [
                { "id": "call-1", "name": "print_box_label", "args": { "box_code": "BOX-042" } }
            ]
        }
    })
    .to_string();
    let events = parse_server_message(&raw).expect("valid server frame");
    assert_eq!(
        events.len(),
        4,
        "2 audio chunks + 1 transcript + 1 toolCall batch: {events:?}"
    );
    assert!(matches!(&events[0], LiveServerEvent::AudioPcm24k(samples) if samples.len() == 2));
}
