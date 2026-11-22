# Libre Computer Le Potato (AML-S905X-CC) Deployment Runbook: `label-agent`

Standalone **MUAMA Enence + `BT320` + `snipeit-mcp` + `Gemini 3.8 Live`** voice-driven inventory clerk and label printer appliance running on `sbc-lepotato` (`10.0.0.68`).

## 1. Node Profile & Hardware Ground Truth
Reference: [`sbc_lepotato_dossier.md`](/home/console-admin/Github/Label-Agent/sbc_lepotato_dossier.md)

| Attribute | Specification | Operational Constraint / Deployment Notes |
| :--- | :--- | :--- |
| **Hardware Model** | **Libre Computer AML-S905X-CC ("Le Potato")** | Board revision `aml-s905x-cc`, 4x ARM Cortex-A53 (`aarch64`) @ 1.416 GHz |
| **RAM / Swap** | **2.0 GB DDR3/DDR4 (1.9 GiB usable)** / **969 MiB zram** | `MemoryMax=256M`, `MemoryHigh=192M` enforced in systemd unit |
| **Storage** | **16 GB eMMC Module (`/dev/mmcblk0`)** | Root `/dev/mmcblk0p2` on `btrfs` (`13 GiB` free, 8% used); hardware `boot0`/`boot1` |
| **Spooling RAM Disk** | `tmpfs` mounted at `/tmp` | All QR code rendering & label compilation in RAM (`PrivateTmp=no`, `/tmp/label-agent-spool`) |
| **Operating System**| **Debian GNU/Linux 13.7 (`trixie`) `aarch64`** | Kernel `6.12.73-g6b2d05eda916`, headless console target |
| **Network IP** | **`10.0.0.68/24` on `eth0`** | Static DHCP reservation on LAN router (`sbc-lepotato.home.local`) |
| **Bluetooth Adapter** | **`UGREEN BT6.0 Adapter` (`33fa:0012`)** | Controller MAC `04:7F:0E:01:21:B3` migrated from `pc-1`; requires `bluetooth` group & `AF_BLUETOOTH` |
| **Handheld Peripheral** | **`MUAMA Enence` (`84:82:51:0D:10:0A`)** | Classic BR/EDR `JL_SPP` RFCOMM Ch 2 (Button A/B RCSP) + `JL_HFP` SCO audio via `bluealsa` |
| **Thermal Label Printer** | **`BT320` (`0fe6:811e`)** | Symlink `/dev/bt320-printer` -> `/dev/usb/lp*`, `59 mm x 102 mm` `TSPL2` direct raw USB; retains CUPS fallback |
| **Inventory MCP Sidecar** | **`snipeit-mcp` v2.0.0** | Streamable HTTP on `127.0.0.1:8000/mcp` -> `https://inventory.molinadeveloping.com` |
| **Voice AI Backend** | **Gemini 3.8 Live (`Gemini Live API`)** | Real-time bidirectional audio & tool calling with `snipeit-mcp` (`GEMINI_API_KEY`) |
| **Clock Synchronization** | `ntpsec.service` / `systemd-timesyncd` | Validated UTC clock for HTTPS/TLS certificate verification |

---

## 2. Pre-Deployment Provisioning Steps

All target commands below are executed via SSH on `console-admin@10.0.0.68` unless explicitly marked for the development workstation (`console-admin@workstation`) or `pc-1`:

### Step 1: Package Installation (`bluez`, `bluez-alsa-utils`, ALSA, CUPS)
Install Bluetooth, BlueALSA (`bluealsa`), audio utilities, and CUPS fallback packages, then add `console-admin` to the `bluetooth` group:

```bash
sudo apt update
sudo apt install -y bluez bluez-alsa-utils alsa-utils libasound2 cups cups-client
sudo usermod -aG bluetooth,audio,lp console-admin
```

