# MUAMA Enence Standalone Inventory & Label Clerk — Design Specification

- **Date**: 2026-11-22
- **Status**: Approved
- **Primary Workspace**: `/home/console-admin/Github/Label-Agent` (with sidecar `/home/console-admin/Github/Inventory-Server/MCPServer`)
- **Target Appliance**: `sbc-lepotato` (`10.0.0.68`, Libre Computer `AML-S905X-CC`, `aarch64` Debian 13 `trixie`)
- **Bluetooth Peripheral**: `MUAMA Enence` (`84:82:51:0D:10:0A`, ZhuHai JieLi `AC69xx`, Classic BR/EDR)
- **Bluetooth Radio**: `UGREEN BT6.0 Adapter` (`33fa:0012`, tested on `pc-1` in Phase 1 then moved permanently to `10.0.0.68`)
- **Thermal Printer**: `BT320` (`0fe6:811e`, `/dev/bt320-printer`, `59 mm × 102 mm` `TSPL2`)
- **Inventory Backend**: Snipe-IT (`https://inventory.molinadeveloping.com`)

---

## 1. Intent and Why

Turn `sbc-lepotato` (`10.0.0.68`) and the handheld `MUAMA Enence` into a dedicated, always-on, standalone **eyes-free Snipe-IT inventory and thermal label clerk** that works when `pc-1` is powered off.

- **Button A ("Me" — Label Creation, Box Intake & Reprint)**: Push-to-talk dedicated to creating, populating, and reprinting `59 mm × 102 mm` `BT320` box labels. Creating a label doubles as structured Snipe-IT intake: if required fields are missing (parent shelf/room location, box name, or asset model), the clerk asks concise spoken follow-up questions over the Enence speaker across turns until the Snipe-IT records are created/updated, then prints the label. When items are added to or removed from an already-labeled box, Button A updates Snipe-IT and reprints a fresh label from live box contents.
- **Button B ("Other" — Inventory Clerk Q&A & Logistics)**: Push-to-talk dedicated to natural-language Snipe-IT questions and logistics (finding items, listing box contents, checking out/relocating assets or boxes, checking counts) via `snipeit-mcp`'s 44 tools, speaking concise answers through the Enence speaker.

---

## 2. Snipe-IT Domain Model (`inventory.molinadeveloping.com`)

Everything above an individual item is modeled as a nested **Snipe-IT Location**, and every item inside a box is a **Snipe-IT Asset** assigned/checked out to that box's Location:

`Building (Location) -> [Floor (Optional Location)] -> Room (Location) -> Shelving Unit (Location) -> Shelf (Location) -> Box (Location) -> Assets`

### Domain Rules & Approved Engineering Calls
1. **Taxonomy Depth (`1..=6` Levels)**: `crates/label-core/src/taxonomy.rs` previously required exact depth `6`. Because real paths such as `Building -> Room -> Shelving Unit -> Shelf -> Box` are **5 levels** (and room/rack boxes may be `1..=6` levels), `LocationPath` and `SnipeItClient::resolve_container_lineage` accept any valid non-empty location chain of **`1..=6` levels** ending at the target Box Location.
2. **Box Contents**: `print_box_label` queries Snipe-IT live for all **Assets** located at `box_location_id` (and permits printing newly created empty boxes with `0` assets).
3. **QR Code Target**: Point printed box QR codes to `https://inventory.molinadeveloping.com/locations/<box_location_id>` when resolved against live Snipe-IT (retaining `/<box_code>` fallback in offline `--dry-run` mode) so scanning a label opens that Box Location directly in Snipe-IT.
4. **Voice Intake Defaults**:
   - When adding an Asset to a Box on Button A, the clerk searches existing Snipe-IT Models and Categories first.
   - If a single Model matches, it uses Snipe-IT's auto-increment `asset_tag` (unless the user spoke a specific tag/serial) and the default deployable Status Label, then checks the Asset out to the Box Location.
   - If the Box Location, parent Shelf/Room, or Asset Model does not exist yet (or matches multiple candidates), the clerk asks **one short spoken question at a time** and creates the missing Location/Model upon confirmation before calling `print_box_label`.

