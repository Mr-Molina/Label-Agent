//! `JieLi` `RcspAuth` mutual handshake and `FE DC BA ... EF` RCSP stream
//! decoder.

use std::collections::HashMap;
use std::env;
use std::fmt::Write as _;
use std::io::Read;
use std::io::Write;

use crate::error::VoiceError;
use crate::safer_plus::bluetooth_e1;
use crate::safer_plus::safer_plus_ar;
use crate::safer_plus::safer_plus_ar_prime;

/// Hardcoded 16-byte `JieLi` `RcspAuth` link key.
pub const RCSP_AUTH_KEY: [u8; 16] = [
    0x06, 0x77, 0x5f, 0x87, 0x91, 0x8d, 0xd4, 0x23, 0x00, 0x5d, 0xf1, 0xd8, 0xcf, 0x0c, 0x14, 0x2b,
];

/// Hardcoded 6-byte `JieLi` `RcspAuth` Bluetooth device address.
pub const RCSP_AUTH_BDADDR: [u8; 6] = [0x11, 0x22, 0x33, 0x33, 0x22, 0x11];

/// Environment variable overriding hex button mapping rules.
pub const ENENCE_BTN_MAP_ENV: &str = "LABEL_AGENT_ENENCE_BTN_MAP";

/// Environment variable overriding the 16-byte `RcspAuth` link key (32 hex).
pub const RCSP_KEY_HEX_ENV: &str = "LABEL_AGENT_RCSP_KEY_HEX";

/// Environment variable setting `"passive"` or custom hex init bytes.
pub const ENENCE_INIT_HEX_ENV: &str = "LABEL_AGENT_ENENCE_INIT_HEX";

/// `JieLi` RCSP opcode for speech capture start notification.
pub const CMD_RECEIVE_SPEECH_START: u8 = 0x04;

/// `JieLi` RCSP opcode for speech capture stop notification.
pub const CMD_RECEIVE_SPEECH_STOP: u8 = 0x05;

/// `JieLi` RCSP opcode for translation mode notification (`op=0x02`).
pub const CMD_TRANSLATION_MODE: u8 = 0x34;

const FRAME_MAGIC: [u8; 3] = [0xFE, 0xDC, 0xBA];
const FRAME_END: u8 = 0xEF;
const PASS_ACK: [u8; 5] = [0x02, b'p', b'a', b's', b's'];
const MAX_FRAME_PAYLOAD: usize = 4096;

/// RFCOMM handshake strategy for connecting to `JieLi` / Enence peers.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RcspHandshakeMode {
    /// 6-step `RcspAuth` using `E1(link_key, rand, bdaddr)`.
    MutualE1 {
        /// 16-byte `SAFER+` link key.
        link_key: [u8; 16],
        /// 6-byte Bluetooth device address passed to `E1`.
        bdaddr: [u8; 6],
    },
    /// Send raw vendor initialization bytes once after RFCOMM connect.
    CustomInit(Vec<u8>),
    /// Do not transmit handshake bytes; read incoming RFCOMM stream passively.
    Passive,
}

impl RcspHandshakeMode {
    /// Resolves handshake mode from `LABEL_AGENT_ENENCE_INIT_HEX` or
    /// `LABEL_AGENT_RCSP_KEY_HEX`, defaulting to stock `MutualE1`.
    ///
    /// # Errors
    /// Returns [`VoiceError::BluetoothProtocol`] if either env var is invalid.
    pub fn from_env() -> Result<Self, VoiceError> {
        let init_val = env::var(ENENCE_INIT_HEX_ENV).ok();
        let key_val = env::var(RCSP_KEY_HEX_ENV).ok();
        Self::from_env_values(init_val.as_deref(), key_val.as_deref())
    }

    /// Parses handshake mode from explicit optional environment string values.
    ///
    /// # Errors
    /// Returns [`VoiceError::BluetoothProtocol`] if hex parsing fails.
    pub fn from_env_values(
        init_hex: Option<&str>,
        rcsp_key_hex: Option<&str>,
    ) -> Result<Self, VoiceError> {
        if let Some(raw_init) = init_hex {
            let trimmed = raw_init.trim();
            if !trimmed.is_empty() {
                if trimmed.eq_ignore_ascii_case("passive") {
                    return Ok(Self::Passive);
                }
                let bytes = parse_hex_bytes(trimmed)?;
                return Ok(Self::CustomInit(bytes));
            }
        }
        if let Some(raw_key) = rcsp_key_hex {
            let trimmed = raw_key.trim();
            if !trimmed.is_empty() {
                let bytes = parse_hex_bytes(trimmed)?;
                let link_key: [u8; 16] =
                    bytes
                        .try_into()
                        .map_err(|bad: Vec<u8>| VoiceError::BluetoothProtocol {
                            message: format!(
                                "{RCSP_KEY_HEX_ENV} must decode to 16 bytes (32 hex), got {}",
                                bad.len()
                            ),
                        })?;
                return Ok(Self::MutualE1 {
                    link_key,
                    bdaddr: RCSP_AUTH_BDADDR,
                });
            }
        }
        Ok(Self::MutualE1 {
            link_key: RCSP_AUTH_KEY,
            bdaddr: RCSP_AUTH_BDADDR,
        })
    }
}

