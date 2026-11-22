//! Main application orchestration and command execution logic for
//! `label-agent`.
//!
//! Provides CLI dispatch, spoken voice command handling, `59 mm x 102 mm`
//! BT320 TSPL2 / PDF / ODT / LBX rendering, physical `/dev/bt320-printer`
//! (`/dev/usb/lp0`) and CUPS spooling, an Enence Live clerk runner, and an
//! HTTP health/control listener.

use std::fs::File;
use std::io::ErrorKind;
use std::io::Read as _;
use std::io::Write as _;
use std::net::TcpListener;
use std::net::TcpStream;
use std::path::Path;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use label_core::BoxLabelSpec;
use label_core::LabelFormat;
use label_core::LocationNode;
use label_core::LocationPath;
use label_core::PrintMode;
use label_core::TaxonomyLevel;
use label_core::VoiceCommandIntent;
use label_inventory::AssetDto;
use label_inventory::HttpMcpClient;
use label_inventory::InventoryConfig;
use label_inventory::InventoryError;
use label_inventory::InventoryRepository;
use label_inventory::LocationDto;
use label_inventory::SnipeItClient;
use label_print::CupsTransport;
use label_print::DryRunTransport;
use label_print::PrintError;
use label_print::PrintJob;
use label_print::PrintReceipt;
use label_print::PrintTransport;
use label_print::UsbLpTransport;
use label_print::FALLBACK_USB_LP_DEVICE;
use label_render::compile_bt320_tspl;
use label_render::compile_dymo_pdf;
use label_render::compile_lbx_label;
use label_render::compile_odt_label;
use label_render::SpoolManager;
use label_voice::connect_rfcomm_channel;
use label_voice::parse_spoken_command;
use label_voice::rcsp::format_hex;
use label_voice::rcsp::generate_host_rand;
use label_voice::rfcomm_linux::set_rfcomm_timeouts;
use label_voice::run_rcsp_mutual_auth_with_key;
use label_voice::AlsaPipeEndpoint;
use label_voice::BluetoothMac;
use label_voice::EnenceButtonEvent;
use label_voice::RcspFrame;
use label_voice::RcspHandshakeMode;
use label_voice::RcspStreamDecoder;
use label_voice::VoiceError;

use crate::clerk::resolve_gemini_api_key;
use crate::clerk::ClerkConfig;
use crate::clerk::ClerkCoordinator;
use crate::clerk::SharedClerkStatus;
use crate::clerk::TungsteniteLiveSessionFactory;
use crate::cli::default_bluealsa_device;
use crate::cli::help_banner;
use crate::cli::parse_cli_args;
use crate::cli::CliOptions;

const RFCOMM_CONNECT_TIMEOUT: Duration = Duration::from_secs(6);
const RFCOMM_POLL_TIMEOUT: Duration = Duration::from_millis(5);
const RFCOMM_RECONNECT_BACKOFF: Duration = Duration::from_secs(2);
const MCP_HEALTH_POLL_INTERVAL: Duration = Duration::from_secs(15);

/// Deterministic mock repository implementing [`InventoryRepository`]
/// with sample 6-level lineage and assets for dry-run and demo execution.
#[non_exhaustive]
#[derive(Debug, Clone, Default)]
pub(crate) struct DemoInventoryRepository;

impl DemoInventoryRepository {
    /// Creates a new demo repository instance.
    #[must_use]
    pub(crate) fn new() -> Self {
        Self
    }
}

impl InventoryRepository for DemoInventoryRepository {
    fn find_location_by_code(&self, code: &str) -> Result<LocationDto, InventoryError> {
        Ok(LocationDto::new(6, code.to_string(), Some(5)))
    }

    fn resolve_container_lineage(
        &self,
        container_code: &str,
    ) -> Result<LocationPath, InventoryError> {
        let nodes = vec![
            LocationNode::new(1, "Main Campus", None, TaxonomyLevel::Building),
            LocationNode::new(2, "F1", Some(1), TaxonomyLevel::Floor),
            LocationNode::new(3, "R101", Some(2), TaxonomyLevel::Room),
            LocationNode::new(4, "Rack1", Some(3), TaxonomyLevel::Furniture),
            LocationNode::new(5, "S1", Some(4), TaxonomyLevel::SubDivision),
            LocationNode::new(6, container_code, Some(5), TaxonomyLevel::ContainerBox),
        ];
        LocationPath::from_container_lineage(nodes).map_err(InventoryError::from)
    }

    fn list_assets_in_location(&self, _location_id: u64) -> Result<Vec<AssetDto>, InventoryError> {
        Ok(vec![
            AssetDto::new(
                101,
                "AST-001".to_string(),
                "Cat6 Patch Cable".to_string(),
                None,
                Some(6),
            ),
            AssetDto::new(
                102,
                "AST-002".to_string(),
                "Fluke Network Tester".to_string(),
                None,
                Some(6),
            ),
            AssetDto::new(
                103,
                "AST-003".to_string(),
                "SFP+ Transceiver".to_string(),
                None,
                Some(6),
            ),
        ])
    }

