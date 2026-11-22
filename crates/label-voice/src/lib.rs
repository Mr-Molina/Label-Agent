//! Voice command capture abstractions and natural-language intent parser
//! for Label-Agent.

pub mod capture;
pub mod error;
pub mod parser;
pub mod rcsp;
pub mod rfcomm_linux;
pub mod safer_plus;
pub mod stt_client;
pub mod vad;

pub use crate::capture::{PcmConfig, StaticUtteranceQueue, UtteranceSource};
pub use crate::error::VoiceError;
pub use crate::parser::parse_spoken_command;
pub use crate::rcsp::{
    run_rcsp_mutual_auth, run_rcsp_mutual_auth_with_key, EnenceButtonEvent, RcspFrame,
    RcspHandshakeMode, RcspStreamDecoder, CMD_RECEIVE_SPEECH_START, CMD_RECEIVE_SPEECH_STOP,
    CMD_TRANSLATION_MODE, RCSP_AUTH_BDADDR, RCSP_AUTH_KEY,
};
pub use crate::rfcomm_linux::{connect_rfcomm_channel, BluetoothMac};
pub use crate::safer_plus::bluetooth_e1;
pub use crate::stt_client::{ApiKeySttClient, SpeechTranscriber, DEFAULT_STT_API_URL};
pub use vad::{compute_rms_s16le, encode_pcm_s16le_to_wav};
