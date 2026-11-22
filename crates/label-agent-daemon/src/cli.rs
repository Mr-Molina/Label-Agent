//! Command-line argument parsing and configuration options for `label-agent`.

use std::path::PathBuf;

use label_core::PrintMode;
use label_inventory::DEFAULT_INVENTORY_URL;
use label_inventory::DEFAULT_MCP_URL;
use label_print::DEFAULT_BT320_DEVICE;
use label_voice::DEFAULT_GEMINI_LIVE_MODEL;
use lexopt::Arg;
use lexopt::Parser;

/// Default local HTTP control/health listen address.
pub(crate) const DEFAULT_LISTEN_ADDR: &str = "127.0.0.1:8090";

/// Default duration in seconds for `--enence-probe` frame capture.
pub(crate) const DEFAULT_PROBE_TIMEOUT_SECS: u64 = 30;

/// Default idle timeout in seconds before closing warm audio/live sessions.
pub(crate) const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 180;

/// Builds the default `bluealsa` SCO PCM device name for an Enence MAC.
#[must_use]
pub(crate) fn default_bluealsa_device(mac: &str) -> String {
    format!("bluealsa:DEV={},PROFILE=sco", mac.trim())
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|val| val.trim().to_owned())
        .filter(|val| !val.is_empty())
}

/// Runtime options parsed from command-line arguments.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CliOptions {
    /// Optional spoken or textual command to execute directly.
    pub(crate) command: Option<String>,
    /// Print execution mode (direct hardware/CUPS or dry-run preview).
    pub(crate) print_mode: PrintMode,
    /// Root spool directory for rendering temporary artifacts.
    pub(crate) spool_dir: PathBuf,
    /// Target CUPS destination printer queue name.
    pub(crate) printer_queue: String,
    /// Target USB character device path for BT320 TSPL2 printing.
    pub(crate) usb_device: PathBuf,
    /// Base URL for the Snipe-IT inventory REST API.
    pub(crate) inventory_base_url: String,
    /// Bind address (`IP:PORT`) for the daemon HTTP control server.
    pub(crate) listen_addr: String,
    /// Whether to run continuously in background daemon mode.
    pub(crate) daemon_mode: bool,
    /// Optional Bluetooth MAC address to run `RcspAuth` + RCSP live probe.
    pub(crate) enence_probe: Option<String>,
    /// Capture timeout in seconds for `--enence-probe`.
    pub(crate) probe_timeout_secs: u64,
    /// Optional Bluetooth MAC address for persistent Enence clerk mode.
    pub(crate) enence_mac: Option<String>,
    /// Endpoint URL for the `snipeit-mcp` Streamable HTTP server.
    pub(crate) mcp_url: String,
    /// Optional ALSA device string for SCO capture and playback.
    pub(crate) alsa_device: Option<String>,
    /// Gemini Live model resource name (`models/...`).
    pub(crate) live_model: String,
    /// Idle timeout in seconds before releasing audio SCO and Gemini WS.
    pub(crate) idle_timeout_secs: u64,
    /// Whether `--help` was requested on the CLI.
    pub(crate) show_help: bool,
}

