# MUAMA Enence Inventory & Label Clerk Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Turn `sbc-lepotato` (`10.0.0.68`) and `MUAMA Enence` (`84:82:51:0D:10:0A`) into a standalone, pure-Rust, two-button Snipe-IT inventory and `BT320` (`59 mm × 102 mm` `TSPL2`) thermal label clerk powered by Gemini 3.8 Live WebSockets and `snipeit-mcp`.

**Architecture:** `label-agent` opens an RFCOMM Channel 2 stream to `MUAMA Enence`, completes JieLi's 6-step `RcspAuth` (`E1`/`SAFER+`) mutual handshake to unlock physical Button A (Label/Intake/Reprint) and Button B (Inventory Clerk Q&A/Logistics), and bridges `bluealsa` HFP SCO audio (`arecord`/`aplay` raw PCM pipes) with `models/gemini-3.8-live` over `tungstenite` WebSockets (`automaticActivityDetection.disabled = true`). Non-destructive Snipe-IT tool calls execute against a local `snipeit-mcp` v2.0.0 sidecar (`http://127.0.0.1:8000/mcp`) while `print_box_label` fetches live Snipe-IT box lineage (`1..=6` levels) and assets in-process and dispatches `TSPL2` to `/dev/bt320-printer`.

**Tech Stack:** Rust 2021 (`>= 1.75`), `tungstenite 0.24` (`rustls-tls-webpki-roots`), `ureq 2.10`, `serde` / `serde_json`, `thiserror 2.0`, `libc 0.2` (isolated Linux `AF_BLUETOOTH` leaf module), `getrandom 0.2`, BlueZ + `bluez-alsa-utils` (`bluealsa`), `snipeit-mcp` v2.0.0.

**Spec:** `docs/superpowers/specs/2026-11-22-enence-inventory-clerk-design.md`

## Global Constraints

- **Style & Lint Gates:** Every Rust task must pass `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `python3 /home/console-admin/.gemini/config/plugins/rust-pro/skills/rust-pro/scripts/google_rust_audit.py . --strict` with `0` errors and `0` warnings.
- **Leaf-Module Hygiene (`GRS-001`–`GRS-003`):** `lib.rs` and `mod.rs` contain strictly `mod` and `pub use` re-exports; single-module `use` granularity (zero `::` inside `{ ... }`); zero glob imports outside `#[cfg(test)] mod tests { use super::*; }`; zero production `.unwrap()`.
- **Cross-Compilation Zero-Sysroot Constraint:** Keep zero C library linkage beyond `libc` so `cargo build --release --target aarch64-unknown-linux-gnu` builds cleanly with `aarch64-linux-gnu-gcc` (`-C target-cpu=cortex-a53 -C target-feature=+aes,+sha2,+crc`).
- **Hardware Constants:** Enence MAC `84:82:51:0D:10:0A`, SPP `RFCOMM Channel 2`, JieLi `RcspAuth` key `06775f87918dd423005df1d8cf0c142b`, hardcoded `RcspAuth` `bdaddr` `11:22:33:33:22:11`, Gemini Live model `models/gemini-3.8-live` (`16 kHz` s16le mono PCM input, `24 kHz` s16le mono PCM output), warm session/SCO idle timeout `180 s`, short-tap threshold `250 ms`, localhost MCP endpoint `http://127.0.0.1:8000/mcp`, inventory URL `https://inventory.molinadeveloping.com`.
- **Secret Safety (Invariant 24):** Never log, echo, or commit `SNIPEIT_API_KEY`, `GEMINI_API_KEY`, or `STT_API_KEY`.

## Review Focus

1. **Prefix/substring collision in Snipe-IT location lookup (`"BOX-1"` matching `"BOX-10"`):** `SnipeItClient::find_location_by_code` previously fell back to `.rows().first()`, silently returning `"BOX-10"` when `"BOX-1"` did not exist; lookup must require a case-insensitive exact name match and return `InventoryError::NotFound` otherwise (tested in Task 1).
2. **Fragmented or coalesced RFCOMM stream reads on `FE DC BA ... EF` frames:** `SOCK_STREAM` reads can split one RCSP frame across two reads or deliver `Button Down` + `Button Up` in a single read; `RcspStreamDecoder` must buffer partial bytes and drain multiple frames per chunk (tested in Task 2).
3. **MCP JSON-Schema keywords rejected by Gemini Live (`$schema`, `additionalProperties`, nullable type arrays `["string", "null"]`):** Unsanitized MCP schemas cause `BidiGenerateContentSetup` to fail; sanitizer must strip unsupported draft keywords recursively and normalize `["string", "null"]` to `{"type": "STRING", "nullable": true}` (tested in Task 4).
4. **Multi-part `serverContent` frames carrying both `24 kHz` audio chunks and `outputTranscription` / `toolCall` in one WebSocket message:** Parser must collect all parts in a single server event rather than returning early on the first part (tested in Task 5).
5. **Short tap (`< 250 ms`) while clerk audio is playing (barge-in):** Must immediately flush outbound speaker audio without transmitting an empty `activityStart`/`activityEnd` turn to Gemini Live (tested in Task 6).

