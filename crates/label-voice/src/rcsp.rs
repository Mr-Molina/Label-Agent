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

const FRAME_MAGIC: [u8; 3] = [0xFE, 0xDC, 0xBA];
const FRAME_END: u8 = 0xEF;
const PASS_ACK: [u8; 5] = [0x02, b'p', b'a', b's', b's'];
const MAX_FRAME_PAYLOAD: usize = 4096;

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
                let parsed = parse_button_map_spec(&spec)?;
                for (pattern, kind) in parsed {
                    decoder.mappings.insert(pattern, kind);
                }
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
            let parsed = parse_button_map_spec(spec)?;
            for (pattern, kind) in parsed {
                decoder.mappings.insert(pattern, kind);
            }
        }
        Ok(decoder)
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
        EnenceButtonEvent::Unknown(frame.clone())
    }

    /// Pushes received stream bytes and returns all decoded button events.
    pub fn push_bytes(&mut self, chunk: &[u8]) -> Vec<EnenceButtonEvent> {
        self.buffer.extend_from_slice(chunk);
        let mut events = Vec::new();

        loop {
            let Some(start) = find_magic_offset(&self.buffer) else {
                let keep = self.buffer.len().min(2);
                let drain_len = self.buffer.len().saturating_sub(keep);
                self.buffer.drain(..drain_len);
                break;
            };
            if start > 0 {
                self.buffer.drain(..start);
            }
            if self.buffer.len() < 8 {
                break;
            }
            let payload_len = usize::from(u16::from_be_bytes([self.buffer[5], self.buffer[6]]));
            if payload_len > MAX_FRAME_PAYLOAD {
                self.buffer.drain(..1);
                continue;
            }
            let total_len = 8 + payload_len;
            if self.buffer.len() < total_len {
                break;
            }
            if self.buffer[total_len - 1] != FRAME_END {
                self.buffer.drain(..1);
                continue;
            }
            let flag = self.buffer[3];
            let opcode = self.buffer[4];
            let payload = self.buffer[7..7 + payload_len].to_vec();
            self.buffer.drain(..total_len);
            let frame = RcspFrame::new(flag, opcode, payload);
            events.push(self.classify_frame(&frame));
        }

        events
    }
}

fn find_magic_offset(buf: &[u8]) -> Option<usize> {
    buf.windows(FRAME_MAGIC.len())
        .position(|window| window == FRAME_MAGIC)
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

fn parse_button_map_spec(spec: &str) -> Result<Vec<(ButtonPattern, ButtonKind)>, VoiceError> {
    let mut out = Vec::new();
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
        let (flag, opcode_str, payload_str) = match parts.as_slice() {
            [op, pay] => (None, *op, *pay),
            [fl, op, pay] => (Some(parse_hex_u8(fl)?), *op, *pay),
            _ => {
                return Err(VoiceError::BluetoothProtocol {
                    message: format!("invalid pattern '{hex_part}', expected OP:HEX or FL:OP:HEX"),
                });
            }
        };
        let opcode = parse_hex_u8(opcode_str)?;
        let payload = parse_hex_bytes(payload_str)?;
        out.push((
            ButtonPattern {
                flag,
                opcode,
                payload,
            },
            kind,
        ));
    }
    Ok(out)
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

/// Executes the 6-step `JieLi` `RcspAuth` mutual challenge-response handshake.
///
/// # Errors
/// Returns [`VoiceError`] if socket I/O or challenge verification fails.
pub fn run_rcsp_mutual_auth<S: Read + Write>(
    stream: &mut S,
    host_rand: [u8; 16],
) -> Result<(), VoiceError> {
    // Step 1: Host sends 0x00 || host_rand (17 B).
    let mut step1 = [0_u8; 17];
    step1[0] = 0x00;
    step1[1..17].copy_from_slice(&host_rand);
    write_all_flushed(stream, &step1, "step 1 host challenge")?;

    // Step 2: Peer responds 0x01 || E1(K, host_rand, BDADDR) (17 B).
    let mut step2 = [0_u8; 17];
    read_exact_msg(stream, &mut step2, "step 2 peer response")?;
    if step2[0] != 0x01 {
        return Err(VoiceError::BluetoothProtocol {
            message: format!(
                "step 2 expected header 0x01, got 0x{:02x} (raw={})",
                step2[0],
                format_hex(&step2)
            ),
        });
    }
    let expected = bluetooth_e1(&RCSP_AUTH_KEY, &host_rand, &RCSP_AUTH_BDADDR);
    if step2[1..17] != expected {
        let ar_prime = safer_plus_ar_prime(&RCSP_AUTH_KEY, &host_rand);
        let ar = safer_plus_ar(&RCSP_AUTH_KEY, &host_rand);
        let mut rev_addr = RCSP_AUTH_BDADDR;
        rev_addr.reverse();
        let e1_rev = bluetooth_e1(&RCSP_AUTH_KEY, &host_rand, &rev_addr);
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
    read_exact_msg(stream, &mut step4, "step 4 peer challenge")?;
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
    let ans = bluetooth_e1(&RCSP_AUTH_KEY, &dev_rand, &RCSP_AUTH_BDADDR);
    let mut step5 = [0_u8; 17];
    step5[0] = 0x01;
    step5[1..17].copy_from_slice(&ans);
    write_all_flushed(stream, &step5, "step 5 host response")?;

    // Step 6: Peer confirms 0x02 || "pass" (5 B).
    let mut step6 = [0_u8; 5];
    read_exact_msg(stream, &mut step6, "step 6 peer pass")?;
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
) -> Result<(), VoiceError> {
    let mut read_so_far = 0_usize;
    while read_so_far < buf.len() {
        match stream.read(&mut buf[read_so_far..]) {
            Ok(0) => {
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
    fn test_rcsp_stream_decoder_configurable_hex_mapping() {
        let dec = RcspStreamDecoder::with_mapping_spec("ButtonADown=C0:09:1122,ButtonBUp=0A:33")
            .expect("mapping spec should parse");
        assert_eq!(
            dec.classify_frame(&RcspFrame::new(0xC0, 0x09, vec![0x11, 0x22])),
            EnenceButtonEvent::ButtonADown
        );
        assert_eq!(
            dec.classify_frame(&RcspFrame::new(0x40, 0x0A, vec![0x33])),
            EnenceButtonEvent::ButtonBUp
        );
    }
}