    fn checkout_asset_to_location(
        &self,
        _asset_tag: &str,
        _location_id: u64,
    ) -> Result<(), InventoryError> {
        Ok(())
    }

    fn relocate_container(
        &self,
        _container_id: u64,
        _new_parent_id: u64,
    ) -> Result<(), InventoryError> {
        Ok(())
    }
}

#[derive(Debug, Clone)]
enum DaemonRepository {
    SnipeIt(SnipeItClient),
    Demo(DemoInventoryRepository),
}

impl InventoryRepository for DaemonRepository {
    fn find_location_by_code(&self, code: &str) -> Result<LocationDto, InventoryError> {
        match self {
            Self::SnipeIt(client) => client.find_location_by_code(code),
            Self::Demo(demo) => demo.find_location_by_code(code),
        }
    }

    fn resolve_container_lineage(
        &self,
        container_code: &str,
    ) -> Result<LocationPath, InventoryError> {
        match self {
            Self::SnipeIt(client) => client.resolve_container_lineage(container_code),
            Self::Demo(demo) => demo.resolve_container_lineage(container_code),
        }
    }

    fn list_assets_in_location(&self, location_id: u64) -> Result<Vec<AssetDto>, InventoryError> {
        match self {
            Self::SnipeIt(client) => client.list_assets_in_location(location_id),
            Self::Demo(demo) => demo.list_assets_in_location(location_id),
        }
    }

    fn checkout_asset_to_location(
        &self,
        asset_tag: &str,
        location_id: u64,
    ) -> Result<(), InventoryError> {
        match self {
            Self::SnipeIt(client) => client.checkout_asset_to_location(asset_tag, location_id),
            Self::Demo(demo) => demo.checkout_asset_to_location(asset_tag, location_id),
        }
    }

    fn relocate_container(
        &self,
        container_id: u64,
        new_parent_id: u64,
    ) -> Result<(), InventoryError> {
        match self {
            Self::SnipeIt(client) => client.relocate_container(container_id, new_parent_id),
            Self::Demo(demo) => demo.relocate_container(container_id, new_parent_id),
        }
    }
}

#[derive(Debug)]
struct DaemonPrintTransport {
    print_mode: PrintMode,
    usb_device: PathBuf,
    printer_queue: String,
    dry_run: DryRunTransport,
}

impl DaemonPrintTransport {
    /// Creates a dynamic per-dispatch print transport.
    #[must_use]
    fn new(print_mode: PrintMode, usb_device: PathBuf, printer_queue: String) -> Self {
        Self {
            print_mode,
            usb_device,
            printer_queue,
            dry_run: DryRunTransport::new(),
        }
    }
}

impl PrintTransport for DaemonPrintTransport {
    fn dispatch(&self, job: &PrintJob) -> Result<PrintReceipt, PrintError> {
        if self.print_mode == PrintMode::DryRun {
            return self.dry_run.dispatch(job);
        }
        let usb_path = resolve_usb_device_path(&self.usb_device);
        if usb_path.exists() {
            UsbLpTransport::new(usb_path).dispatch(job)
        } else {
            CupsTransport::new(PathBuf::from("/usr/bin/lpr"), self.printer_queue.clone())
                .dispatch(job)
        }
    }
}

/// Resolves the active USB character device path (`/dev/bt320-printer` or
/// fallback `/dev/usb/lp0`).
#[must_use]
fn resolve_usb_device_path(configured: &Path) -> PathBuf {
    if configured.exists() {
        configured.to_path_buf()
    } else {
        let fallback = PathBuf::from(FALLBACK_USB_LP_DEVICE);
        if fallback.exists() {
            fallback
        } else {
            configured.to_path_buf()
        }
    }
}