/// Decoded RCSP frame (`FE DC BA flag opcode len_be16 payload EF`).
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RcspFrame {
    flag: u8,
    opcode: u8,
    payload: Vec<u8>,
}

impl RcspFrame {
    /// Constructs a new [`RcspFrame`].
    #[must_use]
    pub fn new(flag: u8, opcode: u8, payload: Vec<u8>) -> Self {
        Self {
            flag,
            opcode,
            payload,
        }
    }

    /// Returns the frame flag byte.
    #[must_use]
    pub fn flag(&self) -> u8 {
        self.flag
    }

    /// Returns the frame opcode byte.
    #[must_use]
    pub fn opcode(&self) -> u8 {
        self.opcode
    }

    /// Returns the frame payload slice.
    #[must_use]
    pub fn payload(&self) -> &[u8] {
        &self.payload
    }

    /// Returns `true` when this frame is `CMD_TRANSLATION_MODE` (`0x34`) with
    /// `op=0x02` mode notification payload prefix.
    #[must_use]
    pub fn is_translation_mode_notification(&self) -> bool {
        self.opcode == CMD_TRANSLATION_MODE && self.payload.first().copied() == Some(0x02)
    }
}

/// Physical button events decoded from `JieLi` RCSP notifications.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnenceButtonEvent {
    /// Primary Button A pressed down.
    ButtonADown,
    /// Primary Button A released.
    ButtonAUp,
    /// Secondary Button B pressed down.
    ButtonBDown,
    /// Secondary Button B released.
    ButtonBUp,
    /// Volume up button pressed.
    VolumeUp,
    /// Volume down button pressed.
    VolumeDown,
    /// Any unrecognized or non-button RCSP frame.
    Unknown(RcspFrame),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ButtonPattern {
    flag: Option<u8>,
    opcode: u8,
    payload: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RawPrefixRule {
    prefix: Vec<u8>,
    kind: ButtonKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ButtonKind {
    ButtonADown,
    ButtonAUp,
    ButtonBDown,
    ButtonBUp,
    VolumeUp,
    VolumeDown,
}

impl ButtonKind {
    fn from_label(label: &str) -> Option<Self> {
        match label.trim().to_ascii_lowercase().as_str() {
            "buttonadown" | "button_a_down" | "a_down" => Some(Self::ButtonADown),
            "buttonaup" | "button_a_up" | "a_up" => Some(Self::ButtonAUp),
            "buttonbdown" | "button_b_down" | "b_down" => Some(Self::ButtonBDown),
            "buttonbup" | "button_b_up" | "b_up" => Some(Self::ButtonBUp),
            "volumeup" | "volume_up" | "vol_up" | "vol+" => Some(Self::VolumeUp),
            "volumedown" | "volume_down" | "vol_down" | "vol-" => Some(Self::VolumeDown),
            _ => None,
        }
    }

    fn to_event(self) -> EnenceButtonEvent {
        match self {
            Self::ButtonADown => EnenceButtonEvent::ButtonADown,
            Self::ButtonAUp => EnenceButtonEvent::ButtonAUp,
            Self::ButtonBDown => EnenceButtonEvent::ButtonBDown,
            Self::ButtonBUp => EnenceButtonEvent::ButtonBUp,
            Self::VolumeUp => EnenceButtonEvent::VolumeUp,
            Self::VolumeDown => EnenceButtonEvent::VolumeDown,
        }
    }
}

/// Incremental RCSP stream decoder buffering split and coalesced frames.
#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct RcspStreamDecoder {
    buffer: Vec<u8>,
    mappings: HashMap<ButtonPattern, ButtonKind>,
    raw_prefixes: Vec<RawPrefixRule>,
}

impl Default for RcspStreamDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl RcspStreamDecoder {
    /// Creates a [`RcspStreamDecoder`] with default `JieLi` key mappings.
    #[must_use]
    pub fn new() -> Self {
        Self {
            buffer: Vec::new(),
            mappings: default_button_mappings(),
            raw_prefixes: Vec::new(),
        }
    }

    /// Creates a [`RcspStreamDecoder`] applying `LABEL_AGENT_ENENCE_BTN_MAP`.
    ///
    /// # Errors
    /// Returns [`VoiceError::BluetoothProtocol`] if the env mapping is malformed.
    pub fn from_env() -> Result<Self, VoiceError> {
        let mut decoder = Self::new();
        if let Ok(spec) = env::var(ENENCE_BTN_MAP_ENV) {
            if !spec.trim().is_empty() {
                decoder.apply_mapping_spec(&spec)?;
            }
        }
        Ok(decoder)
    }

    /// Creates a [`RcspStreamDecoder`] from an explicit mapping override spec.
    ///
    /// # Errors
    /// Returns [`VoiceError::BluetoothProtocol`] if `spec` is malformed.
    pub fn with_mapping_spec(spec: &str) -> Result<Self, VoiceError> {
        let mut decoder = Self::new();
        if !spec.trim().is_empty() {
            decoder.apply_mapping_spec(spec)?;
        }
        Ok(decoder)
    }

    fn apply_mapping_spec(&mut self, spec: &str) -> Result<(), VoiceError> {
        let (frame_rules, raw_rules) = parse_button_map_spec(spec)?;
        for (pattern, kind) in frame_rules {
            self.mappings.insert(pattern, kind);
        }
        self.raw_prefixes.extend(raw_rules);
        self.raw_prefixes
            .sort_by(|a, b| b.prefix.len().cmp(&a.prefix.len()));
        Ok(())
    }

    /// Classifies a single decoded [`RcspFrame`] into an [`EnenceButtonEvent`].
    #[must_use]
    pub fn classify_frame(&self, frame: &RcspFrame) -> EnenceButtonEvent {
        let exact_flag = ButtonPattern {
            flag: Some(frame.flag),
            opcode: frame.opcode,
            payload: frame.payload.clone(),
        };
        if let Some(&kind) = self.mappings.get(&exact_flag) {
            return kind.to_event();
        }
        let any_flag = ButtonPattern {
            flag: None,
            opcode: frame.opcode,
            payload: frame.payload.clone(),
        };
        if let Some(&kind) = self.mappings.get(&any_flag) {
            return kind.to_event();
        }
        match frame.opcode {
            CMD_RECEIVE_SPEECH_START => EnenceButtonEvent::ButtonADown,
            CMD_RECEIVE_SPEECH_STOP => EnenceButtonEvent::ButtonAUp,
            _ => EnenceButtonEvent::Unknown(frame.clone()),
        }
    }

    /// Pushes received stream bytes and returns all decoded button events.
    pub fn push_bytes(&mut self, chunk: &[u8]) -> Vec<EnenceButtonEvent> {
        self.buffer.extend_from_slice(chunk);
        let mut events = Vec::new();
        let mut cursor = 0_usize;

        while cursor < self.buffer.len() {
            let remaining = &self.buffer[cursor..];

            if let Some(rule) = self
                .raw_prefixes
                .iter()
                .find(|r| !r.prefix.is_empty() && remaining.starts_with(&r.prefix))
            {
                let prefix_len = rule.prefix.len();
                events.push(rule.kind.to_event());
                cursor += prefix_len;
                continue;
            }

            if remaining.starts_with(&FRAME_MAGIC) {
                if remaining.len() < 8 {
                    break;
                }
                let payload_len = usize::from(u16::from_be_bytes([remaining[5], remaining[6]]));
                if payload_len <= MAX_FRAME_PAYLOAD {
                    let total_len = 8 + payload_len;
                    if remaining.len() < total_len {
                        break;
                    }
                    if remaining[total_len - 1] == FRAME_END {
                        let frame = RcspFrame::new(
                            remaining[3],
                            remaining[4],
                            remaining[7..7 + payload_len].to_vec(),
                        );
                        events.push(self.classify_frame(&frame));
                        cursor += total_len;
                        continue;
                    }
                }
            }

            if is_partial_magic(remaining) || is_partial_raw_prefix(remaining, &self.raw_prefixes) {
                break;
            }
            cursor += 1;
        }

        if cursor > 0 {
            self.buffer.drain(..cursor);
        }

        events
    }
}

fn is_partial_raw_prefix(buf: &[u8], raw_prefixes: &[RawPrefixRule]) -> bool {
    raw_prefixes
        .iter()
        .any(|rule| buf.len() < rule.prefix.len() && rule.prefix.starts_with(buf))
}

fn is_partial_magic(buf: &[u8]) -> bool {
    buf.len() < FRAME_MAGIC.len() && FRAME_MAGIC.starts_with(buf)
}

fn default_button_mappings() -> HashMap<ButtonPattern, ButtonKind> {
    let entries = [
        (0x07_u8, &[0x01_u8, 0x01][..], ButtonKind::ButtonADown),
        (0x07_u8, &[0x01_u8, 0x00][..], ButtonKind::ButtonAUp),
        (0x07_u8, &[0x02_u8, 0x01][..], ButtonKind::ButtonBDown),
        (0x07_u8, &[0x02_u8, 0x00][..], ButtonKind::ButtonBUp),
        (0x07_u8, &[0x03_u8, 0x01][..], ButtonKind::VolumeUp),
        (0x07_u8, &[0x04_u8, 0x01][..], ButtonKind::VolumeDown),
    ];
    let mut map = HashMap::new();
    for (opcode, payload, kind) in entries {
        map.insert(
            ButtonPattern {
                flag: None,
                opcode,
                payload: payload.to_vec(),
            },
            kind,
        );
    }
    map
}

type ParsedMappings = (Vec<(ButtonPattern, ButtonKind)>, Vec<RawPrefixRule>);

fn parse_button_map_spec(spec: &str) -> Result<ParsedMappings, VoiceError> {
    let mut frame_rules = Vec::new();
    let mut raw_rules = Vec::new();

    for item in spec.split(',') {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((name_part, hex_part)) = trimmed.split_once('=') else {
            return Err(VoiceError::BluetoothProtocol {
                message: format!("invalid button map entry '{trimmed}', expected NAME=OP:HEX"),
            });
        };
        let Some(kind) = ButtonKind::from_label(name_part) else {
            return Err(VoiceError::BluetoothProtocol {
                message: format!("unknown button event '{name_part}' in {ENENCE_BTN_MAP_ENV}"),
            });
        };
        let parts: Vec<&str> = hex_part.split(':').collect();
        match parts.as_slice() {
            [raw_spec] => {
                let prefix = parse_hex_bytes(raw_spec)?;
                if prefix.is_empty() {
                    return Err(VoiceError::BluetoothProtocol {
                        message: format!("empty raw prefix in '{trimmed}'"),
                    });
                }
                raw_rules.push(RawPrefixRule { prefix, kind });
            }
            [tag, raw_hex] if tag.trim().eq_ignore_ascii_case("raw") => {
                let prefix = parse_hex_bytes(raw_hex)?;
                if prefix.is_empty() {
                    return Err(VoiceError::BluetoothProtocol {
                        message: format!("empty raw prefix in '{trimmed}'"),
                    });
                }
                raw_rules.push(RawPrefixRule { prefix, kind });
            }
            [op, pay] => {
                frame_rules.push((
                    ButtonPattern {
                        flag: None,
                        opcode: parse_hex_u8(op)?,
                        payload: parse_hex_bytes(pay)?,
                    },
                    kind,
                ));
            }
            [fl, op, pay] => {
                frame_rules.push((
                    ButtonPattern {
                        flag: Some(parse_hex_u8(fl)?),
                        opcode: parse_hex_u8(op)?,
                        payload: parse_hex_bytes(pay)?,
                    },
                    kind,
                ));
            }
            _ => {
                return Err(VoiceError::BluetoothProtocol {
                    message: format!(
                        "invalid pattern '{hex_part}', expected OP:HEX, FL:OP:HEX, or RAW:HEX"
                    ),
                });
            }
        }
    }
    Ok((frame_rules, raw_rules))
}

fn parse_hex_u8(text: &str) -> Result<u8, VoiceError> {
    let clean = text
        .trim()
        .trim_start_matches("0x")
        .trim_start_matches("0X");
    u8::from_str_radix(clean, 16).map_err(|err| VoiceError::BluetoothProtocol {
        message: format!("invalid hex byte '{text}': {err}"),
    })
}

fn parse_hex_bytes(text: &str) -> Result<Vec<u8>, VoiceError> {
    let clean: String = text
        .trim()
        .trim_start_matches("0x")
        .trim_start_matches("0X")
        .chars()
        .filter(|ch| !ch.is_ascii_whitespace())
        .collect();
    if clean.len() % 2 != 0 {
        return Err(VoiceError::BluetoothProtocol {
            message: format!("odd-length hex payload '{text}'"),
        });
    }
    let mut bytes = Vec::with_capacity(clean.len() / 2);
    for idx in (0..clean.len()).step_by(2) {
        let byte = u8::from_str_radix(&clean[idx..idx + 2], 16).map_err(|err| {
            VoiceError::BluetoothProtocol {
                message: format!("invalid hex payload '{text}': {err}"),
            }
        })?;
        bytes.push(byte);
    }
    Ok(bytes)
}

/// Formats bytes as lowercase contiguous hexadecimal.
#[must_use]
pub fn format_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Generates 16 cryptographically random challenge bytes via the OS CSPRNG.
///
/// # Errors
/// Returns [`VoiceError::BluetoothProtocol`] if OS entropy generation fails.
pub fn generate_host_rand() -> Result<[u8; 16], VoiceError> {
    let mut buf = [0_u8; 16];
    getrandom::getrandom(&mut buf).map_err(|err| VoiceError::BluetoothProtocol {
        message: format!("OS RNG failure generating RcspAuth host challenge: {err}"),
    })?;
    Ok(buf)
}

/// Executes the 6-step `JieLi` `RcspAuth` mutual challenge-response handshake
/// using the stock `RCSP_AUTH_KEY` and `RCSP_AUTH_BDADDR`.
///
/// # Errors
/// Returns [`VoiceError`] if socket I/O or challenge verification fails.
pub fn run_rcsp_mutual_auth<S: Read + Write>(
    stream: &mut S,
    host_rand: [u8; 16],
) -> Result<(), VoiceError> {
    run_rcsp_mutual_auth_with_key(stream, host_rand, &RCSP_AUTH_KEY, &RCSP_AUTH_BDADDR)
}

/// Executes the 6-step `JieLi` `RcspAuth` handshake with a custom `link_key`
/// and `bdaddr`.
///
/// # Errors
/// Returns [`VoiceError`] if socket I/O or challenge verification fails.
pub fn run_rcsp_mutual_auth_with_key<S: Read + Write>(
    stream: &mut S,
    host_rand: [u8; 16],
    link_key: &[u8; 16],
    bdaddr: &[u8; 6],
) -> Result<(), VoiceError> {
    // Step 1: Host sends 0x00 || host_rand (17 B).
    let mut step1 = [0_u8; 17];
    step1[0] = 0x00;
    step1[1..17].copy_from_slice(&host_rand);
    write_all_flushed(stream, &step1, "step 1 host challenge")?;

    // Step 2: Peer responds 0x01 || E1(K, host_rand, BDADDR) (17 B).
    let mut step2 = [0_u8; 17];
    read_exact_msg(stream, &mut step2, "step 2 peer response", true)?;
    if step2[0] != 0x01 {
        return Err(VoiceError::BluetoothProtocol {
            message: format!(
                "step 2 expected header 0x01, got 0x{:02x} (raw={})",
                step2[0],
                format_hex(&step2)
            ),
        });
    }
    let expected = bluetooth_e1(link_key, &host_rand, bdaddr);
    if step2[1..17] != expected {
        let ar_prime = safer_plus_ar_prime(link_key, &host_rand);
        let ar = safer_plus_ar(link_key, &host_rand);
        let mut rev_addr = *bdaddr;
        rev_addr.reverse();
        let e1_rev = bluetooth_e1(link_key, &host_rand, &rev_addr);
        return Err(VoiceError::BluetoothProtocol {
            message: format!(
                "step 2 cipher mismatch: host_rand={}, got={}, expected_e1={}, \
                 ar_prime={}, ar={}, e1_rev_bdaddr={}",
                format_hex(&host_rand),
                format_hex(&step2[1..17]),
                format_hex(&expected),
                format_hex(&ar_prime),
                format_hex(&ar),
                format_hex(&e1_rev)
            ),
        });
    }

    // Step 3: Host confirms 0x02 || "pass" (5 B).
    write_all_flushed(stream, &PASS_ACK, "step 3 host pass")?;

    // Step 4: Peer sends 0x00 || dev_rand (17 B).
    let mut step4 = [0_u8; 17];
    read_exact_msg(stream, &mut step4, "step 4 peer challenge", false)?;
    if step4[0] != 0x00 {
        return Err(VoiceError::BluetoothProtocol {
            message: format!(
                "step 4 expected header 0x00, got 0x{:02x} (raw={})",
                step4[0],
                format_hex(&step4)
            ),
        });
    }
    let mut dev_rand = [0_u8; 16];
    dev_rand.copy_from_slice(&step4[1..17]);

    // Step 5: Host replies 0x01 || E1(K, dev_rand, BDADDR) (17 B).
    let ans = bluetooth_e1(link_key, &dev_rand, bdaddr);
    let mut step5 = [0_u8; 17];
    step5[0] = 0x01;
    step5[1..17].copy_from_slice(&ans);
    write_all_flushed(stream, &step5, "step 5 host response")?;

    // Step 6: Peer confirms 0x02 || "pass" (5 B).
    let mut step6 = [0_u8; 5];
    read_exact_msg(stream, &mut step6, "step 6 peer pass", false)?;
    if step6 != PASS_ACK {
        return Err(VoiceError::BluetoothProtocol {
            message: format!(
                "step 6 expected {}, got {}",
                format_hex(&PASS_ACK),
                format_hex(&step6)
            ),
        });
    }
    Ok(())
}

fn write_all_flushed<W: Write>(
    stream: &mut W,
    data: &[u8],
    context: &str,
) -> Result<(), VoiceError> {
    stream
        .write_all(data)
        .map_err(|err| VoiceError::BluetoothTransport {
            message: format!("RcspAuth {context} write failed: {err}"),
        })?;
    stream
        .flush()
        .map_err(|err| VoiceError::BluetoothTransport {
            message: format!("RcspAuth {context} flush failed: {err}"),
        })
}

fn read_exact_msg<R: Read>(
    stream: &mut R,
    buf: &mut [u8],
    context: &str,
    unanswered_on_zero: bool,
) -> Result<(), VoiceError> {
    let mut read_so_far = 0_usize;
    while read_so_far < buf.len() {
        match stream.read(&mut buf[read_so_far..]) {
            Ok(0) => {
                if unanswered_on_zero && read_so_far == 0 {
                    return Err(VoiceError::RcspStep2Unanswered {
                        reason: format!("peer closed stream (EOF after 0/{} bytes)", buf.len()),
                    });
                }
                return Err(VoiceError::BluetoothTransport {
                    message: format!(
                        "RcspAuth {context} EOF after {read_so_far}/{} bytes (partial={})",
                        buf.len(),
                        format_hex(&buf[..read_so_far])
                    ),
                });
            }
            Ok(n) => {
                read_so_far += n;
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => {
                if unanswered_on_zero
                    && read_so_far == 0
                    && matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::UnexpectedEof
                    )
                {
                    return Err(VoiceError::RcspStep2Unanswered {
                        reason: err.to_string(),
                    });
                }
                return Err(VoiceError::BluetoothTransport {
                    message: format!(
                        "RcspAuth {context} read failed after {read_so_far}/{} bytes \
                         (partial={}): {err}",
                        buf.len(),
                        format_hex(&buf[..read_so_far])
                    ),
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io;

    struct MockDuplexPeer {
        to_host: VecDeque<u8>,
        from_host: Vec<u8>,
        dev_rand: [u8; 16],
        stage: u8,
    }

    impl MockDuplexPeer {
        fn new_valid_jieli_peer(dev_rand: [u8; 16]) -> Self {
            Self {
                to_host: VecDeque::new(),
                from_host: Vec::new(),
                dev_rand,
                stage: 0,
            }
        }
    }

    impl Read for MockDuplexPeer {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let mut count = 0;
            while count < buf.len() {
                if let Some(byte) = self.to_host.pop_front() {
                    buf[count] = byte;
                    count += 1;
                } else {
                    break;
                }
            }
            if count == 0 {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "no mock bytes",
                ))
            } else {
                Ok(count)
            }
        }
    }

    impl Write for MockDuplexPeer {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.from_host.extend_from_slice(buf);
            match self.stage {
                0 if self.from_host.len() >= 17 => {
                    assert_eq!(self.from_host[0], 0x00, "step 1 header must be 0x00");
                    let mut host_rand = [0_u8; 16];
                    host_rand.copy_from_slice(&self.from_host[1..17]);
                    self.from_host.drain(..17);
                    let resp = bluetooth_e1(&RCSP_AUTH_KEY, &host_rand, &RCSP_AUTH_BDADDR);
                    self.to_host.push_back(0x01);
                    self.to_host.extend(resp);
                    self.stage = 1;
                }
                1 if self.from_host.len() >= 5 => {
                    assert_eq!(&self.from_host[..5], &PASS_ACK);
                    self.from_host.drain(..5);
                    self.to_host.push_back(0x00);
                    self.to_host.extend(self.dev_rand);
                    self.stage = 2;
                }
                2 if self.from_host.len() >= 17 => {
                    assert_eq!(self.from_host[0], 0x01, "step 5 header must be 0x01");
                    let expected = bluetooth_e1(&RCSP_AUTH_KEY, &self.dev_rand, &RCSP_AUTH_BDADDR);
                    assert_eq!(&self.from_host[1..17], &expected);
                    self.from_host.drain(..17);
                    self.to_host.extend(PASS_ACK);
                    self.stage = 3;
                }
                _ => {}
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn test_rcsp_mutual_auth_succeeds_with_matching_peer() {
        let mut mock_stream = MockDuplexPeer::new_valid_jieli_peer([0xAA; 16]);
        run_rcsp_mutual_auth(&mut mock_stream, [0x42; 16]).expect("mutual auth must pass");
    }

    #[test]
    fn test_rcsp_mutual_auth_reports_hex_mismatch() {
        let mut mock_stream = MockDuplexPeer {
            to_host: VecDeque::from([
                0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
                0xFF, 0xFF, 0xFF,
            ]),
            from_host: Vec::new(),
            dev_rand: [0xAA; 16],
            stage: 99,
        };
        let err = run_rcsp_mutual_auth(&mut mock_stream, [0x42; 16])
            .expect_err("wrong peer response must fail");
        let msg = err.to_string();
        assert!(msg.contains("cipher mismatch"), "unexpected err: {msg}");
        assert!(msg.contains("ffffffff"), "must log received hex: {msg}");
    }

    #[test]
    fn test_rcsp_stream_decoder_handles_split_and_coalesced_frames() {
        let mut dec = RcspStreamDecoder::new();
        let f1 = [0xFE, 0xDC, 0xBA, 0xC0, 0x01, 0x00, 0x01, 0xAA, 0xEF];
        let f2 = [0xFE, 0xDC, 0xBA, 0xC0, 0x02, 0x00, 0x02, 0xBB, 0xCC, 0xEF];
        assert!(
            dec.push_bytes(&f1[..4]).is_empty(),
            "partial frame must buffer"
        );
        let mut combined = f1[4..].to_vec();
        combined.extend_from_slice(&f2);
        let events = dec.push_bytes(&combined);
        assert_eq!(events.len(), 2, "must emit both decoded frames: {events:?}");
        assert_eq!(
            events[0],
            EnenceButtonEvent::Unknown(RcspFrame::new(0xC0, 0x01, vec![0xAA]))
        );
        assert_eq!(
            events[1],
            EnenceButtonEvent::Unknown(RcspFrame::new(0xC0, 0x02, vec![0xBB, 0xCC]))
        );
    }

    #[test]
    fn test_rcsp_stream_decoder_speech_and_raw_prefix_mapping() {
        let mut dec = RcspStreamDecoder::with_mapping_spec(
            "ButtonADown=C0:09:1122,ButtonBUp=0A:33,VolumeUp=RAW:AA5501",
        )
        .expect("mapping spec should parse");
        assert_eq!(
            dec.classify_frame(&RcspFrame::new(0xC0, 0x09, vec![0x11, 0x22])),
            EnenceButtonEvent::ButtonADown
        );
        assert_eq!(
            dec.classify_frame(&RcspFrame::new(0x40, 0x0A, vec![0x33])),
            EnenceButtonEvent::ButtonBUp
        );
        assert_eq!(
            dec.classify_frame(&RcspFrame::new(0xC0, CMD_RECEIVE_SPEECH_START, vec![0x01])),
            EnenceButtonEvent::ButtonADown
        );
        assert_eq!(
            dec.classify_frame(&RcspFrame::new(0xC0, CMD_RECEIVE_SPEECH_STOP, vec![])),
            EnenceButtonEvent::ButtonAUp
        );
        let mode_frame = RcspFrame::new(0x80, CMD_TRANSLATION_MODE, vec![0x02, 0x01]);
        assert!(mode_frame.is_translation_mode_notification());
        assert!(dec.push_bytes(&[0xAA, 0x55]).is_empty());
        let events = dec.push_bytes(&[0x01, 0xFE, 0xDC, 0xBA, 0xC0, 0x05, 0x00, 0x00, 0xEF]);
        assert_eq!(
            events,
            vec![EnenceButtonEvent::VolumeUp, EnenceButtonEvent::ButtonAUp]
        );
    }

    #[test]
    fn test_rcsp_handshake_mode_from_env_values() {
        assert_eq!(
            RcspHandshakeMode::from_env_values(None, None).expect("default mode"),
            RcspHandshakeMode::MutualE1 {
                link_key: RCSP_AUTH_KEY,
                bdaddr: RCSP_AUTH_BDADDR
            }
        );
        assert_eq!(
            RcspHandshakeMode::from_env_values(Some("passive"), None).expect("passive mode"),
            RcspHandshakeMode::Passive
        );
        assert_eq!(
            RcspHandshakeMode::from_env_values(Some("fedcba01"), None).expect("custom init"),
            RcspHandshakeMode::CustomInit(vec![0xFE, 0xDC, 0xBA, 0x01])
        );
        assert_eq!(
            RcspHandshakeMode::from_env_values(None, Some("00112233445566778899aabbccddeeff"))
                .expect("custom key"),
            RcspHandshakeMode::MutualE1 {
                link_key: [
                    0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc,
                    0xdd, 0xee, 0xff
                ],
                bdaddr: RCSP_AUTH_BDADDR
            }
        );
        assert!(RcspHandshakeMode::from_env_values(None, Some("1234")).is_err());
    }

    struct SilentStep2Peer {
        step2_result: fn(&mut [u8]) -> io::Result<usize>,
        partial_sent: bool,
    }

    impl Read for SilentStep2Peer {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.partial_sent {
                return Ok(0);
            }
            let res = (self.step2_result)(buf);
            if matches!(res, Ok(n) if n > 0) {
                self.partial_sent = true;
            }
            res
        }
    }

    impl Write for SilentStep2Peer {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn test_rcsp_mutual_auth_step2_timeout_and_eof_emit_unanswered_variant() {
        let mut timeout_peer = SilentStep2Peer {
            step2_result: |_| {
                Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "Resource temporarily unavailable",
                ))
            },
            partial_sent: false,
        };
        let timeout_err = run_rcsp_mutual_auth(&mut timeout_peer, [0x42; 16])
            .expect_err("step 2 timeout must fail");
        assert!(
            matches!(timeout_err, VoiceError::RcspStep2Unanswered { .. }),
            "expected RcspStep2Unanswered on timeout, got: {timeout_err:?}"
        );

        let mut eof_peer = SilentStep2Peer {
            step2_result: |_| Ok(0),
            partial_sent: false,
        };
        let eof_err =
            run_rcsp_mutual_auth(&mut eof_peer, [0x42; 16]).expect_err("step 2 EOF must fail");
        assert!(
            matches!(eof_err, VoiceError::RcspStep2Unanswered { .. }),
            "expected RcspStep2Unanswered on immediate EOF, got: {eof_err:?}"
        );

        let mut partial_peer = SilentStep2Peer {
            step2_result: |buf| {
                buf[0] = 0x01;
                Ok(1)
            },
            partial_sent: false,
        };
        let partial_err = run_rcsp_mutual_auth(&mut partial_peer, [0x42; 16])
            .expect_err("step 2 partial EOF must fail");
        assert!(
            matches!(partial_err, VoiceError::BluetoothTransport { .. }),
            "expected BluetoothTransport on partial 1/17 EOF, got: {partial_err:?}"
        );
    }

    #[test]
    fn test_rcsp_stream_decoder_short_magic_raw_prefix_and_noise_skipping() {
        let mut dec = RcspStreamDecoder::with_mapping_spec("VolumeDown=RAW:FEDCBA01")
            .expect("RAW:FEDCBA01 spec must parse");

        // Complete <8-byte raw prefix starting with FE DC BA must emit immediately.
        assert_eq!(
            dec.push_bytes(&[0xFE, 0xDC, 0xBA, 0x01]),
            vec![EnenceButtonEvent::VolumeDown]
        );

        // Split across FE DC BA and trailing 0x01 must buffer and emit on completion.
        assert!(dec.push_bytes(&[0xFE, 0xDC, 0xBA]).is_empty());
        assert_eq!(dec.push_bytes(&[0x01]), vec![EnenceButtonEvent::VolumeDown]);

        // Skip noise + match short raw prefix + standard RCSP frame + split magic.
        let mut stream = vec![0x12; 32];
        stream.extend_from_slice(&[0xFE, 0xDC, 0xBA, 0x01]);
        stream.extend_from_slice(&[0x99, 0x88, 0x77]);
        stream.extend_from_slice(&[0xFE, 0xDC, 0xBA, 0xC0, 0x04, 0x00, 0x00, 0xEF]);
        stream.extend_from_slice(&[0xFE, 0xDC]);

        assert_eq!(
            dec.push_bytes(&stream),
            vec![
                EnenceButtonEvent::VolumeDown,
                EnenceButtonEvent::ButtonADown
            ]
        );
        assert_eq!(
            dec.push_bytes(&[0xBA, 0xC0, 0x05, 0x00, 0x00, 0xEF]),
            vec![EnenceButtonEvent::ButtonAUp]
        );
    }
}
