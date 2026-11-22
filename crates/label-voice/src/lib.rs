//! Voice command capture abstractions and natural-language intent parser
//! for Label-Agent.

pub mod alsa_pipe;
pub mod audio_dsp;
pub mod capture;
pub mod error;
pub mod parser;
pub mod rcsp;
pub mod rfcomm_linux;
pub mod safer_plus;
pub mod stt_client;
pub mod vad;

pub use crate::alsa_pipe::AlsaPipeEndpoint;
pub use crate::alsa_pipe::AudioEndpoint;
pub use crate::alsa_pipe::CAPTURE_SAMPLE_RATE_HZ;
pub use crate::alsa_pipe::DEFAULT_APLAY_BIN;
pub use crate::alsa_pipe::DEFAULT_ARECORD_BIN;
pub use crate::alsa_pipe::PLAYBACK_SAMPLE_RATE_HZ;
pub use crate::audio_dsp::apply_gain_s16le;
pub use crate::audio_dsp::resample_s16le;
pub use crate::audio_dsp::synthesize_earcon_pcm;
pub use crate::audio_dsp::EarconKind;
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