---

### Task 1: Flexible `1..=6` Location Lineage, Exact Box Match & Snipe-IT Location QR URLs

**Files:**
- Modify: `crates/label-core/src/error.rs:1-80`
- Modify: `crates/label-core/src/taxonomy.rs:135-322`
- Modify: `crates/label-core/src/label_spec.rs:154-245`
- Modify: `crates/label-inventory/src/client.rs:280-380`
- Modify: `crates/label-agent-daemon/src/app.rs:157-214`

**Interfaces:**
- Consumes: `LocationNode`, `TaxonomyLevel`, `LocationDto`, `PaginatedResponse<AssetDto>`
- Produces:
  - `LocationPath::from_container_lineage(nodes: Vec<LocationNode>) -> Result<Self, CoreError>` (accepts `1..=6` nodes; final node must have `TaxonomyLevel::ContainerBox`; ancestor nodes must have strictly increasing `TaxonomyLevel::depth()`)
  - `BoxLabelSpec::with_location_id(self, location_id: u64) -> Self` and `BoxLabelSpec::location_id(&self) -> Option<u64>` (`qr_payload_url(&self)` returns `"{base_url}/locations/{id}"` when `Some(id)`, else `"{base_url}/{label_id}"`)
  - `select_exact_location_match(rows: &[LocationDto], code: &str) -> Option<LocationDto>` in `crates/label-inventory/src/client.rs`

- [ ] **Step 1: Write failing tests for 5-level `Building -> Room -> Shelving Unit -> Shelf -> Box` paths, `/locations/{id}` QR URLs, and exact box name matching**