---

## 3. Goals, Non-Goals, and Anti-Goals

- **Goals**:
  - `~0.5–1.0 s` post-release voice turnaround via **Gemini 3.8 Live** (`models/gemini-3.8-live`) bidirectional WebSockets + `< 1 ms` localhost `snipeit-mcp` (`127.0.0.1:8000/mcp`).
  - `< 60 MiB` total RAM across `label-agent`, `snipeit-mcp`, and `bluealsa` on `sbc-lepotato`, with `100%` Google Rust Style Guide compliance (`0` Clippy warnings, `google_rust_audit.py --strict`, `#![forbid(unsafe_code)]` on domain crates and `GRS-008`-audited minimal `OwnedFd` encapsulation if `AF_BLUETOOTH` RFCOMM is bound directly via `libc`).
  - Shared multi-turn session state across Button A and Button B (`180 s` sliding idle window) so follow-up answers and *"reprint that box"* work seamlessly across buttons.
- **Non-Goals**:
  - Rewriting `snipeit-mcp`'s 44 Snipe-IT tools inside `label-inventory`.
  - Running CPU Whisper or local LLMs on the `AML-S905X-CC` Cortex-A53.
- **Anti-Goals**:
  - Printing cached/stale item lists instead of querying Snipe-IT live at print time.
  - Silent button presses without audible earcons.
  - Executing `delete_*` or ambiguous multi-match edits without spoken confirmation.
  - Holding an idle cloud WebSocket open 24/7 or clipping opening syllables on cold wake.

---

## 4. Approaches Considered

| Approach | Summary | Tradeoffs | Decision |
| :--- | :--- | :--- | :--- |
| **1. HTTPS WAV + `snipeit-mcp` + `piper` TTS** | Upload full WAV after release to `gemini-2.5-flash`, run MCP tools, synthesize speech on CPU with `piper`. | Lower audio-token cost (~`$0` TTS), but `~1.5–2.8 s` post-release delay and `~80–120 MiB` RAM + Cortex-A53 TTS CPU bursts. | Rejected |
| **2. `gemini-3.8-live` WebSocket + Localhost `snipeit-mcp`** | Stream `16 kHz` PCM during button hold to `models/gemini-3.8-live` (`automaticActivityDetection.disabled = true`), execute MCP + `print_box_label` tools, stream `24 kHz` voice back to `bluealsa`. | **Fastest (`~0.5–1.0 s`)** and **lightest (`~15–30 MiB` RAM, near-zero CPU)** while keeping `Label-Agent` and `Inventory-Server` decoupled. Slightly higher cloud audio-token cost. | **Selected** |
| **3. Edge `candle` Whisper + LLM + `piper`** | Run Whisper on Cortex-A53 CPU first, then LLM + MCP + `piper`. | `5–10 s` latency (`3–8 s` CPU Whisper bottleneck) and `400–700 MiB` RAM. | Rejected |

---

## 5. System Architecture & Runtime Lifecycle

### 5.1 Bluetooth `RcspAuth` & Phase 1 Verification Gate
- **RFCOMM Channel 2 Unlock**: Connect safe Rust RFCOMM stream to `(84:82:51:0D:10:0A, 2)` and execute the 5-step JieLi `RcspAuth` exchange (`0x00 + rand16` -> `0x01 + challenge16` -> `0x02 + "pass"` -> `0x00 + ack16` -> `0x01 + H(key, challenge, bdaddr)` with key `06775f87918dd423005df1d8cf0c142b`).
- **Phase 1 Live Probe (`pc-1`)**: Before moving `UGREEN BT6.0 Adapter` (`33fa:0012`) to `10.0.0.68`, run `label-agent enence-probe --mac 84:82:51:0D:10:0A` on `pc-1` to empirically verify `RcspAuth` and record the exact hex frames for `Button A Down/Up`, `Button B Down/Up`, `Vol+`, and `Vol-`.