impl Default for CliOptions {
    fn default() -> Self {
        let inventory_base_url =
            non_empty_env("SNIPEIT_BASE_URL").unwrap_or_else(|| DEFAULT_INVENTORY_URL.to_owned());
        let usb_device = non_empty_env("LABEL_AGENT_USB_DEVICE")
            .map_or_else(|| PathBuf::from(DEFAULT_BT320_DEVICE), PathBuf::from);
        let listen_addr = non_empty_env("LABEL_AGENT_LISTEN_ADDR")
            .unwrap_or_else(|| DEFAULT_LISTEN_ADDR.to_owned());
        let enence_mac = non_empty_env("LABEL_AGENT_ENENCE_MAC");
        let mcp_url =
            non_empty_env("LABEL_AGENT_MCP_URL").unwrap_or_else(|| DEFAULT_MCP_URL.to_owned());
        let alsa_device = non_empty_env("LABEL_AGENT_ALSA_DEVICE")
            .or_else(|| enence_mac.as_deref().map(default_bluealsa_device));
        let live_model = non_empty_env("LABEL_AGENT_LIVE_MODEL")
            .unwrap_or_else(|| DEFAULT_GEMINI_LIVE_MODEL.to_owned());
        let idle_timeout_secs = non_empty_env("LABEL_AGENT_IDLE_TIMEOUT_SECS")
            .and_then(|raw| raw.parse::<u64>().ok())
            .filter(|&secs| secs > 0)
            .unwrap_or(DEFAULT_IDLE_TIMEOUT_SECS);

        Self {
            command: None,
            print_mode: PrintMode::ExecutePrint,
            spool_dir: PathBuf::from("/tmp/label-agent-spool"),
            printer_queue: "BT320_Printer".to_owned(),
            usb_device,
            inventory_base_url,
            listen_addr,
            daemon_mode: false,
            enence_probe: None,
            probe_timeout_secs: DEFAULT_PROBE_TIMEOUT_SECS,
            enence_mac,
            mcp_url,
            alsa_device,
            live_model,
            idle_timeout_secs,
            show_help: false,
        }
    }
}

/// Static help banner describing supported CLI options.
#[must_use]
pub(crate) fn help_banner() -> &'static str {
    "Autonomous appliance daemon for label printing.\n\n\
    Usage: label-agent [OPTIONS]\n\n\
    Options:\n  \
      -c, --command <CMD>             Spoken or text command to execute\n  \
          --dry-run                   Simulate without sending print job to hardware\n  \
          --spool-dir <DIR>           Directory for temporary render artifacts\n  \
      -p, --printer <QUEUE>           Destination CUPS printer queue name\n  \
      -d, --device <PATH>             USB character device (/dev/bt320-printer)\n  \
          --inventory-url <URL>       Base URL for Snipe-IT inventory API\n  \
          --listen <IP:PORT>          HTTP control/health listen address\n  \
          --daemon                    Run continuously in background daemon mode\n  \
          --enence-probe <MAC>        Probe MUAMA Enence RFCOMM ch2 + RcspAuth\n  \
          --probe-timeout-secs <N>    Seconds to read post-auth frames (default 30)\n  \
          --enence-mac <MAC>          MUAMA Enence Bluetooth MAC for clerk mode\n  \
          --mcp-url <URL>             Snipe-IT MCP Streamable HTTP endpoint URL\n  \
          --alsa-device <DEV>         ALSA capture/playback device string\n  \
          --live-model <MODEL>        Gemini Live model resource name\n  \
          --idle-timeout-secs <N>     Idle timeout before SCO/WS sleep (default 180)\n  \
      -h, --help                      Display this help banner\n"
}

fn next_utf8_value(parser: &mut Parser) -> Result<String, String> {
    let val = parser.value().map_err(|e| e.to_string())?;
    val.into_string()
        .map_err(|os| format!("invalid UTF-8 argument: {}", os.to_string_lossy()))
}