Add in `crates/label-core/src/taxonomy.rs` (`mod tests`), `crates/label-core/src/label_spec.rs` (`mod tests`), and `crates/label-inventory/src/client.rs` (`mod tests`):
```rust
#[test]
fn test_location_path_accepts_five_level_lineage_without_floor() {
    let nodes = vec![
        LocationNode::new(1, "Main House", None, TaxonomyLevel::Building),
        LocationNode::new(2, "Garage", Some(1), TaxonomyLevel::Room),
        LocationNode::new(3, "Unit A", Some(2), TaxonomyLevel::Furniture),
        LocationNode::new(4, "Shelf 2", Some(3), TaxonomyLevel::SubDivision),
        LocationNode::new(5, "BOX-042", Some(4), TaxonomyLevel::ContainerBox),
    ];
    let path = LocationPath::from_container_lineage(nodes).expect("5-level box path valid");
    assert_eq!(path.breadcrumb(), "Main House > Garage > Unit A > Shelf 2 > BOX-042");
    assert_eq!(path.container_code(), "BOX-042");
}

#[test]
fn test_box_label_spec_qr_url_uses_location_id_when_present() {
    let spec = BoxLabelSpec::new("BOX-042", "https://inventory.molinadeveloping.com", "box", make_test_location_path(), vec![])
        .expect("valid spec")
        .with_location_id(42);
    assert_eq!(spec.qr_payload_url(), "https://inventory.molinadeveloping.com/locations/42");
}

#[test]
fn test_select_exact_location_match_rejects_prefix_collision() {
    let rows = vec![
        LocationDto::new(10, "BOX-10".to_owned(), Some(4)),
        LocationDto::new(11, "BOX-11".to_owned(), Some(4)),
    ];
    assert_eq!(select_exact_location_match(&rows, "BOX-1"), None);
    assert_eq!(select_exact_location_match(&rows, "box-10").map(|d| d.id()), Some(10));
}
```

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p label-core -p label-inventory`
Expected: FAIL (`InvalidContainerDepth { expected: 6, actual: 5 }`, missing `with_location_id`, missing `select_exact_location_match`).

- [ ] **Step 3: Implement `1..=6` `LocationPath` validation, `BoxLabelSpec::with_location_id`, exact location matching, and paginated `list_assets_in_location`**

- In `crates/label-core/src/taxonomy.rs`: reject `nodes.is_empty() || nodes.len() > 6` with `CoreError::InvalidContainerDepth { expected: 6, actual: nodes.len() }`; require `nodes.last()` to be `TaxonomyLevel::ContainerBox` and each adjacent pair `prev.level().depth() < curr.level().depth()`. Update existing `test_location_path_invalid_length` to test `0` nodes and `7` nodes (plus non-`ContainerBox` terminal node).
- In `crates/label-inventory/src/client.rs`: extract `pub(crate) fn select_exact_location_match(rows: &[LocationDto], code: &str) -> Option<LocationDto>` matching `loc.name().eq_ignore_ascii_case(code.trim())` with no `.first()` fallback; in `resolve_container_lineage`, assign `TaxonomyLevel::ContainerBox` to the last ancestor-walk element and map preceding `0..n-1` nodes across levels `1..` (skipping `Floor` automatically when `chain.len() == 5`, i.e. `[Building, Room, Furniture, SubDivision, ContainerBox]`, or `1..=n-1` for `<= 4` nodes); in `list_assets_in_location`, loop `offset` (`limit=500`) until `collected.len() >= paginated.total()`.
- In `crates/label-agent-daemon/src/app.rs`: attach `.with_location_id(loc.id())` in `PrintBoxLabel` when `opts.print_mode == PrintMode::ExecutePrint` and a real Snipe-IT repository is active (keep dry-run tests deterministic or update assertions cleanly).

- [ ] **Step 4: Run tests and style audit**

Run: `cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings && python3 /home/console-admin/.gemini/config/plugins/rust-pro/skills/rust-pro/scripts/google_rust_audit.py . --strict`
Expected: PASS (`0` errors, `0` warnings).

- [ ] **Step 5: Commit**

```bash
git add docs/superpowers/specs/2026-11-22-enence-inventory-clerk-design.md crates/label-core crates/label-inventory crates/label-agent-daemon
git commit -m "feat(core,inventory): support 1..=6 location box paths, exact lookup, and Snipe-IT location QR URLs"
```

---

### Task 2: JieLi `RcspAuth` (`E1` / `SAFER+`), RCSP Stream Decoder & Live `enence-probe` Gate

**Files:**
- Modify: `Cargo.toml`
- Modify: `crates/label-voice/Cargo.toml`
- Modify: `crates/label-voice/src/error.rs`
- Modify: `crates/label-voice/src/lib.rs`
- Create: `crates/label-voice/src/safer_plus.rs`
- Create: `crates/label-voice/src/rcsp.rs`
- Create: `crates/label-voice/src/rfcomm_linux.rs`
- Modify: `crates/label-agent-daemon/src/cli.rs`
- Modify: `crates/label-agent-daemon/src/app.rs`

**Interfaces:**
- Consumes: `VoiceError`
- Produces:
  - `pub fn bluetooth_e1(key: &[u8; 16], rand: &[u8; 16], bdaddr: &[u8; 6]) -> [u8; 16]` (`safer_plus.rs`)
  - `pub const RCSP_AUTH_KEY: [u8; 16]` (`06775f87918dd423005df1d8cf0c142b`), `pub const RCSP_AUTH_BDADDR: [u8; 6]` (`[0x11, 0x22, 0x33, 0x33, 0x22, 0x11]`)
  - `pub fn run_rcsp_mutual_auth<S: Read + Write>(stream: &mut S, host_rand: [u8; 16]) -> Result<(), VoiceError>` (`rcsp.rs`)
  - `pub struct RcspFrame { flag: u8, opcode: u8, payload: Vec<u8> }`, `pub enum EnenceButtonEvent { ButtonADown, ButtonAUp, ButtonBDown, ButtonBUp, VolumeUp, VolumeDown, Unknown(RcspFrame) }`, `pub struct RcspStreamDecoder` with `pub fn push_bytes(&mut self, chunk: &[u8]) -> Vec<EnenceButtonEvent>` (`rcsp.rs`)
  - `pub struct BluetoothMac([u8; 6])` (`FromStr` parsing `"84:82:51:0D:10:0A"`), `pub fn connect_rfcomm_channel(mac: BluetoothMac, channel: u8, timeout: Duration) -> Result<std::fs::File, VoiceError>` (`rfcomm_linux.rs`)

- [ ] **Step 1: Write failing tests for Bluetooth `E1` (`SAFER+`), 6-step `RcspAuth` mutual handshake, and split/coalesced `FE DC BA ... EF` RCSP stream decoding**

Add unit tests in `safer_plus.rs` and `rcsp.rs`:
```rust
#[test]
fn test_rcsp_mutual_auth_succeeds_with_matching_peer() {
    // Simulated Enence peer: receives 0x00||rand_app, replies 0x01||E1(K, rand_app, BDADDR),
    // expects 0x02||"pass", sends 0x00||rand_dev, expects 0x01||E1(K, rand_dev, BDADDR), sends 0x02||"pass".
    let mut mock_stream = MockDuplexPeer::new_valid_jieli_peer([0xAA; 16]);
    run_rcsp_mutual_auth(&mut mock_stream, [0x42; 16]).expect("mutual auth must pass");
}

#[test]
fn test_rcsp_stream_decoder_handles_split_and_coalesced_frames() {
    let mut dec = RcspStreamDecoder::new();
    // Frame 1 split across two reads + Frame 2 coalesced onto second read:
    let f1 = [0xFE, 0xDC, 0xBA, 0xC0, 0x01, 0x00, 0x01, 0xAA, 0xEF];
    let f2 = [0xFE, 0xDC, 0xBA, 0xC0, 0x02, 0x00, 0x02, 0xBB, 0xCC, 0xEF];
    assert!(dec.push_bytes(&f1[..4]).is_empty(), "partial frame must buffer");
    let mut combined = f1[4..].to_vec();
    combined.extend_from_slice(&f2);
    let events = dec.push_bytes(&combined);
    assert_eq!(events.len(), 2, "must emit both decoded frames: {events:?}");
}
```

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p label-voice`
Expected: FAIL (missing modules `safer_plus`, `rcsp`, `rfcomm_linux`).