/// Executes a natural-language or voice command string against the inventory
/// repository and print pipeline.
///
/// # Errors
///
/// Returns an error message string if parsing, inventory resolution,
/// rendering, or print dispatch fails.
pub(crate) fn execute_spoken_command<R: InventoryRepository, T: PrintTransport>(
    utterance: &str,
    repo: &R,
    spooler: &SpoolManager,
    transport: &T,
    queue_name: &str,
    base_url: &str,
    use_location_qr_url: bool,
) -> Result<String, String> {
    let intent =
        parse_spoken_command(utterance).map_err(|err| format!("Voice parsing failed: {err}"))?;

    match intent {
        VoiceCommandIntent::PrintBoxLabel { box_code, format } => {
            let loc = repo
                .find_location_by_code(&box_code)
                .map_err(|err| format!("Location lookup error: {err}"))?;
            let lineage = repo
                .resolve_container_lineage(&box_code)
                .map_err(|err| format!("Location resolution error: {err}"))?;
            let assets = repo
                .list_assets_in_location(loc.id())
                .map_err(|err| format!("Asset lookup error: {err}"))?;
            let mut items = Vec::with_capacity(assets.len());
            for asset in &assets {
                items.push(asset.name().to_string());
            }

            let mut spec = BoxLabelSpec::new(&box_code, base_url, "box", lineage, items)
                .map_err(|err| format!("Label specification error: {err}"))?;
            if use_location_qr_url {
                spec = spec.with_location_id(loc.id());
            }

            let (ext, bytes) = match format {
                LabelFormat::Bt320Tspl => (
                    "tspl",
                    compile_bt320_tspl(&spec)
                        .map_err(|err| format!("TSPL2 rendering failed: {err}"))?,
                ),
                LabelFormat::Dymo30256Pdf => (
                    "pdf",
                    compile_dymo_pdf(&spec)
                        .map_err(|err| format!("PDF rendering failed: {err}"))?,
                ),
                LabelFormat::BoxLabelsOdt => (
                    "odt",
                    compile_odt_label(&spec)
                        .map_err(|err| format!("ODT rendering failed: {err}"))?,
                ),
                LabelFormat::BrotherPtouchLbx => (
                    "lbx",
                    compile_lbx_label(&spec)
                        .map_err(|err| format!("LBX rendering failed: {err}"))?,
                ),
                _ => return Err("unsupported variant".to_owned()),
            };

            let artifact_path = spooler
                .write_artifact(&box_code, ext, &bytes)
                .map_err(|err| format!("Spool artifact error: {err}"))?;

            let job = PrintJob::new(queue_name, artifact_path, format, 1)
                .map_err(|err| format!("Print job creation error: {err}"))?;

            let receipt = transport
                .dispatch(&job)
                .map_err(|err| format!("Print dispatch error: {err}"))?;

            Ok(format!(
                "Printed box label for {box_code} ({ext}) - job ID: {}",
                receipt.job_id()
            ))
        }
        VoiceCommandIntent::QueryBoxContents { box_code } => {
            let loc = repo
                .find_location_by_code(&box_code)
                .map_err(|err| format!("Location lookup error: {err}"))?;
            let lineage = repo
                .resolve_container_lineage(&box_code)
                .map_err(|err| format!("Location resolution error: {err}"))?;
            let assets = repo
                .list_assets_in_location(loc.id())
                .map_err(|err| format!("Asset lookup error: {err}"))?;
            let mut lines = Vec::new();
            lines.push(format!(
                "Box {box_code} located at {}",
                lineage.breadcrumb()
            ));
            lines.push("Contents:".to_string());
            for asset in &assets {
                lines.push(format!(" - {} ({})", asset.name(), asset.asset_tag()));
            }
            Ok(lines.join("\n"))
        }
        VoiceCommandIntent::CheckOutAssetToBox {
            asset_tag,
            box_code,
        } => {
            let loc = repo
                .find_location_by_code(&box_code)
                .map_err(|err| format!("Location lookup error: {err}"))?;
            repo.checkout_asset_to_location(&asset_tag, loc.id())
                .map_err(|err| format!("Checkout error: {err}"))?;
            Ok(format!("Checked out asset {asset_tag} to box {box_code}"))
        }
        VoiceCommandIntent::RelocateBox {
            box_code,
            target_parent_code,
        } => {
            let box_loc = repo
                .find_location_by_code(&box_code)
                .map_err(|err| format!("Box lookup error: {err}"))?;
            let parent_loc = repo
                .find_location_by_code(&target_parent_code)
                .map_err(|err| format!("Target parent lookup error: {err}"))?;
            repo.relocate_container(box_loc.id(), parent_loc.id())
                .map_err(|err| format!("Relocation error: {err}"))?;
            Ok(format!(
                "Relocated box {box_code} to parent {target_parent_code}"
            ))
        }
        _ => Err("unsupported variant".to_owned()),
    }
}

/// Dispatches a single utterance using configured CLI options and environment.
fn dispatch_utterance_with_opts(opts: &CliOptions, utterance: &str) -> Result<String, String> {
    let spooler = SpoolManager::new(opts.spool_dir.clone());
    let api_key = std::env::var("SNIPEIT_API_KEY")
        .ok()
        .filter(|v| !v.trim().is_empty());

    match (opts.print_mode, api_key) {
        (PrintMode::DryRun, _) => {
            let repo = DemoInventoryRepository::new();
            let transport = DryRunTransport::new();
            execute_spoken_command(
                utterance,
                &repo,
                &spooler,
                &transport,
                &opts.printer_queue,
                &opts.inventory_base_url,
                false,
            )
        }
        (PrintMode::ExecutePrint, Some(token)) => {
            let cfg = InventoryConfig::new(
                &opts.inventory_base_url,
                &token,
                std::time::Duration::from_secs(10),
            )
            .map_err(|e| format!("Inventory config error: {e}"))?;
            let repo = SnipeItClient::new(cfg);
            let transport = DaemonPrintTransport::new(
                PrintMode::ExecutePrint,
                opts.usb_device.clone(),
                opts.printer_queue.clone(),
            );
            execute_spoken_command(
                utterance,
                &repo,
                &spooler,
                &transport,
                &opts.printer_queue,
                &opts.inventory_base_url,
                true,
            )
        }
        (PrintMode::ExecutePrint, None) => {
            let repo = DemoInventoryRepository::new();
            let transport = DaemonPrintTransport::new(
                PrintMode::ExecutePrint,
                opts.usb_device.clone(),
                opts.printer_queue.clone(),
            );
            execute_spoken_command(
                utterance,
                &repo,
                &spooler,
                &transport,
                &opts.printer_queue,
                &opts.inventory_base_url,
                false,
            )
        }
        _ => Err("unsupported variant".to_owned()),
    }
}