/// Parses CLI arguments into [`CliOptions`].
///
/// # Errors
/// Returns an error message if argument parsing fails or an option is invalid.
pub(crate) fn parse_cli_args(args: &[String]) -> Result<CliOptions, String> {
    let mut options = CliOptions::default();
    let mut explicit_alsa_device = non_empty_env("LABEL_AGENT_ALSA_DEVICE").is_some();
    let mut parser = Parser::from_args(args);

    while let Some(arg) = parser.next().map_err(|e| e.to_string())? {
        match arg {
            Arg::Short('c') | Arg::Long("command") => {
                options.command = Some(next_utf8_value(&mut parser)?);
            }
            Arg::Long("dry-run") => {
                options.print_mode = PrintMode::DryRun;
            }
            Arg::Long("spool-dir") => {
                options.spool_dir = PathBuf::from(next_utf8_value(&mut parser)?);
            }
            Arg::Short('p') | Arg::Long("printer") => {
                options.printer_queue = next_utf8_value(&mut parser)?;
            }
            Arg::Short('d') | Arg::Long("device") => {
                options.usb_device = PathBuf::from(next_utf8_value(&mut parser)?);
            }
            Arg::Long("inventory-url") => {
                options.inventory_base_url = next_utf8_value(&mut parser)?;
            }
            Arg::Long("listen") => {
                options.listen_addr = next_utf8_value(&mut parser)?;
            }
            Arg::Long("daemon") => {
                options.daemon_mode = true;
            }
            Arg::Long("enence-probe") => {
                options.enence_probe = Some(next_utf8_value(&mut parser)?);
            }
            Arg::Long("probe-timeout-secs") => {
                let raw = next_utf8_value(&mut parser)?;
                let secs: u64 = raw
                    .parse()
                    .map_err(|e| format!("invalid --probe-timeout-secs '{raw}': {e}"))?;
                if secs == 0 {
                    return Err("--probe-timeout-secs must be >= 1".to_owned());
                }
                options.probe_timeout_secs = secs;
            }
            Arg::Long("enence-mac") => {
                options.enence_mac = Some(next_utf8_value(&mut parser)?);
            }
            Arg::Long("mcp-url") => {
                options.mcp_url = next_utf8_value(&mut parser)?;
            }
            Arg::Long("alsa-device") => {
                options.alsa_device = Some(next_utf8_value(&mut parser)?);
                explicit_alsa_device = true;
            }
            Arg::Long("live-model") => {
                options.live_model = next_utf8_value(&mut parser)?;
            }
            Arg::Long("idle-timeout-secs") => {
                let raw = next_utf8_value(&mut parser)?;
                let secs: u64 = raw
                    .parse()
                    .map_err(|e| format!("invalid --idle-timeout-secs '{raw}': {e}"))?;
                if secs == 0 {
                    return Err("--idle-timeout-secs must be >= 1".to_owned());
                }
                options.idle_timeout_secs = secs;
            }
            Arg::Short('h') | Arg::Long("help") => {
                options.show_help = true;
            }
            other => return Err(other.unexpected().to_string()),
        }
    }

    if !explicit_alsa_device {
        if let Some(ref mac) = options.enence_mac {
            options.alsa_device = Some(default_bluealsa_device(mac));
        }
    }

    Ok(options)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_empty_args_to_default() {
        let args: Vec<String> = Vec::new();
        let opts = parse_cli_args(&args).expect("empty args should parse");
        assert_eq!(opts.command, None);
        assert_eq!(opts.print_mode, PrintMode::ExecutePrint);
        assert_eq!(opts.spool_dir, PathBuf::from("/tmp/label-agent-spool"));
        assert_eq!(opts.printer_queue, "BT320_Printer");
        assert_eq!(opts.inventory_base_url, DEFAULT_INVENTORY_URL);
        assert!(!opts.daemon_mode);
        assert_eq!(opts.enence_probe, None);
        assert_eq!(opts.probe_timeout_secs, DEFAULT_PROBE_TIMEOUT_SECS);
        assert_eq!(opts.enence_mac, None);
        assert_eq!(opts.mcp_url, DEFAULT_MCP_URL);
        assert_eq!(opts.alsa_device, None);
        assert_eq!(opts.live_model, DEFAULT_GEMINI_LIVE_MODEL);
        assert_eq!(opts.idle_timeout_secs, DEFAULT_IDLE_TIMEOUT_SECS);
        assert!(!opts.show_help);
    }

    #[test]
    fn parses_command_and_dry_run() {
        let args = vec![
            "-c".to_owned(),
            "print box label for BOX-042".to_owned(),
            "--dry-run".to_owned(),
        ];
        let opts = parse_cli_args(&args).expect("should parse command and dry-run");
        assert_eq!(opts.command.as_deref(), Some("print box label for BOX-042"));
        assert_eq!(opts.print_mode, PrintMode::DryRun);
    }

    #[test]
    fn parses_flags_and_long_options() {
        let args = vec![
            "--command".to_owned(),
            "what is inside box BOX-042".to_owned(),
            "--spool-dir".to_owned(),
            "/var/spool/labels".to_owned(),
            "--printer".to_owned(),
            "Brother_QL_800".to_owned(),
            "--device".to_owned(),
            "/dev/usb/lp0".to_owned(),
            "--inventory-url".to_owned(),
            "https://inventory.molinadeveloping.com".to_owned(),
            "--listen".to_owned(),
            "127.0.0.1:9090".to_owned(),
            "--daemon".to_owned(),
            "--enence-probe".to_owned(),
            "84:82:51:0D:10:0A".to_owned(),
            "--probe-timeout-secs".to_owned(),
            "5".to_owned(),
            "--enence-mac".to_owned(),
            "84:82:51:0D:10:0A".to_owned(),
            "--mcp-url".to_owned(),
            "http://127.0.0.1:8010/mcp".to_owned(),
            "--alsa-device".to_owned(),
            "plughw:1,0".to_owned(),
            "--live-model".to_owned(),
            "models/gemini-3.8-live-exp".to_owned(),
            "--idle-timeout-secs".to_owned(),
            "240".to_owned(),
        ];
        let opts = parse_cli_args(&args).expect("should parse all long flags");
        assert_eq!(opts.command.as_deref(), Some("what is inside box BOX-042"));
        assert_eq!(opts.spool_dir, PathBuf::from("/var/spool/labels"));
        assert_eq!(opts.printer_queue, "Brother_QL_800");
        assert_eq!(opts.usb_device, PathBuf::from("/dev/usb/lp0"));
        assert_eq!(
            opts.inventory_base_url,
            "https://inventory.molinadeveloping.com"
        );
        assert_eq!(opts.listen_addr, "127.0.0.1:9090");
        assert!(opts.daemon_mode);
        assert_eq!(opts.enence_probe.as_deref(), Some("84:82:51:0D:10:0A"));
        assert_eq!(opts.probe_timeout_secs, 5);
        assert_eq!(opts.enence_mac.as_deref(), Some("84:82:51:0D:10:0A"));
        assert_eq!(opts.mcp_url, "http://127.0.0.1:8010/mcp");
        assert_eq!(opts.alsa_device.as_deref(), Some("plughw:1,0"));
        assert_eq!(opts.live_model, "models/gemini-3.8-live-exp");
        assert_eq!(opts.idle_timeout_secs, 240);
    }

    #[test]
    fn defaults_alsa_device_to_bluealsa_when_enence_mac_set() {
        let args = vec!["--enence-mac".to_owned(), "84:82:51:0D:10:0A".to_owned()];
        let opts = parse_cli_args(&args).expect("enence mac should parse");
        assert_eq!(
            opts.alsa_device.as_deref(),
            Some("bluealsa:DEV=84:82:51:0D:10:0A,PROFILE=sco")
        );
    }

    #[test]
    fn parses_help_flag() {
        let args = vec!["-h".to_owned()];
        let opts = parse_cli_args(&args).expect("should parse help flag");
        assert!(opts.show_help);
        assert!(help_banner().contains("Usage: label-agent"));
    }

    #[test]
    fn rejects_unknown_flag_and_zero_timeouts() {
        let args = vec!["--unknown-flag".to_owned()];
        assert!(parse_cli_args(&args).is_err());

        let zero_timeout = vec![
            "--enence-probe".to_owned(),
            "84:82:51:0D:10:0A".to_owned(),
            "--probe-timeout-secs".to_owned(),
            "0".to_owned(),
        ];
        assert!(parse_cli_args(&zero_timeout).is_err());

        let zero_idle = vec!["--idle-timeout-secs".to_owned(), "0".to_owned()];
        assert!(parse_cli_args(&zero_idle).is_err());
    }
}