- [ ] **Step 3: Implement `safer_plus.rs`, `rcsp.rs`, `rfcomm_linux.rs`, and `--enence-probe <MAC>`**

- Add `libc = "0.2"` and `getrandom = "0.2"` to workspace `Cargo.toml` and `crates/label-voice/Cargo.toml`.
- Implement standard Bluetooth Core Spec Vol 2, Part H, §E.1 (`SAFER+` 8-round `Ar`/`Ar'` + `E1` key expansion) in `safer_plus.rs` with zero `unsafe`.
- In `rcsp.rs`, implement the 6-step handshake from Quarkslab's specification:
  1. Write `[0x00]` + `host_rand` (`17 B`).
  2. Read `17 B`; verify header `0x01` and compare `resp[1..17]` against `bluetooth_e1(&RCSP_AUTH_KEY, &host_rand, &RCSP_AUTH_BDADDR)` (log exact hex mismatch in `VoiceError::BluetoothProtocol` if the firmware uses a variant S-box/endianness!).
  3. Write `[0x02, b'p', b'a', b's', b's']` (`5 B`).
  4. Read `17 B`; verify header `0x00` and extract `dev_rand = buf[1..17]`.
  5. Compute `ans = bluetooth_e1(&RCSP_AUTH_KEY, &dev_rand, &RCSP_AUTH_BDADDR)` and write `[0x01]` + `ans` (`17 B`).
  6. Read `5 B` (`[0x02, b'p', b'a', b's', b's']`).
- In `rfcomm_linux.rs` (`#[cfg(target_os = "linux")]`), encapsulate `libc::socket(AF_BLUETOOTH=31, SOCK_STREAM=1, BTPROTO_RFCOMM=3)` + `sockaddr_rc` (`rc_bdaddr` in little-endian Bluetooth byte order: `mac.0` reversed!) into `OwnedFd -> File` with full `GRS-008` `// JUSTIFICATION:` + 6-point `// SAFETY:` comments. Provide a stub returning `VoiceError` on non-Linux targets.
- Wire `--enence-probe <MAC>` in `cli.rs` / `app.rs` connecting to RFCOMM Channel 2, running `run_rcsp_mutual_auth`, and printing every incoming post-auth `RcspFrame` (`flag`, `opcode`, `payload` hex) for 30 seconds.

- [ ] **Step 4: Run unit tests, style audit, AND execute live hardware verification on `pc-1` (`84:82:51:0D:10:0A`)**

Run:
1. `cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings && python3 /home/console-admin/.gemini/config/plugins/rust-pro/skills/rust-pro/scripts/google_rust_audit.py . --strict`
2. Prompt user and run live probe on `pc-1`: `cargo run -p label-agent-daemon -- --enence-probe 84:82:51:0D:10:0A` while pressing `Button A`, `Button B`, `Vol+`, `Vol-`. Record the exact verified `(opcode, payload)` patterns into `RcspStreamDecoder::classify_frame` and pin them with a unit test `test_classify_verified_enence_button_frames`. *(If Step 2 reports a cipher vector mismatch, halt per Rule 20 and inspect the returned 16-byte oracle vector before proceeding.)*

- [ ] **Step 5: Commit**

```bash
git add Cargo.toml Cargo.lock crates/label-voice crates/label-agent-daemon
git commit -m "feat(voice): add JieLi RcspAuth handshake, RFCOMM channel 2 client, and verified Enence button decoder"
```

---

### Task 3: Earcon Synthesizer, `8/16/24 kHz` PCM Resampler & Headless ALSA Pipe Backend

**Files:**
- Create: `crates/label-voice/src/audio_dsp.rs`
- Create: `crates/label-voice/src/alsa_pipe.rs`
- Modify: `crates/label-voice/src/lib.rs`

**Interfaces:**
- Consumes: `VoiceError`
- Produces:
  - `pub enum EarconKind { ReadyToSpeak, StopCapture, PrintDispatched, ErrorTone, VolumeTick }`
  - `pub fn synthesize_earcon_pcm(kind: EarconKind, sample_rate_hz: u32) -> Vec<i16>` (`audio_dsp.rs`)
  - `pub fn resample_s16le(samples: &[i16], src_rate_hz: u32, dst_rate_hz: u32) -> Vec<i16>` (`audio_dsp.rs`)
  - `pub fn apply_gain_s16le(samples: &mut [i16], gain: f32)` (`audio_dsp.rs`, clamped `0.2..=1.5` with saturating `i16` bounds)
  - `pub trait AudioEndpoint: Send { fn ensure_warm(&mut self) -> Result<(), VoiceError>; fn read_capture_chunk(&mut self, buf: &mut [i16]) -> Result<usize, VoiceError>; fn write_playback_pcm(&mut self, samples_24k: &[i16]) -> Result<(), VoiceError>; fn flush_playback(&mut self); fn release_idle(&mut self); }` (`alsa_pipe.rs`)
  - `pub struct AlsaPipeEndpoint` (`arecord` `16 kHz` `S16_LE` + `aplay` `24 kHz` `S16_LE` raw pipes targeting configurable ALSA device string, e.g. `bluealsa:DEV=84:82:51:0D:10:0A,PROFILE=sco`)

