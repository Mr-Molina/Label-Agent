//! Linux `AF_BLUETOOTH` RFCOMM client socket encapsulation.

use std::fmt;
use std::fs::File;
use std::str::FromStr;
use std::time::Duration;

use crate::error::VoiceError;

/// Parsed 6-octet Classic Bluetooth MAC address.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BluetoothMac([u8; 6]);

impl BluetoothMac {
    /// Wraps raw MAC octets in human-readable big-endian transmission order.
    #[must_use]
    pub const fn new(octets: [u8; 6]) -> Self {
        Self(octets)
    }

    /// Returns the 6 MAC octets in canonical big-endian order.
    #[must_use]
    pub const fn octets(&self) -> [u8; 6] {
        self.0
    }

    /// Returns the 6 MAC octets in `BlueZ` little-endian `bdaddr_t` byte order.
    #[must_use]
    pub const fn to_le_bytes(&self) -> [u8; 6] {
        [
            self.0[5], self.0[4], self.0[3], self.0[2], self.0[1], self.0[0],
        ]
    }
}

impl fmt::Display for BluetoothMac {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
            self.0[0], self.0[1], self.0[2], self.0[3], self.0[4], self.0[5]
        )
    }
}

impl FromStr for BluetoothMac {
    type Err = VoiceError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let parts: Vec<&str> = s.trim().split(':').collect();
        if parts.len() != 6 {
            return Err(VoiceError::BluetoothTransport {
                message: format!("invalid Bluetooth MAC '{s}': expected 6 colon-separated octets"),
            });
        }
        let mut octets = [0_u8; 6];
        for (idx, part) in parts.iter().enumerate() {
            if part.len() != 2 {
                return Err(VoiceError::BluetoothTransport {
                    message: format!("invalid MAC octet '{part}' in '{s}'"),
                });
            }
            octets[idx] =
                u8::from_str_radix(part, 16).map_err(|err| VoiceError::BluetoothTransport {
                    message: format!("invalid hex octet '{part}' in '{s}': {err}"),
                })?;
        }
        Ok(Self(octets))
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::fs::File;
    use std::io;
    use std::mem;
    use std::os::fd::AsRawFd as _;
    use std::os::fd::FromRawFd as _;
    use std::os::fd::OwnedFd;
    use std::os::fd::RawFd;
    use std::time::Duration;

    use crate::error::VoiceError;
    use crate::rfcomm_linux::BluetoothMac;

    const BTPROTO_RFCOMM: libc::c_int = 3;

    #[repr(C)]
    pub(super) struct SockaddrRc {
        rc_family: libc::sa_family_t,
        rc_bdaddr: [u8; 6],
        rc_channel: u8,
    }

    pub(super) fn connect(
        mac: BluetoothMac,
        channel: u8,
        timeout: Duration,
    ) -> Result<File, VoiceError> {
        // JUSTIFICATION: Rust stdlib has no `AF_BLUETOOTH`/`BTPROTO_RFCOMM` socket
        // constructor, so `libc::socket` is required for RFCOMM Channel 2 I/O.
        // SAFETY:
        // 1. Preconditions: Constant domain/type/protocol arguments pass no pointers.
        // 2. Alignment: No memory pointers are dereferenced by `libc::socket`.
        // 3. Provenance: Kernel returns a new file descriptor or `-1` with `errno`.
        // 4. Aliasing: Returned descriptor integer is unowned until wrapped below.
        // 5. Volatile: Standard syscall boundary; no hardware MMIO pointers used.
        // 6. Panic safety: Immediate error check prevents wrapping `-1`.
        let raw_fd = unsafe {
            libc::socket(
                libc::AF_BLUETOOTH,
                libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                BTPROTO_RFCOMM,
            )
        };
        if raw_fd < 0 {
            let err = io::Error::last_os_error();
            return Err(VoiceError::BluetoothTransport {
                message: format!("RFCOMM socket creation failed: {err}"),
            });
        }

        // JUSTIFICATION: `OwnedFd` binds the kernel descriptor to RAII drop
        // cleanup so subsequent `?` error paths never leak open sockets.
        // SAFETY:
        // 1. Preconditions: `raw_fd >= 0` was just returned by `libc::socket`.
        // 2. Alignment: Scalar `RawFd` value; no pointer dereference.
        // 3. Provenance: Exclusively owned fd from this process's fd table.
        // 4. Aliasing: Single owner `OwnedFd`; `raw_fd` is not used raw again.
        // 5. Volatile: Not applicable to file descriptor ownership transfer.
        // 6. Panic safety: Drop closes `owned_fd` automatically on unwind.
        let owned_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        set_timeout(owned_fd.as_raw_fd(), libc::SO_RCVTIMEO, timeout)?;
        set_timeout(owned_fd.as_raw_fd(), libc::SO_SNDTIMEO, timeout)?;

        let addr = SockaddrRc {
            rc_family: libc::AF_BLUETOOTH as libc::sa_family_t,
            rc_bdaddr: mac.to_le_bytes(),
            rc_channel: channel,
        };
        let addr_len = mem::size_of::<SockaddrRc>() as libc::socklen_t;
        let addr_ptr = (&addr as *const SockaddrRc).cast::<libc::sockaddr>();

        // JUSTIFICATION: `connect(2)` requires a `sockaddr_rc` pointer because
        // stdlib `TcpStream` / `UnixStream` cannot address Bluetooth RFCOMM.
        // SAFETY:
        // 1. Preconditions: `owned_fd` is a valid socket; `addr_ptr` is non-null.
        // 2. Alignment: `SockaddrRc` is `#[repr(C)]` matching `<bluetooth/rfcomm.h>`.
        // 3. Provenance: `addr` lives on the stack for the entire synchronous call.
        // 4. Aliasing: `connect(2)` only reads `addr_len` bytes from `addr_ptr`.
        // 5. Volatile: Standard kernel socket syscall; no MMIO access.
        // 6. Panic safety: On error `owned_fd` drops and closes the fd cleanly.
        let rc = unsafe { libc::connect(owned_fd.as_raw_fd(), addr_ptr, addr_len) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            return Err(VoiceError::BluetoothTransport {
                message: format!("RFCOMM connect to {mac} channel {channel} failed: {err}"),
            });
        }
        Ok(File::from(owned_fd))
    }