### 5.2 HFP SCO Audio & Cold-Wake Lifecycle
- **During `180 s` Active Window**: Hold both the `bluealsa` HFP SCO audio link and the `gemini-3.8-live` WebSocket open so multi-turn follow-up presses capture at `t = 0 ms` with zero profile-switching or TLS handshake delay.
- **After `180 s` Idle**: Release HFP SCO (preserving Enence battery standby) and close the Gemini Live WebSocket (zero idle cloud usage; clear `sessionResumption` handle).
- **Cold First Press**: Open HFP eSCO (`~250 ms`) and connect the Gemini Live WebSocket (`~300 ms`) in parallel, playing the rising `"ready to speak"` earcon immediately once eSCO capture is live so opening syllables are never clipped.
- **Barge-In & Short Taps**: Pressing Button A or B while the clerk is speaking immediately flushes playback; releases `< 250 ms` without speech act purely as `"stop speaking"` (or are ignored if already silent). `Vol+` / `Vol-` adjust software playback gain (`0.2×–1.5×`).

### 5.3 Gemini 3.8 Live & MCP Tool Bridge
- **Endpoint**: `wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent?key=<API_KEY>` (`GEMINI_API_KEY` or fallback `STT_API_KEY`).
- **Setup**: `model: "models/gemini-3.8-live"`, `responseModalities: ["AUDIO"]`, `realtimeInputConfig.automaticActivityDetection.disabled: true`, `inputAudioTranscription: {}`, `outputAudioTranscription: {}`, `sessionResumption: {}`, `contextWindowCompression: { slidingWindow: {} }`.
- **Mode Injection**: Before `activityStart` on each press, send `clientContent` (`role: "user"`, `turnComplete: false`) tagging either `BUTTON_A (Label & Box Intake / Reprint)` or `BUTTON_B (Inventory Clerk Q&A & Logistics)`.
- **Tools**: Non-destructive tools loaded from `snipeit-mcp` (`POST http://127.0.0.1:8000/mcp` `tools/list`, `behavior: "NON_BLOCKING"`; `delete_*` tools excluded by default unless explicitly enabled) plus `Label-Agent`'s local `print_box_label(box_code, copies)` tool.

### 5.4 `sbc-lepotato` (`10.0.0.68`) Provisioning & Dongle Migration
1. Populate `SNIPEIT_API_KEY` and `GEMINI_API_KEY` in `/etc/label-agent/label-agent.env` (`0600` root-owned, never logged or committed).
2. Install `bluez` and `bluez-alsa-utils` on `10.0.0.68`; configure `bluealsa.service` (`-p hfp-ag -p a2dp-source`).
3. Cross-compile and deploy `snipeit-mcp` (`aarch64`) to `/opt/MCPServer/bin/snipeit-mcp` (`127.0.0.1:8000`, `MCP_ENABLE_LOGISTICS=true`, `SNIPEIT_URL=https://inventory.molinadeveloping.com`).
4. Move `UGREEN BT6.0 Adapter` (`33fa:0012`) from `pc-1` to `10.0.0.68` and migrate the BlueZ bond directory (`/var/lib/bluetooth/<ctrl_mac>/84:82:51:0D:10:0A`, setting `Trusted=true`) so the Enence auto-connects to `10.0.0.68` without re-pairing.
5. Deploy updated `label-agent` (`aarch64`) and verify end-to-end Button A (intake + `BT320` print/reprint) and Button B (Snipe-IT Q&A) with `pc-1` Bluetooth disconnected.

---

## 6. Left to the Builder

- Crate/module structure inside `Label-Agent` and choice of ALSA PCM binding (`alsa`/`cpal` multiarch vs. persistent `arecord`/`aplay` raw PCM pipes to `bluealsa`) for cleanest `aarch64-unknown-linux-gnu` cross-builds under `unsafe_code = "forbid"`.
- Pure-Rust `8/16/24 kHz` linear resampler, earcon synthesis envelopes, MCP-to-Gemini JSON-Schema sanitizer, and additive `/healthz` telemetry fields (`enence_connected`, `mcp_healthy`, `live_session_state`).