- [ ] **Step 1: Write failing DSP and mock audio lifecycle tests**

```rust
#[test]
fn test_resample_s16le_8k_to_16k_and_24k_to_16k_lengths() {
    let src_8k = vec![1000_i16; 160]; // 20 ms @ 8 kHz
    let up_16k = resample_s16le(&src_8k, 8_000, 16_000);
    assert_eq!(up_16k.len(), 320);

    let src_24k = vec![-1000_i16; 480]; // 20 ms @ 24 kHz
    let down_16k = resample_s16le(&src_24k, 24_000, 16_000);
    assert_eq!(down_16k.len(), 320);
}

#[test]
fn test_apply_gain_saturates_without_wrapping() {
    let mut pcm = vec![28_000_i16, -28_000_i16];
    apply_gain_s16le(&mut pcm, 1.5);
    assert_eq!(pcm, vec![i16::MAX, i16::MIN]);
}
```

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p label-voice`
Expected: FAIL (missing `audio_dsp` and `alsa_pipe`).

- [ ] **Step 3: Implement `audio_dsp.rs` and `alsa_pipe.rs`**

- Implement linear-interpolated `resample_s16le`, saturating `apply_gain_s16le` (clamping `gain` to `0.2..=1.5`), and Hann-windowed sine-chime `synthesize_earcon_pcm` in `audio_dsp.rs`.
- Implement `AlsaPipeEndpoint` in `alsa_pipe.rs` managing child `/usr/bin/arecord` (`-q -D <capture_dev> -f S16_LE -r 16000 -c 1 -t raw`) and `/usr/bin/aplay` (`-q -D <playback_dev> -f S16_LE -r 24000 -c 1 -t raw`); `flush_playback` kills/restarts the `aplay` child immediately to drop queued ALSA ring-buffer audio on barge-in; `release_idle` terminates both child processes cleanly so `bluealsa` releases the Bluetooth HFP SCO link after `180 s` idle.

- [ ] **Step 4: Run tests and style audit**

Run: `cargo test -p label-voice && cargo clippy --workspace --all-targets -- -D warnings && python3 /home/console-admin/.gemini/config/plugins/rust-pro/skills/rust-pro/scripts/google_rust_audit.py . --strict`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/label-voice
git commit -m "feat(voice): add earcon synthesizer, s16le resampler, and headless ALSA pipe endpoint"
```

---

### Task 4: `snipeit-mcp` Streamable HTTP Client & Gemini Schema Sanitizer

**Files:**
- Create: `crates/label-inventory/src/mcp_client.rs`
- Modify: `crates/label-inventory/src/lib.rs`

**Interfaces:**
- Consumes: `InventoryError`, `ureq`, `serde_json::Value`
- Produces:
  - `pub const DEFAULT_MCP_URL: &str = "http://127.0.0.1:8000/mcp";`
  - `pub enum DestructiveToolPolicy { ExcludeDeletes, AllowAll }`
  - `pub struct McpToolDeclaration { name: String, description: String, gemini_parameters: Value }`
  - `pub fn sanitize_mcp_schema_for_gemini(schema: &Value) -> Value`
  - `pub trait McpBridge: Send + Sync { fn list_gemini_tools(&self, policy: DestructiveToolPolicy) -> Result<Vec<McpToolDeclaration>, InventoryError>; fn call_tool(&self, name: &str, arguments: &Value) -> Result<Value, InventoryError>; fn health_check(&self) -> bool; }`
  - `pub struct HttpMcpClient` (`POST /mcp` JSON-RPC 2.0 `initialize`, `tools/list`, `tools/call` tracking optional `Mcp-Session-Id` response header)

- [ ] **Step 1: Write failing tests for MCP JSON-Schema sanitization, `delete_*` filtering, and local TCP JSON-RPC round-trip**