Configure `bluealsa` to expose the HFP Audio Gateway (`hfp-ag`) profile for `JL_HFP` SCO capture/playback alongside `a2dp-source`. On Debian 13 (`trixie`) `arm64`, `bluez-alsa-utils` (`4.3.1-3`) installs `bluealsa.service` (`/usr/bin/bluealsa -S -p hfp-ag -p a2dp-source` via `/etc/systemd/system/bluealsa.service.d/override.conf`), matching the `After=`/`Wants=` dependencies in `label-agent.service`:

```bash
sudo mkdir -p /etc/systemd/system/bluealsa.service.d
sudo tee /etc/systemd/system/bluealsa.service.d/override.conf >/dev/null <<'EOF'
[Service]
ExecStart=
ExecStart=/usr/bin/bluealsa -S -p hfp-ag -p a2dp-source
EOF
sudo systemctl daemon-reload
sudo systemctl enable --now bluetooth.service bluealsa.service
```

---

### Step 2: Configure `BT320` Printer Udev Rule & CUPS Fallback
Ensure the `BT320` (`0fe6:811e`) enumerates deterministically at `/dev/bt320-printer` (`0660`, group `lp`) and retain CUPS as a fallback spooler:

```bash
sudo tee /etc/udev/rules.d/99-bt320-printer.rules >/dev/null <<'EOF'
SUBSYSTEM=="usbmisc", ATTRS{idVendor}=="0fe6", ATTRS{idProduct}=="811e", SYMLINK+="bt320-printer", MODE="0660", GROUP="lp"
EOF
sudo udevadm control --reload-rules && sudo udevadm trigger

# Verify USB enumeration and symlink
lsusb | grep -i "0fe6:811e"
ls -l /dev/bt320-printer /dev/usb/lp*

# Retain CUPS fallback service
sudo systemctl enable --now cups.socket cups.service
lpstat -r
```

---

### Step 3: Verify Time Synchronization
Clock synchronization is mandatory for HTTPS TLS handshake validation with `https://inventory.molinadeveloping.com` and the Gemini Live API:

```bash
timedatectl status
```
Ensure `System clock synchronized: yes` and `NTP service: active`.

---

### Step 4: Populate Secrets & Isolated Environment Files
Keep secrets isolated per service: `/etc/label-agent/label-agent.env` (`0600`) serves `label-agent.service` only (including `SNIPEIT_BASE_URL` and `SNIPEIT_API_KEY` for `SnipeItClient` label printing alongside `GEMINI_API_KEY` and `LABEL_AGENT_USB_DEVICE`), while `/etc/snipeit-mcp.env` (`0600`) serves `snipeit-mcp.service` only so `GEMINI_API_KEY` is never exposed to the MCP sidecar. Pre-create both files with `0600` permissions before `sudo tee` so there is zero `0644` window:

```bash
sudo install -d -m 0750 -o root -g console-admin /etc/label-agent && sudo install -m 0600 -o console-admin -g console-admin /dev/null /etc/label-agent/label-agent.env
sudo tee /etc/label-agent/label-agent.env >/dev/null <<'EOF'
GEMINI_API_KEY=<redacted-gemini-api-key>
SNIPEIT_BASE_URL=https://inventory.molinadeveloping.com
SNIPEIT_API_KEY=<redacted-snipeit-api-key>
LABEL_AGENT_USB_DEVICE=/dev/bt320-printer

# Optional Enence RCSP / button mapping overrides (uncomment if overriding compiled defaults)
# LABEL_AGENT_RCSP_KEY_HEX=
# LABEL_AGENT_ENENCE_INIT_HEX=
# LABEL_AGENT_ENENCE_BTN_MAP=
EOF

sudo install -m 0600 -o console-admin -g console-admin /dev/null /etc/snipeit-mcp.env
sudo tee /etc/snipeit-mcp.env >/dev/null <<'EOF'
SNIPEIT_URL=https://inventory.molinadeveloping.com
SNIPEIT_API_KEY=<redacted-snipeit-api-key>
MCP_HOST=127.0.0.1
MCP_PORT=8000
MCP_ENABLE_LOGISTICS=true
EOF
```

