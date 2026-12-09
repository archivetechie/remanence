//! Error types for the SCSI layer.

use thiserror::Error;

/// Linux SG host-adapter status indicating that the command timed out.
pub const SG_ERR_DID_TIME_OUT: u16 = 0x0003;

/// Top-level error for all SCSI operations.
#[derive(Debug, Error)]
pub enum ScsiError {
    /// A cooperative operation stops before dispatching a command.
    #[error("tape verification cancelled")]
    Cancelled,
    /// A response was shorter than the SCSI spec requires.
    #[error("response too short: got {got} bytes, need at least {need}")]
    Truncated {
        /// How many bytes we actually received.
        got: usize,
        /// How many bytes the spec requires.
        need: usize,
    },

    /// A field in the response had a value the spec does not allow here.
    #[error("invalid response value at byte {offset}: {detail}")]
    InvalidResponse {
        /// Byte offset of the offending field in the response buffer.
        offset: usize,
        /// Human-readable description of what was wrong.
        detail: &'static str,
    },

    /// The OS rejected the ioctl, or the device returned a check-condition
    /// with sense data. Currently only emitted on Linux from `sg_io`.
    #[cfg(target_os = "linux")]
    #[error("SG_IO ioctl failed: {0}")]
    Io(#[from] std::io::Error),

    /// The target responded with CHECK CONDITION without a host or driver
    /// failure. The captured sense buffer may be empty or incomplete; callers
    /// must establish its usability before deciding what completed.
    /// A simultaneous host/driver failure is instead a `TransportError`.
    ///
    /// `bytes_transferred` is the kernel-reported count of bytes that
    /// actually moved across the SG_IO data phase before the target
    /// raised CHECK CONDITION — computed from `dxfer_len - resid`.
    /// LTO drives frequently return CHECK CONDITION mid-transfer
    /// (ILI on a short read, EOM on write, etc.), and Layer 3a needs
    /// the partial-transfer count to surface a faithful
    /// `WriteOutcome::bytes_written` / `read_block` length to the
    /// caller. Always 0 for `execute_none` (no data phase).
    /// Preserves the partial transfer count on the WRITE-EOM path.
    #[cfg(target_os = "linux")]
    #[error("SCSI check condition (bytes_transferred={bytes_transferred}): sense={sense:02x?}")]
    CheckCondition {
        /// Up to 32 bytes of REQUEST SENSE data the HBA captured for us.
        sense: Vec<u8>,
        /// Bytes that crossed the data phase before CHECK CONDITION.
        bytes_transferred: u32,
    },

    /// The target returned a SCSI status byte other than GOOD or CHECK
    /// CONDITION while the host/driver transport itself reported success.
    /// This keeps target-level states such as BUSY, RESERVATION CONFLICT,
    /// and TASK SET FULL distinct from cable/HBA/driver transport faults.
    #[cfg(target_os = "linux")]
    #[error("unexpected SCSI status: status=0x{status:02x}")]
    UnexpectedStatus {
        /// Raw SCSI status byte from the device.
        status: u8,
    },

    /// The SG_IO ioctl returned 0 but a status field in the response header
    /// indicates the transport failed (host adapter error, driver error, or
    /// the SG `info` check bit was set on a non-CHECK-CONDITION completion).
    /// The kernel hands back a response like this for cable disconnects,
    /// bus resets, and timeouts that the
    /// driver caught after we passed the ioctl boundary. It may carry status
    /// 02h (CHECK CONDITION) and the sense captured alongside the failure.
    #[cfg(target_os = "linux")]
    #[error(
        "SG_IO transport error: status=0x{status:02x} host_status=0x{host_status:04x} \
         driver_status=0x{driver_status:04x} info=0x{info:08x}"
    )]
    TransportError {
        /// Raw SCSI status byte from the device.
        status: u8,
        /// Host-adapter status (SG_ERR_DID_*).
        host_status: u16,
        /// Linux SCSI driver status (SG_ERR_DRIVER_*).
        driver_status: u16,
        /// SG `info` field; bit 0 (SG_INFO_OK_MASK) is set for a non-GOOD
        /// completion, including an ordinary CHECK CONDITION.
        info: u32,
        /// Sense bytes, if the driver captured any.
        sense: Vec<u8>,
    },

    /// The host refused allocation or request size before dispatching any CDB.
    /// Unlike a generic adapter InvalidInput, this proves no command was issued.
    #[error("invalid argument: {0}")]
    HostCapacityRefused(&'static str),

    /// A caller-supplied argument violated a documented constraint of the
    /// transport. Distinct from [`ScsiError::InvalidResponse`], which is
    /// about bytes coming back from the device.
    #[error("invalid argument: {0}")]
    InvalidInput(&'static str),
}

impl ScsiError {
    /// Whether a transport completion reports a host-adapter timeout.
    /// Target status, driver status, sense and info do not change this predicate.
    /// Returns false on targets without Linux transport completions.
    pub fn is_host_timeout(&self) -> bool {
        match self {
            #[cfg(target_os = "linux")]
            Self::TransportError { host_status, .. } => *host_status == SG_ERR_DID_TIME_OUT,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a Linux transport completion can carry a host timeout.
    #[test]
    fn host_timeout_rejects_non_transport_errors() {
        for error in [
            ScsiError::Cancelled,
            ScsiError::Truncated { got: 1, need: 2 },
            ScsiError::InvalidResponse {
                offset: 0,
                detail: "test response",
            },
            ScsiError::HostCapacityRefused("test allocation"),
            ScsiError::InvalidInput("test argument"),
        ] {
            assert!(!error.is_host_timeout(), "{error:?}");
        }
        #[cfg(target_os = "linux")]
        for error in [
            ScsiError::Io(std::io::Error::from(std::io::ErrorKind::TimedOut)),
            ScsiError::CheckCondition {
                sense: vec![0x70, 0, 2],
                bytes_transferred: 0,
            },
            ScsiError::UnexpectedStatus { status: 0x08 },
        ] {
            assert!(!error.is_host_timeout(), "{error:?}");
        }
    }

    /// The host code alone decides, regardless of target status, sense or info.
    #[cfg(target_os = "linux")]
    #[test]
    fn host_timeout_uses_only_the_did_time_out_host_code() {
        assert_eq!(SG_ERR_DID_TIME_OUT, 0x0003);
        for (status, sense, driver_status, info) in [
            (0, Vec::new(), 0, 0),
            (
                0x02,
                vec![0x70, 0, 2, 0, 0, 0, 0, 10, 0, 0, 0, 0, 4, 7],
                8,
                1,
            ),
            (0x08, vec![0xff], 0xffff, u32::MAX),
        ] {
            for host_status in [0x0003, 0, 0x0001] {
                let error = ScsiError::TransportError {
                    status,
                    host_status,
                    driver_status,
                    info,
                    sense: sense.clone(),
                };
                assert_eq!(error.is_host_timeout(), host_status == 0x0003, "{error:?}");
            }
        }
    }
}