```rust
#[test]
fn test_sanitize_mcp_schema_for_gemini_strips_unsupported_keywords_and_normalizes_nullable() {
    let raw = serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "serial": { "type": ["string", "null"], "description": "Optional serial" },
            "limit": { "type": "integer", "default": 20 }
        },
        "required": ["limit"]
    });
    let clean = sanitize_mcp_schema_for_gemini(&raw);
    assert!(clean.get("$schema").is_none());
    assert!(clean.get("additionalProperties").is_none());
    assert_eq!(clean["type"], "OBJECT");
    assert_eq!(clean["properties"]["serial"]["type"], "STRING");
    assert_eq!(clean["properties"]["serial"]["nullable"], true);
}
```
Also add an ephemeral `127.0.0.1:0` `TcpListener` test verifying `HttpMcpClient::list_gemini_tools(DestructiveToolPolicy::ExcludeDeletes)` drops `delete_asset` / `delete_location` while keeping `search_assets` and `create_location`, and forwards `Mcp-Session-Id` on `call_tool`.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p label-inventory`
Expected: FAIL (missing `mcp_client`).

- [ ] **Step 3: Implement `mcp_client.rs` and re-export in `crates/label-inventory/src/lib.rs`**

- Recursively remove `$schema`, `additionalProperties`, `$defs`, `definitions`, `default`, `examples`, and uppercase Gemini `type` strings (`OBJECT`, `STRING`, `INTEGER`, `NUMBER`, `BOOLEAN`, `ARRAY`), converting two-element `["<t>", "null"]` unions into `"type": "<T>", "nullable": true`.
- Filter out tool names starting with `"delete_"` when `DestructiveToolPolicy::ExcludeDeletes`.
- Implement `health_check(&self)` via `GET <origin>/healthz` (`2s` timeout).

- [ ] **Step 4: Run tests and style audit**

Run: `cargo test -p label-inventory && cargo clippy --workspace --all-targets -- -D warnings && python3 /home/console-admin/.gemini/config/plugins/rust-pro/skills/rust-pro/scripts/google_rust_audit.py . --strict`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/label-inventory
git commit -m "feat(inventory): add Streamable HTTP snipeit-mcp client and Gemini tool schema sanitizer"
```

---

### Task 5: Gemini 3.8 Live Bidirectional WebSocket Protocol & Session Client

**Files:**
- Modify: `Cargo.toml`
- Modify: `crates/label-voice/Cargo.toml`
- Create: `crates/label-voice/src/live_protocol.rs`
- Create: `crates/label-voice/src/live_client.rs`
- Modify: `crates/label-voice/src/lib.rs`

**Interfaces:**
- Consumes: `VoiceError`, `encode_base64` (`stt_client.rs`)
- Produces:
  - `pub const DEFAULT_GEMINI_LIVE_MODEL: &str = "models/gemini-3.8-live";`
  - `pub enum ClerkButtonMode { LabelIntake, InventoryClerk }`
  - `pub struct LiveToolCall { id: String, name: String, args: Value }`
  - `pub enum LiveServerEvent { SetupComplete, AudioPcm24k(Vec<i16>), InputTranscript(String), OutputTranscript(String), ToolCalls(Vec<LiveToolCall>), SessionResumptionHandle(String), Interrupted, TurnComplete, GoAway }`
  - `pub fn build_setup_json(model: &str, system_prompt: &str, function_declarations: &[Value], resume_handle: Option<&str>) -> Value`
  - `pub fn build_mode_context_json(mode: ClerkButtonMode) -> Value` (`clientContent` with `role: "user"`, `turnComplete: false`)
  - `pub fn build_activity_start_json() -> Value`, `pub fn build_pcm_16k_json(pcm_s16le: &[i16]) -> Value`, `pub fn build_activity_end_json() -> Value`, `pub fn build_tool_response_json(id: &str, name: &str, result: &Value) -> Value`
  - `pub fn parse_server_message(json_text: &str) -> Result<Vec<LiveServerEvent>, VoiceError>`
  - `pub trait LiveSession: Send { fn send_json(&mut self, msg: &Value) -> Result<(), VoiceError>; fn try_recv_events(&mut self, timeout: Duration) -> Result<Vec<LiveServerEvent>, VoiceError>; fn close(&mut self); }`
  - `pub struct TungsteniteLiveSession`

- [ ] **Step 1: Write failing tests for setup JSON (`automaticActivityDetection.disabled: true`, `NON_BLOCKING` tools), Base64 s16le PCM round-trip, and multi-part `serverContent` + `toolCall` parsing**

```rust
#[test]
fn test_parse_server_event_extracts_multipart_audio_and_tool_calls() {
    let raw = serde_json::json!({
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
    }).to_string();
    let events = parse_server_message(&raw).expect("valid server frame");
    assert_eq!(events.len(), 4, "2 audio chunks + 1 transcript + 1 toolCall batch: {events:?}");
}
```

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p label-voice`
Expected: FAIL (missing `live_protocol` and `live_client`).

- [ ] **Step 3: Add `tungstenite` (`rustls-tls-webpki-roots`) and implement `live_protocol.rs` and `live_client.rs`**

- Add `tungstenite = { version = "0.24", default-features = false, features = ["rustls-tls-webpki-roots"] }` to workspace `Cargo.toml` and `crates/label-voice/Cargo.toml`.
- Implement RFC 4648 `decode_base64` (complementing `encode_base64`) and all `BidiGenerateContent` builders/parsers in `live_protocol.rs`:
  - `setup` sets `generationConfig.responseModalities = ["AUDIO"]`, `realtimeInputConfig.automaticActivityDetection.disabled = true`, `inputAudioTranscription = {}`, `outputAudioTranscription = {}`, `contextWindowCompression = {"slidingWindow": {}}`, `sessionResumption` (`{"handle": h}` or `{}`), and marks every tool declaration `"behavior": "NON_BLOCKING"`.
  - `build_activity_start_json()` emits `{"realtimeInput": {"activityStart": {}}}` and `build_activity_end_json()` emits `{"realtimeInput": {"activityEnd": {}}}` (never `audioStreamEnd`).
- Implement `TungsteniteLiveSession` in `live_client.rs` connecting to `wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent?key={api_key}` with non-blocking/read-timeout socket polling so capture and playback interleave smoothly without deadlocks.

- [ ] **Step 4: Run tests and style audit**

Run: `cargo test -p label-voice && cargo clippy --workspace --all-targets -- -D warnings && python3 /home/console-admin/.gemini/config/plugins/rust-pro/skills/rust-pro/scripts/google_rust_audit.py . --strict`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add Cargo.toml Cargo.lock crates/label-voice
git commit -m "feat(voice): add Gemini 3.8 Live WebSocket protocol codec and tungstenite session client"
```