---

### Step 5: Cross-Compile and Deploy `snipeit-mcp` v2.0.0 Sidecar
On the development workstation (`console-admin@workstation`):

1. **Cross-Compile `snipeit-mcp` for ARM64 (`aarch64-unknown-linux-gnu`)**:
   ```bash
   cd /home/console-admin/Github/Inventory-Server/MCPServer
   rustup target add aarch64-unknown-linux-gnu
   cargo build --release --target aarch64-unknown-linux-gnu
   scp target/aarch64-unknown-linux-gnu/release/snipeit-mcp console-admin@10.0.0.68:/tmp/snipeit-mcp.new
   ```

2. **Install Binary and Complete Systemd Unit on `10.0.0.68`**:
   ```bash
   sudo mkdir -p /opt/MCPServer/bin
   sudo install -m 0755 -o console-admin -g console-admin /tmp/snipeit-mcp.new /opt/MCPServer/bin/snipeit-mcp
   rm -f /tmp/snipeit-mcp.new

   sudo tee /etc/systemd/system/snipeit-mcp.service >/dev/null <<'EOF'
   [Unit]
   Description=Snipe-IT MCP v2.0.0 Sidecar (HTTP Streamable)
   After=network-online.target ntpsec.service
   Wants=network-online.target

   [Service]
   Type=simple
   User=console-admin
   Group=console-admin
   EnvironmentFile=/etc/snipeit-mcp.env
   ExecStart=/opt/MCPServer/bin/snipeit-mcp
   Restart=on-failure
   RestartSec=5s
   NoNewPrivileges=true
   ProtectSystem=strict
   ProtectHome=read-only

   [Install]
   WantedBy=multi-user.target
   EOF

   sudo systemctl daemon-reload
   sudo systemctl enable --now snipeit-mcp.service
   systemctl is-active snipeit-mcp.service
   ```

---

### Step 6: Migrate UGREEN BT6.0 Adapter & Enence BlueZ Bond from `pc-1`
1. **Export Bond from `pc-1` before unplugging the dongle**:
   ```bash
   # On pc-1:
   sudo tar -C /var/lib/bluetooth -czpf /tmp/enence-bond.tar.gz 04:7F:0E:01:21:B3
   scp /tmp/enence-bond.tar.gz console-admin@10.0.0.68:/tmp/enence-bond.tar.gz
   ```

2. **Move the `UGREEN BT6.0 Adapter` (`33fa:0012`) USB dongle to `sbc-lepotato` (`10.0.0.68`) and restore the BlueZ bond**:
   ```bash
   # On 10.0.0.68:
   lsusb | grep -i "33fa:0012"
   sudo systemctl stop bluealsa.service bluetooth.service
   sudo install -d -m 0700 /var/lib/bluetooth
   sudo tar -C /var/lib/bluetooth -xzpf /tmp/enence-bond.tar.gz
   rm -f /tmp/enence-bond.tar.gz

   # Start BlueZ with the UGREEN BT6.0 Adapter attached, then set Trusted=true cleanly
   # (Alternatively, update Trusted=true inside [General] via Python configparser while bluetooth.service is stopped)
   sudo systemctl start bluetooth.service bluealsa.service
   sudo bluetoothctl trust 84:82:51:0D:10:0A
   sudo bluetoothctl info 84:82:51:0D:10:0A
   ```
   Confirm `Trusted: yes` and `Paired: yes` (and `Connected: yes` when the Enence is powered on).

---

### Step 7: Cross-Compile and Deploy `label-agent` (`aarch64`)

On the development workstation (`console-admin@workstation`):

1. **Cross-Compile for ARM64 (`aarch64-unknown-linux-gnu`)**:
   ```bash
   cd /home/console-admin/Github/Label-Agent
   rustup target add aarch64-unknown-linux-gnu
   cargo build --release --target aarch64-unknown-linux-gnu --bin label-agent
   ```