    pub(super) fn set_file_timeouts(file: &File, timeout: Duration) -> Result<(), VoiceError> {
        let fd = file.as_raw_fd();
        set_timeout(fd, libc::SO_RCVTIMEO, timeout)?;
        set_timeout(fd, libc::SO_SNDTIMEO, timeout)
    }

    fn set_timeout(fd: RawFd, opt_name: libc::c_int, timeout: Duration) -> Result<(), VoiceError> {
        let tv = libc::timeval {
            tv_sec: timeout.as_secs().try_into().unwrap_or(libc::time_t::MAX),
            tv_usec: timeout.subsec_micros() as libc::suseconds_t,
        };
        let tv_len = mem::size_of::<libc::timeval>() as libc::socklen_t;
        let tv_ptr = (&tv as *const libc::timeval).cast::<libc::c_void>();

        // JUSTIFICATION: `SO_RCVTIMEO`/`SO_SNDTIMEO` require `setsockopt(2)` on
        // the RFCOMM socket fd because `std::fs::File` exposes no timeout API.
        // SAFETY:
        // 1. Preconditions: `fd` is an open socket owned by caller; `tv_ptr` valid.
        // 2. Alignment: `tv` is stack-allocated `libc::timeval` with C alignment.
        // 3. Provenance: `tv` outlives the synchronous `setsockopt` syscall.
        // 4. Aliasing: Kernel reads `tv_len` bytes immutably without retaining ptr.
        // 5. Volatile: Standard kernel socket option syscall; no MMIO pointers.
        // 6. Panic safety: Does not allocate or alter ownership on failure.
        let rc = unsafe { libc::setsockopt(fd, libc::SOL_SOCKET, opt_name, tv_ptr, tv_len) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            return Err(VoiceError::BluetoothTransport {
                message: format!("setsockopt timeout failed on RFCOMM socket: {err}"),
            });
        }
        Ok(())
    }
}

/// Connects an RFCOMM stream socket to `mac` on `channel` with socket timeouts.
///
/// # Errors
/// Returns [`VoiceError`] if socket creation, connection, or timeout fails.
pub fn connect_rfcomm_channel(
    mac: BluetoothMac,
    channel: u8,
    timeout: Duration,
) -> Result<File, VoiceError> {
    #[cfg(target_os = "linux")]
    {
        imp::connect(mac, channel, timeout)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (mac, channel, timeout);
        Err(VoiceError::BluetoothTransport {
            message: "RFCOMM sockets are only supported on Linux targets".to_owned(),
        })
    }
}

/// Updates read/write socket timeouts on an already-connected RFCOMM stream.
///
/// # Errors
/// Returns [`VoiceError`] if `setsockopt` fails or target is non-Linux.
pub fn set_rfcomm_timeouts(file: &File, timeout: Duration) -> Result<(), VoiceError> {
    #[cfg(target_os = "linux")]
    {
        imp::set_file_timeouts(file, timeout)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (file, timeout);
        Err(VoiceError::BluetoothTransport {
            message: "RFCOMM sockets are only supported on Linux targets".to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bluetooth_mac_parse_and_le_order() {
        let mac: BluetoothMac = "84:82:51:0D:10:0A"
            .parse()
            .expect("valid colon MAC must parse");
        assert_eq!(mac.octets(), [0x84, 0x82, 0x51, 0x0D, 0x10, 0x0A]);
        assert_eq!(mac.to_le_bytes(), [0x0A, 0x10, 0x0D, 0x51, 0x82, 0x84]);
        assert_eq!(mac.to_string(), "84:82:51:0D:10:0A");
    }

    #[test]
    fn test_bluetooth_mac_rejects_malformed() {
        assert!("84:82:51:0D:10".parse::<BluetoothMac>().is_err());
        assert!("84:82:51:0D:10:ZZ".parse::<BluetoothMac>().is_err());
        assert!("8482510D100A".parse::<BluetoothMac>().is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_sockaddr_rc_matches_linux_abi_size() {
        assert_eq!(std::mem::size_of::<imp::SockaddrRc>(), 10);
    }
}