---

### Task 6: Enence Clerk Coordinator State Machine, `print_box_label` Tool & Daemon Integration

**Files:**
- Create: `crates/label-agent-daemon/src/clerk.rs`
- Modify: `crates/label-agent-daemon/src/cli.rs`
- Modify: `crates/label-agent-daemon/src/app.rs`
- Modify: `crates/label-agent-daemon/src/main.rs`

**Interfaces:**
- Consumes: Tasks 1–5 (`InventoryRepository`, `McpBridge`, `EnenceButtonEvent`, `AudioEndpoint`, `LiveSession`, `SpoolManager`, `PrintTransport`)
- Produces:
  - `pub(crate) struct ClerkRuntimeStatus { enence_connected: bool, mcp_healthy: bool, live_session_warm: bool }`
  - `pub(crate) struct ClerkCoordinator<A: AudioEndpoint, L: LiveSessionFactory, M: McpBridge, R: InventoryRepository, P: PrintTransport>` (`clerk.rs`)
  - Extended `CliOptions` (`enence_mac: Option<String>` via `--enence-mac` / `LABEL_AGENT_ENENCE_MAC`, `mcp_url: String` via `--mcp-url` / `LABEL_AGENT_MCP_URL`, `alsa_device: Option<String>` via `--alsa-device` / `LABEL_AGENT_ALSA_DEVICE`, `idle_timeout_secs: u64` via `--idle-timeout-secs` / `LABEL_AGENT_IDLE_TIMEOUT_SECS` default `180`)

- [ ] **Step 1: Write failing state-machine tests in `crates/label-agent-daemon/src/clerk.rs`**

Cover with deterministic mocks (`MockAudioEndpoint`, `MockLiveSession`, `MockMcpBridge`, `DemoInventoryRepository`, `DryRunTransport`):
1. `test_button_a_cold_wake_opens_audio_and_live_ws_plays_ready_earcon_and_prints_label`: `ButtonADown` -> warms `AudioEndpoint` + connects `LiveSession` -> plays `EarconKind::ReadyToSpeak` -> injects `ClerkButtonMode::LabelIntake` + `activityStart` + PCM -> `ButtonAUp` (`>= 250 ms`) -> sends `activityEnd` -> executes `print_box_label("BOX-042")` against live repository + `DryRunTransport` -> returns `toolResponse` -> streams `24 kHz` reply audio.
2. `test_button_b_routes_snipeit_mcp_tool_call_and_reuses_warm_session`: `ButtonBDown` within `180 s` reuses the open `LiveSession` (`0` reconnects), injects `ClerkButtonMode::InventoryClerk`, routes `search_assets` to `MockMcpBridge::call_tool`, and returns `toolResponse`.
3. `test_short_tap_during_playback_flushes_audio_without_sending_turn`: `ButtonADown` followed `100 ms` later by `ButtonAUp` while `is_playing == true` calls `audio.flush_playback()` and sends `0` `activityEnd` turns.
4. `test_idle_timeout_180s_releases_audio_sco_and_closes_live_ws`: advancing clock past `180 s` calls `audio.release_idle()`, `live.close()`, and clears `resume_handle`.

- [ ] **Step 2: Run tests to verify failure**

Run: `cargo test -p label-agent-daemon`
Expected: FAIL (missing `clerk` module and new `CliOptions` flags).

- [ ] **Step 3: Implement `clerk.rs`, CLI flags, and `/healthz` telemetry**

- Implement `ClerkCoordinator` in `clerk.rs` with system instructions enforcing the approved Snipe-IT domain rules (nested Locations down to Box, Assets inside Box, asking one concise spoken question at a time for missing Location/Model fields on Button A, offering label reprint when box contents change on Button B, confirming before ambiguous edits).
- Register local `print_box_label` (`box_code: STRING`, `copies: INTEGER`) alongside `McpBridge::list_gemini_tools(DestructiveToolPolicy::ExcludeDeletes)`. `print_box_label` always calls `repo.find_location_by_code`, `repo.resolve_container_lineage`, and `repo.list_assets_in_location` fresh at invocation time before `compile_bt320_tspl`.
- Resolve Gemini API key from `GEMINI_API_KEY` with fallback to `STT_API_KEY`.
- Spawn the background Enence RFCOMM reconnect + `ClerkCoordinator` thread in `--daemon` mode when `enence_mac` is configured, exposing shared `ClerkRuntimeStatus` in `GET /healthz` (`"enence_connected":bool,"mcp_healthy":bool,"live_session_warm":bool`) while keeping all existing `/healthz` keys unchanged.