/// Builds the JSON payload returned by `GET /healthz`.
#[must_use]
pub(crate) fn build_healthz_json(opts: &CliOptions, status: &SharedClerkStatus) -> String {
    let usb_path = resolve_usb_device_path(&opts.usb_device);
    let usb_present = usb_path.exists();
    let clerk = status.snapshot();
    let payload = serde_json::json!({
        "status": "ok",
        "service": "label-agent",
        "board": "aml-s905x-cc",
        "inventory_url": opts.inventory_base_url,
        "label_geometry": "59x102mm",
        "printer_protocol": "TSPL2",
        "usb_device": usb_path.display().to_string(),
        "usb_connected": usb_present,
        "enence_connected": clerk.enence_connected(),
        "mcp_healthy": clerk.mcp_healthy(),
        "live_session_warm": clerk.live_session_warm(),
    });
    format!("{payload}\n")
}

/// Handles a single incoming HTTP connection on the daemon control socket.
pub(crate) fn handle_http_stream_with_status(
    mut stream: TcpStream,
    opts: &CliOptions,
    status: &SharedClerkStatus,
) {
    let mut buf = [0_u8; 4096];
    let n = match stream.read(&mut buf) {
        Ok(0) | Err(_) => return,
        Ok(n) => n,
    };
    let req = String::from_utf8_lossy(&buf[..n]);
    let first_line = req.lines().next().unwrap_or("");

    if first_line.starts_with("GET /healthz") {
        let body = build_healthz_json(opts, status);
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
            Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
    } else if first_line.starts_with("POST /api/v1/command") {
        let body_part = req.split_once("\r\n\r\n").map_or("", |(_, b)| b).trim();
        let mut call_opts = opts.clone();
        if body_part.contains("\"dry_run\":true") || body_part.contains("\"dry_run\": true") {
            call_opts.print_mode = PrintMode::DryRun;
        }
        let cmd_text = extract_command_field(body_part).unwrap_or_else(|| body_part.to_owned());
        match dispatch_utterance_with_opts(&call_opts, &cmd_text) {
            Ok(msg) => {
                let escaped = msg.replace('"', "\\\"").replace('\n', "\\n");
                let json = format!("{{\"status\":\"ok\",\"result\":\"{escaped}\"}}\n");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                    Content-Length: {}\r\nConnection: close\r\n\r\n{json}",
                    json.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
            Err(err) => {
                let escaped = err.replace('"', "\\\"").replace('\n', "\\n");
                let json = format!("{{\"status\":\"error\",\"error\":\"{escaped}\"}}\n");
                let resp = format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\n\
                    Content-Length: {}\r\nConnection: close\r\n\r\n{json}",
                    json.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        }
    } else {
        let body = "{\"status\":\"not_found\"}\n";
        let resp = format!(
            "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\n\
            Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
    }
}

/// Extracts `"command":"..."` from a simple JSON payload or returns `None`.
fn extract_command_field(input: &str) -> Option<String> {
    let key_idx = input.find("\"command\"")?;
    let after_key = &input[key_idx + 9..];
    let colon_idx = after_key.find(':')?;
    let after_colon = after_key[colon_idx + 1..].trim_start();
    if !after_colon.starts_with('"') {
        return None;
    }
    let rest = &after_colon[1..];
    let end_quote = rest.find('"')?;
    Some(rest[..end_quote].to_owned())
}

/// Formats a decoded [`EnenceButtonEvent`] for `--enence-probe` output.
#[must_use]
fn format_probe_event(event: &EnenceButtonEvent) -> String {
    match event {
        EnenceButtonEvent::Unknown(frame) => format!("Unknown({})", format_rcsp_frame(frame)),
        other => format!("{other:?}"),
    }
}

/// Formats an [`RcspFrame`] with flag, opcode, and payload hex.
#[must_use]
fn format_rcsp_frame(frame: &RcspFrame) -> String {
    let mode_tag = if frame.is_translation_mode_notification() {
        " [translation-mode]"
    } else {
        ""
    };
    format!(
        "flag=0x{:02x} opcode=0x{:02x} payload={}{mode_tag}",
        frame.flag(),
        frame.opcode(),
        format_hex(frame.payload())
    )
}

/// Returns `true` when `RcspAuth` Step 2 received zero bytes (timeout or
/// immediate EOF) and the probe should fall back to passive RFCOMM listening.
#[must_use]
fn is_step2_unanswered(err: &VoiceError) -> bool {
    matches!(err, VoiceError::RcspStep2Unanswered { .. })
}

/// Connects to an Enence RFCOMM channel 2 stream and completes `handshake`,
/// falling back to passive listening when `RcspAuth` Step 2 is unanswered.
fn connect_enence_rfcomm(
    mac: BluetoothMac,
    auth_timeout: Duration,
    handshake: &RcspHandshakeMode,
    log_prefix: &str,
) -> Result<File, String> {
    let mut stream = connect_rfcomm_channel(mac, 2, auth_timeout)
        .map_err(|err| format!("{log_prefix} RFCOMM connect failed: {err}"))?;

    match handshake {
        RcspHandshakeMode::MutualE1 { link_key, bdaddr } => {
            let host_rand = generate_host_rand().map_err(|err| err.to_string())?;
            match run_rcsp_mutual_auth_with_key(&mut stream, host_rand, link_key, bdaddr) {
                Ok(()) => Ok(stream),
                Err(ref err) if is_step2_unanswered(err) => {
                    println!(
                        "{log_prefix} stock RcspAuth unanswered; falling back to passive \
                         RFCOMM listener"
                    );
                    drop(stream);
                    thread::sleep(Duration::from_millis(1600));
                    connect_rfcomm_channel(mac, 2, auth_timeout).map_err(|reconn| {
                        format!("{log_prefix} passive reconnect failed: {reconn}")
                    })
                }
                Err(err) => Err(format!("{log_prefix} RcspAuth failed: {err}")),
            }
        }
        RcspHandshakeMode::CustomInit(init_bytes) => {
            stream
                .write_all(init_bytes)
                .and_then(|()| stream.flush())
                .map_err(|err| format!("{log_prefix} custom init write failed: {err}"))?;
            Ok(stream)
        }
        RcspHandshakeMode::Passive => Ok(stream),
        _ => Err("unsupported RCSP handshake mode".to_owned()),
    }
}

/// Connects to an Enence device over RFCOMM Channel 2, runs `JieLi` `RcspAuth`,
/// and prints every incoming post-auth RCSP frame for `timeout`.
fn run_enence_probe(mac_str: &str, timeout: Duration) -> Result<String, String> {
    let mac: BluetoothMac = mac_str
        .parse()
        .map_err(|err| format!("Invalid Bluetooth MAC '{mac_str}': {err}"))?;
    let mut decoder = RcspStreamDecoder::from_env()
        .map_err(|err| format!("Invalid button mapping configuration: {err}"))?;
    let handshake = RcspHandshakeMode::from_env()
        .map_err(|err| format!("Invalid RCSP handshake configuration: {err}"))?;
    let auth_timeout = Duration::from_secs(timeout.as_secs().clamp(3, 10));

    println!("[enence-probe] Connecting RFCOMM channel 2 to {mac}...");
    let mut stream = connect_enence_rfcomm(mac, auth_timeout, &handshake, "[enence-probe]")?;
    println!(
        "[enence-probe] Connected RFCOMM channel 2; listening for {}s...",
        timeout.as_secs()
    );

    set_rfcomm_timeouts(&stream, Duration::from_millis(250))
        .map_err(|err| format!("Enence probe timeout setup failed: {err}"))?;

    let deadline = Instant::now() + timeout;
    let mut buf = [0_u8; 256];
    let mut frame_count: usize = 0;

    while Instant::now() < deadline {
        match stream.read(&mut buf) {
            Ok(0) => {
                println!("[enence-probe] Peer closed RFCOMM stream.");
                break;
            }
            Ok(n) => {
                println!("[enence-probe] raw rx ({n} B): {}", format_hex(&buf[..n]));
                let events = decoder.push_bytes(&buf[..n]);
                for event in events {
                    frame_count += 1;
                    println!(
                        "[enence-probe] frame #{frame_count}: {}",
                        format_probe_event(&event)
                    );
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) => {}
            Err(err) => {
                return Err(format!("Enence probe read error: {err}"));
            }
        }
    }

    Ok(format!(
        "Enence probe complete for {mac}: {frame_count} frame(s) captured in {}s.",
        timeout.as_secs()
    ))
}

fn spawn_enence_clerk_thread(
    mac_str: &str,
    opts: &CliOptions,
    status: SharedClerkStatus,
) -> Result<(), String> {
    let mac: BluetoothMac = mac_str
        .parse()
        .map_err(|err| format!("Invalid --enence-mac '{mac_str}': {err}"))?;
    let gemini_api_key = match resolve_gemini_api_key() {
        Ok(key) => Some(key),
        Err(_) => {
            eprintln!(
                "label-agent warning: GEMINI_API_KEY/STT_API_KEY not set; \
                 HTTP /healthz and Enence RFCOMM active, Gemini Live wake will fail until \
                 configured"
            );
            None
        }
    };
    let alsa_dev = opts
        .alsa_device
        .clone()
        .unwrap_or_else(|| default_bluealsa_device(mac_str));

    let audio = AlsaPipeEndpoint::new(&alsa_dev, &alsa_dev)
        .map_err(|err| format!("Invalid ALSA device '{alsa_dev}': {err}"))?;
    let live_factory = TungsteniteLiveSessionFactory::new(gemini_api_key);
    let mcp = HttpMcpClient::new(&opts.mcp_url, Duration::from_secs(10))
        .map_err(|err| format!("Invalid --mcp-url '{}': {err}", opts.mcp_url))?;

    let snipeit_key = std::env::var("SNIPEIT_API_KEY")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    let has_live_snipeit_key = snipeit_key.is_some();
    let repo = match snipeit_key {
        Some(token) => {
            let cfg =
                InventoryConfig::new(&opts.inventory_base_url, &token, Duration::from_secs(10))
                    .map_err(|err| format!("Inventory config error: {err}"))?;
            DaemonRepository::SnipeIt(SnipeItClient::new(cfg))
        }
        None => DaemonRepository::Demo(DemoInventoryRepository::new()),
    };

    let transport = DaemonPrintTransport::new(
        opts.print_mode,
        opts.usb_device.clone(),
        opts.printer_queue.clone(),
    );

    let spooler = SpoolManager::new(opts.spool_dir.clone());
    let clerk_cfg = ClerkConfig {
        live_model: opts.live_model.clone(),
        printer_queue: opts.printer_queue.clone(),
        inventory_base_url: opts.inventory_base_url.clone(),
        use_location_qr_url: has_live_snipeit_key,
        idle_timeout: Duration::from_secs(opts.idle_timeout_secs),
        ..ClerkConfig::default()
    };

    let mut decoder = RcspStreamDecoder::from_env()
        .map_err(|err| format!("Invalid button mapping configuration: {err}"))?;
    let handshake = RcspHandshakeMode::from_env()
        .map_err(|err| format!("Invalid RCSP handshake configuration: {err}"))?;

    let mut coordinator = ClerkCoordinator::new(
        audio,
        live_factory,
        mcp,
        repo,
        spooler,
        transport,
        clerk_cfg,
    )
    .with_status(status.clone());

    thread::Builder::new()
        .name("enence-clerk".to_owned())
        .spawn(move || {
            run_enence_clerk_loop(mac, &handshake, &mut decoder, &mut coordinator, &status);
        })
        .map_err(|err| format!("Failed to spawn enence-clerk thread: {err}"))?;

    Ok(())
}

fn run_enence_clerk_loop<R: InventoryRepository, P: PrintTransport>(
    mac: BluetoothMac,
    handshake: &RcspHandshakeMode,
    decoder: &mut RcspStreamDecoder,
    coordinator: &mut ClerkCoordinator<
        AlsaPipeEndpoint,
        TungsteniteLiveSessionFactory,
        HttpMcpClient,
        R,
        P,
    >,
    status: &SharedClerkStatus,
) {
    loop {
        coordinator.check_idle_timeout(Instant::now());
        coordinator.refresh_mcp_health();
        let mut stream =
            match connect_enence_rfcomm(mac, RFCOMM_CONNECT_TIMEOUT, handshake, "[enence-clerk]") {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("[enence-clerk] {err}; retrying...");
                    status.mark_enence_connected(false);
                    coordinator.check_idle_timeout(Instant::now());
                    thread::sleep(RFCOMM_RECONNECT_BACKOFF);
                    continue;
                }
            };

        if let Err(err) = set_rfcomm_timeouts(&stream, RFCOMM_POLL_TIMEOUT) {
            eprintln!("[enence-clerk] timeout config error: {err}");
            status.mark_enence_connected(false);
            coordinator.check_idle_timeout(Instant::now());
            thread::sleep(RFCOMM_RECONNECT_BACKOFF);
            continue;
        }

        status.mark_enence_connected(true);
        println!("[enence-clerk] Connected to Enence {mac}");

        let mut buf = [0_u8; 256];
        let mut last_mcp_check = Instant::now();

        loop {
            let now = Instant::now();
            match stream.read(&mut buf) {
                Ok(0) => {
                    eprintln!("[enence-clerk] Enence RFCOMM peer disconnected.");
                    break;
                }
                Ok(n) => {
                    let events = decoder.push_bytes(&buf[..n]);
                    for event in events {
                        if let Err(err) = coordinator.handle_button_event(event, now) {
                            eprintln!("[enence-clerk] button handler error: {err}");
                        }
                    }
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                    ) => {}
                Err(err) => {
                    eprintln!("[enence-clerk] RFCOMM read error: {err}");
                    break;
                }
            }

            if let Err(err) = coordinator.step(Duration::from_millis(2), Instant::now()) {
                eprintln!("[enence-clerk] coordinator step error: {err}");
            }

            if last_mcp_check.elapsed() >= MCP_HEALTH_POLL_INTERVAL {
                coordinator.refresh_mcp_health();
                last_mcp_check = Instant::now();
            }
        }

        coordinator.on_bluetooth_disconnected(Instant::now());
        coordinator.check_idle_timeout(Instant::now());
        thread::sleep(RFCOMM_RECONNECT_BACKOFF);
    }
}

/// Primary CLI application driver. Parses arguments and executes the requested
/// operation or launches the daemon HTTP listener.
///
/// # Errors
///
/// Returns an error message string if arguments are invalid or command
/// execution fails.
pub(crate) fn run_from_args(args: &[String]) -> Result<String, String> {
    let opts = parse_cli_args(args)?;
    if opts.show_help {
        return Ok(help_banner().to_string());
    }

    if let Some(ref mac_str) = opts.enence_probe {
        run_enence_probe(mac_str, Duration::from_secs(opts.probe_timeout_secs))
    } else if let Some(ref utterance) = opts.command {
        dispatch_utterance_with_opts(&opts, utterance)
    } else if opts.daemon_mode {
        let _ = std::fs::create_dir_all(&opts.spool_dir);
        let clerk_status = SharedClerkStatus::default();
        if let Some(ref mac_str) = opts.enence_mac {
            spawn_enence_clerk_thread(mac_str, &opts, clerk_status.clone())?;
        }
        let listener = TcpListener::bind(&opts.listen_addr)
            .map_err(|e| format!("Failed to bind {}: {e}", opts.listen_addr))?;
        for stream in listener.incoming().flatten() {
            handle_http_stream_with_status(stream, &opts, &clerk_status);
        }
        Ok("label-agent daemon stopped.".to_string())
    } else {
        Ok(help_banner().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clerk::ClerkRuntimeStatus;

    #[test]
    fn test_run_from_args_help() {
        let args = vec!["--help".to_string()];
        let output = run_from_args(&args).expect("help should succeed");
        assert!(output.contains("Autonomous appliance daemon"));
    }

    #[test]
    fn test_run_from_args_print_box_label_dry_run() {
        let args = vec![
            "--command".to_string(),
            "print box label for BOX-042".to_string(),
            "--dry-run".to_string(),
        ];
        let output = run_from_args(&args).expect("print box label should succeed");
        assert!(output.contains("Printed box label for BOX-042 (pdf)"));
    }

    #[test]
    fn test_run_from_args_print_bt320_tspl_dry_run() {
        let args = vec![
            "--command".to_string(),
            "print tspl label for BOX-042".to_string(),
            "--dry-run".to_string(),
        ];
        let output = run_from_args(&args).expect("bt320 tspl print should succeed");
        assert!(output.contains("Printed box label for BOX-042 (tspl)"));
    }

    #[test]
    fn test_run_from_args_print_brother_dry_run() {
        let args = vec![
            "--command".to_string(),
            "print label for BOX-042 on brother".to_string(),
            "--dry-run".to_string(),
        ];
        let output = run_from_args(&args).expect("brother print should succeed");
        assert!(output.contains("Printed box label for BOX-042 (lbx)"));
    }

    #[test]
    fn test_run_from_args_print_odt_dry_run() {
        let args = vec![
            "--command".to_string(),
            "print odt label for BOX-042".to_string(),
            "--dry-run".to_string(),
        ];
        let output = run_from_args(&args).expect("odt print should succeed");
        assert!(output.contains("Printed box label for BOX-042 (odt)"));
    }

    #[test]
    fn test_run_from_args_query_box_dry_run() {
        let args = vec![
            "--command".to_string(),
            "what is inside box BOX-042".to_string(),
            "--dry-run".to_string(),
        ];
        let output = run_from_args(&args).expect("query box should succeed");
        assert!(output.contains("BOX-042"));
        assert!(output.contains("Main Campus > F1 > R101 > Rack1 > S1 > BOX-042"));
        assert!(output.contains("Cat6 Patch Cable"));
    }

    #[test]
    fn test_extract_command_field() {
        let json = r#"{"command": "print tspl label for BOX-042", "dry_run": true}"#;
        assert_eq!(
            extract_command_field(json).as_deref(),
            Some("print tspl label for BOX-042")
        );
    }

    #[test]
    fn test_execute_spoken_command_uses_location_id_qr_when_enabled() {
        let repo = DemoInventoryRepository::new();
        let spool_dir = std::env::temp_dir().join("label_agent_task1_loc_qr_test");
        let _ = std::fs::remove_dir_all(&spool_dir);
        let spooler = SpoolManager::new(spool_dir.clone());
        let transport = DryRunTransport::new();

        let summary = execute_spoken_command(
            "print tspl label for BOX-042",
            &repo,
            &spooler,
            &transport,
            "bt320",
            "https://inventory.molinadeveloping.com",
            true,
        )
        .expect("tspl print with location QR should succeed");
        assert!(summary.contains("Printed box label for BOX-042 (tspl)"));

        transport.with_jobs(|jobs| {
            assert_eq!(jobs.len(), 1);
            let tspl_bytes =
                std::fs::read(jobs[0].artifact_path()).expect("spooled TSPL artifact readable");
            let tspl_text = String::from_utf8_lossy(&tspl_bytes);
            assert!(tspl_text.contains("https://inventory.molinadeveloping.com/locations/6"));
        });
        let _ = std::fs::remove_dir_all(&spool_dir);
    }

    #[test]
    fn test_healthz_includes_clerk_telemetry_and_preserves_existing_keys() {
        let opts = CliOptions::default();
        let shared = SharedClerkStatus::new(ClerkRuntimeStatus::new(true, false, true));

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let opts_clone = opts.clone();
        let shared_clone = shared.clone();

        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept healthz");
            handle_http_stream_with_status(stream, &opts_clone, &shared_clone);
        });

        let mut client = TcpStream::connect(addr).expect("connect loopback");
        client
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .expect("send request");
        let mut raw = String::new();
        client.read_to_string(&mut raw).expect("read response");
        server.join().expect("server thread join");

        let body = raw.split_once("\r\n\r\n").map_or("", |(_, b)| b);
        let parsed: serde_json::Value = serde_json::from_str(body).expect("valid healthz json");
        assert_eq!(parsed["status"], "ok");
        assert_eq!(parsed["service"], "label-agent");
        assert_eq!(parsed["board"], "aml-s905x-cc");
        assert_eq!(parsed["label_geometry"], "59x102mm");
        assert_eq!(parsed["printer_protocol"], "TSPL2");
        assert!(parsed.get("inventory_url").is_some());
        assert!(parsed.get("usb_device").is_some());
        assert!(parsed.get("usb_connected").is_some());
        assert_eq!(parsed["enence_connected"], true);
        assert_eq!(parsed["mcp_healthy"], false);
        assert_eq!(parsed["live_session_warm"], true);
    }

    #[test]
    fn test_healthz_escapes_json_strings() {
        let opts = CliOptions {
            inventory_base_url: "https://inv.example.test/path?q=\"quoted\"\\slash".to_owned(),
            ..CliOptions::default()
        };
        let shared = SharedClerkStatus::default();
        let raw = build_healthz_json(&opts, &shared);
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("valid escaped json");
        assert_eq!(parsed["inventory_url"], opts.inventory_base_url);
        assert!(raw.ends_with('\n'));
    }

    struct ZeroByteStep2Stream {
        mode: std::io::ErrorKind,
    }

    impl std::io::Read for ZeroByteStep2Stream {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            if self.mode == std::io::ErrorKind::UnexpectedEof {
                Ok(0)
            } else {
                Err(std::io::Error::new(self.mode, "simulated zero-byte read"))
            }
        }
    }

    impl std::io::Write for ZeroByteStep2Stream {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn test_is_step2_unanswered_matches_structured_variant_only() {
        assert!(is_step2_unanswered(&VoiceError::RcspStep2Unanswered {
            reason: "Resource temporarily unavailable (os error 11)".to_owned(),
        }));
        assert!(is_step2_unanswered(&VoiceError::RcspStep2Unanswered {
            reason: "peer closed stream (EOF after 0/17 bytes)".to_owned(),
        }));
        assert!(!is_step2_unanswered(&VoiceError::BluetoothTransport {
            message: "RcspAuth step 2 peer response EOF after 0/17 bytes".to_owned(),
        }));
        assert!(!is_step2_unanswered(&VoiceError::BluetoothProtocol {
            message: "step 2 cipher mismatch".to_owned(),
        }));

        let mut timeout_stream = ZeroByteStep2Stream {
            mode: std::io::ErrorKind::TimedOut,
        };
        let err = run_rcsp_mutual_auth_with_key(
            &mut timeout_stream,
            [0x11; 16],
            &label_voice::RCSP_AUTH_KEY,
            &label_voice::RCSP_AUTH_BDADDR,
        )
        .expect_err("timed out step 2 must error");
        assert!(is_step2_unanswered(&err));

        let mut eof_stream = ZeroByteStep2Stream {
            mode: std::io::ErrorKind::UnexpectedEof,
        };
        let eof_err = run_rcsp_mutual_auth_with_key(
            &mut eof_stream,
            [0x11; 16],
            &label_voice::RCSP_AUTH_KEY,
            &label_voice::RCSP_AUTH_BDADDR,
        )
        .expect_err("EOF step 2 must error");
        assert!(is_step2_unanswered(&eof_err));
    }

    #[test]
    fn test_daemon_print_transport_resolves_usb_device_dynamically_after_construction() {
        let base_dir =
            std::env::temp_dir().join(format!("label_agent_dyn_usb_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base_dir);
        std::fs::create_dir_all(&base_dir).expect("create test dir");

        let usb_sink = base_dir.join("mock_bt320_usb_lp");
        let artifact_path = base_dir.join("BOX-042.tspl");
        let payload = b"SIZE 59 mm,102 mm\r\nCLS\r\nPRINT 1,1\r\n";
        std::fs::write(&artifact_path, payload).expect("write tspl artifact");

        // Construct transport BEFORE the USB device file exists on disk.
        assert!(!usb_sink.exists());
        let transport = DaemonPrintTransport::new(
            PrintMode::ExecutePrint,
            usb_sink.clone(),
            "nonexistent-cups-queue".to_owned(),
        );

        // Hot-plug the mock USB device file AFTER transport construction.
        std::fs::write(&usb_sink, b"").expect("create mock usb sink");
        let job = PrintJob::new("BT320_Printer", artifact_path, LabelFormat::Bt320Tspl, 1)
            .expect("valid print job");

        let receipt = transport
            .dispatch(&job)
            .expect("dynamic USB dispatch should succeed after device appears");
        assert!(
            receipt.job_id().starts_with("usblp-"),
            "expected usblp- receipt, got {}",
            receipt.job_id()
        );
        let written = std::fs::read(&usb_sink).expect("read mock usb sink");
        assert_eq!(written.as_slice(), payload);

        let _ = std::fs::remove_dir_all(&base_dir);
    }
}