2. **Backup Existing Binary and Deploy New Executable to `10.0.0.68`**:
   ```bash
   scp target/aarch64-unknown-linux-gnu/release/label-agent console-admin@10.0.0.68:/tmp/label-agent.new
   ssh console-admin@10.0.0.68 'if [ -f /usr/local/bin/label-agent ]; then
     if [ ! -e /usr/local/bin/label-agent.v1.bak ]; then
       sudo cp -np /usr/local/bin/label-agent /usr/local/bin/label-agent.v1.bak
     else
       sudo cp -np /usr/local/bin/label-agent "/usr/local/bin/label-agent.$(date +%Y%m%d%H%M%S).bak"
     fi
   fi &&
   sudo install -m 0755 /tmp/label-agent.new /usr/local/bin/label-agent &&
   rm -f /tmp/label-agent.new'
   ```

3. **Install and Enable Systemd Service Unit**:
   ```bash
   scp deploy/systemd/label-agent.service console-admin@10.0.0.68:/tmp/label-agent.service
   ssh console-admin@10.0.0.68 "sudo install -m 0644 /tmp/label-agent.service /etc/systemd/system/label-agent.service && \
     rm -f /tmp/label-agent.service && \
     sudo systemctl daemon-reload && \
     sudo systemctl enable --now label-agent.service"
   ```

---

## 3. Post-Deployment Verification Checklist

Verify live operational health on `sbc-lepotato` (`10.0.0.68`):

- [ ] **Daemon & Sidecar Processes**: `systemctl status bluetooth.service bluealsa.service snipeit-mcp.service label-agent.service` all report `active (running)`.
- [ ] **Memory Footprint**: `systemctl show label-agent.service -p MemoryCurrent` reports `< 25M` (below `MemoryHigh=192M` and `MemoryMax=256M`).
- [ ] **RAM Spool Directory**: `/tmp/label-agent-spool` exists under `tmpfs` for zero-wear disk writes.
- [ ] **Health Endpoint**: `curl -sS http://127.0.0.1:8090/healthz` returns JSON with `"status":"ok"`, `"enence_connected":true`, `"mcp_healthy":true`, and `"live_session_warm":true|false` (boolean).
- [ ] **Bluetooth & BlueALSA**: `bluetoothctl info 84:82:51:0D:10:0A` shows `Paired: yes`, `Trusted: yes`, `Connected: yes`, and `bluealsa-aplay -L` / `arecord -L` enumerate the `bluealsa` PCM.
- [ ] **Button B Spoken Inventory Q&A**: Hold/press **Button B** on the `MUAMA Enence`, ask an inventory question (e.g., location or asset lookup against `snipeit-mcp`), and verify spoken Gemini 3.8 Live audio response plays back through the Enence speaker.
- [ ] **Button A `59 mm x 102 mm` `TSPL2` Box Label Print**: Press **Button A** on the `MUAMA Enence` to create/select a box location and verify `BT320` prints a `59 mm x 102 mm` `TSPL2` label containing a scannable `https://inventory.molinadeveloping.com/locations/<id>` QR URL.
- [ ] **Clock Sync & Firewall**: `timedatectl status` confirms `System clock synchronized: yes`; `sudo ufw status numbered` maintains `22/tcp` allow rule and unobstructed outbound HTTPS.

---

## 4. Rollback and Disaster Recovery

In the event of binary regression or hardware faults:
```bash
# Stop daemon
sudo systemctl stop label-agent.service

# Inspect systemd logs
sudo journalctl -u label-agent.service --no-pager -n 100

# Roll back to pre-deployment backup binary if present
if [ -f /usr/local/bin/label-agent.v1.bak ]; then
    sudo cp -a /usr/local/bin/label-agent.v1.bak /usr/local/bin/label-agent
    sudo systemctl restart label-agent.service
fi
```