- [ ] **Step 4: Run full workspace verification & `aarch64-unknown-linux-gnu` release cross-compile**

Run:
```bash
cargo fmt --all -- --check
python3 /home/console-admin/.gemini/config/plugins/rust-pro/skills/rust-pro/scripts/google_rust_audit.py . --strict
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo build --release --target aarch64-unknown-linux-gnu
```
Expected: All pass (`0` warnings, `0` audit violations, `target/aarch64-unknown-linux-gnu/release/label-agent` built).

- [ ] **Step 5: Commit**

```bash
git add crates/label-agent-daemon
git commit -m "feat(daemon): integrate Enence two-button Gemini 3.8 Live inventory and label clerk"
```

---

### Task 7: `sbc-lepotato` (`10.0.0.68`) Provisioning, `snipeit-mcp` Sidecar, `UGREEN BT6.0` Migration & Live Certification

**Files:**
- Modify: `deploy/systemd/label-agent.service`
- Modify: `deploy/lepotato-prep-checklist.md`

**Interfaces:**
- Consumes: `target/aarch64-unknown-linux-gnu/release/label-agent`, `/home/console-admin/Github/Inventory-Server/MCPServer`

- [ ] **Step 1: Update `deploy/systemd/label-agent.service` and `deploy/lepotato-prep-checklist.md`**

- In `deploy/systemd/label-agent.service`: add `bluetooth` to `SupplementaryGroups=lp audio bluetooth`, ensure `AF_BLUETOOTH` is permitted if `RestrictAddressFamilies` is present, and document `LABEL_AGENT_ENENCE_MAC=84:82:51:0D:10:0A` + `LABEL_AGENT_MCP_URL=http://127.0.0.1:8000/mcp`.
- Verify unit syntax locally (`systemd-analyze verify` or config inspection) and commit repo deployment updates:
```bash
git add deploy/systemd/label-agent.service deploy/lepotato-prep-checklist.md
git commit -m "chore(deploy): configure label-agent systemd unit and runbook for Enence Bluetooth and snipeit-mcp"
```

- [ ] **Step 2: Cross-compile and deploy `snipeit-mcp` (`aarch64-unknown-linux-gnu`) + `bluez`/`bluez-alsa-utils` on `10.0.0.68`**

- Build `snipeit-mcp` in `/home/console-admin/Github/Inventory-Server/MCPServer` (`cargo build --release --target aarch64-unknown-linux-gnu`), copy binary to `10.0.0.68:/opt/MCPServer/bin/snipeit-mcp`, configure `snipeit-mcp.service` (`127.0.0.1:8000`, `SNIPEIT_URL=https://inventory.molinadeveloping.com`, `MCP_ENABLE_LOGISTICS=true`), and install `bluez` + `bluez-alsa-utils` (`bluealsa -p hfp-ag -p a2dp-source`) on `10.0.0.68`.

- [ ] **Step 3: User Checkpoint — Populate Secrets & Migrate `UGREEN BT6.0 Adapter` (`33fa:0012`) to `10.0.0.68`**

- Pause and request the user to:
  1. Populate `SNIPEIT_API_KEY` and `GEMINI_API_KEY` in `/etc/label-agent/label-agent.env` (`0600`) on `10.0.0.68` (and `/etc/snipeit-mcp.env`).
  2. Unplug `UGREEN BT6.0 Adapter` (`33fa:0012`) from `pc-1` and plug it into `sbc-lepotato` (`10.0.0.68`) alongside the powered-on `BT320` printer.
- Copy `/var/lib/bluetooth/04:7F:0E:01:21:B3/84:82:51:0D:10:0A` from `pc-1` to `10.0.0.68` (`Trusted=true`), restart `bluetooth.service` + `bluealsa.service`, and confirm `bluetoothctl info 84:82:51:0D:10:0A` shows `Connected: yes` on `10.0.0.68`.

- [ ] **Step 4: Deploy `label-agent` to `10.0.0.68` and run end-to-end live verification**

- Stage `/usr/local/bin/label-agent` (backing up prior binary per Rule 30/35), update `/etc/systemd/system/label-agent.service`, `systemctl daemon-reload && systemctl restart snipeit-mcp label-agent`.
- Verify:
  1. `curl -sS http://127.0.0.1:8090/healthz` on `10.0.0.68` returns `"status":"ok"`, `"enence_connected":true`, `"mcp_healthy":true`.
  2. Live **Button B** press: ask an inventory question against `https://inventory.molinadeveloping.com` and confirm spoken response on the Enence speaker.
  3. Live **Button A** press: intake/update a box and confirm a `59 mm × 102 mm` `TSPL2` label prints on `/dev/bt320-printer` with live Snipe-IT contents and `/locations/<id>` QR code.
