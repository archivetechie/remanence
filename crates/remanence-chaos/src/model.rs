//! Stateful virtual SSC tape and SMC changer transport for crash tests.
//!
//! `VirtualTape::durable_frontier` counts durable leading records. WRITE and
//! immediate WRITE FILEMARKS buffer new records; fixed WRITE contributes one
//! record per block. Overwrite retracts the frontier to the overwrite position.
//! `VirtualWorld::power_cut(bay, keep)` retains any prefix from the frontier
//! through EOD and invalidates position. Generic also queues UNIT ATTENTION
//! `06/29/00`; the measured profile leaves no attention pending.
//! INQUIRY leaves that attention pending. READ POSITION sets LONU/MPU until
//! successful LOAD, REWIND, or LOCATE; relative I/O refuses unknown position.
//!
//! Synchronization follows [SSC-3 revision 01c][ssc], section 4.2.8:
//!
//! | Modeled command | Clause | Synchronization |
//! | --- | --- | --- |
//! | WRITE FILEMARKS(6) | 6.9 | IMMED=0, including count zero, proves all records |
//! | READ(6) | 6.4 | Flush before reading |
//! | LOCATE(10), LOCATE(16) | 6.3, 7.3 | Flush before positioning |
//! | REWIND | 7.8 | Flush before rewinding |
//! | LOAD UNLOAD | 7.2 | Flush before loading or unloading |
//! | SPACE(6), SPACE(16) | 6.6, 7.10 | Flush except zero count outside EOD mode |
//!
//! Positioning completes synchronously here, including IMMED requests. Queries
//! (TUR, INQUIRY, MODE SENSE, READ POSITION, READ BLOCK LIMITS, LOG SENSE,
//! MAINTENANCE IN) do not flush. MODE SELECT's supported block/compression fields
//! do not guarantee synchronization; partition changes are not modeled. Changer
//! MOVE MEDIUM and READ ELEMENT STATUS do not synchronize a drive.
//!
//! [ssc]: https://www.13thmonkey.org/documentation/SCSI/ssc3r01c.pdf
//!
//! `ChaosTransport` applies scenario fault `RSP-01` (or action
//! `{"lost_response":true}`) after a successful underlying command. The existing
//! matcher and transient/persistent scopes apply to every command. It returns
//! Linux SG `TransportError` with DID_TIME_OUT, empty sense, and unknown host
//! position; the command's media or changer effects remain intact.
//!
//! `crate::file_model::MemoryDirectory` separates written and durable inode bytes
//! and directory entries. Crashes retain any byte prefix of an unsynced append;
//! unsynced creates and renames may disappear. A failed sync discards dirty bytes
//! and a later successful sync cannot restore them. The shared
//! `remanence_library::durable_file` traits feed checkpoint, parity, and audit
//! journals without changing their framing or synchronization order. Host files
//! mirror visible bytes for existing replay and locking; crash snapshots replace
//! them with surviving model bytes in a fresh state directory.
//!
//! The API write-owner durability tests checkpoint three objects on one tape.
//! They capture every command completion, append, before/after sync, namespace
//! operation, and client commit receipt. The default suite retains only the tape
//! frontier and discards unsynced bytes and names at every cut: the maximum-loss
//! choice exposes a missing barrier. It also samples failed syncs and one-byte /
//! penultimate-byte tears at the first dirty header and last dirty frame sync
//! of each file.
//! Four independent recovery workers keep this suite near one minute. The
//! missing-barrier control stays in the default suite and stops at its first loss.
//!
//! `DriveProfile::MeasuredHpLto6` models the reporter's lost-mark and short-ERASE
//! answers, including simulated command expiry; `Generic` retains the defaults.
//!
//! The ignored full suite explores all buffered record counts through eight
//! records (otherwise first/middle/last), both namespace outcomes, and journal
//! tails at zero, one, middle, penultimate, and final byte. Tail choices vary one
//! journal at a time with minimum tape retention; this is a deterministic boundary
//! matrix, not the Cartesian product of all failures. Every sync boundary also
//! explores a failed sync followed by a successful retry. Run the full suite with
//! `cargo test -p remanence-api --lib durability -- --ignored` (about 12 minutes).
//! See `docs/architecture-overview.md` for suite commands and refusal references.
//!
//! Restart uses the daemon checkpoint replay and the in-process write/read
//! session engines. It checks receipts, exact payloads, durable authority limits,
//! and the next append position. Tail discard uses operator preview/confirmation.
//! Durable commits whose reply is not yet delivered may also appear on restart.
//!
//! A test-only transport sets IMMED on every WRITE FILEMARKS. The same property
//! must detect lost acknowledged bytes. Known recovery refusals without tape
//! identity are counted and pinned explicitly; they remain recovery defects,
//! not evidence that the full refusal-identity requirement passes.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use remanence_library::transport::{SgTransport, TimeoutClass, TransferOutcome};
use remanence_library::{DeviceCaptures, ElementLayout, IdentitySource, Library};
use remanence_scsi::{Inquiry, ScsiError};

const DEFAULT_BLOCK_SIZE: u32 = 1024 * 1024;
const DEFAULT_CAPACITY_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_BLOCK_LENGTH: u32 = 0x00ff_ffff;
const MIN_BLOCK_LENGTH: u16 = 1;
const CHANGER_PATH: &str = "/dev/sg-chaos-changer";
const DRIVE_PATH_PREFIX: &str = "/dev/sg-chaos-drive-";

/// Shared virtual library state cloned into changer and drive transports.
pub type SharedVirtualWorld = Arc<Mutex<VirtualWorld>>;

/// One virtual tape record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Record {
    /// One data block written by a single WRITE(6) command.
    Block(Vec<u8>),
    /// An all-zero data block stored sparsely by the virtual transport.
    ///
    /// This preserves the exact record length and readback bytes without
    /// allocating gigabytes for terminal-index separation extents in
    /// hermetic tape-model tests.
    ZeroBlock(u32),
    /// One tape filemark.
    Filemark,
}

/// A virtual cartridge held by the model.
#[derive(Clone, Debug)]
pub struct VirtualTape {
    /// Tape records in physical order.
    pub records: Vec<Record>,
    /// Current fixed sense (key, ASC, ASCQ) at the missing end-of-data mark.
    pub missing_eod_sense: Option<(u8, u8, u8)>,
    /// Record boundary left by a successful short ERASE, if still intact.
    pub short_erased_end: Option<usize>,
    /// Opt-in partial bytes returned by a measured variable READ at a lost mark.
    pub torn_read_bytes: Option<u32>,
    /// Physical records that return an unrecovered read error until overwritten.
    pub unreadable_records: BTreeSet<usize>,
    /// Number of leading records proved durable by a synchronizing command.
    pub durable_frontier: usize,
    /// EOM early-warning threshold in bytes.
    pub capacity_bytes: u64,
    /// Total data bytes written through this model.
    pub written_bytes: u64,
    /// Whether the model reports the medium as write-protected.
    pub write_protected: bool,
    /// Whether the model reports WORM media.
    pub worm: bool,
    /// Current fixed block size reported by MODE SENSE.
    pub block_size: u32,
    /// Hardware compression flag reported by MODE SENSE.
    pub compression: bool,
    /// Additional partitions reported by Medium Partition MODE SENSE.
    pub additional_partitions: u8,
    /// Test-only device quirk: acknowledge MODE SELECT while retaining the
    /// prior block size reported by subsequent MODE SENSE.
    pub retain_block_size_on_mode_select: bool,
    /// Test-only device quirk: acknowledge MODE SELECT while retaining the
    /// prior compression state reported by subsequent MODE SENSE.
    pub retain_compression_on_mode_select: bool,
    /// TapeAlert flags currently reported for this cartridge.
    pub tape_alert_flags: BTreeSet<u8>,
    /// Whether this cartridge is a cleaning cartridge.
    pub cleaning_cart: bool,
    /// If set, the cartridge is considered expired and fast-ejects when loaded.
    pub cleaning_cart_expired: bool,
    /// If set, the cartridge clears the drive's dirty state after this many ops.
    pub cleaning_cycle_ops: Option<u64>,
}

impl VirtualTape {
    /// Build an empty writable virtual tape.
    pub fn empty(capacity_bytes: u64, block_size: u32) -> Self {
        Self {
            records: Vec::new(),
            durable_frontier: 0,
            missing_eod_sense: None,
            short_erased_end: None,
            torn_read_bytes: None,
            unreadable_records: BTreeSet::new(),
            capacity_bytes,
            written_bytes: 0,
            write_protected: false,
            worm: false,
            block_size,
            compression: false,
            additional_partitions: 0,
            retain_block_size_on_mode_select: false,
            retain_compression_on_mode_select: false,
            tape_alert_flags: BTreeSet::new(),
            cleaning_cart: false,
            cleaning_cart_expired: false,
            cleaning_cycle_ops: None,
        }
    }
}

/// One exported tape file. Offsets retain individual data-record boundaries;
/// the optional filemark records its absolute physical record index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportedTapeFile {
    /// Physical record index of the first record in this file.
    pub start_record: usize,
    /// Concatenated data bytes, with sparse zero records expanded.
    pub bytes: Vec<u8>,
    /// Byte offset of each data record within `bytes`.
    pub record_offsets: Vec<usize>,
    /// Physical index of the terminating filemark, absent for a torn tail.
    pub filemark_record: Option<usize>,
}

/// Portable byte streams and physical boundaries from the chaos tape model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportedTapeImage {
    /// Files in order, including empty files terminated by filemarks.
    pub files: Vec<ExportedTapeFile>,
    /// EOD is immediately after the last physical record.
    pub eod_record: usize,
}

impl VirtualTape {
    /// Export all physical records, including consecutive filemarks and a
    /// possible unterminated tail. A final filemark does not invent an extra file.
    pub fn export_image(&self) -> ExportedTapeImage {
        let mut files = Vec::new();
        let mut file = ExportedTapeFile {
            start_record: 0,
            bytes: Vec::new(),
            record_offsets: Vec::new(),
            filemark_record: None,
        };
        for (index, record) in self.records.iter().enumerate() {
            match record {
                Record::Block(bytes) => {
                    file.record_offsets.push(file.bytes.len());
                    file.bytes.extend_from_slice(bytes);
                }
                Record::ZeroBlock(len) => {
                    file.record_offsets.push(file.bytes.len());
                    file.bytes.resize(
                        file.bytes
                            .len()
                            .checked_add(*len as usize)
                            .expect("exported tape file length overflows usize"),
                        0,
                    );
                }
                Record::Filemark => {
                    file.filemark_record = Some(index);
                    files.push(file);
                    file = ExportedTapeFile {
                        start_record: index + 1,
                        bytes: Vec::new(),
                        record_offsets: Vec::new(),
                        filemark_record: None,
                    };
                }
            }
        }
        if !file.record_offsets.is_empty() {
            files.push(file);
        }
        ExportedTapeImage {
            files,
            eod_record: self.records.len(),
        }
    }
}

#[cfg(test)]
mod image_export_tests {
    use super::*;

    #[test]
    fn export_expands_zeros_preserves_filemarks_and_physical_eod() {
        let mut tape = VirtualTape::empty(1024, 4);
        assert_eq!(
            tape.export_image(),
            ExportedTapeImage {
                files: vec![],
                eod_record: 0
            }
        );
        tape.records = vec![
            Record::Block(vec![1, 2]),
            Record::ZeroBlock(4),
            Record::Filemark,
            Record::Filemark,
            Record::Block(vec![3]),
        ];
        let exported = tape.export_image();
        assert_eq!(exported.eod_record, 5);
        assert_eq!(
            exported.files,
            vec![
                ExportedTapeFile {
                    start_record: 0,
                    bytes: vec![1, 2, 0, 0, 0, 0],
                    record_offsets: vec![0, 2],
                    filemark_record: Some(2)
                },
                ExportedTapeFile {
                    start_record: 3,
                    bytes: vec![],
                    record_offsets: vec![],
                    filemark_record: Some(3)
                },
                ExportedTapeFile {
                    start_record: 4,
                    bytes: vec![3],
                    record_offsets: vec![0],
                    filemark_record: None
                },
            ]
        );
        tape.records.push(Record::Filemark);
        let complete = tape.export_image();
        assert_eq!(complete.eod_record, 6);
        assert_eq!(complete.files.len(), 3);
        assert_eq!(complete.files[2].filemark_record, Some(5));
    }
}

fn record_data_bytes(records: &[Record]) -> u64 {
    records
        .iter()
        .map(|record| match record {
            Record::Block(block) => block.len() as u64,
            Record::ZeroBlock(len) => u64::from(*len),
            Record::Filemark => 0,
        })
        .sum()
}

fn recompute_written_bytes(tape: &mut VirtualTape) {
    tape.written_bytes = record_data_bytes(&tape.records);
}

impl Default for VirtualTape {
    fn default() -> Self {
        Self::empty(DEFAULT_CAPACITY_BYTES, DEFAULT_BLOCK_SIZE)
    }
}

/// One storage slot in the virtual changer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SlotState {
    /// SCSI element address of this storage slot.
    pub address: u16,
    /// Whether the model reports a cartridge present in this slot.
    pub full: bool,
    /// Barcode currently in the slot.
    pub barcode: Option<String>,
    /// Whether the accessor can reach this slot.
    pub access: bool,
    /// Whether the slot reports an element exception.
    pub except: bool,
}

/// Shared virtual changer/tape state.
#[derive(Clone, Debug)]
pub struct VirtualWorld {
    /// Every modeled command paired with the timeout class active at issue.
    pub command_log: Vec<ModelCommandRecord>,
    /// Current modeled command count per drive bay.
    pub drive_commands_in_flight: HashMap<u16, u32>,
    /// Highest modeled command concurrency observed per drive bay.
    pub max_drive_commands_in_flight: HashMap<u16, u32>,
    /// Barcode-keyed virtual tapes.
    pub tapes: HashMap<String, VirtualTape>,
    /// Storage slots in element-address order.
    pub slots: Vec<SlotState>,
    /// Drive bay element address to loaded barcode.
    pub drive_bays: HashMap<u16, Option<String>>,
    /// Drive bay element address to source slot, when known.
    pub drive_source_slots: HashMap<u16, Option<u16>>,
    /// Virtual changer serial returned by VPD 0x80.
    pub changer_serial: String,
    /// Drive bay element address to drive serial returned by VPD 0x80.
    pub drive_serials: HashMap<u16, String>,
    /// Drive bay element address to drive-level TapeAlert flags.
    pub drive_alert_flags: HashMap<u16, BTreeSet<u8>>,
    /// Per-bay cleaning simulation state.
    pub drive_states: HashMap<u16, VirtualDriveState>,
    /// Changer element layout.
    pub element_layout: ElementLayout,
    /// A magazine the operator has pulled out of the changer, if any.
    pub removed_magazine: Option<RemovedMagazine>,
    /// Unit attention the changer reports to its next command other than
    /// INQUIRY, as (key, ASC, ASCQ).
    pub changer_unit_attention: Option<(u8, u8, u8)>,
    /// Changer TEST UNIT READY commands still to answer with status BUSY.
    pub changer_busy_polls: u32,
}

/// A storage magazine pulled out of the virtual changer.
///
/// While it is out, element status reports its slots empty, inaccessible and
/// with element exception `3B/12` (medium magazine removed), and a MOVE MEDIUM
/// touching one of them answers `02/3B/12`. Cartridges stay in `slots`, so a
/// test can change them while the magazine is out, as an operator might. The
/// operator reinserts it after `reinsert_after_polls` changer TEST UNIT READY
/// commands; reinsertion queues unit attention `06/28/00` when
/// `unit_attention_on_insert` is set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemovedMagazine {
    /// Storage slot addresses the magazine carries.
    pub slots: BTreeSet<u16>,
    /// Changer TEST UNIT READY polls before reinsertion; `None` keeps it out.
    pub reinsert_after_polls: Option<u32>,
    /// Changer TEST UNIT READY polls answered while it is out.
    pub polls: u32,
    /// The whole changer answers NOT READY `02/3B/12` to TEST UNIT READY and
    /// MOVE MEDIUM while it is out, as a single-magazine autoloader does.
    /// Otherwise TEST UNIT READY is GOOD and only its slots are unavailable.
    pub not_ready_while_removed: bool,
    /// Reinsertion queues unit attention `06/28/00`.
    pub unit_attention_on_insert: bool,
}

/// How a simulated drive reports whether its loaded cartridge is WORM.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MediumTypeReporting {
    /// Type the cartridge in the MODE SENSE header (the default behavior).
    #[default]
    Header,
    /// Report header medium type zero and answer the Medium Configuration page.
    ConfigurationPage,
    /// Report header medium type zero and refuse the Medium Configuration page.
    Unsupported,
}

impl MediumTypeReporting {
    /// Produce the header medium type without changing the loaded tape's state.
    fn medium_type(self, worm: bool) -> u8 {
        match self {
            Self::Header if worm => 0x9c,
            Self::Header => 0x98,
            Self::ConfigurationPage | Self::Unsupported => 0,
        }
    }
}

/// Opt-in answers for the reporter's measured drive; Generic keeps the usual model.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DriveProfile {
    /// The original virtual drive answers.
    #[default]
    Generic,
    /// HP LTO-6 answers observed during power-loss recovery.
    MeasuredHpLto6,
}

/// Simulated durations for the measured profile's timed failure answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MeasuredTimings {
    /// M14: READ at the short-erased end, in milliseconds.
    pub read_at_short_erased_end_ms: u32,
    /// W18: partial READ at a lost mark, in milliseconds.
    pub read_at_lost_mark_ms: u32,
    /// M8: SPACE(EOD) at a lost mark from BOT, in milliseconds.
    pub space_eod_missing_mark_ms: u32,
    /// M8's longest SPACE over filemarks, used for every count, in milliseconds.
    pub space_filemarks_missing_mark_ms: u32,
}

impl Default for MeasuredTimings {
    fn default() -> Self {
        Self {
            read_at_short_erased_end_ms: 923_000,
            read_at_lost_mark_ms: 368_000,
            space_eod_missing_mark_ms: 310_000,
            space_filemarks_missing_mark_ms: 956_000,
        }
    }
}

/// Opt-in outcomes of rewriting the filemark immediately before a repair end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RewriteFault {
    /// Power fails before the write changes the tape.
    CutBeforeWrite,
    /// The stretch leaves the rewritten mark and preceding records unreadable.
    CutInsideStretch {
        /// Number of damaged records before the rewritten filemark.
        damaged: usize,
    },
    /// The stretch lands, but its end-of-data mark does not.
    CutAfterStretch,
    /// Both the filemark and end land before power fails.
    CutAfterBoth,
    /// Good completion hides a missing end behind the drive's recent-write view.
    GoodButEndNotWritten,
    /// Good completion hides a changed block behind the recent-write view.
    GoodButBlockChanged {
        /// Distance back from the rewritten filemark to the changed block.
        back: usize,
    },
    /// Good completion defers the end until the next accepted motion.
    GoodButEndAtNextMotion,
}

/// Per-drive mechanical, removal-lock and cleaning simulation state.
#[derive(Clone, Debug, Default)]
pub struct VirtualDriveState {
    /// Opt-in drive-specific answers.
    pub profile: DriveProfile,
    /// Simulated durations used only by the measured profile.
    pub measured_timings: MeasuredTimings,
    /// A returned lost-mark SPACE sense makes position reporting falsely claim BOT.
    missing_mark_false_bop: bool,
    /// How MODE SENSE reports the loaded cartridge's WORM state.
    pub medium_type_reporting: MediumTypeReporting,
    /// One-shot current fixed sense (key, ASC, ASCQ) for the next READ POSITION; off by default.
    pub next_read_position_sense: Option<(u8, u8, u8)>,
    /// Opt-in current fixed senses (key, ASC, ASCQ) rejecting successive SSC LOADs.
    /// Default empty; each answer consumes one entry without performing the LOAD.
    pub load_senses: std::collections::VecDeque<(u8, u8, u8)>,
    /// One-shot sense on a READ that reaches this record.
    pub read_sense_at: Option<(u64, (u8, u8, u8))>,
    /// One-shot sense on a forward SPACE that crosses this record.
    pub space_sense_at: Option<(u64, (u8, u8, u8))>,
    /// Number of SPACE(EOD) commands to complete before reporting a missing mark.
    pub normal_eod_spaces: usize,
    /// This model's single initiator PREVENT survives transport close/reopen.
    pub removal_prevented: bool,
    /// After how many drive ops the drive becomes dirty.
    pub dirty_after_ops: Option<u64>,
    /// Number of drive ops since the last clean-cycle reset.
    pub op_count: u64,
    /// Remaining ops before a cleaning cartridge auto-ejects.
    pub cleaning_cycle_ops_remaining: Option<u64>,
    /// Whether the drive has already reported flag 20 for the current dirty cycle.
    pub dirty_alert_reported: bool,
    /// The cartridge in this bay sits unthreaded, as after an SSC UNLOAD
    /// that no changer move followed: TEST UNIT READY and media commands
    /// answer NOT READY / INITIALIZING COMMAND REQUIRED (`02/04/02`) until an
    /// SSC LOAD threads it. Moving the cartridge out of the bay clears it.
    pub initializing_command_required: bool,
    /// Opt in to SSC UNLOAD leaving a seated cartridge unthreaded.
    pub unload_leaves_unthreaded: bool,
    /// Opt in (default 0, off): a cartridge seated in this bay answers NOT READY /
    /// MEDIUM NOT PRESENT (`02/3A/00`) to TEST UNIT READY and to media commands until this
    /// many SSC LOADs have arrived, as a drive that did not thread a cartridge after MOVE
    /// MEDIUM does. Each SSC LOAD takes one off, so `1` answers NO MEDIUM until the first
    /// LOAD and `2` answers it again after that LOAD. Moving the cartridge out of the bay
    /// clears it.
    pub no_medium_until_loads: u32,
    /// Opt in to one ready-transition attention after each successful SSC LOAD.
    pub ready_transition_after_load: bool,
    /// Fault consumed only by a one-filemark rewrite of an existing filemark.
    pub rewrite_fault: Option<RewriteFault>,
    /// Opt in to charging later commands for a timed-out command's remaining work.
    pub busy_after_expiry: bool,
    /// Milliseconds of abandoned work still occupying the drive.
    busy_remaining_ms: u32,
    /// Recent written records, starting at the stored index, followed by cached EOD.
    rewrite_read_view: Option<(usize, Vec<Record>)>,
    /// An end that lands only when an accepted motion starts.
    pending_rewrite_end: bool,
    /// LOAD's attention remains pending across INQUIRY, behind reset attention.
    ready_transition_pending: bool,
    /// Reset unit attention remains pending until an eligible command consumes it.
    pub reset_unit_attention: bool,
    /// Reset destroys position knowledge until LOAD, REWIND, or LOCATE completes.
    pub position_unknown: bool,
}

impl VirtualDriveState {
    /// A cut resets drive knowledge without applying another tape truncation.
    fn reset_after_power_cut(&mut self) {
        self.reset_unit_attention = self.profile == DriveProfile::Generic;
        self.position_unknown = true;
        self.ready_transition_pending = false;
        self.rewrite_read_view = None;
        self.pending_rewrite_end = false;
        self.busy_remaining_ms = 0;
    }
}

impl VirtualWorld {
    /// Build a single-drive virtual library with `slot_count` storage slots.
    pub fn single_drive(
        changer_serial: impl Into<String>,
        bay: u16,
        drive_serial: impl Into<String>,
        slot_start: u16,
        slot_count: u16,
    ) -> Self {
        let slots = (0..slot_count)
            .map(|offset| SlotState {
                address: slot_start.saturating_add(offset),
                full: false,
                barcode: None,
                access: true,
                except: false,
            })
            .collect::<Vec<_>>();
        let mut drive_serials = HashMap::new();
        drive_serials.insert(bay, drive_serial.into());
        let mut drive_bays = HashMap::new();
        drive_bays.insert(bay, None);
        let mut drive_source_slots = HashMap::new();
        drive_source_slots.insert(bay, None);
        let mut drive_alert_flags = HashMap::new();
        drive_alert_flags.insert(bay, BTreeSet::new());
        let mut drive_states = HashMap::new();
        drive_states.insert(bay, VirtualDriveState::default());
        Self {
            command_log: Vec::new(),
            drive_commands_in_flight: HashMap::new(),
            max_drive_commands_in_flight: HashMap::new(),
            tapes: HashMap::new(),
            slots,
            drive_bays,
            drive_source_slots,
            changer_serial: changer_serial.into(),
            drive_serials,
            drive_alert_flags,
            drive_states,
            element_layout: ElementLayout {
                robot_address: 0,
                drive_start: bay,
                drive_count: 1,
                slot_start,
                slot_count,
                ie_start: 0,
                ie_count: 0,
            },
            removed_magazine: None,
            changer_unit_attention: None,
            changer_busy_polls: 0,
        }
    }

    /// Pull a magazine carrying `slots` out of the changer. It stays out until
    /// [`Self::reinsert_magazine`] or its configured poll count.
    pub fn remove_magazine(&mut self, slots: impl IntoIterator<Item = u16>) {
        self.removed_magazine = Some(RemovedMagazine {
            slots: slots.into_iter().collect(),
            reinsert_after_polls: None,
            polls: 0,
            not_ready_while_removed: false,
            unit_attention_on_insert: true,
        });
    }

    /// Reinsert the removed magazine now, queueing its unit attention.
    pub fn reinsert_magazine(&mut self) {
        if let Some(magazine) = self.removed_magazine.take() {
            if magazine.unit_attention_on_insert {
                self.changer_unit_attention = Some((0x06, 0x28, 0x00));
            }
        }
    }

    /// True while a magazine is out and carries `slot`.
    pub fn slot_in_removed_magazine(&self, slot: u16) -> bool {
        self.removed_magazine
            .as_ref()
            .is_some_and(|magazine| magazine.slots.contains(&slot))
    }

    /// Cut drive power, retaining exactly `keep` records, including every durable record.
    /// Invalid bays or retention choices leave the world unchanged.
    pub fn power_cut(&mut self, bay: u16, keep: usize) -> Result<(), ScsiError> {
        let barcode = self
            .loaded_barcode(bay)
            .ok_or(ScsiError::InvalidInput("power cut requires loaded tape"))?
            .to_owned();
        let tape = self
            .tapes
            .get_mut(&barcode)
            .ok_or(ScsiError::InvalidInput("missing virtual tape"))?;
        if !(tape.durable_frontier..=tape.records.len()).contains(&keep) {
            return Err(ScsiError::InvalidInput(
                "power cut keep is outside buffered frontier",
            ));
        }
        tape.records.truncate(keep);
        tape.unreadable_records.retain(|&index| index < keep);
        if tape.short_erased_end != Some(keep) {
            tape.short_erased_end = None;
        }
        tape.durable_frontier = keep;
        recompute_written_bytes(tape);
        let state = self.drive_states.entry(bay).or_default();
        state.reset_after_power_cut();
        Ok(())
    }

    /// Cut power mid-write, retaining the chosen prefix and leaving it without an EOD mark.
    pub fn power_cut_during_write(&mut self, bay: u16, keep: usize) -> Result<(), ScsiError> {
        self.power_cut(bay, keep)?;
        let barcode = self
            .loaded_barcode(bay)
            .expect("power cut checked tape")
            .to_owned();
        let tape = self.tapes.get_mut(&barcode).expect("loaded tape");
        tape.missing_eod_sense = Some((3, 0x14, 0));
        tape.short_erased_end = None;
        Ok(())
    }

    /// Return the role to use for a transport factory path.
    pub fn role_for_path(&self, path: impl AsRef<std::path::Path>) -> Option<DeviceRole> {
        let path = path.as_ref().to_string_lossy();
        if path == CHANGER_PATH {
            return Some(DeviceRole::Changer);
        }
        let suffix = path.strip_prefix(DRIVE_PATH_PREFIX)?;
        let bay = u16::from_str_radix(suffix, 16).ok()?;
        self.drive_serials
            .contains_key(&bay)
            .then_some(DeviceRole::Drive { bay })
    }

    /// Insert a tape and place its barcode in the given storage slot.
    pub fn put_tape_in_slot(
        &mut self,
        slot_address: u16,
        barcode: impl Into<String>,
        tape: VirtualTape,
    ) {
        let barcode = barcode.into();
        self.tapes.insert(barcode.clone(), tape);
        let slot = self
            .slots
            .iter_mut()
            .find(|slot| slot.address == slot_address)
            .expect("slot address belongs to virtual world");
        slot.full = true;
        slot.barcode = Some(barcode);
    }

    /// Insert a tape and mark it loaded in `bay`.
    pub fn put_tape_in_drive(
        &mut self,
        bay: u16,
        barcode: impl Into<String>,
        source_slot: Option<u16>,
        tape: VirtualTape,
    ) {
        let barcode = barcode.into();
        self.tapes.insert(barcode.clone(), tape);
        self.drive_bays.insert(bay, Some(barcode));
        self.drive_source_slots.insert(bay, source_slot);
    }

    /// Leave the cartridge in `bay` unthreaded, as a daemon killed between
    /// SSC UNLOAD and the changer move does: the drive then answers NOT
    /// READY / INITIALIZING COMMAND REQUIRED until an SSC LOAD arrives.
    pub fn leave_cartridge_unthreaded(&mut self, bay: u16) {
        self.drive_states
            .entry(bay)
            .or_default()
            .initializing_command_required = true;
    }

    fn awaits_initializing_command(&self, bay: u16) -> bool {
        self.drive_bays.get(&bay).is_some_and(Option::is_some)
            && self
                .drive_states
                .get(&bay)
                .is_some_and(|state| state.initializing_command_required)
    }

    fn answers_no_medium_until_load(&self, bay: u16) -> bool {
        self.drive_bays.get(&bay).is_some_and(Option::is_some)
            && self
                .drive_states
                .get(&bay)
                .is_some_and(|state| state.no_medium_until_loads > 0)
    }

    /// Loaded barcode in `bay`, if any.
    pub fn loaded_barcode(&self, bay: u16) -> Option<&str> {
        self.drive_bays.get(&bay)?.as_deref()
    }

    /// Set one TapeAlert flag on a virtual cartridge.
    pub fn set_tape_alert(&mut self, barcode: impl AsRef<str>, flag: u8) -> bool {
        if !(1..=remanence_scsi::log_sense::TAPE_ALERT_FLAG_COUNT).contains(&flag) {
            return false;
        }
        let Some(tape) = self.tapes.get_mut(barcode.as_ref()) else {
            return false;
        };
        tape.tape_alert_flags.insert(flag)
    }

    /// Set one drive-level TapeAlert flag on a virtual bay.
    pub fn set_drive_alert(&mut self, bay: u16, flag: u8) -> bool {
        if !(1..=remanence_scsi::log_sense::TAPE_ALERT_FLAG_COUNT).contains(&flag) {
            return false;
        }
        self.drive_alert_flags.entry(bay).or_default().insert(flag)
    }

    /// Arm one bay to become dirty after `dirty_after_ops` drive commands.
    pub fn arm_drive_dirty_after_ops(&mut self, bay: u16, dirty_after_ops: u64) -> bool {
        let Some(state) = self.drive_states.get_mut(&bay) else {
            return false;
        };
        state.dirty_after_ops = Some(dirty_after_ops);
        state.op_count = 0;
        state.dirty_alert_reported = false;
        true
    }

    /// Mark one storage slot inaccessible in the honest model state.
    pub fn set_slot_inaccessible(&mut self, address: u16) -> bool {
        let Some(slot) = self.slots.iter_mut().find(|slot| slot.address == address) else {
            return false;
        };
        slot.access = false;
        slot.except = true;
        true
    }

    /// Mark one storage slot full while leaving its barcode unreadable.
    pub fn set_slot_full_without_voltag(&mut self, address: u16) -> bool {
        let Some(slot) = self.slots.iter_mut().find(|slot| slot.address == address) else {
            return false;
        };
        slot.full = true;
        slot.barcode = None;
        true
    }

    /// Build a public `Library` snapshot consistent with this virtual world.
    pub fn library_snapshot(&self) -> Library {
        let changer_inquiry = parse_inquiry(changer_inquiry_response());
        let elements = self.element_status_bytes();
        let element_status =
            remanence_scsi::read_element_status::parse(&elements).expect("model RES parses");
        let captures = DeviceCaptures {
            changer_inquiry,
            unit_serial: self.changer_serial.clone(),
            device_id: None,
            element_status,
            changer_sg: PathBuf::from(CHANGER_PATH),
            changer_sysfs: PathBuf::from("/sys/chaos/changer"),
        };
        let mut library = Library::from_captures(captures);
        for bay in &mut library.drive_bays {
            if let Some(installed) = &mut bay.installed {
                installed.identity_source = IdentitySource::DvcidAndInquiry;
                installed.sg_path = Some(drive_path(bay.element_address));
                installed.sysfs_path = Some(PathBuf::from(format!(
                    "/sys/chaos/drive/{:04x}",
                    bay.element_address
                )));
            }
        }
        library
    }

    fn element_status_bytes(&self) -> Vec<u8> {
        let mut pages = Vec::new();
        append_element_page(
            &mut pages,
            1,
            COMMON_DESC_LEN,
            vec![common_descriptor(
                self.element_layout.robot_address,
                false,
                None,
                None,
            )],
            false,
        );

        let slot_descs = self
            .slots
            .iter()
            .map(|slot| {
                if self.slot_in_removed_magazine(slot.address) {
                    let mut desc =
                        descriptor_with_voltag(slot.address, false, None, None, None, false, true);
                    desc[4] = 0x3b;
                    desc[5] = 0x12;
                    return desc;
                }
                descriptor_with_voltag(
                    slot.address,
                    slot.full,
                    slot.barcode.as_deref(),
                    None,
                    None,
                    slot.access,
                    slot.except,
                )
            })
            .collect::<Vec<_>>();
        append_element_page(&mut pages, 2, DESC_WITH_VOLTAG_LEN, slot_descs, true);

        let drive_descs = self
            .drive_serials
            .iter()
            .map(|(&bay, serial)| {
                let barcode = self.drive_bays.get(&bay).and_then(Option::as_deref);
                let source = self.drive_source_slots.get(&bay).copied().flatten();
                descriptor_with_voltag(
                    bay,
                    barcode.is_some(),
                    barcode,
                    source,
                    Some(serial.as_str()),
                    true,
                    false,
                )
            })
            .collect::<Vec<_>>();
        append_element_page(
            &mut pages,
            4,
            DESC_WITH_VOLTAG_AND_DVCID_LEN,
            drive_descs,
            true,
        );

        let num_elements = 1 + self.slots.len() + self.drive_serials.len();
        let mut response = vec![0u8; 8];
        response[0..2].copy_from_slice(&self.element_layout.robot_address.to_be_bytes());
        response[2..4].copy_from_slice(&(num_elements as u16).to_be_bytes());
        response[5] = ((pages.len() >> 16) & 0xff) as u8;
        response[6] = ((pages.len() >> 8) & 0xff) as u8;
        response[7] = (pages.len() & 0xff) as u8;
        response.extend_from_slice(&pages);
        response
    }
}

/// Device role for a `ModelTransport` instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceRole {
    /// Medium changer device.
    Changer,
    /// Sequential-access tape drive in a bay element.
    Drive {
        /// Drive bay element address.
        bay: u16,
    },
}

/// One model-transport command issue, including its active timeout class.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelCommandRecord {
    /// Virtual target that received the command.
    pub role: DeviceRole,
    /// CDB opcode, or zero when an empty invalid CDB was presented.
    pub opcode: u8,
    /// Timeout class most recently selected before this command.
    pub timeout_class: TimeoutClass,
}

struct ModelCommandGuard {
    world: SharedVirtualWorld,
    bay: Option<u16>,
}

impl Drop for ModelCommandGuard {
    fn drop(&mut self) {
        let Some(bay) = self.bay else {
            return;
        };
        let mut world = self.world.lock().expect("virtual world lock");
        let count = world
            .drive_commands_in_flight
            .get_mut(&bay)
            .expect("in-flight drive command was registered");
        *count = count.checked_sub(1).expect("in-flight count underflow");
    }
}

/// Stateful virtual SCSI transport for one changer or drive device.
#[derive(Debug)]
pub struct ModelTransport {
    world: SharedVirtualWorld,
    role: DeviceRole,
    position: u64,
    timeout_class: TimeoutClass,
}

impl ModelTransport {
    /// Construct a model transport for one virtual device.
    pub fn new(world: SharedVirtualWorld, role: DeviceRole) -> Self {
        Self {
            world,
            role,
            position: 0,
            timeout_class: TimeoutClass::Inquiry,
        }
    }

    /// Return the role this transport is serving.
    pub fn role(&self) -> DeviceRole {
        self.role
    }

    fn begin_command(&self, cdb: &[u8]) -> ModelCommandGuard {
        let bay = match self.role {
            DeviceRole::Changer => None,
            DeviceRole::Drive { bay } => Some(bay),
        };
        {
            let mut world = self.world.lock().expect("virtual world lock");
            world.command_log.push(ModelCommandRecord {
                role: self.role,
                opcode: cdb.first().copied().unwrap_or(0),
                timeout_class: self.timeout_class,
            });
            if let Some(bay) = bay {
                let in_flight = world.drive_commands_in_flight.entry(bay).or_default();
                *in_flight = in_flight.saturating_add(1);
                assert_eq!(
                    *in_flight, 1,
                    "model transport observed more than one drive command in flight"
                );
                let observed = *in_flight;
                let maximum = world.max_drive_commands_in_flight.entry(bay).or_default();
                *maximum = (*maximum).max(observed);
            }
        }
        ModelCommandGuard {
            world: Arc::clone(&self.world),
            bay,
        }
    }

    fn prepare_command(&self, cdb: &[u8]) -> Result<(), ScsiError> {
        let opcode = cdb.first().copied().unwrap_or(0);
        let DeviceRole::Drive { bay } = self.role else {
            // INQUIRY does not consume a pending unit attention; changer TEST
            // UNIT READY reports it after modelling the magazine.
            if !matches!(opcode, 0x00 | 0x12) {
                let mut world = self.world.lock().expect("virtual world lock");
                if let Some((key, asc, ascq)) = world.changer_unit_attention.take() {
                    return Err(check_condition(fixed_sense(key, asc, ascq, None, 0), 0));
                }
            }
            return Ok(());
        };
        let mut world = self.world.lock().expect("virtual world lock");
        let state = world.drive_states.entry(bay).or_default();
        // Abandoned drive work is charged before every command, including INQUIRY.
        if state.busy_remaining_ms > self.timeout_class.duration_ms() {
            state.busy_remaining_ms -= self.timeout_class.duration_ms();
            return Err(host_timeout());
        }
        state.busy_remaining_ms = 0;
        // INQUIRY does not consume a pending unit attention.
        if opcode != 0x12 && std::mem::take(&mut state.reset_unit_attention) {
            return Err(check_condition(fixed_sense(0x06, 0x29, 0x00, None, 0), 0));
        }
        if opcode != 0x12 && std::mem::take(&mut state.ready_transition_pending) {
            return Err(current_check_condition((6, 0x28, 0), 0));
        }
        if opcode == 0x34 {
            if let Some((key, asc, ascq)) = state.next_read_position_sense.take() {
                return Err(check_condition(fixed_sense(key, asc, ascq, None, 0), 0));
            }
        }
        if state.position_unknown && matches!(opcode, 0x08 | 0x0a | 0x10 | 0x11 | 0x91) {
            return Err(check_condition(fixed_sense(0x03, 0x15, 0x02, None, 0), 0));
        }
        // SSC synchronize-before-operation commands. Immediate positioning is
        // completed synchronously by this model; WFM IMMED is buffered separately.
        let space_sync = match opcode {
            0x11 if cdb.len() >= 5 => cdb[1] & 7 == 3 || read_u24(cdb, 2) != Some(0),
            0x91 if cdb.len() >= 12 => cdb[1] & 7 == 3 || cdb[4..12].iter().any(|byte| *byte != 0),
            _ => false,
        };
        if space_sync || matches!(opcode, 0x01 | 0x08 | 0x1b | 0x2b | 0x92) {
            if let Some(barcode) = world.loaded_barcode(bay).map(str::to_owned) {
                if let Some(tape) = world.tapes.get_mut(&barcode) {
                    tape.durable_frontier = tape.records.len();
                }
            }
        }
        Ok(())
    }

    fn position_known(&self) {
        if let DeviceRole::Drive { bay } = self.role {
            self.world
                .lock()
                .expect("virtual world lock")
                .drive_states
                .entry(bay)
                .or_default()
                .position_unknown = false;
        }
    }

    fn drive_bay(&self) -> Result<u16, ScsiError> {
        match self.role {
            DeviceRole::Drive { bay } => Ok(bay),
            DeviceRole::Changer => Err(ScsiError::InvalidInput("drive command sent to changer")),
        }
    }

    fn ensure_changer(&self) -> Result<(), ScsiError> {
        match self.role {
            DeviceRole::Changer => Ok(()),
            DeviceRole::Drive { .. } => {
                Err(ScsiError::InvalidInput("changer command sent to drive"))
            }
        }
    }

    fn advance_drive_cleaning_state(&self, world: &mut VirtualWorld) -> Result<bool, ScsiError> {
        let bay = self.drive_bay()?;
        let Some(barcode) = world.loaded_barcode(bay).map(str::to_string) else {
            return Ok(false);
        };
        let Some(tape) = world.tapes.get(&barcode) else {
            return Ok(false);
        };
        if tape.cleaning_cart {
            let mut auto_eject = false;
            {
                let state = world.drive_states.entry(bay).or_default();
                if let Some(remaining) = state.cleaning_cycle_ops_remaining.as_mut() {
                    if *remaining > 0 {
                        *remaining -= 1;
                    }
                    if *remaining == 0 {
                        auto_eject = true;
                        state.cleaning_cycle_ops_remaining = None;
                    }
                }
            }
            if auto_eject {
                let source_slot = world.drive_source_slots.get(&bay).copied().flatten();
                if let Some(source_slot) = source_slot {
                    let barcode = world
                        .drive_bays
                        .get_mut(&bay)
                        .and_then(Option::take)
                        .ok_or(ScsiError::InvalidInput("cleaning cart vanished"))?;
                    put_into_element(&mut *world, source_slot, barcode, Some(source_slot))?;
                    world.drive_source_slots.insert(bay, None);
                }
            }
            return Ok(auto_eject);
        }

        let dirty_reached = {
            let state = world.drive_states.entry(bay).or_default();
            state.op_count = state.op_count.saturating_add(1);
            if let Some(dirty_after_ops) = state.dirty_after_ops {
                state.op_count >= dirty_after_ops
            } else {
                false
            }
        };
        if dirty_reached {
            world.drive_alert_flags.entry(bay).or_default().insert(20);
        }
        Ok(false)
    }

    fn with_loaded_tape<R>(
        &self,
        world: &mut VirtualWorld,
        f: impl FnOnce(&mut VirtualTape) -> Result<R, ScsiError>,
    ) -> Result<R, ScsiError> {
        let bay = self.drive_bay()?;
        if world.awaits_initializing_command(bay) {
            return Err(check_condition(initializing_command_required_sense(), 0));
        }
        if world.answers_no_medium_until_load(bay) {
            return Err(check_condition(no_medium_sense(), 0));
        }
        let barcode = world
            .drive_bays
            .get(&bay)
            .and_then(Option::as_ref)
            .cloned()
            .ok_or(ScsiError::InvalidInput("drive bay has no loaded tape"))?;
        let tape = world
            .tapes
            .get_mut(&barcode)
            .ok_or(ScsiError::InvalidInput(
                "loaded barcode has no virtual tape",
            ))?;
        f(tape)
    }

    fn inquiry(&self, buf: &mut [u8], evpd: bool, page: u8) -> Result<TransferOutcome, ScsiError> {
        let world = self.world.lock().expect("virtual world lock");
        let response = if evpd && page == 0x80 {
            match self.role {
                DeviceRole::Changer => vpd80_response(&world.changer_serial),
                DeviceRole::Drive { bay } => {
                    let serial = world
                        .drive_serials
                        .get(&bay)
                        .ok_or(ScsiError::InvalidInput("unknown drive bay"))?;
                    vpd80_response(serial)
                }
            }
        } else if evpd {
            return Err(ScsiError::InvalidInput("unsupported VPD page"));
        } else {
            match self.role {
                DeviceRole::Changer => changer_inquiry_response(),
                DeviceRole::Drive { .. } => tape_inquiry_response(),
            }
        };
        copy_response(buf, &response)
    }

    fn read_block_limits(&self, buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
        self.drive_bay()?;
        copy_response(buf, &rbl_response(MAX_BLOCK_LENGTH, MIN_BLOCK_LENGTH))
    }

    fn mode_sense(&self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
        let mut world = self.world.lock().expect("virtual world lock");
        if cdb.get(2).is_some_and(|page| page & 0x3f == 0x11) {
            let additional =
                self.with_loaded_tape(&mut world, |tape| Ok(tape.additional_partitions))?;
            return copy_response(buf, &[11, 0, 0, 0, 0x11, 6, 1, additional, 0, 0, 0, 0]);
        }
        if cdb
            .get(2)
            .is_some_and(|page| page & 0x3f == remanence_scsi::mode::PAGE_MEDIUM_CONFIGURATION)
        {
            let worm = self.with_loaded_tape(&mut world, |tape| Ok(tape.worm))?;
            let reporting = world
                .drive_states
                .entry(self.drive_bay()?)
                .or_default()
                .medium_type_reporting;
            if reporting == MediumTypeReporting::Unsupported {
                return Err(check_condition(fixed_sense(0x05, 0x24, 0x00, None, 0), 0));
            }
            let mut response = [0u8; 44];
            response[0] = 43;
            response[1] = reporting.medium_type(worm);
            response[3] = 8;
            response[12] = remanence_scsi::mode::PAGE_MEDIUM_CONFIGURATION;
            response[13] = 0x1e;
            response[14] = u8::from(worm);
            return copy_response(buf, &response);
        }
        let (block_length, compression, write_protected, worm) =
            self.with_loaded_tape(&mut world, |tape| {
                Ok((
                    tape.block_size,
                    tape.compression,
                    tape.write_protected,
                    tape.worm,
                ))
            })?;
        let medium_type = world
            .drive_states
            .entry(self.drive_bay()?)
            .or_default()
            .medium_type_reporting
            .medium_type(worm);
        copy_response(
            buf,
            &mode_sense_response(block_length, compression, write_protected, medium_type),
        )
    }

    fn read_position(&self, buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
        let bay = self.drive_bay()?;
        let flags = if self.position == 0 { 0x80 } else { 0x00 };
        let mut response = rp_long_response(flags, 0, self.position);
        let world = self.world.lock().expect("virtual world lock");
        if world.drive_states.get(&bay).is_some_and(|state| {
            state.profile == DriveProfile::MeasuredHpLto6 && state.missing_mark_false_bop
        }) {
            return copy_response(buf, &rp_long_response(0x80, 0, 0));
        }
        if world
            .drive_states
            .get(&bay)
            .is_some_and(|state| state.position_unknown)
        {
            response[0] = 0x0c; // LONU and MPU: neither logical object nor file is known.
        }
        // Position reporting also works without media or before initialization.
        let file = world
            .drive_bays
            .get(&bay)
            .and_then(Option::as_ref)
            .and_then(|barcode| world.tapes.get(barcode))
            .map_or(0, |tape| {
                tape.records
                    .iter()
                    .take(self.position as usize)
                    .filter(|record| matches!(record, Record::Filemark))
                    .count() as u64
            });
        response[16..24].copy_from_slice(&file.to_be_bytes());
        copy_response(buf, &response)
    }

    /// MAINTENANCE IN: the RSOC one_command probe (`A3h/0Ch`) and READ END
    /// OF WRAP POSITION long form (`A3h/1Fh/45h`).
    ///
    /// The model affirms REOWP support and answers the harvest with a
    /// single-wrap map whose EOD position is the loaded tape's record
    /// count — a minimal but §6.4-valid geometry (one EOD wrap with a
    /// positive span), enough for load-harvest tests to calibrate a
    /// volume against the model without real wrap physics.
    fn maintenance_in(&self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
        let service_action = cdb.get(1).copied().unwrap_or(0) & 0x1F;
        match service_action {
            // REPORT SUPPORTED OPERATION CODES, one_command format:
            // SUPPORT 011b (supported per the standard), 12-byte CDB usage.
            0x0C => {
                self.drive_bay()?;
                let mut response = vec![0x00, 0b011, 0x00, 0x0C];
                response.extend_from_slice(&[0u8; 12]);
                copy_response(buf, &response)
            }
            // READ END OF WRAP POSITION, long form: header (2-byte data
            // length + 2 reserved) then one 12-byte descriptor for wrap 0
            // of partition 0 ending at the tape's current record count.
            0x1F => {
                let mut world = self.world.lock().expect("virtual world lock");
                let end_loi = self
                    .with_loaded_tape(&mut world, |tape| Ok((tape.records.len() as u64).max(1)))?;
                let mut response = Vec::with_capacity(16);
                response.extend_from_slice(&14u16.to_be_bytes()); // 2 reserved + 12
                response.extend_from_slice(&[0x00, 0x00]);
                response.extend_from_slice(&0u16.to_be_bytes()); // wrap 0
                response.extend_from_slice(&0u16.to_be_bytes()); // partition 0
                response.extend_from_slice(&[0x00, 0x00]); // reserved
                response.extend_from_slice(&end_loi.to_be_bytes()[2..8]);
                copy_response(buf, &response)
            }
            _ => Err(ScsiError::InvalidInput(
                "unsupported MAINTENANCE IN service action",
            )),
        }
    }

    fn log_sense(&self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
        let bay = self.drive_bay()?;
        let page_code = cdb.get(2).copied().unwrap_or(0) & 0x3f;
        let page = match page_code {
            remanence_scsi::log_sense::PAGE_TAPE_ALERT => {
                let world = self.world.lock().expect("virtual world lock");
                let mut flags = world
                    .drive_alert_flags
                    .get(&bay)
                    .cloned()
                    .unwrap_or_default();
                if let Some(barcode) = world.loaded_barcode(bay) {
                    if let Some(tape) = world.tapes.get(barcode) {
                        flags.extend(tape.tape_alert_flags.iter().copied());
                    }
                }
                remanence_scsi::log_sense::synthesize_tape_alert_page(&flags)
            }
            remanence_scsi::log_sense::PAGE_WRITE_ERROR_COUNTER
            | remanence_scsi::log_sense::PAGE_READ_ERROR_COUNTER => {
                remanence_scsi::log_sense::synthesize_error_counter_page(page_code, 0, 0)
            }
            _ => return Err(ScsiError::InvalidInput("unsupported LOG SENSE page")),
        };
        let n = page.len().min(buf.len()).min(log_sense_alloc_len(cdb));
        buf[..n].copy_from_slice(&page[..n]);
        Ok(TransferOutcome::clean(n as u32))
    }

    fn changer_test_unit_ready(&self) -> Result<(), ScsiError> {
        let mut world = self.world.lock().expect("virtual world lock");
        if world.changer_busy_polls > 0 {
            world.changer_busy_polls -= 1;
            return Err(busy_status());
        }
        // A pending unit attention is reported before any not-ready state.
        if let Some((key, asc, ascq)) = world.changer_unit_attention.take() {
            return Err(check_condition(fixed_sense(key, asc, ascq, None, 0), 0));
        }
        if let Some(magazine) = world.removed_magazine.as_mut() {
            magazine.polls = magazine.polls.saturating_add(1);
            let not_ready = magazine.not_ready_while_removed;
            if magazine
                .reinsert_after_polls
                .is_some_and(|polls| magazine.polls >= polls)
            {
                world.reinsert_magazine();
            } else if not_ready {
                return Err(check_condition(magazine_removed_sense(), 0));
            }
        }
        if let Some((key, asc, ascq)) = world.changer_unit_attention.take() {
            return Err(check_condition(fixed_sense(key, asc, ascq, None, 0), 0));
        }
        Ok(())
    }

    fn test_unit_ready(&self) -> Result<(), ScsiError> {
        if self.role == DeviceRole::Changer {
            return self.changer_test_unit_ready();
        }
        let bay = self.drive_bay()?;
        let world = self.world.lock().expect("virtual world lock");
        if world.awaits_initializing_command(bay) {
            return Err(check_condition(initializing_command_required_sense(), 0));
        }
        if world.answers_no_medium_until_load(bay) {
            return Err(check_condition(no_medium_sense(), 0));
        }
        match world.drive_bays.get(&bay) {
            Some(Some(barcode)) if world.tapes.contains_key(barcode) => Ok(()),
            Some(_) => Err(check_condition(no_medium_sense(), 0)),
            None => Err(ScsiError::InvalidInput("unknown drive bay")),
        }
    }

    fn read_6(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
        let fixed = fixed_cdb(cdb);
        let transfer_len = read_u24(cdb, 2).ok_or(ScsiError::InvalidInput("short READ(6) CDB"))?;
        let mut world = self.world.lock().expect("virtual world lock");
        let position = usize::try_from(self.position)
            .map_err(|_| ScsiError::InvalidInput("model position exceeds usize"))?;
        let bay = self.drive_bay()?;
        let state = world.drive_states.entry(bay).or_default();
        let measured = state.profile == DriveProfile::MeasuredHpLto6;
        let timings = state.measured_timings;
        let mut read_fault = state.read_sense_at;
        let read_view = state.rewrite_read_view.clone();
        let mut timed_duration = None;
        let mut unknown = false;
        let mut torn_bytes = None;
        let mut success_advance = 0u64;
        let mut error_advance = 0u64;
        let buffer_len = buf.len();
        let outcome = self.with_loaded_tape(&mut world, |tape| {
            let mut record_at = |index: usize, bytes: u32, residual: usize| {
                let lba = position + index;
                if let Some((at, sense)) = read_fault {
                    if at == lba as u64 {
                        read_fault = None;
                        return Err(current_check_condition(sense, bytes));
                    }
                }
                if let Some((start, records)) = &read_view {
                    if let Some(offset) = lba.checked_sub(*start).filter(|&n| n <= records.len()) {
                        return records.get(offset).ok_or_else(|| {
                            check_condition(blank_check_eod_sense_with_residual(residual), bytes)
                        });
                    }
                }
                if tape.unreadable_records.contains(&lba) {
                    return Err(current_check_condition((3, 0x11, 0), bytes));
                }
                tape.records.get(lba).ok_or_else(|| {
                    if let Some(sense) = tape.missing_eod_sense {
                        if measured {
                            if !fixed && index == 0 && lba == tape.records.len() {
                                if let Some(n) = tape.torn_read_bytes.filter(|&n| n < transfer_len)
                                {
                                    if n as usize > buffer_len {
                                        return ScsiError::InvalidInput(
                                            "torn READ buffer too small",
                                        );
                                    }
                                    torn_bytes = Some(n);
                                    unknown = true;
                                    timed_duration = Some(timings.read_at_lost_mark_ms);
                                    return check_condition(
                                        fixed_sense(
                                            3,
                                            0x11,
                                            0,
                                            Some(i64::from(transfer_len - n)),
                                            0,
                                        ),
                                        n,
                                    );
                                }
                            }
                            return check_condition(
                                fixed_sense(3, 0x11, 0, (index == 0).then_some(residual as i64), 0),
                                bytes,
                            );
                        }
                        unknown = index == 0;
                        current_check_condition(sense, bytes)
                    } else if measured && index == 0 && tape.short_erased_end == Some(lba) {
                        timed_duration = Some(timings.read_at_short_erased_end_ms);
                        check_condition(fixed_sense(3, 0x14, 0, Some(residual as i64), 0), bytes)
                    } else {
                        check_condition(blank_check_eod_sense_with_residual(residual), bytes)
                    }
                })
            };
            if fixed {
                let block_size = fixed_block_size(tape.block_size)?;
                let records_requested = usize::try_from(transfer_len)
                    .map_err(|_| ScsiError::InvalidInput("fixed READ count exceeds usize"))?;
                let transfer_bytes =
                    fixed_transfer_bytes(records_requested, block_size, "fixed READ")?;
                if buf.len() < transfer_bytes {
                    return Err(ScsiError::InvalidInput("fixed READ buffer too small"));
                }
                let mut bytes_read = 0usize;
                for record_index in 0..records_requested {
                    let record = record_at(
                        record_index,
                        bytes_read as u32,
                        records_requested - record_index,
                    )
                    .inspect_err(|_| error_advance = record_index as u64)?;
                    match record {
                        Record::Block(block) => {
                            if block.len() != block_size {
                                return Err(ScsiError::InvalidInput(
                                    "fixed READ encountered non-fixed-size block",
                                ));
                            }
                            let end = bytes_read + block_size;
                            buf[bytes_read..end].copy_from_slice(block);
                            bytes_read = end;
                        }
                        Record::ZeroBlock(len) => {
                            if usize::try_from(*len).ok() != Some(block_size) {
                                return Err(ScsiError::InvalidInput(
                                    "fixed READ encountered non-fixed-size sparse zero block",
                                ));
                            }
                            let end = bytes_read + block_size;
                            buf[bytes_read..end].fill(0);
                            bytes_read = end;
                        }
                        Record::Filemark => {
                            let residual = records_requested - record_index;
                            error_advance = record_index as u64 + 1;
                            return Err(check_condition(
                                filemark_sense_with_residual(residual),
                                bytes_read as u32,
                            ));
                        }
                    }
                }
                success_advance = records_requested as u64;
                Ok(TransferOutcome::clean(bytes_read as u32))
            } else {
                let record = record_at(0, 0, transfer_len as usize)?;
                match record {
                    Record::Block(block) => {
                        let n = block.len().min(buf.len());
                        buf[..n].copy_from_slice(&block[..n]);
                        success_advance = 1;
                        Ok(TransferOutcome::clean(n as u32))
                    }
                    Record::ZeroBlock(len) => {
                        let n = usize::try_from(*len)
                            .map_err(|_| {
                                ScsiError::InvalidInput("sparse zero block exceeds usize")
                            })?
                            .min(buf.len());
                        buf[..n].fill(0);
                        success_advance = 1;
                        Ok(TransferOutcome::clean(n as u32))
                    }
                    Record::Filemark => {
                        error_advance = 1;
                        Err(check_condition(
                            filemark_sense_with_residual(transfer_len as usize),
                            0,
                        ))
                    }
                }
            }
        });
        let state = world.drive_states.entry(bay).or_default();
        state.read_sense_at = read_fault;
        if let Some(n) = torn_bytes {
            buf[..n as usize].fill(0);
        }
        if unknown {
            state.position_unknown = true;
        }
        let outcome = match (timed_duration, outcome) {
            (
                Some(duration),
                Err(ScsiError::CheckCondition {
                    sense,
                    bytes_transferred,
                }),
            ) => Err(self.timed_failure(state, duration, sense, bytes_transferred)),
            (_, outcome) => outcome,
        };
        let outcome = match outcome {
            Ok(outcome) => {
                self.position = self.position.saturating_add(success_advance);
                outcome
            }
            Err(err) => {
                self.position = self.position.saturating_add(error_advance);
                return Err(err);
            }
        };
        if self.advance_drive_cleaning_state(&mut world)? {
            self.position = 0;
        }
        Ok(outcome)
    }

    fn write_6(&mut self, cdb: &[u8], buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
        let fixed = fixed_cdb(cdb);
        let transfer_len = read_u24(cdb, 2).ok_or(ScsiError::InvalidInput("short WRITE(6) CDB"))?;
        let mut world = self.world.lock().expect("virtual world lock");
        let position = usize::try_from(self.position)
            .map_err(|_| ScsiError::InvalidInput("model position exceeds usize"))?;
        let mut crossed_eom = false;
        let mut records_written = 0u64;
        let measured = world
            .drive_states
            .entry(self.drive_bay()?)
            .or_default()
            .profile
            == DriveProfile::MeasuredHpLto6;
        self.with_loaded_tape(&mut world, |tape| {
            if tape.write_protected {
                return Err(ScsiError::InvalidInput("virtual tape is write protected"));
            }
            let expected = if fixed {
                fixed_transfer_bytes(
                    transfer_len as usize,
                    fixed_block_size(tape.block_size)?,
                    "fixed WRITE",
                )?
            } else {
                transfer_len as usize
            };
            if buf.len() != expected {
                return Err(ScsiError::InvalidInput(
                    "WRITE buffer length does not match transfer length",
                ));
            }
            if transfer_len == 0 {
                return Ok(());
            }
            if measured
                && tape
                    .short_erased_end
                    .is_some_and(|end| position.min(tape.records.len()) <= end)
            {
                tape.short_erased_end = None;
            }
            tape.unreadable_records
                .retain(|&index| index < position.min(tape.records.len()));
            if position < tape.records.len() {
                tape.records.truncate(position);
                tape.durable_frontier = tape.durable_frontier.min(position);
                recompute_written_bytes(tape);
            }
            if fixed {
                let block_size = fixed_block_size(tape.block_size)?;
                let records = usize::try_from(transfer_len)
                    .map_err(|_| ScsiError::InvalidInput("fixed WRITE count exceeds usize"))?;
                let expected_len = fixed_transfer_bytes(records, block_size, "fixed WRITE")?;
                if buf.len() != expected_len {
                    return Err(ScsiError::InvalidInput(
                        "fixed WRITE buffer length does not match count * block size",
                    ));
                }
                for block in buf.chunks_exact(block_size) {
                    if block.iter().all(|byte| *byte == 0) {
                        let len = u32::try_from(block.len()).map_err(|_| {
                            ScsiError::InvalidInput("sparse zero block length exceeds u32")
                        })?;
                        tape.records.push(Record::ZeroBlock(len));
                    } else {
                        tape.records.push(Record::Block(block.to_vec()));
                    }
                }
                records_written = records as u64;
            } else {
                if usize::try_from(transfer_len).ok() != Some(buf.len()) {
                    return Err(ScsiError::InvalidInput(
                        "variable WRITE buffer length does not match transfer length",
                    ));
                }
                if buf.iter().all(|byte| *byte == 0) {
                    let len = u32::try_from(buf.len()).map_err(|_| {
                        ScsiError::InvalidInput("sparse zero block length exceeds u32")
                    })?;
                    tape.records.push(Record::ZeroBlock(len));
                } else {
                    tape.records.push(Record::Block(buf.to_vec()));
                }
                records_written = 1;
            }
            tape.missing_eod_sense = None;
            tape.written_bytes = tape.written_bytes.saturating_add(buf.len() as u64);
            crossed_eom = tape.written_bytes > tape.capacity_bytes;
            Ok(())
        })?;
        if records_written > 0 {
            let state = world.drive_states.entry(self.drive_bay()?).or_default();
            state.rewrite_read_view = None;
            state.pending_rewrite_end = false;
        }
        self.position = self.position.saturating_add(records_written);
        if self.advance_drive_cleaning_state(&mut world)? {
            self.position = 0;
        }
        if crossed_eom {
            Err(check_condition(eom_sense(0x00, 0), buf.len() as u32))
        } else {
            Ok(TransferOutcome::clean(buf.len() as u32))
        }
    }

    /// R2 faults share the ordinary filemark handler and its media bookkeeping.
    fn write_filemarks(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
        let count = read_u24(cdb, 2).ok_or(ScsiError::InvalidInput("short WRITE FILEMARKS CDB"))?;
        let mut world = self.world.lock().expect("virtual world lock");
        let position = usize::try_from(self.position)
            .map_err(|_| ScsiError::InvalidInput("model position exceeds usize"))?;
        let bay = self.drive_bay()?;
        let state = world.drive_states.entry(bay).or_default();
        let measured = state.profile == DriveProfile::MeasuredHpLto6;
        let armed_fault = state.rewrite_fault;
        let mut fault = None;
        let mut read_view = None;
        self.with_loaded_tape(&mut world, |tape| {
            if count == 1 && matches!(tape.records.get(position), Some(Record::Filemark)) {
                fault = armed_fault;
            }
            if fault == Some(RewriteFault::CutBeforeWrite) {
                return Ok(());
            }
            if fault.is_some()
                || (measured
                    && count > 0
                    && tape
                        .short_erased_end
                        .is_some_and(|end| position.min(tape.records.len()) <= end))
            {
                tape.short_erased_end = None;
            }
            if count > 0 {
                tape.unreadable_records
                    .retain(|&index| index < position.min(tape.records.len()));
            }
            if matches!(
                fault,
                Some(RewriteFault::CutInsideStretch { .. } | RewriteFault::CutAfterStretch)
            ) {
                tape.records.truncate(position + 1);
                tape.missing_eod_sense = Some((3, 0x14, 0));
                if let Some(RewriteFault::CutInsideStretch { damaged }) = fault {
                    tape.unreadable_records
                        .extend(position.saturating_sub(damaged)..=position);
                }
                tape.durable_frontier = tape.records.len();
                recompute_written_bytes(tape);
                return Ok(());
            }
            if count > 0 && position < tape.records.len() {
                tape.records.truncate(position);
                tape.durable_frontier = tape.durable_frontier.min(position);
                recompute_written_bytes(tape);
            }
            if count > 0 {
                tape.missing_eod_sense = None;
            }
            for _ in 0..count {
                tape.records.push(Record::Filemark);
            }
            if cdb[1] & 1 == 0 {
                tape.durable_frontier = tape.records.len();
            }
            if matches!(
                fault,
                Some(RewriteFault::GoodButEndNotWritten | RewriteFault::GoodButBlockChanged { .. })
            ) {
                let start = position.saturating_sub(9);
                read_view = Some((start, tape.records[start..=position].to_vec()));
            }
            match fault {
                Some(RewriteFault::GoodButEndNotWritten | RewriteFault::GoodButEndAtNextMotion) => {
                    tape.missing_eod_sense = Some((3, 0x14, 0));
                }
                Some(RewriteFault::GoodButBlockChanged { back }) => {
                    if let Some(record) = position
                        .checked_sub(back)
                        .and_then(|i| tape.records.get_mut(i))
                    {
                        match record {
                            Record::Block(bytes) if !bytes.is_empty() => bytes[0] ^= 1,
                            Record::ZeroBlock(len) if *len > 0 => {
                                let mut bytes = vec![0; *len as usize];
                                bytes[0] = 1;
                                *record = Record::Block(bytes);
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            Ok(())
        })?;
        let state = world.drive_states.entry(bay).or_default();
        if count > 0 {
            state.rewrite_read_view = read_view;
            state.pending_rewrite_end = fault == Some(RewriteFault::GoodButEndAtNextMotion);
        }
        if let Some(fault) = fault {
            state.rewrite_fault = None;
            if matches!(
                fault,
                RewriteFault::CutBeforeWrite
                    | RewriteFault::CutInsideStretch { .. }
                    | RewriteFault::CutAfterStretch
                    | RewriteFault::CutAfterBoth
            ) {
                state.reset_after_power_cut();
                let barcode = world.loaded_barcode(bay).expect("loaded tape").to_owned();
                let tape = world.tapes.get_mut(&barcode).expect("loaded tape");
                tape.durable_frontier = tape.records.len();
                recompute_written_bytes(tape);
                return Err(host_timeout());
            }
        }
        self.position = self.position.saturating_add(u64::from(count));
        if self.advance_drive_cleaning_state(&mut world)? {
            self.position = 0;
        }
        Ok(())
    }

    fn mode_select(&mut self, buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
        let mut world = self.world.lock().expect("virtual world lock");
        self.with_loaded_tape(&mut world, |tape| {
            // A block descriptor (block descriptor length 8) sets the block length; 0 selects
            // variable-block mode, as on a real drive (SSC MODE SELECT block descriptor).
            if buf.len() >= 12 && buf[3] >= 8 {
                let block_length =
                    ((buf[9] as u32) << 16) | ((buf[10] as u32) << 8) | buf[11] as u32;
                if !tape.retain_block_size_on_mode_select {
                    tape.block_size = block_length;
                }
            }
            let page_offset = buf.get(3).copied().map(|bdl| 4 + bdl as usize);
            if let Some(page_offset) = page_offset {
                if buf.len() > page_offset + 2
                    && (buf[page_offset] & 0x3f) == 0x0f
                    && !tape.retain_compression_on_mode_select
                {
                    tape.compression = buf[page_offset + 2] & 0x80 != 0;
                }
            }
            Ok(())
        })?;
        Ok(TransferOutcome::clean(buf.len() as u32))
    }

    fn load_unload(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
        let load = cdb.get(4).copied().unwrap_or(0) & 0x01 != 0;
        if load {
            let mut world = self.world.lock().expect("virtual world lock");
            let bay = self.drive_bay()?;
            if !world.drive_bays.contains_key(&bay) {
                return Err(ScsiError::InvalidInput("unknown drive bay"));
            }
            let Some(barcode) = world.drive_bays[&bay].clone() else {
                return Err(ScsiError::InvalidInput("load requested with empty bay"));
            };
            {
                let state = world.drive_states.entry(bay).or_default();
                if let Some((key, asc, ascq)) = state.load_senses.pop_front() {
                    return Err(check_condition(fixed_sense(key, asc, ascq, None, 0), 0));
                }
            }
            self.land_pending_end(&mut world, bay);
            {
                let state = world.drive_states.entry(bay).or_default();
                state.rewrite_read_view = None;
                state.ready_transition_pending = state.ready_transition_after_load;
                state.initializing_command_required = false;
                state.no_medium_until_loads = state.no_medium_until_loads.saturating_sub(1);
            }
            let expired = world
                .tapes
                .get(&barcode)
                .is_some_and(|tape| tape.cleaning_cart_expired);
            let cleaning_cycle_ops = world
                .tapes
                .get(&barcode)
                .and_then(|tape| tape.cleaning_cycle_ops);
            self.position = 0;
            if expired {
                world.drive_alert_flags.entry(bay).or_default().insert(22);
                let source_slot = world.drive_source_slots.get(&bay).copied().flatten();
                if let Some(source_slot) = source_slot {
                    let barcode = world
                        .drive_bays
                        .get_mut(&bay)
                        .and_then(Option::take)
                        .ok_or(ScsiError::InvalidInput("expired cleaning cart vanished"))?;
                    put_into_element(&mut world, source_slot, barcode, Some(source_slot))?;
                    world.drive_source_slots.insert(bay, None);
                }
                world
                    .drive_states
                    .entry(bay)
                    .or_default()
                    .cleaning_cycle_ops_remaining = None;
                return Ok(());
            }
            let state = world.drive_states.entry(bay).or_default();
            state.op_count = 0;
            state.dirty_alert_reported = false;
            state.cleaning_cycle_ops_remaining = cleaning_cycle_ops;
            if let Some(flags) = world.drive_alert_flags.get_mut(&bay) {
                flags.remove(&20);
            }
            Ok(())
        } else {
            let mut world = self.world.lock().expect("virtual world lock");
            let bay = self.drive_bay()?;
            if world.drive_states.entry(bay).or_default().removal_prevented {
                return Err(check_condition(fixed_sense(0x05, 0x53, 0x02, None, 0), 0));
            }
            self.land_pending_end(&mut world, bay);
            world.drive_states.entry(bay).or_default().rewrite_read_view = None;
            if world.loaded_barcode(bay).is_some() {
                let state = world.drive_states.entry(bay).or_default();
                if state.unload_leaves_unthreaded {
                    state.initializing_command_required = true;
                }
            }
            self.position = 0;
            Ok(())
        }
    }

    fn rewind(&mut self) {
        self.position = 0;
    }

    fn locate(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
        let lba = match cdb.first().copied() {
            Some(0x92) if cdb.len() >= 12 => u64::from_be_bytes([
                cdb[4], cdb[5], cdb[6], cdb[7], cdb[8], cdb[9], cdb[10], cdb[11],
            ]),
            Some(0x2b) if cdb.len() >= 7 => {
                u32::from_be_bytes([cdb[3], cdb[4], cdb[5], cdb[6]]) as u64
            }
            _ => return Err(ScsiError::InvalidInput("short LOCATE CDB")),
        };
        let bay = self.drive_bay()?;
        self.land_pending_end(&mut self.world.lock().expect("virtual world lock"), bay);
        self.position = lba;
        Ok(())
    }

    fn space(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
        let (code, count) = match cdb.first().copied() {
            Some(0x11) if cdb.len() >= 5 => {
                let raw = read_u24(cdb, 2).expect("length checked");
                ((cdb[1] & 0x07), sign_extend_24(raw) as i64)
            }
            Some(0x91) if cdb.len() >= 12 => (
                cdb[1] & 0x07,
                i64::from_be_bytes([
                    cdb[4], cdb[5], cdb[6], cdb[7], cdb[8], cdb[9], cdb[10], cdb[11],
                ]),
            ),
            _ => return Err(ScsiError::InvalidInput("short SPACE CDB")),
        };
        if matches!(code, 0 | 1 | 3) {
            let bay = self.drive_bay()?;
            self.land_pending_end(&mut self.world.lock().expect("virtual world lock"), bay);
        }
        match code {
            0 => self.space_blocks(count),
            1 => self.space_filemarks(count),
            3 => {
                let mut world = self.world.lock().expect("virtual world lock");
                let bay = self.drive_bay()?;
                if let Some(tape) = world.loaded_barcode(bay).and_then(|b| world.tapes.get(b)) {
                    let end = tape.records.len() as u64;
                    let missing = tape.missing_eod_sense;
                    let state = world.drive_states.entry(bay).or_default();
                    if let Some(sense) = missing {
                        if state.normal_eod_spaces == 0 {
                            state.position_unknown = true;
                            if state.profile == DriveProfile::MeasuredHpLto6 {
                                return Err(self.missing_mark_space_failure(
                                    state,
                                    state.measured_timings.space_eod_missing_mark_ms,
                                    None,
                                ));
                            }
                            return Err(current_check_condition(sense, 0));
                        }
                        state.normal_eod_spaces -= 1;
                    }
                    self.position = end;
                }
                Ok(())
            }
            _ => Err(ScsiError::InvalidInput("unsupported SPACE code")),
        }
    }

    fn space_blocks(&mut self, count: i64) -> Result<(), ScsiError> {
        let mut world = self.world.lock().expect("virtual world lock");
        let bay = self.drive_bay()?;
        let tape = world.loaded_barcode(bay).and_then(|b| world.tapes.get(b));
        let end = tape.map_or(0, |t| t.records.len() as u64);
        let missing = tape.and_then(|t| t.missing_eod_sense);
        let start = self.position;
        let requested_end = if count >= 0 {
            start.saturating_add(count as u64)
        } else {
            let magnitude = count.unsigned_abs();
            if magnitude > start {
                self.position = 0;
                let residual = residual_after_partial_space(count, start, self.position);
                return Err(check_condition(space_residual_sense(residual, 0x00), 0));
            }
            start - magnitude
        };
        if count > 0 {
            let state = world.drive_states.entry(bay).or_default();
            check_forward_space(
                state,
                start,
                requested_end.saturating_sub(1).min(end),
                missing.filter(|_| requested_end > end),
            )?;
        }
        self.position = requested_end.min(end);
        if requested_end != self.position {
            let residual = residual_after_partial_space(count, start, self.position);
            return Err(check_condition(space_residual_sense(residual, 0x08), 0));
        }
        Ok(())
    }

    fn space_filemarks(&mut self, count: i64) -> Result<(), ScsiError> {
        if count == 0 {
            return Ok(());
        }
        let mut world = self.world.lock().expect("virtual world lock");
        let bay = self.drive_bay()?;
        let tape = world.loaded_barcode(bay).and_then(|b| world.tapes.get(b));
        let missing = tape.and_then(|t| t.missing_eod_sense);
        let records = tape.map(|t| t.records.clone()).unwrap_or_default();
        let start = self.position;
        let mut remaining = count.unsigned_abs();
        if count > 0 {
            while remaining > 0 {
                let mut pos = self.position as usize;
                let mut found = false;
                while pos < records.len() {
                    if matches!(records[pos], Record::Filemark) {
                        check_forward_space(
                            world.drive_states.entry(bay).or_default(),
                            self.position,
                            pos as u64,
                            None,
                        )?;
                        self.position = (pos + 1) as u64;
                        found = true;
                        break;
                    }
                    pos += 1;
                }
                if !found {
                    let state = world.drive_states.entry(bay).or_default();
                    if state.profile == DriveProfile::MeasuredHpLto6 && missing.is_some() {
                        check_forward_space(state, self.position, records.len() as u64, None)?;
                        state.position_unknown = true;
                        return Err(self.missing_mark_space_failure(
                            state,
                            state.measured_timings.space_filemarks_missing_mark_ms,
                            (count > 1).then_some(count.min(i64::from(u32::MAX))),
                        ));
                    }
                    check_forward_space(
                        world.drive_states.entry(bay).or_default(),
                        self.position,
                        records.len() as u64,
                        missing,
                    )?;
                    self.position = records.len() as u64;
                    let traversed = count.unsigned_abs() - remaining;
                    let residual = count - i64::try_from(traversed).unwrap_or(i64::MAX);
                    return Err(check_condition(space_residual_sense(residual, 0x08), 0));
                }
                remaining -= 1;
            }
        } else {
            while remaining > 0 {
                if self.position == 0 {
                    let traversed = start as i64 - self.position as i64;
                    let residual = count + traversed;
                    return Err(check_condition(space_residual_sense(residual, 0x00), 0));
                }
                let mut pos = self.position.saturating_sub(1) as usize;
                let mut found = false;
                loop {
                    if matches!(records.get(pos), Some(Record::Filemark)) {
                        self.position = pos as u64;
                        found = true;
                        break;
                    }
                    if pos == 0 {
                        break;
                    }
                    pos -= 1;
                }
                if !found {
                    self.position = 0;
                    let traversed = start as i64 - self.position as i64;
                    let residual = count + traversed;
                    return Err(check_condition(space_residual_sense(residual, 0x00), 0));
                }
                remaining -= 1;
            }
        }
        Ok(())
    }

    /// Simulate expiry without waiting or changing command effects already applied.
    fn timed_failure(
        &self,
        state: &mut VirtualDriveState,
        duration_ms: u32,
        sense: Vec<u8>,
        bytes: u32,
    ) -> ScsiError {
        if duration_ms > self.timeout_class.duration_ms() {
            if state.busy_after_expiry {
                state.busy_remaining_ms = duration_ms - self.timeout_class.duration_ms();
            }
            host_timeout()
        } else {
            check_condition(sense, bytes)
        }
    }

    /// Only a returned measured SPACE sense enables the false BOT report.
    fn missing_mark_space_failure(
        &self,
        state: &mut VirtualDriveState,
        duration_ms: u32,
        information: Option<i64>,
    ) -> ScsiError {
        if duration_ms <= self.timeout_class.duration_ms() {
            state.missing_mark_false_bop = true;
        }
        self.timed_failure(
            state,
            duration_ms,
            fixed_sense(3, 0x14, 0, information, 0),
            0,
        )
    }

    /// Short ERASE validates before flushing, then changes the tail under one lock.
    fn erase_6(&self, cdb: &[u8]) -> Result<(), ScsiError> {
        let DeviceRole::Drive { bay } = self.role else {
            return Err(ScsiError::InvalidInput("unsupported no-data CDB"));
        };
        let mut world = self.world.lock().expect("virtual world lock");
        let state = world.drive_states.entry(bay).or_default();
        if state.profile != DriveProfile::MeasuredHpLto6 {
            return Err(ScsiError::InvalidInput("unsupported no-data CDB"));
        }
        if cdb.len() < 6 {
            return Err(ScsiError::InvalidInput("short ERASE(6) CDB"));
        }
        if cdb.get(1).copied().unwrap_or(0) & 1 != 0 {
            return Err(current_check_condition((5, 0x24, 0), 0));
        }
        if state.position_unknown {
            return Err(current_check_condition((3, 0x15, 2), 0));
        }
        if world.awaits_initializing_command(bay) {
            return Err(check_condition(initializing_command_required_sense(), 0));
        }
        if world.answers_no_medium_until_load(bay) {
            return Err(check_condition(no_medium_sense(), 0));
        }
        match world.drive_bays.get(&bay) {
            Some(Some(barcode)) if world.tapes.contains_key(barcode) => {}
            Some(_) => return Err(check_condition(no_medium_sense(), 0)),
            None => return Err(ScsiError::InvalidInput("unknown drive bay")),
        }
        self.with_loaded_tape(&mut world, |tape| {
            if tape.write_protected {
                return Err(ScsiError::InvalidInput("virtual tape is write protected"));
            }
            if self.position > tape.records.len() as u64 {
                return Err(current_check_condition((5, 0x24, 0), 0));
            }
            let position = self.position as usize;
            tape.durable_frontier = tape.records.len();
            tape.records.truncate(position);
            tape.unreadable_records.retain(|&index| index < position);
            tape.durable_frontier = position;
            recompute_written_bytes(tape);
            tape.missing_eod_sense = None;
            tape.short_erased_end = Some(position);
            Ok(())
        })?;
        let state = world.drive_states.entry(bay).or_default();
        state.rewrite_read_view = None;
        state.pending_rewrite_end = false;
        Ok(())
    }

    /// An accepted motion lands the deferred rewrite end before inspecting the tape.
    fn land_pending_end(&self, world: &mut VirtualWorld, bay: u16) {
        if std::mem::take(
            &mut world
                .drive_states
                .entry(bay)
                .or_default()
                .pending_rewrite_end,
        ) {
            if let Some(tape) = world
                .loaded_barcode(bay)
                .map(str::to_owned)
                .and_then(|barcode| world.tapes.get_mut(&barcode))
            {
                tape.missing_eod_sense = None;
            }
        }
    }

    /// LOCATE and REWIND alone clear the measured false BOT report.
    fn clear_false_bop(&self) {
        if let DeviceRole::Drive { bay } = self.role {
            self.world
                .lock()
                .expect("virtual world lock")
                .drive_states
                .entry(bay)
                .or_default()
                .missing_mark_false_bop = false;
        }
    }

    fn move_medium(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
        if cdb.len() < 8 {
            return Err(ScsiError::InvalidInput("short MOVE MEDIUM CDB"));
        }
        let src = u16::from_be_bytes([cdb[4], cdb[5]]);
        let dst = u16::from_be_bytes([cdb[6], cdb[7]]);
        let mut world = self.world.lock().expect("virtual world lock");
        let magazine_blocks_move = world.removed_magazine.as_ref().is_some_and(|magazine| {
            magazine.not_ready_while_removed
                || magazine.slots.contains(&src)
                || magazine.slots.contains(&dst)
        });
        if magazine_blocks_move {
            return Err(check_condition(magazine_removed_sense(), 0));
        }
        let barcode = take_from_element(&mut world, src)?;
        put_into_element(&mut world, dst, barcode, Some(src))
    }
}

impl SgTransport for ModelTransport {
    fn execute_in(&mut self, cdb: &[u8], buf: &mut [u8]) -> Result<TransferOutcome, ScsiError> {
        let _command = self.begin_command(cdb);
        self.prepare_command(cdb)?;
        match cdb.first().copied() {
            Some(0x05) => self.read_block_limits(buf),
            Some(0x08) => self.read_6(cdb, buf),
            Some(0x12) => self.inquiry(
                buf,
                cdb.get(1).copied().unwrap_or(0) & 0x01 != 0,
                cdb.get(2).copied().unwrap_or(0),
            ),
            Some(0x1a) => self.mode_sense(cdb, buf),
            Some(0x34) => self.read_position(buf),
            Some(0x4d) => self.log_sense(cdb, buf),
            Some(0xa3) => self.maintenance_in(cdb, buf),
            Some(0xb8) => {
                self.ensure_changer()?;
                let world = self.world.lock().expect("virtual world lock");
                copy_response(buf, &world.element_status_bytes())
            }
            _ => Err(ScsiError::InvalidInput("unsupported data-in CDB")),
        }
    }

    fn execute_none(&mut self, cdb: &[u8]) -> Result<(), ScsiError> {
        let _command = self.begin_command(cdb);
        self.prepare_command(cdb)?;
        match cdb.first().copied() {
            Some(0x00) => self.test_unit_ready(),
            Some(0x01) => {
                let bay = self.drive_bay()?;
                {
                    let mut world = self.world.lock().expect("virtual world lock");
                    self.land_pending_end(&mut world, bay);
                    world.drive_states.entry(bay).or_default().rewrite_read_view = None;
                }
                self.rewind();
                self.position_known();
                self.clear_false_bop();
                Ok(())
            }
            Some(0x10) => self.write_filemarks(cdb),
            Some(0x11 | 0x91) => self.space(cdb),
            Some(0x19) => self.erase_6(cdb),
            Some(0x1b) => {
                self.load_unload(cdb)?;
                self.position_known();
                Ok(())
            }
            Some(0x1e) => {
                let bay = self.drive_bay()?;
                let prevent = cdb
                    .get(4)
                    .copied()
                    .ok_or(ScsiError::InvalidInput("short PREVENT/ALLOW CDB"))?;
                self.world
                    .lock()
                    .expect("virtual world lock")
                    .drive_states
                    .entry(bay)
                    .or_default()
                    .removal_prevented = prevent & 1 != 0;
                Ok(())
            }
            Some(0x2b | 0x92) => {
                self.drive_bay()?;
                self.locate(cdb)?;
                self.position_known();
                self.clear_false_bop();
                Ok(())
            }
            Some(0xa5) => {
                self.ensure_changer()?;
                self.move_medium(cdb)
            }
            _ => Err(ScsiError::InvalidInput("unsupported no-data CDB")),
        }
    }

    fn execute_out(&mut self, cdb: &[u8], buf: &[u8]) -> Result<TransferOutcome, ScsiError> {
        let _command = self.begin_command(cdb);
        self.prepare_command(cdb)?;
        match cdb.first().copied() {
            Some(0x0a) => self.write_6(cdb, buf),
            Some(0x15) => self.mode_select(buf),
            _ => Err(ScsiError::InvalidInput("unsupported data-out CDB")),
        }
    }

    fn set_timeout_for(&mut self, class: TimeoutClass) {
        self.timeout_class = class;
    }
}

fn copy_response(buf: &mut [u8], response: &[u8]) -> Result<TransferOutcome, ScsiError> {
    let n = buf.len().min(response.len());
    buf[..n].copy_from_slice(&response[..n]);
    Ok(TransferOutcome::clean(n as u32))
}

fn log_sense_alloc_len(cdb: &[u8]) -> usize {
    if cdb.len() >= 9 {
        u16::from_be_bytes([cdb[7], cdb[8]]) as usize
    } else {
        usize::MAX
    }
}

fn drive_path(bay: u16) -> PathBuf {
    PathBuf::from(format!("{DRIVE_PATH_PREFIX}{bay:04x}"))
}

fn parse_inquiry(bytes: Vec<u8>) -> Inquiry {
    Inquiry::parse(&bytes).expect("bundled model inquiry fixture parses")
}

fn changer_inquiry_response() -> Vec<u8> {
    include_bytes!("../../../fixtures/inquiry/changer-msl-g3.bin").to_vec()
}

fn tape_inquiry_response() -> Vec<u8> {
    include_bytes!("../../../fixtures/inquiry/drive1-lto9.bin").to_vec()
}

fn vpd80_response(serial: &str) -> Vec<u8> {
    let bytes = serial.as_bytes();
    let mut v = vec![0x00, 0x80, 0x00, bytes.len() as u8];
    v.extend_from_slice(bytes);
    v
}

fn rbl_response(max_block_length: u32, min_block_length: u16) -> Vec<u8> {
    let mut buf = vec![0u8; 6];
    let max = max_block_length.to_be_bytes();
    buf[1] = max[1];
    buf[2] = max[2];
    buf[3] = max[3];
    let min = min_block_length.to_be_bytes();
    buf[4] = min[0];
    buf[5] = min[1];
    buf
}

fn mode_sense_response(
    block_length: u32,
    dce: bool,
    write_protected: bool,
    medium_type: u8,
) -> Vec<u8> {
    let mut buf = vec![0u8; 28];
    buf[0] = 27;
    buf[1] = medium_type;
    buf[2] = if write_protected { 0x90 } else { 0x10 };
    buf[3] = 8;
    let bl = block_length.to_be_bytes();
    buf[9] = bl[1];
    buf[10] = bl[2];
    buf[11] = bl[3];
    buf[12] = 0x0f;
    buf[13] = 14;
    buf[14] = if dce { 0x80 } else { 0x00 };
    buf
}

fn rp_long_response(flags: u8, partition: u32, lba: u64) -> Vec<u8> {
    let mut v = vec![0u8; 32];
    v[0] = flags;
    v[4..8].copy_from_slice(&partition.to_be_bytes());
    v[8..16].copy_from_slice(&lba.to_be_bytes());
    v
}

const COMMON_DESC_LEN: usize = 12;
const VOLTAG_BLOCK_LEN: usize = 36;
const DESC_WITH_VOLTAG_LEN: usize = COMMON_DESC_LEN + VOLTAG_BLOCK_LEN;
const DVCID_DESCRIPTOR_HEADER_LEN: usize = 4;
const DESC_WITH_VOLTAG_AND_DVCID_LEN: usize =
    DESC_WITH_VOLTAG_LEN + DVCID_DESCRIPTOR_HEADER_LEN + 32;

fn append_element_page(
    out: &mut Vec<u8>,
    element_type: u8,
    desc_len: usize,
    descriptors: Vec<Vec<u8>>,
    pvoltag: bool,
) {
    if descriptors.is_empty() {
        return;
    }
    let page_bytes = desc_len * descriptors.len();
    out.push(element_type);
    out.push(if pvoltag { 0x80 } else { 0x00 });
    out.extend_from_slice(&(desc_len as u16).to_be_bytes());
    out.push(0);
    out.push(((page_bytes >> 16) & 0xff) as u8);
    out.push(((page_bytes >> 8) & 0xff) as u8);
    out.push((page_bytes & 0xff) as u8);
    for mut desc in descriptors {
        desc.resize(desc_len, 0);
        out.extend_from_slice(&desc);
    }
}

fn common_descriptor(
    address: u16,
    full: bool,
    source: Option<u16>,
    serial: Option<&str>,
) -> Vec<u8> {
    let mut desc = vec![0u8; COMMON_DESC_LEN];
    desc[0..2].copy_from_slice(&address.to_be_bytes());
    if full {
        desc[2] |= 0x01;
    }
    if let Some(source) = source {
        desc[9] |= 0x80;
        desc[10..12].copy_from_slice(&source.to_be_bytes());
    }
    if let Some(serial) = serial {
        append_dvcid_descriptor(&mut desc, serial);
    }
    desc
}

fn descriptor_with_voltag(
    address: u16,
    full: bool,
    barcode: Option<&str>,
    source: Option<u16>,
    serial: Option<&str>,
    access: bool,
    except: bool,
) -> Vec<u8> {
    let mut desc = common_descriptor(address, full, source, None);
    if access {
        desc[2] |= 0x08;
    }
    if except {
        desc[2] |= 0x04;
    }
    let mut voltag = [b' '; VOLTAG_BLOCK_LEN];
    if let Some(barcode) = barcode {
        for (dst, src) in voltag.iter_mut().take(32).zip(barcode.as_bytes()) {
            *dst = *src;
        }
    }
    desc.extend_from_slice(&voltag);
    if let Some(serial) = serial {
        append_dvcid_descriptor(&mut desc, serial);
    }
    desc
}

fn append_dvcid_descriptor(out: &mut Vec<u8>, serial: &str) {
    let mut ident = [b' '; 32];
    for (dst, src) in ident.iter_mut().zip(serial.as_bytes()) {
        *dst = *src;
    }
    out.extend_from_slice(&[0x02, 0x00, 0x00, ident.len() as u8]);
    out.extend_from_slice(&ident);
}

fn take_from_element(world: &mut VirtualWorld, element: u16) -> Result<String, ScsiError> {
    if let Some(slot) = world.slots.iter_mut().find(|slot| slot.address == element) {
        if !slot.full {
            return Err(ScsiError::InvalidInput("source slot is empty"));
        }
        let Some(barcode) = slot.barcode.take() else {
            return Err(ScsiError::InvalidInput(
                "source slot has no readable barcode",
            ));
        };
        slot.full = false;
        return Ok(barcode);
    }
    if let Some(entry) = world.drive_bays.get_mut(&element) {
        let barcode = entry
            .take()
            .ok_or(ScsiError::InvalidInput("source bay is empty"))?;
        world.drive_source_slots.insert(element, None);
        if let Some(state) = world.drive_states.get_mut(&element) {
            state.initializing_command_required = false;
            state.no_medium_until_loads = 0;
            state.rewrite_read_view = None;
            state.pending_rewrite_end = false;
        }
        return Ok(barcode);
    }
    Err(ScsiError::InvalidInput("unknown source element"))
}

fn put_into_element(
    world: &mut VirtualWorld,
    element: u16,
    barcode: String,
    source: Option<u16>,
) -> Result<(), ScsiError> {
    if let Some(slot) = world.slots.iter_mut().find(|slot| slot.address == element) {
        if slot.full {
            return Err(ScsiError::InvalidInput("destination slot is occupied"));
        }
        slot.full = true;
        slot.barcode = Some(barcode);
        return Ok(());
    }
    if let Some(entry) = world.drive_bays.get_mut(&element) {
        if entry.is_some() {
            return Err(ScsiError::InvalidInput("destination bay is occupied"));
        }
        *entry = Some(barcode);
        world.drive_source_slots.insert(element, source);
        return Ok(());
    }
    Err(ScsiError::InvalidInput("unknown destination element"))
}

fn read_u24(cdb: &[u8], offset: usize) -> Option<u32> {
    Some(
        ((*cdb.get(offset)? as u32) << 16)
            | ((*cdb.get(offset + 1)? as u32) << 8)
            | (*cdb.get(offset + 2)? as u32),
    )
}

fn fixed_cdb(cdb: &[u8]) -> bool {
    cdb.get(1).copied().unwrap_or(0) & 0x01 != 0
}

fn fixed_block_size(block_size: u32) -> Result<usize, ScsiError> {
    let block_size = usize::try_from(block_size)
        .map_err(|_| ScsiError::InvalidInput("fixed block size exceeds usize"))?;
    if block_size == 0 {
        return Err(ScsiError::InvalidInput("fixed block size is zero"));
    }
    Ok(block_size)
}

fn fixed_transfer_bytes(
    records: usize,
    block_size: usize,
    operation: &'static str,
) -> Result<usize, ScsiError> {
    records
        .checked_mul(block_size)
        .ok_or(ScsiError::InvalidInput(match operation {
            "fixed READ" => "fixed READ byte count overflow",
            "fixed WRITE" => "fixed WRITE byte count overflow",
            _ => "fixed transfer byte count overflow",
        }))
}

fn sign_extend_24(value: u32) -> i32 {
    if value & 0x0080_0000 != 0 {
        (value | 0xff00_0000) as i32
    } else {
        value as i32
    }
}

fn residual_after_partial_space(requested: i64, start: u64, actual_end: u64) -> i64 {
    let traversed = actual_end as i128 - start as i128;
    let residual = requested as i128 - traversed;
    residual.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

#[cfg(target_os = "linux")]
fn check_condition(sense: Vec<u8>, bytes_transferred: u32) -> ScsiError {
    ScsiError::CheckCondition {
        sense,
        bytes_transferred,
    }
}

#[cfg(not(target_os = "linux"))]
fn check_condition(_sense: Vec<u8>, _bytes_transferred: u32) -> ScsiError {
    ScsiError::InvalidInput("CHECK CONDITION synthesis is Linux-only")
}

#[cfg(all(test, target_os = "linux"))]
fn is_filemark_check_condition(err: &ScsiError) -> bool {
    matches!(err, ScsiError::CheckCondition { sense, .. } if sense.get(2).copied().unwrap_or(0) & 0x80 != 0)
}

#[cfg(all(test, not(target_os = "linux")))]
fn is_filemark_check_condition(_err: &ScsiError) -> bool {
    false
}

/// Check the records attempted by a forward SPACE, including its first absent record.
fn check_forward_space(
    state: &mut VirtualDriveState,
    start: u64,
    last: u64,
    missing: Option<(u8, u8, u8)>,
) -> Result<(), ScsiError> {
    if let Some((at, sense)) = state.space_sense_at {
        if (start..=last).contains(&at) {
            state.space_sense_at = None;
            return Err(current_check_condition(sense, 0));
        }
    }
    if let Some(sense) = missing {
        state.position_unknown = true;
        return Err(current_check_condition(sense, 0));
    }
    Ok(())
}

/// Linux SG DID_TIME_OUT used by simulated expiry and power loss inside R2.
fn host_timeout() -> ScsiError {
    ScsiError::TransportError {
        status: 0,
        host_status: 0x03,
        driver_status: 0,
        info: 1,
        sense: Vec::new(),
    }
}

fn current_check_condition((key, asc, ascq): (u8, u8, u8), bytes: u32) -> ScsiError {
    check_condition(fixed_sense(key, asc, ascq, None, 0), bytes)
}

fn fixed_sense(key: u8, asc: u8, ascq: u8, information: Option<i64>, flags: u8) -> Vec<u8> {
    let mut sense = vec![0u8; 32];
    sense[0] = 0x70;
    sense[2] = (key & 0x0f) | flags;
    if let Some(information) = information {
        sense[0] |= 0x80;
        sense[3..7].copy_from_slice(&(information as i32).to_be_bytes());
    }
    sense[7] = 24;
    sense[12] = asc;
    sense[13] = ascq;
    sense
}

fn filemark_sense_with_residual(residual: usize) -> Vec<u8> {
    fixed_sense(0x00, 0x00, 0x01, Some(residual as i64), 0x80)
}

fn blank_check_eod_sense_with_residual(residual: usize) -> Vec<u8> {
    fixed_sense(0x08, 0x00, 0x05, Some(residual as i64), 0x00)
}

#[cfg(target_os = "linux")]
fn busy_status() -> ScsiError {
    ScsiError::UnexpectedStatus { status: 0x08 }
}

#[cfg(not(target_os = "linux"))]
fn busy_status() -> ScsiError {
    ScsiError::InvalidInput("target busy")
}

fn magazine_removed_sense() -> Vec<u8> {
    fixed_sense(0x02, 0x3b, 0x12, None, 0)
}

fn no_medium_sense() -> Vec<u8> {
    fixed_sense(0x02, 0x3a, 0x00, None, 0x00)
}

fn initializing_command_required_sense() -> Vec<u8> {
    fixed_sense(0x02, 0x04, 0x02, None, 0x00)
}

fn eom_sense(key: u8, residual: i64) -> Vec<u8> {
    fixed_sense(key, 0x00, 0x00, Some(residual), 0x40)
}

fn space_residual_sense(residual: i64, key: u8) -> Vec<u8> {
    fixed_sense(key, 0x00, 0x05, Some(residual), 0x00)
}

#[cfg(test)]
mod tests {
    use super::*;
    use remanence_library::{AccessPolicy, StaticAllowlist};
    use remanence_scsi::{read_element_status, read_position, read_write, space, write_filemarks};

    fn world() -> SharedVirtualWorld {
        let mut world = VirtualWorld::single_drive("LIB-MODEL", 0x0100, "DRV-MODEL", 0x0400, 2);
        world.put_tape_in_slot(0x0400, "TAPE001", VirtualTape::default());
        Arc::new(Mutex::new(world))
    }

    /// T2. Exercise the cartridge state and independently armed faults through model drives.
    #[cfg(target_os = "linux")]
    #[test]
    fn missing_eod_model() {
        use remanence_library::{DriveHandle, SpaceKind, TapeIoError};
        const BAY: u16 = 0x100;
        fn open(world: &SharedVirtualWorld) -> DriveHandle {
            DriveHandle::open_standalone_with_transport(
                std::path::Path::new("/virtual/missing-eod"),
                Box::new(ModelTransport::new(
                    world.clone(),
                    DeviceRole::Drive { bay: BAY },
                )),
                &StaticAllowlist::new(["DRV-MODEL"]),
            )
            .unwrap()
        }
        fn setup() -> (SharedVirtualWorld, DriveHandle) {
            let world = world();
            let mut tape = VirtualTape::empty(1024, 4);
            tape.records = vec![
                Record::Block(vec![7; 4]),
                Record::Filemark,
                Record::ZeroBlock(4),
            ];
            tape.durable_frontier = 2;
            world
                .lock()
                .unwrap()
                .put_tape_in_drive(BAY, "TAPE001", Some(0x400), tape);
            let drive = open(&world);
            {
                let mut w = world.lock().unwrap();
                assert!(w.power_cut_during_write(BAY, 1).is_err());
                assert_eq!(w.tapes["TAPE001"].records.len(), 3);
                assert!(w.tapes["TAPE001"].missing_eod_sense.is_none());
                w.power_cut_during_write(BAY, 2).unwrap();
                assert_eq!(
                    w.tapes["TAPE001"].records,
                    [Record::Block(vec![7; 4]), Record::Filemark]
                );
                assert_eq!(w.tapes["TAPE001"].durable_frontier, 2);
            }
            (world, drive)
        }
        fn sense(error: TapeIoError, expected: (u8, u8, u8)) {
            let evidence = error.completion_evidence();
            let s = evidence.current_sense().unwrap();
            assert_eq!((s.key, s.asc, s.ascq), expected);
            assert_eq!(evidence.host_transferred_bytes, Some(0));
            assert_eq!(evidence.transferred_bytes, Some(0));
            assert!(!evidence.residual_valid);
        }
        let (world, mut drive) = setup();
        let missing = (3, 0x14, 0);
        sense(drive.read_block(&mut [0; 4]).unwrap_err(), (6, 0x29, 0));
        sense(drive.read_block(&mut [0; 4]).unwrap_err(), (3, 0x15, 2));
        for op in [0, 1, 2, 3] {
            assert_eq!(drive.locate(2).unwrap().lba, 2);
            let error = match op {
                0 => drive.read_block(&mut [0; 4]).unwrap_err(),
                1 => drive.space(1, SpaceKind::Filemarks).unwrap_err(),
                2 => drive.space(1, SpaceKind::Blocks).unwrap_err(),
                _ => drive.space(0, SpaceKind::EndOfData).unwrap_err(),
            };
            sense(error, missing);
            assert!(world.lock().unwrap().drive_states[&BAY].position_unknown);
            sense(drive.read_block(&mut [0; 4]).unwrap_err(), (3, 0x15, 2));
        }
        for pos in 0..=2 {
            assert_eq!(drive.locate(pos).unwrap().lba, pos);
            assert!(!world.lock().unwrap().drive_states[&BAY].position_unknown);
        }
        drive.locate(0).unwrap();
        world
            .lock()
            .unwrap()
            .drive_states
            .get_mut(&BAY)
            .unwrap()
            .read_sense_at = Some((0, (3, 0x11, 0)));
        sense(drive.read_block(&mut [0; 4]).unwrap_err(), (3, 0x11, 0));
        drive.locate(0).unwrap();
        assert_eq!(drive.read_block(&mut [0; 4]).unwrap(), 4);
        world
            .lock()
            .unwrap()
            .drive_states
            .get_mut(&BAY)
            .unwrap()
            .space_sense_at = Some((1, (3, 0x11, 0)));
        sense(
            drive.space(1, SpaceKind::Filemarks).unwrap_err(),
            (3, 0x11, 0),
        );
        drive.locate(1).unwrap();
        assert_eq!(
            drive
                .space(1, SpaceKind::Filemarks)
                .unwrap()
                .position_after
                .lba,
            2
        );
        world
            .lock()
            .unwrap()
            .drive_states
            .get_mut(&BAY)
            .unwrap()
            .next_read_position_sense = Some((3, 0x14, 3));
        sense(drive.position().unwrap_err(), (3, 0x14, 3));
        assert_eq!(drive.position().unwrap().lba, 2);
        world
            .lock()
            .unwrap()
            .drive_states
            .get_mut(&BAY)
            .unwrap()
            .normal_eod_spaces = 2;
        for _ in 0..2 {
            assert_eq!(
                drive
                    .space(0, SpaceKind::EndOfData)
                    .unwrap()
                    .position_after
                    .lba,
                2
            );
        }
        sense(drive.space(0, SpaceKind::EndOfData).unwrap_err(), missing);

        // Fixed READ retains its complete prefix even when its final sense changes.
        drive.locate(0).unwrap();
        let mut raw = ModelTransport::new(world.clone(), DeviceRole::Drive { bay: BAY });
        world
            .lock()
            .unwrap()
            .tapes
            .get_mut("TAPE001")
            .unwrap()
            .records[1] = Record::Block(vec![8; 4]);
        let mut bytes = [0xaa; 12];
        let error = raw.execute_in(&[8, 1, 0, 0, 3, 0], &mut bytes).unwrap_err();
        let ScsiError::CheckCondition {
            sense: s,
            bytes_transferred,
        } = error
        else {
            panic!("{error:?}")
        };
        assert_eq!(bytes_transferred, 8);
        assert_eq!(s, fixed_sense(3, 0x14, 0, None, 0));
        assert_eq!(bytes, [7, 7, 7, 7, 8, 8, 8, 8, 0xaa, 0xaa, 0xaa, 0xaa]);
        assert_eq!(raw.position, 2);

        for filemark in [false, true] {
            let (world, mut drive) = setup();
            sense(drive.test_unit_ready().unwrap_err(), (6, 0x29, 0));
            drop(drive);
            let mut drive = open(&world);
            drive.locate(2).unwrap();
            if filemark {
                drive.write_filemarks(0).unwrap();
            } else {
                // The fixed zero-count command has no data buffer.
                let mut raw = ModelTransport::new(world.clone(), DeviceRole::Drive { bay: BAY });
                raw.write_6(&[0x0a, 1, 0, 0, 0, 0], &[]).unwrap();
            }
            sense(drive.space(0, SpaceKind::EndOfData).unwrap_err(), missing);
            drive.locate(2).unwrap();
            if filemark {
                drive.write_filemarks(1).unwrap();
            } else {
                drive.write_block(&[9; 4]).unwrap();
            }
            assert_eq!(
                drive
                    .space(0, SpaceKind::EndOfData)
                    .unwrap()
                    .position_after
                    .lba,
                3
            );
        }
    }

    /// The drive setting controls headers and support; the tape controls WORMM.
    #[test]
    fn medium_configuration_reports_loaded_tape_worm_mode() {
        use remanence_scsi::mode::{build_mode_sense6_cdb, PageControl, PAGE_MEDIUM_CONFIGURATION};
        for reporting in [
            MediumTypeReporting::Header,
            MediumTypeReporting::ConfigurationPage,
            MediumTypeReporting::Unsupported,
        ] {
            for worm in [false, true] {
                let world = world();
                {
                    let mut world = world.lock().unwrap();
                    let tape = VirtualTape {
                        worm,
                        ..Default::default()
                    };
                    world.put_tape_in_drive(0x100, "TAPE001", Some(0x400), tape);
                    world
                        .drive_states
                        .get_mut(&0x100)
                        .unwrap()
                        .medium_type_reporting = reporting;
                }
                let mut drive = ModelTransport::new(world, DeviceRole::Drive { bay: 0x100 });
                let mut response = [0; 255];
                drive
                    .execute_in(
                        &build_mode_sense6_cdb(PageControl::Current, 0x0f, 255),
                        &mut response,
                    )
                    .unwrap();
                let expected_type = if reporting == MediumTypeReporting::Header {
                    if worm {
                        0x9c
                    } else {
                        0x98
                    }
                } else {
                    0
                };
                assert_eq!(response[1], expected_type);
                let result = drive.execute_in(
                    &build_mode_sense6_cdb(PageControl::Current, PAGE_MEDIUM_CONFIGURATION, 255),
                    &mut response,
                );
                if reporting == MediumTypeReporting::Unsupported {
                    assert!(
                        matches!(result, Err(ScsiError::CheckCondition { sense, .. })
                        if sense[2] == 5 && sense[12..14] == [0x24, 0])
                    );
                } else {
                    assert_eq!(result.unwrap().bytes_transferred, 44);
                    assert_eq!(&response[..4], &[43, expected_type, 0, 8]);
                    assert_eq!(&response[12..15], &[0x1d, 0x1e, u8::from(worm)]);
                }
            }
        }
    }

    /// Page support must not hide an absent or unthreaded cartridge.
    #[test]
    fn medium_configuration_checks_readiness_before_page_support() {
        use remanence_scsi::mode::{build_mode_sense6_cdb, PageControl, PAGE_MEDIUM_CONFIGURATION};
        let world = world();
        world
            .lock()
            .unwrap()
            .drive_states
            .get_mut(&0x100)
            .unwrap()
            .medium_type_reporting = MediumTypeReporting::Unsupported;
        let mut drive = ModelTransport::new(world.clone(), DeviceRole::Drive { bay: 0x100 });
        let cdb = build_mode_sense6_cdb(PageControl::Current, PAGE_MEDIUM_CONFIGURATION, 255);
        let mut response = [0; 255];
        assert!(matches!(
            drive.execute_in(&cdb, &mut response),
            Err(ScsiError::InvalidInput("drive bay has no loaded tape"))
        ));
        world.lock().unwrap().put_tape_in_drive(
            0x100,
            "TAPE001",
            Some(0x400),
            VirtualTape::default(),
        );
        for (initializing, expected) in [(true, [0x04, 0x02]), (false, [0x3a, 0])] {
            {
                let mut world = world.lock().unwrap();
                let state = world.drive_states.get_mut(&0x100).unwrap();
                state.initializing_command_required = initializing;
                state.no_medium_until_loads = u32::from(!initializing);
            }
            assert!(matches!(drive.execute_in(&cdb, &mut response),
                Err(ScsiError::CheckCondition { sense, .. }) if sense[2] == 2 && sense[12..14] == expected));
        }
    }

    /// READ POSITION must not acquire the media/readiness preconditions of READ.
    #[test]
    fn read_position_without_media_and_before_initialization() {
        let world = world();
        let mut drive = ModelTransport::new(world.clone(), DeviceRole::Drive { bay: 0x100 });
        drive.position = 2;
        for loaded in [false, true] {
            if loaded {
                let tape = VirtualTape {
                    records: vec![Record::Block(vec![1]), Record::Filemark],
                    ..Default::default()
                };
                world
                    .lock()
                    .unwrap()
                    .put_tape_in_drive(0x100, "TAPE001", Some(0x400), tape);
            }
            for initializing in [false, true] {
                world
                    .lock()
                    .unwrap()
                    .drive_states
                    .entry(0x100)
                    .or_default()
                    .initializing_command_required = initializing;
                let mut response = [0; 32];
                drive
                    .execute_in(&read_position::build_cdb_long(), &mut response)
                    .unwrap();
                assert_eq!(u64::from_be_bytes(response[8..16].try_into().unwrap()), 2);
                assert_eq!(
                    u64::from_be_bytes(response[16..24].try_into().unwrap()),
                    u64::from(loaded)
                );
            }
        }
    }

    #[test]
    fn library_snapshot_opens_and_loads_through_public_api() {
        let world = world();
        let library = world.lock().unwrap().library_snapshot();
        let policy = StaticAllowlist::new([library.serial.clone()]);
        assert!(policy.allows("LIB-MODEL"));
        let factory_world = Arc::clone(&world);
        let mut handle = library
            .open_with(&policy, move |path| {
                let role = factory_world
                    .lock()
                    .unwrap()
                    .role_for_path(path)
                    .expect("known model path");
                Ok(Box::new(ModelTransport::new(
                    Arc::clone(&factory_world),
                    role,
                )))
            })
            .expect("open model library");

        handle.load(0x0400, 0x0100, &policy).expect("load slot");

        assert_eq!(
            world.lock().unwrap().loaded_barcode(0x0100),
            Some("TAPE001")
        );
    }

    /// The dismount pair removes the unthreaded cartridge and clears its state.
    #[test]
    fn unload_then_move_recovers_unthreaded_cartridge() {
        let world = world();
        {
            let mut world = world.lock().unwrap();
            world
                .drive_states
                .get_mut(&0x0100)
                .unwrap()
                .unload_leaves_unthreaded = true;
        }
        let mut changer = ModelTransport::new(Arc::clone(&world), DeviceRole::Changer);
        let mut drive = ModelTransport::new(Arc::clone(&world), DeviceRole::Drive { bay: 0x0100 });
        let move_cdb = |src: u16, dst: u16| {
            let mut cdb = [0u8; 12];
            cdb[0] = 0xa5;
            cdb[4..6].copy_from_slice(&src.to_be_bytes());
            cdb[6..8].copy_from_slice(&dst.to_be_bytes());
            cdb
        };
        changer
            .execute_none(&move_cdb(0x0400, 0x0100))
            .expect("seat cartridge");
        drive
            .execute_none(&remanence_scsi::load_unload::build_cdb(false))
            .expect("SSC UNLOAD");
        let error = drive
            .execute_none(&[0; 6])
            .expect_err("unthreaded cartridge is not ready");
        let ScsiError::CheckCondition { sense, .. } = error else {
            panic!("sense required")
        };
        assert_eq!((sense[2] & 0xf, sense[12], sense[13]), (2, 4, 2));
        assert_eq!(
            world.lock().unwrap().loaded_barcode(0x0100),
            Some("TAPE001")
        );
        changer
            .execute_none(&move_cdb(0x0100, 0x0400))
            .expect("move home completes dismount");
        {
            let world = world.lock().unwrap();
            assert_eq!(world.loaded_barcode(0x0100), None);
            assert!(!world.drive_states[&0x0100].initializing_command_required);
            assert_eq!(world.slots[0].barcode.as_deref(), Some("TAPE001"));
        }
        changer
            .execute_none(&move_cdb(0x0400, 0x0100))
            .expect("seat cartridge again");
        drive
            .execute_none(&[0; 6])
            .expect("cartridge is ready after the dismount pair");
    }

    #[test]
    fn drive_test_unit_ready_reports_ready_and_no_medium() {
        let world = Arc::new(Mutex::new(VirtualWorld::single_drive(
            "LIB-MODEL",
            0x0100,
            "DRV-MODEL",
            0x0400,
            1,
        )));
        let mut drive = ModelTransport::new(Arc::clone(&world), DeviceRole::Drive { bay: 0x0100 });

        let err = drive.execute_none(&[0, 0, 0, 0, 0, 0]).unwrap_err();
        let ScsiError::CheckCondition { sense, .. } = err else {
            panic!("empty bay should report no-medium check condition");
        };
        assert_eq!(sense[2] & 0x0f, 0x02);
        assert_eq!(sense[12], 0x3a);
        assert_eq!(sense[13], 0x00);

        world.lock().unwrap().put_tape_in_drive(
            0x0100,
            "TAPE001",
            Some(0x0400),
            VirtualTape::default(),
        );
        drive
            .execute_none(&[0, 0, 0, 0, 0, 0])
            .expect("loaded tape is ready in the honest model");
    }

    #[test]
    fn drive_read_write_filemarks_and_position_are_record_oriented() {
        let mut world = VirtualWorld::single_drive("LIB-MODEL", 0x0100, "DRV-MODEL", 0x0400, 1);
        world.put_tape_in_drive(0x0100, "TAPE001", Some(0x0400), VirtualTape::default());
        let world = Arc::new(Mutex::new(world));
        let mut drive = ModelTransport::new(Arc::clone(&world), DeviceRole::Drive { bay: 0x0100 });

        let first = b"alpha";
        let second = b"beta";
        drive
            .execute_out(
                &read_write::build_write_variable_cdb(first.len() as u32),
                first,
            )
            .expect("write first");
        drive
            .execute_out(
                &read_write::build_write_variable_cdb(second.len() as u32),
                second,
            )
            .expect("write second");
        drive
            .execute_none(&write_filemarks::build_cdb_6(1))
            .expect("filemark");
        let mut rp = [0u8; 32];
        drive
            .execute_in(&read_position::build_cdb_long(), &mut rp)
            .expect("read position");
        assert_eq!(u64::from_be_bytes(rp[8..16].try_into().unwrap()), 3);

        drive.rewind();
        drive
            .execute_none(&space::build_cdb_6(space::SpaceCode::EndOfData, 0))
            .expect("space to EOD after trailing filemark");
        drive
            .execute_in(&read_position::build_cdb_long(), &mut rp)
            .expect("read EOD position");
        assert_eq!(
            u64::from_be_bytes(rp[8..16].try_into().unwrap()),
            3,
            "EOD must be after both data blocks and the trailing filemark"
        );

        drive.rewind();
        let err = drive
            .execute_none(&space::build_cdb_6(space::SpaceCode::Blocks, -1))
            .expect_err("negative SPACE from BOT reports residual");
        assert!(matches!(
            err,
            ScsiError::CheckCondition { ref sense, .. }
                if sense.get(7).copied() == Some(24)
        ));
        let mut buf = [0u8; 16];
        let n = drive
            .execute_in(
                &read_write::build_read_variable_cdb(buf.len() as u32),
                &mut buf,
            )
            .expect("read first")
            .bytes_transferred as usize;
        assert_eq!(&buf[..n], first);
        let n = drive
            .execute_in(
                &read_write::build_read_variable_cdb(buf.len() as u32),
                &mut buf,
            )
            .expect("read second")
            .bytes_transferred as usize;
        assert_eq!(&buf[..n], second);
        let err = drive
            .execute_in(
                &read_write::build_read_variable_cdb(buf.len() as u32),
                &mut buf,
            )
            .expect_err("filemark sense");
        assert!(is_filemark_check_condition(&err));
        // Synthetic variable READ boundaries carry residual bytes, just as
        // fixed READ boundaries carry residual blocks. Neither transfers data.
        for error in [
            err,
            drive
                .execute_in(
                    &read_write::build_read_variable_cdb(buf.len() as u32),
                    &mut buf,
                )
                .expect_err("EOD after the filemark"),
        ] {
            let ScsiError::CheckCondition {
                sense,
                bytes_transferred,
            } = error
            else {
                panic!("boundary completion");
            };
            assert_eq!(bytes_transferred, 0);
            assert_ne!(sense[0] & 0x80, 0);
            assert_eq!(
                u32::from_be_bytes(sense[3..7].try_into().unwrap()),
                buf.len() as u32
            );
        }
    }

    #[test]
    fn fixed_batch_write_produces_byte_identical_model_image_to_serial_variable_writes() {
        fn loaded_world() -> SharedVirtualWorld {
            let mut world = VirtualWorld::single_drive("LIB-MODEL", 0x0100, "DRV-MODEL", 0x0400, 1);
            world.put_tape_in_drive(0x0100, "TAPE001", Some(0x0400), VirtualTape::empty(1024, 4));
            Arc::new(Mutex::new(world))
        }

        let blocks = [b"abcd".as_slice(), b"efgh".as_slice(), b"ijkl".as_slice()];
        let serial_world = loaded_world();
        let mut serial_drive =
            ModelTransport::new(Arc::clone(&serial_world), DeviceRole::Drive { bay: 0x0100 });
        for block in blocks {
            serial_drive
                .execute_out(
                    &read_write::build_write_variable_cdb(block.len() as u32),
                    block,
                )
                .expect("serial variable WRITE(6)");
        }
        let serial_records = serial_world
            .lock()
            .expect("serial world")
            .tapes
            .get("TAPE001")
            .expect("serial tape")
            .records
            .clone();

        let batched_world = loaded_world();
        let mut batched_drive = ModelTransport::new(
            Arc::clone(&batched_world),
            DeviceRole::Drive { bay: 0x0100 },
        );
        let batch = blocks.concat();
        batched_drive
            .execute_out(&read_write::build_write_fixed_cdb(3), &batch)
            .expect("fixed batched WRITE(6)");
        let batched_records = batched_world
            .lock()
            .expect("batched world")
            .tapes
            .get("TAPE001")
            .expect("batched tape")
            .records
            .clone();

        assert_eq!(batched_records, serial_records);

        batched_drive.rewind();
        let mut read_buf = [0u8; 12];
        let read = batched_drive
            .execute_in(&read_write::build_read_fixed_cdb(3), &mut read_buf)
            .expect("fixed batched READ(6)");
        assert_eq!(read.bytes_transferred, 12);
        assert_eq!(&read_buf, batch.as_slice());
    }

    /// Pin per-command classes through production SPACE, LOCATE and REWIND dispatch.
    #[test]
    fn model_records_timeout_class_per_command_and_asserts_single_in_flight() {
        let mut world = VirtualWorld::single_drive("LIB-MODEL", 0x0100, "DRV-MODEL", 0x0400, 1);
        world.put_tape_in_drive(0x0100, "TAPE001", Some(0x0400), VirtualTape::empty(1024, 4));
        let world = Arc::new(Mutex::new(world));
        let mut drive = ModelTransport::new(Arc::clone(&world), DeviceRole::Drive { bay: 0x0100 });
        drive.set_timeout_for(TimeoutClass::TapeIo);
        drive
            .execute_out(&read_write::build_write_fixed_cdb(1), b"abcd")
            .expect("model WRITE");
        drive.set_timeout_for(TimeoutClass::TapeStatus);
        let mut position = [0u8; 32];
        drive
            .execute_in(
                &remanence_scsi::read_position::build_cdb_long(),
                &mut position,
            )
            .expect("model READ POSITION");

        let world = world.lock().expect("world");
        assert_eq!(
            world
                .command_log
                .iter()
                .map(|record| (record.opcode, record.timeout_class))
                .collect::<Vec<_>>(),
            vec![
                (0x0a, TimeoutClass::TapeIo),
                (0x34, TimeoutClass::TapeStatus),
            ]
        );
        assert_eq!(world.max_drive_commands_in_flight.get(&0x0100), Some(&1));
        drop(world);

        #[cfg(target_os = "linux")]
        {
            use remanence_library::{DriveHandle, SpaceKind, TapeIoErrorKind};

            // A fresh loaded fixture resets position and faults between cases.
            let loaded_drive = || {
                let mut world =
                    VirtualWorld::single_drive("LIB-MODEL", 0x0100, "DRV-MODEL", 0x0400, 1);
                let mut tape = VirtualTape::empty(1024, 4);
                tape.records = vec![Record::Block(b"abcd".to_vec()), Record::Filemark];
                tape.durable_frontier = tape.records.len();
                world.put_tape_in_drive(0x0100, "TAPE001", Some(0x0400), tape);
                let world = Arc::new(Mutex::new(world));
                let drive = DriveHandle::open_standalone_with_transport(
                    std::path::Path::new("/virtual/space-timeout"),
                    Box::new(ModelTransport::new(
                        Arc::clone(&world),
                        DeviceRole::Drive { bay: 0x0100 },
                    )),
                    &StaticAllowlist::new(["DRV-MODEL"]),
                )
                .expect("allowlisted model drive");
                // Exclude opener INQUIRY records and release the lock before dispatch.
                world.lock().expect("world").command_log.clear();
                (world, drive)
            };

            let mut observed = Vec::new();
            let mut expected = Vec::new();
            for (label, kind, count, pipelined, boundary, opcode) in [
                (
                    "blocks small",
                    SpaceKind::Blocks,
                    1,
                    false,
                    Ok(false),
                    Some(0x11),
                ),
                (
                    "blocks large",
                    SpaceKind::Blocks,
                    9_000_000,
                    false,
                    Ok(true),
                    Some(0x91),
                ),
                (
                    "filemarks small",
                    SpaceKind::Filemarks,
                    1,
                    false,
                    Ok(false),
                    Some(0x11),
                ),
                (
                    "filemarks large",
                    SpaceKind::Filemarks,
                    9_000_000,
                    false,
                    Ok(true),
                    Some(0x91),
                ),
                (
                    "EOD small",
                    SpaceKind::EndOfData,
                    1,
                    false,
                    Ok(false),
                    Some(0x11),
                ),
                (
                    "EOD large",
                    SpaceKind::EndOfData,
                    9_000_000,
                    false,
                    Ok(false),
                    Some(0x11),
                ),
                (
                    "EOD pipelined",
                    SpaceKind::EndOfData,
                    0,
                    true,
                    Ok(false),
                    Some(0x11),
                ),
                (
                    "sequential refused",
                    SpaceKind::SequentialFilemarks,
                    1,
                    false,
                    Err("invalid request"),
                    None,
                ),
            ] {
                let (world, mut drive) = loaded_drive();
                let result = if pipelined {
                    drive.space_pipelined(count, kind)
                } else {
                    drive.space(count, kind)
                };
                // Inspect every dispatch before evaluating its result, including boundaries.
                let world = world.lock().expect("world");
                let space_commands = world
                    .command_log
                    .iter()
                    .filter(|record| matches!(record.opcode, 0x11 | 0x91))
                    .map(|record| (record.opcode, record.timeout_class))
                    .collect::<Vec<_>>();
                let status_commands = world
                    .command_log
                    .iter()
                    .filter(|record| record.opcode == 0x34)
                    .map(|record| (record.opcode, record.timeout_class))
                    .collect::<Vec<_>>();
                let outcome = result
                    .map(|space| space.stopped_at_boundary)
                    .map_err(|error| {
                        if matches!(
                            error.kind,
                            TapeIoErrorKind::InvalidRequest(ScsiError::InvalidInput(_))
                        ) {
                            "invalid request".to_owned()
                        } else {
                            format!("unexpected error: {error:?}")
                        }
                    });
                observed.push((
                    label,
                    outcome,
                    space_commands,
                    status_commands,
                    world.max_drive_commands_in_flight.get(&0x0100).copied(),
                ));
                expected.push((
                    label,
                    boundary.map_err(str::to_owned),
                    opcode
                        .into_iter()
                        .map(|op| (op, TimeoutClass::Space))
                        .collect::<Vec<_>>(),
                    opcode
                        .into_iter()
                        .map(|_| (0x34, TimeoutClass::TapeStatus))
                        .collect::<Vec<_>>(),
                    Some(1),
                ));
            }
            for (label, target_lba, commands) in [
                (
                    "LOCATE",
                    Some(1),
                    vec![
                        (0x92, TimeoutClass::Positioning),
                        (0x34, TimeoutClass::TapeStatus),
                    ],
                ),
                ("REWIND", None, vec![(0x01, TimeoutClass::Rewind)]),
            ] {
                let (world, mut drive) = loaded_drive();
                let result = match target_lba {
                    Some(lba) => drive.locate(lba).map(|_| ()),
                    None => drive.rewind(),
                };
                let world = world.lock().expect("world");
                // Keep the full log, including LOCATE's inline READ POSITION.
                let recorded = world
                    .command_log
                    .iter()
                    .map(|record| (record.opcode, record.timeout_class))
                    .collect::<Vec<_>>();
                observed.push((
                    label,
                    result
                        .map(|()| false)
                        .map_err(|error| format!("unexpected error: {error:?}")),
                    recorded,
                    vec![],
                    world.max_drive_commands_in_flight.get(&0x0100).copied(),
                ));
                expected.push((label, Ok(false), commands, vec![], Some(1)));
            }
            // One comparison exposes every row's command-class regression.
            assert_eq!(observed, expected);
        }
    }

    #[test]
    fn overwrite_recomputes_written_bytes_for_eom() {
        let mut world = VirtualWorld::single_drive("LIB-MODEL", 0x0100, "DRV-MODEL", 0x0400, 1);
        world.put_tape_in_drive(
            0x0100,
            "TAPE001",
            Some(0x0400),
            VirtualTape::empty(12, DEFAULT_BLOCK_SIZE),
        );
        let world = Arc::new(Mutex::new(world));
        let mut drive = ModelTransport::new(Arc::clone(&world), DeviceRole::Drive { bay: 0x0100 });
        let block = [0xa5; 8];

        drive
            .execute_out(
                &read_write::build_write_variable_cdb(block.len() as u32),
                &block,
            )
            .expect("first write below EOM threshold");
        drive
            .execute_out(
                &read_write::build_write_variable_cdb(block.len() as u32),
                &block,
            )
            .expect_err("second append crosses EOM threshold");

        drive.rewind();
        drive
            .execute_out(
                &read_write::build_write_variable_cdb(block.len() as u32),
                &block,
            )
            .expect("overwrite after rewind truncates stale bytes before EOM check");

        let guard = world.lock().expect("virtual world lock");
        let tape = guard.tapes.get("TAPE001").expect("tape exists");
        assert_eq!(tape.records.len(), 1);
        assert_eq!(tape.written_bytes, block.len() as u64);
    }

    #[test]
    fn filemark_overwrite_recomputes_written_bytes() {
        let mut world = VirtualWorld::single_drive("LIB-MODEL", 0x0100, "DRV-MODEL", 0x0400, 1);
        world.put_tape_in_drive(0x0100, "TAPE001", Some(0x0400), VirtualTape::default());
        let world = Arc::new(Mutex::new(world));
        let mut drive = ModelTransport::new(Arc::clone(&world), DeviceRole::Drive { bay: 0x0100 });
        let block = [0x5a; 8];

        for _ in 0..2 {
            drive
                .execute_out(
                    &read_write::build_write_variable_cdb(block.len() as u32),
                    &block,
                )
                .expect("write block");
        }

        drive.rewind();
        drive
            .execute_none(&write_filemarks::build_cdb_6(1))
            .expect("filemark overwrite");

        let guard = world.lock().expect("virtual world lock");
        let tape = guard.tapes.get("TAPE001").expect("tape exists");
        assert_eq!(tape.records, vec![Record::Filemark]);
        assert_eq!(tape.written_bytes, 0);
    }

    #[test]
    fn read_element_status_response_parses_after_move() {
        let world = world();
        {
            let mut changer = ModelTransport::new(Arc::clone(&world), DeviceRole::Changer);
            changer
                .execute_none(&remanence_scsi::move_medium::build_cdb(
                    0, 0x0400, 0x0100, false,
                ))
                .expect("move");
        }
        let mut changer = ModelTransport::new(Arc::clone(&world), DeviceRole::Changer);
        let mut buf = vec![0u8; 4096];
        let n = changer
            .execute_in(
                &read_element_status::build_cdb(0, 0, 16, true, true, true, 4096),
                &mut buf,
            )
            .expect("RES")
            .bytes_transferred as usize;
        let parsed = read_element_status::parse(&buf[..n]).expect("parse RES");
        let drive = parsed
            .elements
            .iter()
            .find(|element| element.address == 0x0100)
            .expect("drive element");
        assert!(drive.full);
        assert_eq!(drive.primary_voltag.as_deref(), Some("TAPE001"));
        assert_eq!(drive.source_address, Some(0x0400));
        assert_eq!(drive.drive_serial.as_deref(), Some("DRV-MODEL"));
    }

    #[test]
    fn slot_seeders_round_trip_access_and_blank_voltag() {
        let mut world = VirtualWorld::single_drive("LIB-MODEL", 0x0100, "DRV-MODEL", 0x0400, 2);

        assert!(world.set_slot_inaccessible(0x0400));
        assert!(world.set_slot_full_without_voltag(0x0401));

        let library = world.library_snapshot();
        let inaccessible = library
            .slots
            .iter()
            .find(|slot| slot.element_address == 0x0400)
            .expect("inaccessible slot");
        let blank = library
            .slots
            .iter()
            .find(|slot| slot.element_address == 0x0401)
            .expect("blank-voltag slot");
        assert!(!inaccessible.accessible);
        assert!(!inaccessible.full);
        assert!(blank.accessible);
        assert!(blank.full);
        assert_eq!(blank.cartridge, None);
    }

    #[test]
    fn dirty_drive_sets_flag_20_after_configured_ops() {
        let mut world = VirtualWorld::single_drive("LIB-MODEL", 0x0100, "DRV-MODEL", 0x0400, 1);
        world.put_tape_in_drive(0x0100, "TAPE001", Some(0x0400), VirtualTape::default());
        assert!(world.arm_drive_dirty_after_ops(0x0100, 2));
        let world = Arc::new(Mutex::new(world));
        let mut drive = ModelTransport::new(Arc::clone(&world), DeviceRole::Drive { bay: 0x0100 });
        let block = b"dirty";

        drive
            .execute_out(
                &read_write::build_write_variable_cdb(block.len() as u32),
                block,
            )
            .expect("first write");
        drive
            .execute_out(
                &read_write::build_write_variable_cdb(block.len() as u32),
                block,
            )
            .expect("second write");

        let guard = world.lock().expect("virtual world lock");
        assert!(guard
            .drive_alert_flags
            .get(&0x0100)
            .is_some_and(|flags| flags.contains(&20)));
    }

    #[test]
    fn cleaning_cart_clears_dirty_and_auto_ejects_after_cycle() {
        let mut world = VirtualWorld::single_drive("LIB-MODEL", 0x0100, "DRV-MODEL", 0x0400, 1);
        let cleaning = VirtualTape {
            cleaning_cart: true,
            cleaning_cycle_ops: Some(1),
            ..VirtualTape::default()
        };
        world.put_tape_in_slot(0x0400, "CLN001L9", VirtualTape::default());
        world.put_tape_in_drive(0x0100, "CLN001L9", Some(0x0400), cleaning);
        if let Some(slot) = world.slots.iter_mut().find(|slot| slot.address == 0x0400) {
            slot.full = false;
            slot.barcode = None;
        }
        world.arm_drive_dirty_after_ops(0x0100, 1);
        let world = Arc::new(Mutex::new(world));
        let mut drive = ModelTransport::new(Arc::clone(&world), DeviceRole::Drive { bay: 0x0100 });

        drive
            .execute_none(&remanence_scsi::load_unload::build_cdb(true))
            .expect("load cleaning cart");
        drive
            .execute_out(&read_write::build_write_variable_cdb(5), b"clean")
            .expect("cleaning cycle op");

        let guard = world.lock().expect("virtual world lock");
        assert_eq!(guard.loaded_barcode(0x0100), None);
        let slot = guard
            .slots
            .iter()
            .find(|slot| slot.address == 0x0400)
            .expect("source slot");
        assert_eq!(slot.barcode.as_deref(), Some("CLN001L9"));
    }

    #[test]
    fn expired_cleaning_cart_fast_ejects_with_flag_22() {
        let mut world = VirtualWorld::single_drive("LIB-MODEL", 0x0100, "DRV-MODEL", 0x0400, 1);
        let cleaning = VirtualTape {
            cleaning_cart: true,
            cleaning_cart_expired: true,
            ..VirtualTape::default()
        };
        world.put_tape_in_slot(0x0400, "CLN002L9", VirtualTape::default());
        world.put_tape_in_drive(0x0100, "CLN002L9", Some(0x0400), cleaning);
        if let Some(slot) = world.slots.iter_mut().find(|slot| slot.address == 0x0400) {
            slot.full = false;
            slot.barcode = None;
        }
        let world = Arc::new(Mutex::new(world));
        let mut drive = ModelTransport::new(Arc::clone(&world), DeviceRole::Drive { bay: 0x0100 });

        drive
            .execute_none(&remanence_scsi::load_unload::build_cdb(true))
            .expect("load expired cleaning cart");

        let guard = world.lock().expect("virtual world lock");
        assert!(guard
            .drive_alert_flags
            .get(&0x0100)
            .is_some_and(|flags| flags.contains(&22)));
        assert_eq!(guard.loaded_barcode(0x0100), None);
        let slot = guard
            .slots
            .iter()
            .find(|slot| slot.address == 0x0400)
            .expect("source slot");
        assert_eq!(slot.barcode.as_deref(), Some("CLN002L9"));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod l1b_tests {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use remanence_api::read_core::CapturePayloadSink;
    use remanence_format::{
        stream_rem_tar_object_with_manifest_anchor, write_rem_tar_object, FormatError, RemTarFile,
        RemTarObjectOptions,
    };
    use remanence_library::{
        AuditEvent, AuditOutcome, BlockRead, DriveHandle, IoErrorKind, LibraryHandle, MoveError,
        StaticAllowlist,
    };
    use remanence_parity::{
        scan_reconstruct_filemark_map, DriveHandleRawSink, DriveHandleRawSource, FileRowsKind,
        FileRowsReport, FileRowsState, JournalError, ObjectParitySource, OpenTrust,
        ParityAuditHook, ParityError, ParityScheme, ParitySink, RecoveryEvent, RecoveryOutcome,
        SchemeId, ScopedFilemarkMap, TapeFilePosition, TapeReportPublisher,
        TerminalTripleCloseInput, TerminalTripleObjectReservation, DEFAULT_INDEX_SEPARATION_BYTES,
    };
    use rusqlite::{params, Connection};
    use serde_json::{json, Value};
    use tempfile::TempDir;

    use crate::{ChaosTransport, DeviceCtx, FaultEngine};
    use remanence_scsi::ScsiError;

    const LIB_SERIAL: &str = "LIB-L1B";
    const DRIVE_SERIAL: &str = "DRV-L1B";
    const BAY: u16 = 0x0100;
    const SLOT: u16 = 0x0400;
    const BARCODE: &str = "TAPE001";
    const BLOCK_SIZE: u32 = 256 * 1024;
    const TAPE_UUID: [u8; 16] = [0xc7; 16];

    #[derive(Clone)]
    struct WrittenObject {
        tape_file_number: u64,
        block_count: u64,
        manifest_sha256: [u8; 32],
        payload_first_body_lba: u64,
        payload: Vec<u8>,
        scoped_map: ScopedFilemarkMap,
    }

    #[derive(Default)]
    struct RecordingHook {
        events: Mutex<Vec<RecoveryEvent>>,
    }

    #[derive(Default)]
    struct ModelJournal {
        bundles: Vec<FileRowsReport>,
    }

    impl TapeReportPublisher for ModelJournal {
        remanence_parity::fixture_publication_methods!();
        fn tape_uuid(&self) -> [u8; 16] {
            TAPE_UUID
        }

        fn publish_fixture(
            &mut self,
            report: &remanence_parity::authority::ShadowPublication,
        ) -> Result<(), JournalError> {
            for bundle in &report.bundles {
                self.bundles.push(bundle.clone());
            }
            Ok(())
        }

        fn load_committed(&self) -> Result<FileRowsState, JournalError> {
            let retained_end = self
                .bundles
                .iter()
                .rposition(|bundle| bundle.kind == FileRowsKind::FixtureBoundary)
                .map_or(0, |index| index + 1);
            let retained = &self.bundles[..retained_end];
            let last = retained
                .iter()
                .rev()
                .find(|bundle| bundle.kind != FileRowsKind::FixtureBoundary);
            Ok(FileRowsState {
                entries: retained
                    .iter()
                    .filter(|bundle| bundle.kind != FileRowsKind::FixtureBoundary)
                    .flat_map(|bundle| bundle.entries.iter().cloned())
                    .collect(),
                highest_protected_ordinal: last
                    .map_or(0, |bundle| bundle.highest_protected_ordinal),
                total_committed_ordinals: last.map_or(0, |bundle| bundle.total_committed_ordinals),
                orphaned_bundles: self.bundles[retained_end..].to_vec(),
            })
        }
    }

    impl RecordingHook {
        fn events(&self) -> Vec<RecoveryEvent> {
            self.events.lock().expect("hook lock").clone()
        }
    }

    impl ParityAuditHook for RecordingHook {
        fn on_recovery(&self, event: &RecoveryEvent) {
            self.events.lock().expect("hook lock").push(event.clone());
        }
    }

    fn loaded_world(capacity_bytes: u64) -> SharedVirtualWorld {
        let mut world = VirtualWorld::single_drive(LIB_SERIAL, BAY, DRIVE_SERIAL, SLOT, 1);
        world.put_tape_in_drive(
            BAY,
            BARCODE,
            Some(SLOT),
            VirtualTape::empty(capacity_bytes, BLOCK_SIZE),
        );
        Arc::new(Mutex::new(world))
    }

    fn slotted_world(capacity_bytes: u64) -> SharedVirtualWorld {
        let mut world = VirtualWorld::single_drive(LIB_SERIAL, BAY, DRIVE_SERIAL, SLOT, 1);
        world.put_tape_in_slot(
            SLOT,
            BARCODE,
            VirtualTape::empty(capacity_bytes, BLOCK_SIZE),
        );
        Arc::new(Mutex::new(world))
    }

    fn policy() -> StaticAllowlist {
        StaticAllowlist::new([LIB_SERIAL])
    }

    fn scheme() -> ParityScheme {
        ParityScheme {
            id: SchemeId::new_static("chaos-l1b-rs"),
            data_blocks_per_stripe: 2,
            parity_blocks_per_stripe: 1,
            stripes_per_neighborhood: 2,
        }
    }

    fn open_handle(world: SharedVirtualWorld, engine: Option<FaultEngine>) -> LibraryHandle {
        let library = world.lock().expect("world lock").library_snapshot();
        let policy = policy();
        library
            .open_with(&policy, move |path| {
                let role = world
                    .lock()
                    .expect("world lock")
                    .role_for_path(path)
                    .ok_or_else(|| IoErrorKind {
                        kind: "NotFound",
                        message: format!("unknown model path {}", path.display()),
                        raw_os_error: None,
                    })?;
                let ctx = device_ctx(&world, role);
                let model = ModelTransport::new(Arc::clone(&world), role);
                let transport: Box<dyn SgTransport> = if let Some(engine) = engine.clone() {
                    Box::new(ChaosTransport::new(model, engine, ctx))
                } else {
                    Box::new(ChaosTransport::disabled(model))
                };
                Ok(transport)
            })
            .expect("open model library")
    }

    fn open_drive(world: SharedVirtualWorld, engine: Option<FaultEngine>) -> DriveHandle {
        let policy = policy();
        let mut handle = open_handle(world, engine);
        handle.open_drive(BAY, &policy).expect("open model drive")
    }

    fn device_ctx(world: &SharedVirtualWorld, role: DeviceRole) -> DeviceCtx {
        let mut ctx = DeviceCtx::new().with_backend("model");
        match role {
            DeviceRole::Changer => {
                let library_id = world.lock().expect("world lock").changer_serial.clone();
                ctx = ctx.with_library_id(library_id);
            }
            DeviceRole::Drive { bay } => {
                ctx = ctx.with_drive_id(format!("bay-{bay:04x}"));
                if let Some(barcode) = world
                    .lock()
                    .expect("world lock")
                    .loaded_barcode(bay)
                    .map(str::to_string)
                {
                    ctx = ctx.with_tape_id(barcode.clone()).with_barcode(barcode);
                }
            }
        }
        ctx
    }

    fn test_payload() -> Vec<u8> {
        (0..37_000).map(|i| ((i * 31 + 17) % 251) as u8).collect()
    }

    fn capacity_input(projected_object_blocks: u64) -> TerminalTripleObjectReservation {
        let scheme = scheme();
        TerminalTripleCloseInput {
            projected_object_present: true,
            projected_object_blocks,
            block_size_bytes: BLOCK_SIZE,
            current_epoch_fill_blocks: 0,
            data_shards_per_epoch: u64::from(scheme.data_blocks_per_stripe)
                * u64::from(scheme.stripes_per_neighborhood),
            parity_shards_per_epoch: u64::from(scheme.parity_blocks_per_stripe)
                * u64::from(scheme.stripes_per_neighborhood),
            pending_completed_sidecars: 0,
            sidecar_entries_before_object: 0,
            structural_entries_before_object: 1,
            object_rows_before_object: 0,
            object_filemark_blocks: 1,
            sidecar_filemark_blocks: 1,
            parity_map_filemark_blocks: 1,
            replica_filemark_blocks: 1,
            gap_filemark_blocks: 1,
            gap_nominal_bytes: DEFAULT_INDEX_SEPARATION_BYTES,
            safety_margin_blocks: 3,
            remaining_tape_blocks: 100_000,
            capacity_basis_blocks: 100_002,
            low_watermark_blocks: 0,
            high_watermark_blocks: 1,
            pending_completed_epoch_parity_bytes: 0,
            remaining_spool_bytes: u64::MAX,
        }
        .reserve_object()
        .expect("chaos exact terminal reservation")
    }

    fn write_object(world: SharedVirtualWorld) -> WrittenObject {
        let payload = test_payload();
        let (tape_file_number, block_count, manifest_sha256, payload_first_body_lba) = {
            let mut drive = open_drive(Arc::clone(&world), None);
            drive.load().expect("load drive");
            // This fixture supplies the new load's known media identity.
            drive
                .bind_identity_generation(drive.identity_generation())
                .expect("bind fixture identity");
            // The device-model fixture owns this synthetic blank medium. The
            // API tests exercise physical admission; here the subject is I/O.
            let position = drive.position().unwrap();
            let _admission = drive
                .install_append_admission(crate::model::FixtureAppendProof(
                    TAPE_UUID,
                    position.partition,
                    position.lba,
                    drive.identity_generation(),
                ))
                .unwrap();
            let mut raw = DriveHandleRawSink::new(&mut drive);
            raw.configure_parity_write_session(BLOCK_SIZE)
                .expect("configure parity session");
            let mut journal = ModelJournal::default();
            let mut sink = ParitySink::new_with_journal(
                &mut raw,
                &mut journal,
                scheme(),
                TAPE_UUID,
                BLOCK_SIZE,
                remanence_parity::WriterIdentity::fixed(
                    "remanence-test".into(),
                    std::time::SystemTime::UNIX_EPOCH.into(),
                ),
            )
            .expect("open parity sink");
            sink.write_bootstrap().expect("write bootstrap");
            let (tape_file_number, _) = sink
                .begin_object_with_terminal_triple_reservation(capacity_input(128))
                .expect("begin object");

            let mut options = RemTarObjectOptions::new(
                "00000000-0000-4000-8000-00000000c001",
                "chaos-l1b-object",
                "2026-06-21T00:00:00Z",
                "00000000-0000-4000-8000-00000000c002",
            );
            options.chunk_size = BLOCK_SIZE as usize;
            let files = [RemTarFile {
                path: "payload.bin",
                file_id: "payload",
                data: &payload,
                mtime: Some("0"),
                executable: Some(false),
            }];
            let layout =
                write_rem_tar_object(&mut sink, &options, &files).expect("write REM-OBJECT object");
            let summary = sink.finish_object().expect("finish object");
            assert_eq!(summary.tape_file_number, tape_file_number);
            assert_eq!(summary.data_block_count, layout.projected_size_blocks);
            sink.finish().expect("finish tape parity session");
            (
                tape_file_number,
                summary.data_block_count,
                layout.manifest_sha256,
                layout.files[0]
                    .first_chunk_lba
                    .expect("payload has data chunks")
                    .0,
            )
        };
        let scoped_map = scoped_map_from_world(Arc::clone(&world));
        WrittenObject {
            tape_file_number,
            block_count,
            manifest_sha256,
            payload_first_body_lba,
            payload,
            scoped_map,
        }
    }

    fn scoped_map_from_world(world: SharedVirtualWorld) -> ScopedFilemarkMap {
        let mut drive = open_drive(world, None);
        let mut raw = DriveHandleRawSource::new(&mut drive);
        let map =
            scan_reconstruct_filemark_map(&mut raw, &TAPE_UUID, BLOCK_SIZE).expect("scan map");
        let highest = map.max_sidecar_end_exclusive();
        assert!(highest > 0, "finished test object should be protected");
        ScopedFilemarkMap::from_catalog(map, highest)
    }

    fn physical_lba(written: &WrittenObject, body_lba: u64) -> u64 {
        written
            .scoped_map
            .map
            .physical_position(TapeFilePosition {
                tape_file_number: written.tape_file_number,
                block_within_file: body_lba,
            })
            .expect("physical position")
            .lba
    }

    fn open_source<'a>(
        raw: &'a mut DriveHandleRawSource<'_>,
        written: &WrittenObject,
    ) -> ObjectParitySource<'a> {
        ObjectParitySource::open(
            raw,
            scheme(),
            TAPE_UUID,
            written.scoped_map.clone(),
            BLOCK_SIZE,
            written.tape_file_number,
            OpenTrust::RequireValidated,
        )
        .expect("open object parity source")
    }

    fn read_payload(
        world: SharedVirtualWorld,
        engine: Option<FaultEngine>,
        written: &WrittenObject,
    ) -> Result<Vec<u8>, FormatError> {
        let mut drive = open_drive(world, engine);
        let mut raw = DriveHandleRawSource::new(&mut drive);
        let mut source = open_source(&mut raw, written);
        let mut captured = Vec::new();
        let result = {
            let mut sink = CapturePayloadSink::new(&mut captured);
            let result = stream_rem_tar_object_with_manifest_anchor(
                &mut source,
                BLOCK_SIZE as usize,
                written.block_count,
                &mut sink,
                Some(written.manifest_sha256),
            );
            if result.is_ok() {
                sink.finish().expect("captured payload finalizes");
            }
            result
        };
        result.map(|_| captured)
    }

    fn chaos_state(prefix: &str, scenario_id: &str, seed: &str) -> (TempDir, PathBuf) {
        let temp = tempfile::Builder::new()
            .prefix(prefix)
            .tempdir()
            .expect("tempdir");
        let state_path = temp.path().join("state.db");
        let conn = create_state(&state_path, scenario_id, seed);
        drop(conn);
        (temp, state_path)
    }

    fn create_state(path: &Path, scenario_id: &str, seed: &str) -> Connection {
        let conn = Connection::open(path).expect("open sqlite state");
        conn.execute_batch(
            r#"
            CREATE TABLE scenarios (
                id TEXT PRIMARY KEY,
                seed TEXT NOT NULL,
                time_scale REAL NOT NULL DEFAULT 1.0,
                source_path TEXT,
                source_json TEXT NOT NULL,
                armed_at TEXT NOT NULL DEFAULT '2026-06-21T00:00:00.000Z'
            );
            CREATE TABLE faults (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                scenario_id TEXT NOT NULL,
                ordinal INTEGER NOT NULL,
                catalogue_id TEXT NOT NULL,
                target_json TEXT NOT NULL,
                trigger_json TEXT NOT NULL,
                action_json TEXT NOT NULL,
                scope TEXT NOT NULL
            );
            CREATE TABLE corrupt_ranges (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                scenario_id TEXT NOT NULL,
                fault_id INTEGER,
                tape_id TEXT,
                drive_id TEXT,
                lba INTEGER,
                offset INTEGER NOT NULL,
                length INTEGER NOT NULL,
                mode TEXT NOT NULL,
                scope TEXT NOT NULL,
                seed TEXT,
                created_at TEXT NOT NULL DEFAULT '2026-06-21T00:00:00.000Z'
            );
            CREATE TABLE events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                ts TEXT NOT NULL,
                scenario_id TEXT,
                fault_id INTEGER,
                catalogue_id TEXT,
                event_json TEXT NOT NULL
            );
            "#,
        )
        .expect("create sqlite schema");
        conn.execute(
            "INSERT INTO scenarios(id, seed, source_json) VALUES (?1, ?2, '{}')",
            params![scenario_id, seed],
        )
        .expect("insert scenario");
        conn
    }

    fn insert_fault(
        conn: &Connection,
        scenario_id: &str,
        catalogue_id: &str,
        target: Value,
        trigger: Value,
        action: Value,
        scope: &str,
    ) {
        let ordinal: i64 = conn
            .query_row("SELECT COUNT(*) FROM faults", [], |row| row.get(0))
            .expect("fault count");
        conn.execute(
            r#"
            INSERT INTO faults(
                scenario_id, ordinal, catalogue_id, target_json,
                trigger_json, action_json, scope
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            "#,
            params![
                scenario_id,
                ordinal,
                catalogue_id,
                target.to_string(),
                trigger.to_string(),
                action.to_string(),
                scope
            ],
        )
        .expect("insert fault");
    }

    fn event_log_path(state_path: &Path) -> PathBuf {
        PathBuf::from(format!("{}.events.jsonl", state_path.display()))
    }

    fn read_jsonl(path: &Path) -> Vec<Value> {
        fs::read_to_string(path)
            .expect("read event log")
            .lines()
            .map(|line| serde_json::from_str(line).expect("parse event"))
            .collect()
    }

    fn arm_med05(state_path: &Path, scenario_id: &str, lba: u64) -> FaultEngine {
        let conn = Connection::open(state_path).expect("open state");
        insert_fault(
            &conn,
            scenario_id,
            "MED-05",
            json!({"tape": BARCODE}),
            json!({"op": "read", "lba": lba}),
            json!({"status": "good", "mutate": {"mode": "xor", "offset": 32, "length": 64}}),
            "transient",
        );
        drop(conn);
        FaultEngine::from_state_path(state_path).expect("load fault engine")
    }

    fn arm_med01(state_path: &Path, scenario_id: &str, lba: u64) -> FaultEngine {
        let conn = Connection::open(state_path).expect("open state");
        insert_fault(
            &conn,
            scenario_id,
            "MED-01",
            json!({"tape": BARCODE}),
            json!({"op": "read", "lba": lba}),
            json!({}),
            "transient",
        );
        drop(conn);
        FaultEngine::from_state_path(state_path).expect("load fault engine")
    }

    fn arm_med01_and_med05(
        state_path: &Path,
        scenario_id: &str,
        erasure_lba: u64,
        mutation_lba: u64,
    ) -> FaultEngine {
        let conn = Connection::open(state_path).expect("open state");
        insert_fault(
            &conn,
            scenario_id,
            "MED-01",
            json!({"tape": BARCODE}),
            json!({"op": "read", "lba": erasure_lba}),
            json!({}),
            "transient",
        );
        insert_fault(
            &conn,
            scenario_id,
            "MED-05",
            json!({"tape": BARCODE}),
            json!({"op": "read", "lba": mutation_lba}),
            json!({"status": "good", "mutate": {"mode": "xor", "offset": 32, "length": 64}}),
            "transient",
        );
        drop(conn);
        FaultEngine::from_state_path(state_path).expect("load fault engine")
    }

    fn arm_tape_alert(
        state_path: &Path,
        scenario_id: &str,
        catalogue_id: &str,
        target: Value,
        flags: &[u8],
        scope: &str,
    ) -> FaultEngine {
        let conn = Connection::open(state_path).expect("open state");
        insert_fault(
            &conn,
            scenario_id,
            catalogue_id,
            target,
            json!({"op": "log_sense"}),
            json!({"tape_alert": flags}),
            scope,
        );
        drop(conn);
        FaultEngine::from_state_path(state_path).expect("load fault engine")
    }

    fn arm_library_fault(
        state_path: &Path,
        scenario_id: &str,
        catalogue_id: &str,
        op: &str,
        action: Value,
        scope: &str,
    ) -> FaultEngine {
        let conn = Connection::open(state_path).expect("open state");
        insert_fault(
            &conn,
            scenario_id,
            catalogue_id,
            json!({"library": LIB_SERIAL}),
            json!({"op": op}),
            action,
            scope,
        );
        drop(conn);
        FaultEngine::from_state_path(state_path).expect("load fault engine")
    }

    fn arm_element_status_fault(
        state_path: &Path,
        scenario_id: &str,
        catalogue_id: &str,
        slot: u16,
    ) -> FaultEngine {
        let conn = Connection::open(state_path).expect("open state");
        insert_fault(
            &conn,
            scenario_id,
            catalogue_id,
            json!({"library": LIB_SERIAL, "slot": slot}),
            json!({"op": "read_element_status"}),
            json!({}),
            "library",
        );
        drop(conn);
        FaultEngine::from_state_path(state_path).expect("load fault engine")
    }

    fn arm_lib11_no_medium(state_path: &Path, scenario_id: &str) -> FaultEngine {
        let conn = Connection::open(state_path).expect("open state");
        insert_fault(
            &conn,
            scenario_id,
            "LIB-11",
            json!({"drive": format!("bay-{BAY:04x}")}),
            json!({"op": "read"}),
            json!({}),
            "drive",
        );
        drop(conn);
        FaultEngine::from_state_path(state_path).expect("load fault engine")
    }

    fn assert_alert_flags(alerts: &remanence_library::TapeAlerts, expected: &[u8]) {
        let actual = alerts.active().iter().copied().collect::<Vec<_>>();
        assert_eq!(actual, expected);
    }

    fn event_for<'a>(events: &'a [Value], catalogue_id: &str) -> &'a Value {
        events
            .iter()
            .find(|event| event["catalogue_id"] == catalogue_id)
            .unwrap_or_else(|| panic!("{catalogue_id} event missing from {events:#?}"))
    }

    fn sense_tuple(sense: &[u8]) -> (u8, u8, u8) {
        let decoded = remanence_scsi::decode_sense(sense).expect("decode fixed sense");
        (decoded.key, decoded.asc, decoded.ascq)
    }

    fn scsi_error_tuple(err: &ScsiError) -> (u8, u8, u8) {
        match err {
            ScsiError::CheckCondition { sense, .. } => sense_tuple(sense),
            other => panic!("expected CHECK CONDITION, got {other:?}"),
        }
    }

    type CapturedSense = Arc<Mutex<Vec<(u8, u8, u8, bool)>>>;

    fn capture_finished_sense(handle: &mut LibraryHandle) -> CapturedSense {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_for_hook = Arc::clone(&captured);
        handle.set_audit_hook(move |event| {
            if let AuditEvent::Finished {
                outcome:
                    AuditOutcome::ScsiError {
                        sense: Some(sense),
                        dirty,
                        ..
                    },
                ..
            } = event
            {
                let (key, asc, ascq) = sense_tuple(sense);
                captured_for_hook
                    .lock()
                    .expect("capture lock")
                    .push((key, asc, ascq, *dirty));
            }
        });
        captured
    }

    /// Out-of-band library changes refuse commands and replace the cached view.
    #[test]
    fn element_preflight_refuses_changed_source_and_full_destination() {
        for destination_changes in [false, true] {
            let world = slotted_world(64 * 1024 * 1024);
            let mut handle = open_handle(Arc::clone(&world), None);
            {
                let mut world = world.lock().unwrap();
                if destination_changes {
                    world.put_tape_in_drive(BAY, "OTHER", None, VirtualTape::default());
                } else {
                    world.put_tape_in_slot(SLOT, "OTHER", VirtualTape::default());
                }
                world.command_log.clear();
            }
            assert!(matches!(
                handle.move_medium(SLOT, BAY, &policy()),
                Err(remanence_library::MoveError {
                    kind: remanence_library::MoveErrorKind::InventoryChanged { .. },
                    ..
                })
            ));
            assert_eq!(handle.library(), &world.lock().unwrap().library_snapshot());
            assert!(world
                .lock()
                .unwrap()
                .command_log
                .iter()
                .all(|c| c.opcode != 0xa5));
        }
    }

    /// A drive emptied by another initiator receives no SSC UNLOAD.
    #[test]
    fn unload_preflight_refuses_empty_drive_and_normal_commands_dispatch_once() {
        let world = slotted_world(64 * 1024 * 1024);
        let mut handle = open_handle(Arc::clone(&world), None);
        handle.move_medium(SLOT, BAY, &policy()).unwrap();
        let mut drive = handle.open_drive(BAY, &policy()).unwrap();
        drive.unload().unwrap();
        {
            let mut world = world.lock().unwrap();
            assert_eq!(
                world
                    .command_log
                    .iter()
                    .filter(|c| c.opcode == 0xa5)
                    .count(),
                1
            );
            assert_eq!(
                world
                    .command_log
                    .iter()
                    .filter(|c| c.opcode == 0x1b)
                    .count(),
                1
            );
            world.drive_bays.insert(BAY, None);
            world.drive_source_slots.insert(BAY, None);
            world.command_log.clear();
        }
        assert!(matches!(
            drive.unload(),
            Err(remanence_library::DriveOpError {
                kind: remanence_library::DriveOpErrorKind::Inventory(_),
                ..
            })
        ));
        assert!(!drive.observed_library().unwrap().drive_bays[0].loaded);
        assert!(world
            .lock()
            .unwrap()
            .command_log
            .iter()
            .all(|c| c.opcode != 0x1b));
    }

    #[test]
    fn changer_honest_refresh_and_move_succeed() {
        let world = slotted_world(64 * 1024 * 1024);
        let mut handle = open_handle(Arc::clone(&world), None);

        handle.refresh().expect("honest refresh");
        let slot = handle
            .library()
            .slots
            .iter()
            .find(|slot| slot.element_address == SLOT)
            .expect("slot");
        assert!(slot.full);
        assert!(slot.accessible);
        assert_eq!(slot.cartridge.as_deref(), Some(BARCODE));

        handle
            .move_medium(SLOT, BAY, &policy())
            .expect("honest move");

        let bay = handle
            .library()
            .drive_bays
            .iter()
            .find(|bay| bay.element_address == BAY)
            .expect("bay");
        assert!(bay.loaded);
        assert_eq!(bay.loaded_tape.as_deref(), Some(BARCODE));
        assert!(!handle.is_dirty());
    }

    #[test]
    fn lib01_move_medium_returns_source_empty_sense_without_dirtying_snapshot() {
        let world = slotted_world(64 * 1024 * 1024);
        let (_temp, state_path) =
            chaos_state("remanence-chaos-l1b-lib01", "l1b-lib01", "seed-lib01");
        let engine = arm_library_fault(
            &state_path,
            "l1b-lib01",
            "LIB-01",
            "move_medium",
            json!({}),
            "library",
        );
        let mut handle = open_handle(Arc::clone(&world), Some(engine));
        let captured = capture_finished_sense(&mut handle);

        let err = handle
            .move_medium(SLOT, BAY, &policy())
            .expect_err("LIB-01 fails move");

        match err {
            remanence_library::MoveError {
                kind: remanence_library::MoveErrorKind::SourceEmpty { addr },
                ..
            } => assert_eq!(addr, SLOT),
            other => panic!("expected SourceEmpty, got {other:?}"),
        }
        assert!(!handle.is_dirty());
        assert_eq!(
            captured.lock().expect("capture lock").as_slice(),
            &[(0x05, 0x3b, 0x0e, false)]
        );
    }

    #[test]
    fn lib08_move_medium_returns_door_open_sense() {
        let world = slotted_world(64 * 1024 * 1024);
        let (_temp, state_path) =
            chaos_state("remanence-chaos-l1b-lib08", "l1b-lib08", "seed-lib08");
        let engine = arm_library_fault(
            &state_path,
            "l1b-lib08",
            "LIB-08",
            "move_medium",
            json!({}),
            "library",
        );
        let mut handle = open_handle(Arc::clone(&world), Some(engine));
        let captured = capture_finished_sense(&mut handle);

        let err = handle
            .move_medium(SLOT, BAY, &policy())
            .expect_err("LIB-08 fails move");

        match err {
            remanence_library::MoveError {
                kind: remanence_library::MoveErrorKind::ScsiError(err),
                ..
            } => assert_eq!(scsi_error_tuple(&err), (0x02, 0x04, 0x18)),
            other => panic!("expected ScsiError, got {other:?}"),
        }
        assert_eq!(
            captured.lock().expect("capture lock").as_slice(),
            &[(0x02, 0x04, 0x18, false)]
        );
    }

    #[test]
    fn lib08_refresh_returns_door_open_sense() {
        let world = slotted_world(64 * 1024 * 1024);
        let (_temp, state_path) = chaos_state(
            "remanence-chaos-l1b-lib08-refresh",
            "l1b-lib08-refresh",
            "seed-lib08-refresh",
        );
        let engine = arm_library_fault(
            &state_path,
            "l1b-lib08-refresh",
            "LIB-08",
            "read_element_status",
            json!({}),
            "library",
        );
        let mut handle = open_handle(Arc::clone(&world), Some(engine));

        let err = handle.refresh().expect_err("LIB-08 fails refresh");

        assert_eq!(scsi_error_tuple(&err), (0x02, 0x04, 0x18));
    }

    #[test]
    fn lib05_refresh_reports_full_slot_without_readable_barcode() {
        let world = slotted_world(64 * 1024 * 1024);
        let (_temp, state_path) =
            chaos_state("remanence-chaos-l1b-lib05", "l1b-lib05", "seed-lib05");
        let engine = arm_element_status_fault(&state_path, "l1b-lib05", "LIB-05", SLOT);
        let mut handle = open_handle(Arc::clone(&world), Some(engine));

        handle.refresh().expect("LIB-05 refresh");

        let slot = handle
            .library()
            .slots
            .iter()
            .find(|slot| slot.element_address == SLOT)
            .expect("slot");
        assert!(slot.full);
        assert_eq!(slot.cartridge, None);
        assert!(slot.accessible);
        let events = read_jsonl(&event_log_path(&state_path));
        let event = event_for(&events, "LIB-05");
        assert_eq!(event["operation"], "read_element_status");
        assert_eq!(event["element_status"]["action"], "blank_voltag");
        assert_eq!(event["element_status"]["applied"], json!([SLOT]));
    }

    #[test]
    fn lib09_refresh_reports_inaccessible_slot() {
        let world = slotted_world(64 * 1024 * 1024);
        let (_temp, state_path) =
            chaos_state("remanence-chaos-l1b-lib09", "l1b-lib09", "seed-lib09");
        let engine = arm_element_status_fault(&state_path, "l1b-lib09", "LIB-09", SLOT);
        let mut handle = open_handle(Arc::clone(&world), Some(engine));

        handle.refresh().expect("LIB-09 refresh");

        let slot = handle
            .library()
            .slots
            .iter()
            .find(|slot| slot.element_address == SLOT)
            .expect("slot");
        assert!(slot.full);
        assert!(!slot.accessible);
        assert_eq!(slot.cartridge.as_deref(), Some(BARCODE));
        let events = read_jsonl(&event_log_path(&state_path));
        let event = event_for(&events, "LIB-09");
        assert_eq!(event["operation"], "read_element_status");
        assert_eq!(event["element_status"]["action"], "set_exception");
        assert_eq!(event["element_status"]["applied"], json!([SLOT]));
    }

    #[test]
    fn lib03_successful_move_queues_one_unit_attention_on_next_changer_command() {
        let world = slotted_world(64 * 1024 * 1024);
        let (_temp, state_path) =
            chaos_state("remanence-chaos-l1b-lib03", "l1b-lib03", "seed-lib03");
        let engine = arm_library_fault(
            &state_path,
            "l1b-lib03",
            "LIB-03",
            "move_medium",
            json!({}),
            "library",
        );
        let mut handle = open_handle(Arc::clone(&world), Some(engine));

        handle
            .move_medium(SLOT, BAY, &policy())
            .expect("move succeeds before UA");

        // The next command is now the RES header probe. Its one-shot UA
        // triggers the existing full-read fallback before any second MOVE.
        handle
            .move_medium(BAY, SLOT, &policy())
            .expect("fresh RES absorbs one-shot UA");
        assert_eq!(
            world
                .lock()
                .unwrap()
                .command_log
                .iter()
                .filter(|c| c.opcode == 0xa5)
                .count(),
            2
        );
    }

    #[test]
    fn lib11_drive_read_without_medium_maps_to_no_medium() {
        let world = Arc::new(Mutex::new(VirtualWorld::single_drive(
            LIB_SERIAL,
            BAY,
            DRIVE_SERIAL,
            SLOT,
            1,
        )));
        let (_temp, state_path) =
            chaos_state("remanence-chaos-l1b-lib11", "l1b-lib11", "seed-lib11");
        let engine = arm_lib11_no_medium(&state_path, "l1b-lib11");
        let mut drive = open_drive(Arc::clone(&world), Some(engine));
        let mut buf = vec![0u8; BLOCK_SIZE as usize];

        let err = drive.read_block(&mut buf).expect_err("LIB-11 read fails");

        assert!(matches!(
            err,
            remanence_library::TapeIoError {
                kind: remanence_library::TapeIoErrorKind::NoMedium,
                ..
            }
        ));
    }

    #[test]
    fn tape_alert_honest_device_reports_seeded_tape_flags() {
        let world = loaded_world(64 * 1024 * 1024);
        let mut drive = open_drive(Arc::clone(&world), None);

        let clean = drive.read_tape_alerts().expect("read clean alerts");
        assert_alert_flags(&clean, &[]);

        {
            let mut world = world.lock().expect("world lock");
            assert!(world.set_tape_alert(BARCODE, 7));
            assert!(world.set_tape_alert(BARCODE, 19));
        }
        let seeded = drive.read_tape_alerts().expect("read seeded alerts");
        assert_alert_flags(&seeded, &[7, 19]);
    }

    #[test]
    fn tape_alert_med07_tape_scope_sets_flags_and_jsonl() {
        let world = loaded_world(64 * 1024 * 1024);
        let (_temp, state_path) =
            chaos_state("remanence-chaos-l1b-med07", "l1b-med07", "seed-med07");
        let engine = arm_tape_alert(
            &state_path,
            "l1b-med07",
            "MED-07",
            json!({"tape": BARCODE}),
            &[7, 19],
            "tape",
        );
        let mut drive = open_drive(Arc::clone(&world), Some(engine));

        let alerts = drive.read_tape_alerts().expect("read MED-07 alerts");

        assert_alert_flags(&alerts, &[7, 19]);
        let events = read_jsonl(&event_log_path(&state_path));
        let event = event_for(&events, "MED-07");
        assert_eq!(event["operation"], "log_sense");
        assert_eq!(event["seed"], "seed-med07");
        assert_eq!(event["tape_alert"], json!([7, 19]));
    }

    #[test]
    fn tape_alert_cln01_drive_scope_sets_drive_flag() {
        let world = loaded_world(64 * 1024 * 1024);
        let (_temp, state_path) =
            chaos_state("remanence-chaos-l1b-cln01", "l1b-cln01", "seed-cln01");
        let engine = arm_tape_alert(
            &state_path,
            "l1b-cln01",
            "CLN-01",
            json!({"drive": format!("bay-{BAY:04x}")}),
            &[20],
            "drive",
        );
        let mut drive = open_drive(Arc::clone(&world), Some(engine));

        let alerts = drive.read_tape_alerts().expect("read CLN-01 alerts");

        assert_alert_flags(&alerts, &[20]);
        let events = read_jsonl(&event_log_path(&state_path));
        let event = event_for(&events, "CLN-01");
        assert_eq!(event["operation"], "log_sense");
        assert_eq!(event["tape_alert"], json!([20]));
    }

    #[test]
    fn tape_alert_hw04_reports_multiple_drive_flags() {
        let world = loaded_world(64 * 1024 * 1024);
        let (_temp, state_path) = chaos_state("remanence-chaos-l1b-hw04", "l1b-hw04", "seed-hw04");
        let engine = arm_tape_alert(
            &state_path,
            "l1b-hw04",
            "HW-04",
            json!({"drive": format!("bay-{BAY:04x}")}),
            &[58, 16],
            "drive",
        );
        let mut drive = open_drive(Arc::clone(&world), Some(engine));

        let alerts = drive.read_tape_alerts().expect("read HW-04 alerts");

        assert_alert_flags(&alerts, &[16, 58]);
        let events = read_jsonl(&event_log_path(&state_path));
        let event = event_for(&events, "HW-04");
        assert_eq!(event["tape_alert"], json!([58, 16]));
    }

    #[test]
    fn tape_alert_fault_persists_across_repeated_reads() {
        let world = loaded_world(64 * 1024 * 1024);
        let (_temp, state_path) = chaos_state(
            "remanence-chaos-l1b-alert-persist",
            "l1b-alert-persist",
            "seed-persist",
        );
        let engine = arm_tape_alert(
            &state_path,
            "l1b-alert-persist",
            "MED-07",
            json!({"tape": BARCODE}),
            &[7, 19],
            "tape",
        );
        let mut drive = open_drive(Arc::clone(&world), Some(engine));

        let first = drive.read_tape_alerts().expect("first TapeAlert read");
        let second = drive.read_tape_alerts().expect("second TapeAlert read");

        assert_alert_flags(&first, &[7, 19]);
        assert_alert_flags(&second, &[7, 19]);
        let events = read_jsonl(&event_log_path(&state_path));
        let count = events
            .iter()
            .filter(|event| event["catalogue_id"] == "MED-07")
            .count();
        assert_eq!(count, 2, "persistent alert should emit on both reads");
    }

    #[test]
    fn faithful_device_round_trip_through_parity_and_format() {
        let world = loaded_world(64 * 1024 * 1024);
        let written = write_object(Arc::clone(&world));

        let payload = read_payload(Arc::clone(&world), None, &written).expect("read object");

        assert_eq!(payload, written.payload);
        let records = world
            .lock()
            .expect("world lock")
            .tapes
            .get(BARCODE)
            .expect("tape")
            .records
            .clone();
        assert!(records
            .iter()
            .any(|record| matches!(record, Record::Filemark)));
        assert!(
            records
                .iter()
                .filter(|record| matches!(record, Record::Block(_)))
                .count()
                >= written.block_count as usize
        );
    }

    #[test]
    fn med05_good_status_corruption_surfaces_at_digest_layer() {
        let world = loaded_world(64 * 1024 * 1024);
        let written = write_object(Arc::clone(&world));
        let target_lba = physical_lba(&written, written.payload_first_body_lba);
        let (_temp, state_path) =
            chaos_state("remanence-chaos-l1b-med05", "l1b-med05", "seed-med05");
        let engine = arm_med05(&state_path, "l1b-med05", target_lba);

        let err = read_payload(Arc::clone(&world), Some(engine), &written)
            .expect_err("silent corruption must fail digest validation");

        assert!(
            matches!(err, FormatError::FileDigestMismatch { ref path, .. } if path == "payload.bin")
                || matches!(err, FormatError::ManifestDigestMismatch),
            "unexpected digest error: {err:?}"
        );
        let events = read_jsonl(&event_log_path(&state_path));
        let med05 = events
            .iter()
            .find(|event| event["catalogue_id"] == "MED-05")
            .expect("MED-05 event");
        assert_eq!(med05["lba_before"], target_lba);
        assert_eq!(med05["seed"], "seed-med05");
        assert_eq!(med05["mutation_summary"]["offset"], 32);
        assert_eq!(med05["mutation_summary"]["length"], 64);
    }

    /// A restored host cursor must not be confused with the physical tail.
    /// The transport faithfully models the destructive SSC overwrite that API
    /// append admission must prevent after state rollback.
    #[test]
    fn restored_append_cursor_supersedes_later_records_in_the_device_model() {
        let world = loaded_world(64 * 1024 * 1024);
        let mut drive = open_drive(world.clone(), None);
        drive.write_block(&vec![0xa1; BLOCK_SIZE as usize]).unwrap();
        drive.write_filemarks(1).unwrap();
        let snapshot_eod = drive.position().unwrap().lba;
        drive.write_block(&vec![0xb2; BLOCK_SIZE as usize]).unwrap();
        drive.write_filemarks(1).unwrap();
        drive.locate(snapshot_eod).unwrap();
        drive.write_block(&vec![0xc3; BLOCK_SIZE as usize]).unwrap();
        let locked = world.lock().unwrap();
        let records = &locked.tapes[BARCODE].records;
        assert_eq!(records.len(), snapshot_eod as usize + 1);
        assert_eq!(records[0], Record::Block(vec![0xa1; BLOCK_SIZE as usize]));
        assert_eq!(
            records[snapshot_eod as usize],
            Record::Block(vec![0xc3; BLOCK_SIZE as usize])
        );
        assert!(!records
            .iter()
            .any(|r| r == &Record::Block(vec![0xb2; BLOCK_SIZE as usize])));
    }

    #[test]
    fn eom_early_warning_flows_through_fixed_sense() {
        let world = loaded_world(1);
        let mut drive = open_drive(world, None);
        drive.load().expect("load drive");
        // This fixture supplies the new load's known media identity.
        drive
            .bind_identity_generation(drive.identity_generation())
            .expect("bind fixture identity");

        let outcome = drive
            .write_block(&vec![0xa5; BLOCK_SIZE as usize])
            .expect("write crosses EOM as early warning");

        assert!(outcome.early_warning);
        assert!(!outcome.end_of_medium);
        assert_eq!(outcome.bytes_written, BLOCK_SIZE);
    }

    #[test]
    fn med01_erasure_recovers_and_reports_unrecoverable_damage() {
        let world = loaded_world(64 * 1024 * 1024);
        let written = write_object(Arc::clone(&world));
        let target_lba = physical_lba(&written, 0);
        let peer_lba = physical_lba(&written, 2);

        let (_recover_temp, recover_state) = chaos_state(
            "remanence-chaos-l1b-med01-ok",
            "l1b-med01-ok",
            "seed-med01-ok",
        );
        let recover_engine = arm_med01(&recover_state, "l1b-med01-ok", target_lba);
        let hook = Arc::new(RecordingHook::default());
        {
            let mut drive = open_drive(Arc::clone(&world), Some(recover_engine));
            let mut raw = DriveHandleRawSource::new(&mut drive);
            let mut source = open_source(&mut raw, &written);
            source.set_audit_hook(Some(hook.clone() as Arc<dyn ParityAuditHook>));
            let mut block = vec![0u8; BLOCK_SIZE as usize];
            let bytes = source.read_block(&mut block).expect("recovered read");
            assert_eq!(bytes, BLOCK_SIZE as usize);
        }
        assert!(hook
            .events()
            .iter()
            .any(|event| matches!(event.outcome, RecoveryOutcome::Recovered)));

        let (_lost_temp, lost_state) = chaos_state(
            "remanence-chaos-l1b-med01-lost",
            "l1b-med01-lost",
            "seed-med01-lost",
        );
        let lost_engine = arm_med01(&lost_state, "l1b-med01-lost", peer_lba);
        let lost_hook = Arc::new(RecordingHook::default());
        let err = {
            let mut drive = open_drive(Arc::clone(&world), Some(lost_engine));
            let mut raw = DriveHandleRawSource::new(&mut drive);
            let mut source = open_source(&mut raw, &written);
            source.set_audit_hook(Some(lost_hook.clone() as Arc<dyn ParityAuditHook>));
            source
                .recover_block_at(0)
                .expect_err("peer loss exceeds m=1")
        };
        assert!(matches!(
            err,
            ParityError::Unrecoverable {
                lost_count: 2,
                limit: 1,
                ..
            }
        ));
        assert!(lost_hook.events().iter().any(|event| matches!(
            event.outcome,
            RecoveryOutcome::Unrecoverable { lost_count: 2 }
        )));
    }

    #[test]
    fn med05_peer_corruption_during_reconstruction_is_unrecoverable() {
        let world = loaded_world(64 * 1024 * 1024);
        let written = write_object(Arc::clone(&world));
        let target_lba = physical_lba(&written, 0);
        let peer_lba = physical_lba(&written, 2);
        let (_temp, state_path) = chaos_state(
            "remanence-chaos-l1b-med05-peer",
            "l1b-med05-peer",
            "seed-med05-peer",
        );
        let engine = arm_med01_and_med05(&state_path, "l1b-med05-peer", target_lba, peer_lba);
        let hook = Arc::new(RecordingHook::default());

        {
            let mut drive = open_drive(Arc::clone(&world), Some(engine));
            let mut raw = DriveHandleRawSource::new(&mut drive);
            let mut source = open_source(&mut raw, &written);
            source.set_audit_hook(Some(hook.clone() as Arc<dyn ParityAuditHook>));
            let mut block = vec![0u8; BLOCK_SIZE as usize];
            source
                .read_block(&mut block)
                .expect_err("MED-01 target plus corrupt peer should be unrecoverable");
        }

        assert!(hook.events().iter().any(|event| matches!(
            event.outcome,
            RecoveryOutcome::Unrecoverable { lost_count: 2 }
        )));
    }

    #[test]
    fn changer_load_couples_barcode_to_per_tape_fault_targeting() {
        let world = slotted_world(64 * 1024 * 1024);
        {
            let mut handle = open_handle(Arc::clone(&world), None);
            let policy = policy();
            handle.load(SLOT, BAY, &policy).expect("load from slot");
        }
        assert_eq!(
            world.lock().expect("world lock").loaded_barcode(BAY),
            Some(BARCODE)
        );
        let (_temp, state_path) =
            chaos_state("remanence-chaos-l1b-changer", "l1b-changer", "seed-changer");
        let conn = Connection::open(&state_path).expect("open state");
        insert_fault(
            &conn,
            "l1b-changer",
            "MED-05",
            json!({"tape": BARCODE}),
            json!({"op": "read"}),
            json!({"status": "good", "mutate": {"mode": "xor", "offset": 0, "length": 16}}),
            "transient",
        );
        drop(conn);
        let engine = FaultEngine::from_state_path(&state_path).expect("load fault engine");
        let mut drive = open_drive(Arc::clone(&world), Some(engine));
        let original = vec![0x5a; BLOCK_SIZE as usize];
        drive.write_block(&original).expect("write block");
        drive.rewind().expect("rewind");
        let _ = drive.position().expect("refresh chaos LBA after rewind");
        let mut read_back = vec![0u8; BLOCK_SIZE as usize];
        let bytes = drive.read_block(&mut read_back).expect("read block");

        assert_eq!(bytes, BLOCK_SIZE as usize);
        assert_ne!(read_back, original);
        let events = read_jsonl(&event_log_path(&state_path));
        let med05 = events
            .iter()
            .find(|event| event["catalogue_id"] == "MED-05")
            .expect("MED-05 event");
        assert_eq!(med05["barcode"], BARCODE);
        assert_eq!(med05["mutation_summary"]["applied_length"], 16);
    }

    // ---- Transient changer not-ready: magazine and door ----------------

    const HOME_SLOT: u16 = SLOT;
    const OTHER_SLOT: u16 = SLOT + 1;

    type Captured = Arc<Mutex<Vec<String>>>;

    /// Bounded, fast wait for tests: polls every millisecond.
    fn fast_wait(timeout: std::time::Duration) -> remanence_library::ChangerReadyWait {
        remanence_library::ChangerReadyWait::bounded(timeout)
            .with_poll_interval(std::time::Duration::from_millis(1))
            .with_progress_interval(std::time::Duration::from_millis(2))
    }

    fn observed_wait(
        timeout: std::time::Duration,
    ) -> (remanence_library::ChangerReadyWait, Captured) {
        let phases: Captured = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&phases);
        let wait = fast_wait(timeout).with_observer(Arc::new(move |event| {
            sink.lock()
                .expect("phase lock")
                .push(format!("{:?} {}", event.phase, event.condition));
        }));
        (wait, phases)
    }

    /// Cartridge seated in the drive, its home slot and one spare slot empty.
    fn unloaded_drive_world() -> SharedVirtualWorld {
        let mut world = VirtualWorld::single_drive(LIB_SERIAL, BAY, DRIVE_SERIAL, SLOT, 2);
        world.put_tape_in_drive(
            BAY,
            BARCODE,
            Some(HOME_SLOT),
            VirtualTape::empty(64 * 1024 * 1024, BLOCK_SIZE),
        );
        Arc::new(Mutex::new(world))
    }

    fn capture_move_audit(handle: &mut LibraryHandle) -> Captured {
        let captured: Captured = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&captured);
        handle.set_audit_hook(move |event| {
            let operation = match event {
                AuditEvent::Started { operation, .. }
                | AuditEvent::Finished { operation, .. }
                | AuditEvent::Refused { operation, .. }
                | AuditEvent::Warning { operation, .. } => operation,
            };
            if !matches!(operation, remanence_library::AuditOp::Move { .. }) {
                return;
            }
            let entry = match event {
                AuditEvent::Started { .. } => "started".to_string(),
                AuditEvent::Finished {
                    outcome: AuditOutcome::Success { .. },
                    ..
                } => "finished ok".to_string(),
                AuditEvent::Finished {
                    outcome:
                        AuditOutcome::ScsiError {
                            sense: Some(sense), ..
                        },
                    ..
                } => {
                    let (key, asc, ascq) = sense_tuple(sense);
                    format!("finished {key:02x}/{asc:02x}/{ascq:02x}")
                }
                AuditEvent::Finished { .. } => "finished other".to_string(),
                AuditEvent::Refused { reason, .. } => format!("refused {reason}"),
                AuditEvent::Warning { .. } => return,
            };
            sink.lock().expect("audit lock").push(entry);
        });
        captured
    }

    fn changer_opcodes(world: &SharedVirtualWorld) -> Vec<u8> {
        world
            .lock()
            .expect("world lock")
            .command_log
            .iter()
            .filter(|command| command.role == DeviceRole::Changer)
            .map(|command| command.opcode)
            .collect()
    }

    fn count(opcodes: &[u8], opcode: u8) -> usize {
        opcodes
            .iter()
            .filter(|candidate| **candidate == opcode)
            .count()
    }

    fn strings(entries: &Captured) -> Vec<String> {
        entries.lock().expect("capture lock").clone()
    }

    #[test]
    fn magazine_out_before_the_unload_move_waits_first_then_moves_home_after_checking_both_ends() {
        let world = unloaded_drive_world();
        let mut handle = open_handle(Arc::clone(&world), None);
        let (wait, phases) = observed_wait(std::time::Duration::from_secs(10));
        handle.set_changer_ready_wait(wait);
        let audit = capture_move_audit(&mut handle);
        {
            let mut world = world.lock().expect("world lock");
            world.remove_magazine([HOME_SLOT, OTHER_SLOT]);
            let magazine = world.removed_magazine.as_mut().expect("magazine out");
            magazine.reinsert_after_polls = Some(3);
            magazine.unit_attention_on_insert = false;
        }
        let before = changer_opcodes(&world).len();

        handle
            .move_medium(BAY, HOME_SLOT, &policy())
            .expect("the move home rides out the open magazine");

        {
            let world = world.lock().expect("world lock");
            assert!(world.removed_magazine.is_none());
            assert_eq!(world.drive_bays[&BAY], None);
            assert_eq!(world.slots[0].barcode.as_deref(), Some(BARCODE));
        }
        let opcodes = changer_opcodes(&world)[before..].to_vec();
        // Fresh element status already shows the home slot in an open
        // magazine, so the wait starts before any MOVE is issued.
        assert_eq!(count(&opcodes, 0xa5), 1, "{opcodes:02x?}");
        assert_eq!(count(&opcodes, 0x00), 3, "{opcodes:02x?}");
        // Element status is read after the changer answers ready and before
        // the MOVE MEDIUM.
        let last_tur = opcodes.iter().rposition(|op| *op == 0x00).unwrap();
        let retry = opcodes.iter().rposition(|op| *op == 0xa5).unwrap();
        assert!(opcodes[last_tur..retry].contains(&0xb8), "{opcodes:02x?}");
        assert_eq!(strings(&audit), ["started", "finished ok"]);
        let phases = strings(&phases);
        assert_eq!(
            phases.first().map(String::as_str),
            Some("Waiting element 0x0400 medium magazine removed (3b/12)")
        );
        assert!(
            phases
                .last()
                .is_some_and(|phase| phase.starts_with("Ready ")),
            "{phases:?}"
        );
        assert!(!handle.is_dirty());
        let slot = &handle.library().slots[0];
        assert!(slot.full && slot.accessible);
        assert_eq!(slot.cartridge.as_deref(), Some(BARCODE));
    }

    #[test]
    fn magazine_still_open_at_the_deadline_refuses_with_refreshed_inventory_and_no_move() {
        let world = unloaded_drive_world();
        let mut handle = open_handle(Arc::clone(&world), None);
        let (wait, phases) = observed_wait(std::time::Duration::from_millis(40));
        handle.set_changer_ready_wait(wait);
        let audit = capture_move_audit(&mut handle);
        world
            .lock()
            .expect("world lock")
            .remove_magazine([HOME_SLOT, OTHER_SLOT]);

        let err = handle
            .move_medium(BAY, HOME_SLOT, &policy())
            .expect_err("the magazine never returns");

        match err {
            remanence_library::MoveError {
                kind: remanence_library::MoveErrorKind::NotReady { src, dst, detail },
                ..
            } => {
                assert_eq!((src, dst), (BAY, HOME_SLOT));
                assert!(detail.contains("medium magazine removed"), "{detail}");
            }
            other => panic!("expected NotReady, got {other:?}"),
        }
        // The pre-move wait ran out: the move bound to fail is never sent.
        assert_eq!(strings(&audit), ["refused NotReady"]);
        assert_eq!(count(&changer_opcodes(&world), 0xa5), 0);
        assert!(strings(&phases)
            .last()
            .is_some_and(|phase| phase.starts_with("GaveUp ")));
        assert_eq!(
            world.lock().expect("world lock").loaded_barcode(BAY),
            Some(BARCODE)
        );
        assert!(!handle.is_dirty());
        // The refreshed inventory still names the cartridge in the drive and
        // shows the home slot temporarily unavailable.
        let bay = &handle.library().drive_bays[0];
        assert!(bay.loaded);
        assert_eq!(bay.loaded_tape.as_deref(), Some(BARCODE));
        let home = &handle.library().slots[0];
        assert!(!home.accessible);
        assert_eq!(
            home.exception,
            Some(remanence_library::ElementException {
                asc: 0x3b,
                ascq: 0x12
            })
        );
    }

    #[test]
    fn inventory_change_while_the_magazine_is_out_refuses_without_retry() {
        let world = unloaded_drive_world();
        let mut handle = open_handle(Arc::clone(&world), None);
        let operator_world = Arc::clone(&world);
        // While the magazine is out, the operator loads a cartridge into the
        // home slot.
        let wait =
            fast_wait(std::time::Duration::from_secs(10)).with_observer(Arc::new(move |event| {
                if event.phase == remanence_library::ChangerWaitPhase::Waiting {
                    let mut world = operator_world.lock().expect("world lock");
                    world.tapes.insert("OTHER01".into(), VirtualTape::default());
                    world.slots[0].full = true;
                    world.slots[0].barcode = Some("OTHER01".into());
                    world
                        .removed_magazine
                        .as_mut()
                        .expect("magazine out")
                        .reinsert_after_polls = Some(2);
                }
            }));
        handle.set_changer_ready_wait(wait);
        let audit = capture_move_audit(&mut handle);
        world
            .lock()
            .expect("world lock")
            .remove_magazine([HOME_SLOT, OTHER_SLOT]);

        let err = handle
            .move_medium(BAY, HOME_SLOT, &policy())
            .expect_err("a changed destination is never retried");

        match err {
            remanence_library::MoveError {
                kind: remanence_library::MoveErrorKind::InventoryChanged { addr, found, .. },
                ..
            } => {
                assert_eq!(addr, HOME_SLOT);
                assert!(found.contains("OTHER01"), "{found}");
            }
            other => panic!("expected InventoryChanged, got {other:?}"),
        }
        assert_eq!(strings(&audit), ["refused InventoryChanged"]);
        assert_eq!(count(&changer_opcodes(&world), 0xa5), 0);
        let world = world.lock().expect("world lock");
        assert_eq!(world.loaded_barcode(BAY), Some(BARCODE));
        assert_eq!(world.slots[0].barcode.as_deref(), Some("OTHER01"));
        let home = &handle.library().slots[0];
        assert!(home.full);
        assert_eq!(home.cartridge.as_deref(), Some("OTHER01"));
    }

    #[test]
    fn unit_attention_after_the_magazine_closes_is_consumed_and_the_load_succeeds() {
        let world = slotted_world(64 * 1024 * 1024);
        let mut handle = open_handle(Arc::clone(&world), None);
        handle.set_changer_ready_wait(fast_wait(std::time::Duration::from_secs(10)));
        let audit = capture_move_audit(&mut handle);
        {
            let mut world = world.lock().expect("world lock");
            world.remove_magazine([]);
            let magazine = world.removed_magazine.as_mut().expect("magazine out");
            // A single-magazine changer: the whole unit is not ready.
            magazine.not_ready_while_removed = true;
            magazine.reinsert_after_polls = Some(2);
        }
        let before = changer_opcodes(&world).len();

        handle
            .move_medium(SLOT, BAY, &policy())
            .expect("load succeeds after the unit attention");

        let opcodes = changer_opcodes(&world)[before..].to_vec();
        // Poll 1: 02/3B/12. Poll 2: reinsertion, 06/28/00. Poll 3: GOOD.
        assert_eq!(count(&opcodes, 0x00), 3, "{opcodes:02x?}");
        assert_eq!(count(&opcodes, 0xa5), 2, "{opcodes:02x?}");
        assert_eq!(
            strings(&audit),
            ["started", "finished 02/3b/12", "started", "finished ok"]
        );
        let world = world.lock().expect("world lock");
        assert_eq!(world.changer_unit_attention, None);
        assert_eq!(world.loaded_barcode(BAY), Some(BARCODE));
        assert!(!world.slots[0].full);
    }

    #[test]
    fn door_open_sense_is_waited_out_and_the_move_retried_once() {
        let world = slotted_world(64 * 1024 * 1024);
        let (_temp, state_path) =
            chaos_state("remanence-chaos-door-wait", "door-wait", "seed-door-wait");
        let engine = arm_library_fault(
            &state_path,
            "door-wait",
            "LIB-08",
            "move_medium",
            json!({}),
            "transient",
        );
        let mut handle = open_handle(Arc::clone(&world), Some(engine));
        handle.set_changer_ready_wait(fast_wait(std::time::Duration::from_secs(10)));
        let audit = capture_move_audit(&mut handle);

        handle
            .move_medium(SLOT, BAY, &policy())
            .expect("the door closes before the retry");

        assert_eq!(
            strings(&audit),
            ["started", "finished 02/04/18", "started", "finished ok"]
        );
        assert_eq!(
            world.lock().expect("world lock").loaded_barcode(BAY),
            Some(BARCODE)
        );
    }

    #[test]
    fn non_transient_move_failures_fail_at_once_with_the_wait_enabled() {
        for (catalogue_id, expected) in [
            ("LIB-01", (0x05, 0x3b, 0x0e)),
            ("LIB-02", (0x05, 0x3b, 0x0d)),
            ("LIB-07", (0x04, 0x44, 0x00)),
        ] {
            let world = slotted_world(64 * 1024 * 1024);
            let scenario = format!("no-wait-{catalogue_id}");
            let (_temp, state_path) =
                chaos_state("remanence-chaos-no-wait", &scenario, "seed-no-wait");
            let engine = arm_library_fault(
                &state_path,
                &scenario,
                catalogue_id,
                "move_medium",
                json!({}),
                "library",
            );
            let mut handle = open_handle(Arc::clone(&world), Some(engine));
            handle.set_changer_ready_wait(fast_wait(std::time::Duration::from_secs(10)));
            let audit = capture_move_audit(&mut handle);
            let before = changer_opcodes(&world).len();

            let err = handle
                .move_medium(SLOT, BAY, &policy())
                .expect_err("non-transient sense fails");

            match (catalogue_id, err) {
                (
                    "LIB-01",
                    remanence_library::MoveError {
                        kind: remanence_library::MoveErrorKind::SourceEmpty { addr },
                        ..
                    },
                ) => assert_eq!(addr, SLOT),
                (
                    "LIB-02",
                    remanence_library::MoveError {
                        kind: remanence_library::MoveErrorKind::DestinationFull { addr },
                        ..
                    },
                ) => assert_eq!(addr, BAY),
                (
                    "LIB-07",
                    remanence_library::MoveError {
                        kind: remanence_library::MoveErrorKind::ScsiError(err),
                        ..
                    },
                ) => {
                    assert_eq!(scsi_error_tuple(&err), expected)
                }
                (_, other) => panic!("{catalogue_id}: unexpected {other:?}"),
            }
            let (key, asc, ascq) = expected;
            assert_eq!(
                strings(&audit),
                [
                    "started".to_string(),
                    format!("finished {key:02x}/{asc:02x}/{ascq:02x}")
                ]
            );
            assert_eq!(
                count(&changer_opcodes(&world)[before..], 0x00),
                0,
                "{catalogue_id} must not poll for readiness"
            );
            assert!(!handle.is_dirty());
        }
    }

    #[test]
    fn open_magazine_slots_are_unavailable_without_poisoning_inventory_or_other_moves() {
        let mut world = VirtualWorld::single_drive(LIB_SERIAL, BAY, DRIVE_SERIAL, SLOT, 2);
        world.put_tape_in_slot(OTHER_SLOT, BARCODE, VirtualTape::default());
        let world = Arc::new(Mutex::new(world));
        let mut handle = open_handle(Arc::clone(&world), None);
        handle.set_changer_ready_wait(fast_wait(std::time::Duration::from_secs(10)));
        world
            .lock()
            .expect("world lock")
            .remove_magazine([HOME_SLOT]);

        handle
            .refresh()
            .expect("refresh succeeds with a magazine out");
        assert!(!handle.is_dirty());
        let open = &handle.library().slots[0];
        assert!(!open.accessible && !open.full);
        assert_eq!(
            open.exception,
            Some(remanence_library::ElementException {
                asc: 0x3b,
                ascq: 0x12
            })
        );
        assert!(handle.library().slots[1].accessible);

        let before = changer_opcodes(&world).len();
        handle
            .move_medium(OTHER_SLOT, BAY, &policy())
            .expect("a move between available elements is unaffected");
        assert_eq!(count(&changer_opcodes(&world)[before..], 0x00), 0);
        assert_eq!(
            world.lock().expect("world lock").loaded_barcode(BAY),
            Some(BARCODE)
        );
    }

    /// A single-magazine changer: the whole unit answers 02/3B/12 while the
    /// magazine is out, so element status hides nothing and the MOVE fails.
    fn whole_unit_magazine_out(world: &SharedVirtualWorld, reinsert_after_polls: Option<u32>) {
        let mut world = world.lock().expect("world lock");
        world.remove_magazine([]);
        let magazine = world.removed_magazine.as_mut().expect("magazine out");
        magazine.not_ready_while_removed = true;
        magazine.reinsert_after_polls = reinsert_after_polls;
    }

    fn persistent_door_open(
        world: &SharedVirtualWorld,
        scenario: &str,
    ) -> (TempDir, LibraryHandle) {
        let (temp, state_path) = chaos_state("remanence-chaos-door", scenario, "seed-door");
        let engine = arm_library_fault(
            &state_path,
            scenario,
            "LIB-08",
            "move_medium",
            json!({}),
            "library",
        );
        (temp, open_handle(Arc::clone(world), Some(engine)))
    }

    fn move_error_tuple(err: MoveError) -> (u8, u8, u8) {
        match err {
            remanence_library::MoveError {
                kind: remanence_library::MoveErrorKind::ScsiError(err),
                ..
            } => scsi_error_tuple(&err),
            other => panic!("expected the original sense, got {other:?}"),
        }
    }

    #[test]
    fn source_swapped_and_seen_by_another_handle_during_the_wait_is_not_retried() {
        let world = slotted_world(64 * 1024 * 1024);
        let mut handle = open_handle(Arc::clone(&world), None);
        // A drive handle shares the changer inventory; its unload pre-check
        // refreshes that inventory mid-wait, so only the move's own pre-move
        // snapshot still remembers the original cartridge.
        let drive = Arc::new(Mutex::new(
            handle.open_drive(BAY, &policy()).expect("open drive"),
        ));
        let operator_world = Arc::clone(&world);
        let wait =
            fast_wait(std::time::Duration::from_secs(10)).with_observer(Arc::new(move |event| {
                if event.phase == remanence_library::ChangerWaitPhase::Waiting {
                    {
                        let mut world = operator_world.lock().expect("world lock");
                        world.tapes.insert("SWAP01".into(), VirtualTape::default());
                        world.slots[0].barcode = Some("SWAP01".into());
                    }
                    let _ = drive.lock().expect("drive lock").unload();
                }
            }));
        handle.set_changer_ready_wait(wait);
        let audit = capture_move_audit(&mut handle);
        whole_unit_magazine_out(&world, Some(2));

        let err = handle
            .move_medium(SLOT, BAY, &policy())
            .expect_err("a swapped source is never moved");

        match err {
            remanence_library::MoveError {
                kind:
                    remanence_library::MoveErrorKind::InventoryChanged {
                        addr,
                        expected,
                        found,
                    },
                ..
            } => {
                assert_eq!(addr, SLOT);
                assert!(expected.contains(BARCODE), "{expected}");
                assert!(found.contains("SWAP01"), "{found}");
            }
            other => panic!("expected InventoryChanged, got {other:?}"),
        }
        assert_eq!(
            strings(&audit),
            ["started", "finished 02/3b/12", "refused InventoryChanged"]
        );
        assert_eq!(count(&changer_opcodes(&world), 0xa5), 1);
        assert_eq!(world.lock().expect("world lock").loaded_barcode(BAY), None);
    }

    #[test]
    fn unlabelled_source_is_never_waited_for_or_retried() {
        let world = slotted_world(64 * 1024 * 1024);
        assert!(world
            .lock()
            .expect("world lock")
            .set_slot_full_without_voltag(SLOT));
        let mut handle = open_handle(Arc::clone(&world), None);
        let (wait, phases) = observed_wait(std::time::Duration::from_secs(10));
        handle.set_changer_ready_wait(wait);
        let audit = capture_move_audit(&mut handle);
        whole_unit_magazine_out(&world, Some(1));
        let before = changer_opcodes(&world).len();

        let err = handle
            .move_medium(SLOT, BAY, &policy())
            .expect_err("an unlabelled source fails as before");

        assert_eq!(move_error_tuple(err), (0x02, 0x3b, 0x12));
        assert_eq!(strings(&audit), ["started", "finished 02/3b/12"]);
        assert!(strings(&phases).is_empty());
        assert_eq!(count(&changer_opcodes(&world)[before..], 0x00), 0);
    }

    #[test]
    fn retries_run_out_and_the_last_sense_is_returned() {
        let world = slotted_world(64 * 1024 * 1024);
        let (_temp, mut handle) = persistent_door_open(&world, "door-retries");
        handle.set_changer_ready_wait(
            fast_wait(std::time::Duration::from_secs(10)).with_max_retries(2),
        );
        let audit = capture_move_audit(&mut handle);

        let err = handle
            .move_medium(SLOT, BAY, &policy())
            .expect_err("the door never closes for MOVE MEDIUM");

        assert_eq!(move_error_tuple(err), (0x02, 0x04, 0x18));
        assert_eq!(
            strings(&audit),
            [
                "started",
                "finished 02/04/18",
                "started",
                "finished 02/04/18",
                "started",
                "finished 02/04/18",
            ]
        );
        assert_eq!(world.lock().expect("world lock").loaded_barcode(BAY), None);
    }

    #[test]
    fn one_deadline_spans_every_retry() {
        let world = slotted_world(64 * 1024 * 1024);
        let (_temp, mut handle) = persistent_door_open(&world, "door-deadline");
        let (wait, phases) = observed_wait(std::time::Duration::from_millis(60));
        handle.set_changer_ready_wait(wait.with_max_retries(10_000));
        let audit = capture_move_audit(&mut handle);
        let started = std::time::Instant::now();

        let err = handle
            .move_medium(SLOT, BAY, &policy())
            .expect_err("the deadline ends the retries");

        let elapsed = started.elapsed();
        assert_eq!(move_error_tuple(err), (0x02, 0x04, 0x18));
        assert!(
            elapsed >= std::time::Duration::from_millis(60),
            "{elapsed:?}"
        );
        assert!(elapsed < std::time::Duration::from_secs(5), "{elapsed:?}");
        let audit = strings(&audit);
        let attempts = audit.iter().filter(|entry| *entry == "started").count();
        assert!((2..10_000).contains(&attempts), "{attempts}");
        let phases = strings(&phases);
        assert_eq!(
            phases.iter().filter(|p| p.starts_with("GaveUp ")).count(),
            1,
            "{phases:?}"
        );
        assert!(phases.iter().filter(|p| p.starts_with("Waiting ")).count() >= 2);
    }

    #[test]
    fn non_transient_poll_answer_ends_the_wait_at_once() {
        let world = slotted_world(64 * 1024 * 1024);
        let mut handle = open_handle(Arc::clone(&world), None);
        let operator_world = Arc::clone(&world);
        let phases: Captured = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&phases);
        handle.set_changer_ready_wait(fast_wait(std::time::Duration::from_secs(30)).with_observer(
            Arc::new(move |event| {
                sink.lock()
                    .expect("phase lock")
                    .push(format!("{:?}", event.phase));
                if event.phase == remanence_library::ChangerWaitPhase::Waiting {
                    // The next changer command answers a hardware error.
                    operator_world
                        .lock()
                        .expect("world lock")
                        .changer_unit_attention = Some((0x04, 0x44, 0x00));
                }
            }),
        ));
        whole_unit_magazine_out(&world, None);
        let before = changer_opcodes(&world).len();
        let started = std::time::Instant::now();

        let err = handle
            .move_medium(SLOT, BAY, &policy())
            .expect_err("a hardware error ends the wait");

        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(move_error_tuple(err), (0x02, 0x3b, 0x12));
        assert_eq!(strings(&phases), ["Waiting", "GaveUp"]);
        assert_eq!(count(&changer_opcodes(&world)[before..], 0x00), 1);
    }

    #[test]
    fn busy_polls_are_tolerated_a_few_times_then_end_the_wait() {
        for (busy, succeeds) in [(remanence_library::CHANGER_BUSY_POLLS, true), (5, false)] {
            let world = slotted_world(64 * 1024 * 1024);
            let scenario = format!("door-busy-{busy}");
            let (_temp, state_path) = chaos_state("remanence-chaos-busy", &scenario, "seed-busy");
            let engine = arm_library_fault(
                &state_path,
                &scenario,
                "LIB-08",
                "move_medium",
                json!({}),
                "transient",
            );
            let mut handle = open_handle(Arc::clone(&world), Some(engine));
            handle.set_changer_ready_wait(fast_wait(std::time::Duration::from_secs(10)));
            world.lock().expect("world lock").changer_busy_polls = busy;

            let result = handle.move_medium(SLOT, BAY, &policy());

            if succeeds {
                result.expect("busy polls within the tolerance");
                assert_eq!(
                    world.lock().expect("world lock").loaded_barcode(BAY),
                    Some(BARCODE)
                );
            } else {
                let err = result.expect_err("a changer that stays busy ends the wait");
                assert_eq!(move_error_tuple(err), (0x02, 0x04, 0x18));
                assert_eq!(world.lock().expect("world lock").loaded_barcode(BAY), None);
            }
        }
    }

    #[test]
    fn a_stop_signal_ends_or_prevents_the_wait() {
        use std::sync::atomic::{AtomicBool, Ordering};
        for preset in [true, false] {
            let world = slotted_world(64 * 1024 * 1024);
            let mut handle = open_handle(Arc::clone(&world), None);
            let stop = Arc::new(AtomicBool::new(preset));
            let trigger = Arc::clone(&stop);
            let phases: Captured = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&phases);
            handle.set_changer_ready_wait(
                fast_wait(std::time::Duration::from_secs(30))
                    .with_stop_signal("daemon shutdown", Arc::clone(&stop))
                    .with_observer(Arc::new(move |event| {
                        sink.lock()
                            .expect("phase lock")
                            .push(format!("{:?}", event.phase));
                        trigger.store(true, Ordering::SeqCst);
                    })),
            );
            whole_unit_magazine_out(&world, None);
            let before = changer_opcodes(&world).len();
            let started = std::time::Instant::now();

            let err = handle
                .move_medium(SLOT, BAY, &policy())
                .expect_err("a stopped wait fails as before");

            assert!(started.elapsed() < std::time::Duration::from_secs(5));
            assert_eq!(move_error_tuple(err), (0x02, 0x3b, 0x12));
            assert_eq!(count(&changer_opcodes(&world)[before..], 0x00), 0);
            let expected: &[&str] = if preset { &[] } else { &["Waiting", "GaveUp"] };
            assert_eq!(strings(&phases), expected, "preset={preset}");
        }
    }

    #[test]
    fn a_stop_during_the_pre_move_wait_sends_no_move() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let world = unloaded_drive_world();
        let mut handle = open_handle(Arc::clone(&world), None);
        let stop = Arc::new(AtomicBool::new(false));
        let trigger = Arc::clone(&stop);
        handle.set_changer_ready_wait(
            fast_wait(std::time::Duration::from_secs(30))
                .with_stop_signal("daemon shutdown", Arc::clone(&stop))
                .with_observer(Arc::new(move |event| {
                    if event.phase == remanence_library::ChangerWaitPhase::Waiting {
                        trigger.store(true, Ordering::SeqCst);
                    }
                })),
        );
        let audit = capture_move_audit(&mut handle);
        world
            .lock()
            .expect("world lock")
            .remove_magazine([HOME_SLOT, OTHER_SLOT]);
        let started = std::time::Instant::now();

        let err = handle
            .move_medium(BAY, HOME_SLOT, &policy())
            .expect_err("a stopped pre-move wait refuses");

        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert!(
            matches!(
                err,
                remanence_library::MoveError {
                    kind: remanence_library::MoveErrorKind::NotReady { .. },
                    ..
                }
            ),
            "{err:?}"
        );
        assert_eq!(strings(&audit), ["refused NotReady"]);
        assert_eq!(count(&changer_opcodes(&world), 0xa5), 0);
        assert_eq!(
            world.lock().expect("world lock").loaded_barcode(BAY),
            Some(BARCODE)
        );
        // A stop already set before the move spends no time; the MOVE goes
        // out exactly as without the wait.
        stop.store(true, Ordering::SeqCst);
        let err = handle
            .move_medium(BAY, HOME_SLOT, &policy())
            .expect_err("the move fails as without the wait");
        assert_eq!(move_error_tuple(err), (0x02, 0x3b, 0x12));
        assert_eq!(count(&changer_opcodes(&world), 0xa5), 1);
    }

    #[test]
    fn source_swapped_during_a_pre_move_wait_that_gives_up_sends_no_move() {
        let world = unloaded_drive_world();
        let mut handle = open_handle(Arc::clone(&world), None);
        let operator_world = Arc::clone(&world);
        handle.set_changer_ready_wait(fast_wait(std::time::Duration::from_secs(30)).with_observer(
            Arc::new(move |event| {
                if event.phase == remanence_library::ChangerWaitPhase::Waiting {
                    let mut world = operator_world.lock().expect("world lock");
                    // The operator swaps the drive's cartridge, and the next
                    // poll answers a hardware error, ending the wait.
                    world.tapes.insert("SWAP02".into(), VirtualTape::default());
                    world.drive_bays.insert(BAY, Some("SWAP02".into()));
                    world.changer_unit_attention = Some((0x04, 0x44, 0x00));
                }
            }),
        ));
        let audit = capture_move_audit(&mut handle);
        world
            .lock()
            .expect("world lock")
            .remove_magazine([HOME_SLOT, OTHER_SLOT]);

        let err = handle
            .move_medium(BAY, HOME_SLOT, &policy())
            .expect_err("a swapped source is never moved");

        match err {
            remanence_library::MoveError {
                kind: remanence_library::MoveErrorKind::InventoryChanged { addr, found, .. },
                ..
            } => {
                assert_eq!(addr, BAY);
                assert!(found.contains("SWAP02"), "{found}");
            }
            other => panic!("expected InventoryChanged, got {other:?}"),
        }
        assert_eq!(strings(&audit), ["refused InventoryChanged"]);
        assert_eq!(count(&changer_opcodes(&world), 0xa5), 0);
    }

    #[test]
    fn unit_attention_on_the_move_after_a_pre_move_wait_is_waited_out() {
        let world = unloaded_drive_world();
        let (_temp, state_path) = chaos_state(
            "remanence-chaos-prewait-ua",
            "prewait-ua",
            "seed-prewait-ua",
        );
        let engine = arm_library_fault(
            &state_path,
            "prewait-ua",
            "LIB-04",
            "move_medium",
            json!({}),
            "transient",
        );
        let mut handle = open_handle(Arc::clone(&world), Some(engine));
        let (wait, phases) = observed_wait(std::time::Duration::from_secs(10));
        handle.set_changer_ready_wait(wait);
        let audit = capture_move_audit(&mut handle);
        {
            let mut world = world.lock().expect("world lock");
            world.remove_magazine([HOME_SLOT, OTHER_SLOT]);
            let magazine = world.removed_magazine.as_mut().expect("magazine out");
            magazine.reinsert_after_polls = Some(2);
            magazine.unit_attention_on_insert = false;
        }

        handle
            .move_medium(BAY, HOME_SLOT, &policy())
            .expect("the unit attention on the first MOVE is a retry-path answer");

        assert_eq!(
            strings(&audit),
            ["started", "finished 06/29/02", "started", "finished ok"]
        );
        // Pre-move wait plus one retry wait.
        let waits = strings(&phases)
            .iter()
            .filter(|phase| phase.starts_with("Waiting "))
            .count();
        assert_eq!(waits, 2);
        assert_eq!(
            world.lock().expect("world lock").slots[0]
                .barcode
                .as_deref(),
            Some(BARCODE)
        );
    }

    #[test]
    fn the_pre_move_wait_counts_against_the_retry_bound() {
        let world = unloaded_drive_world();
        let (_temp, state_path) = chaos_state(
            "remanence-chaos-prewait-bound",
            "prewait-bound",
            "seed-prewait-bound",
        );
        let engine = arm_library_fault(
            &state_path,
            "prewait-bound",
            "LIB-04",
            "move_medium",
            json!({}),
            "transient",
        );
        let mut handle = open_handle(Arc::clone(&world), Some(engine));
        handle.set_changer_ready_wait(
            fast_wait(std::time::Duration::from_secs(10)).with_max_retries(1),
        );
        let audit = capture_move_audit(&mut handle);
        {
            let mut world = world.lock().expect("world lock");
            world.remove_magazine([HOME_SLOT, OTHER_SLOT]);
            let magazine = world.removed_magazine.as_mut().expect("magazine out");
            magazine.reinsert_after_polls = Some(1);
            magazine.unit_attention_on_insert = false;
        }

        let err = handle
            .move_medium(BAY, HOME_SLOT, &policy())
            .expect_err("the one permitted wait was spent before the move");

        assert_eq!(move_error_tuple(err), (0x06, 0x29, 0x02));
        assert_eq!(strings(&audit), ["started", "finished 06/29/02"]);
    }
}

/// Test-only authority for synthetic transport fixtures that own all media bytes.
#[cfg(test)]
struct FixtureAppendProof([u8; 16], u32, u64, u64);
// SAFETY: fixture callers exclusively own synthetic transports and their entire
// contents. This capability is never compiled into production code.
#[cfg(test)]
unsafe impl remanence_library::AppendBoundaryProof for FixtureAppendProof {
    fn into_boundary(self) -> ([u8; 16], u32, u64, u64) {
        (self.0, self.1, self.2, self.3)
    }
}

/// Raw-CDB witnesses for the measured power-loss model and its Generic control.
#[cfg(all(test, target_os = "linux"))]
mod measured_profile_tests {
    use super::*;

    const BAY: u16 = 0x100;
    const TAPE: &str = "MEASURED";

    fn drive(profile: DriveProfile) -> (SharedVirtualWorld, ModelTransport) {
        let mut world = VirtualWorld::single_drive("LIB", BAY, "DRIVE", 0x400, 0);
        world.put_tape_in_drive(BAY, TAPE, None, VirtualTape::empty(1024, 4));
        world.drive_states.get_mut(&BAY).unwrap().profile = profile;
        let world = Arc::new(Mutex::new(world));
        let mut model = ModelTransport::new(world.clone(), DeviceRole::Drive { bay: BAY });
        model.set_timeout_for(TimeoutClass::Space);
        (world, model)
    }

    fn none(model: &mut ModelTransport, cdb: &[u8]) -> Result<(), ScsiError> {
        model.execute_none(cdb)
    }

    /// A scripted LOAD notice preserves the seated cartridge and mechanical state.
    #[test]
    fn load_ua_script_rejects_once_without_loading() {
        let (world, mut model) = drive(DriveProfile::default());
        {
            let mut world = world.lock().unwrap();
            let state = world.drive_states.get_mut(&BAY).unwrap();
            state.load_senses = [(6, 0x28, 0)].into();
            state.initializing_command_required = true;
            state.no_medium_until_loads = 1;
            state.op_count = 7;
            state.dirty_alert_reported = true;
            state.cleaning_cycle_ops_remaining = Some(5);
        }
        model.position = 3;
        let cdb = [0x1b, 0, 0, 0, 1, 0];
        let error = none(&mut model, &cdb).unwrap_err();
        assert_sense(error, (6, 0x28, 0), None, 0);
        assert_eq!(model.position, 3);
        {
            let world = world.lock().unwrap();
            let state = &world.drive_states[&BAY];
            assert!(state.initializing_command_required);
            assert_eq!(state.no_medium_until_loads, 1);
            assert_eq!(state.op_count, 7);
            assert!(state.dirty_alert_reported);
            assert_eq!(state.cleaning_cycle_ops_remaining, Some(5));
            assert!(state.load_senses.is_empty());
            assert_eq!(world.loaded_barcode(BAY), Some(TAPE));
            assert_eq!(world.drive_source_slots[&BAY], None);
        }
        none(&mut model, &cdb).expect("second LOAD executes");
        let world = world.lock().unwrap();
        assert_eq!(
            world
                .command_log
                .iter()
                .filter(|c| c.opcode == 0x1b)
                .count(),
            2
        );
        assert!(!world.drive_states[&BAY].initializing_command_required);
        assert_eq!(world.drive_states[&BAY].no_medium_until_loads, 0);
        assert_eq!(world.loaded_barcode(BAY), Some(TAPE));
        assert_eq!(model.position, 0);
    }

    fn write(model: &mut ModelTransport, bytes: &[u8]) -> Result<TransferOutcome, ScsiError> {
        model.execute_out(&[0x0a, 0, 0, 0, bytes.len() as u8, 0], bytes)
    }

    fn locate(model: &mut ModelTransport, position: u32) {
        let mut cdb = [0x2b, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        cdb[3..7].copy_from_slice(&position.to_be_bytes());
        none(model, &cdb).unwrap();
    }

    fn read(model: &mut ModelTransport, fixed: bool, count: u8) -> ScsiError {
        let mut buf = [0xa5; 64];
        let err = model
            .execute_in(&[0x08, u8::from(fixed), 0, 0, count, 0], &mut buf)
            .unwrap_err();
        assert_eq!(
            buf, [0xa5; 64],
            "failed first-record READ transfers no bytes"
        );
        err
    }

    fn assert_sense(err: ScsiError, triple: (u8, u8, u8), info: Option<u32>, bytes: u32) {
        let ScsiError::CheckCondition {
            sense,
            bytes_transferred,
        } = err
        else {
            panic!("expected raw sense, got {err:?}");
        };
        assert_eq!(sense[0], if info.is_some() { 0xf0 } else { 0x70 });
        assert_eq!((sense[2], sense[12], sense[13]), triple);
        assert_eq!(&sense[3..7], &info.unwrap_or(0).to_be_bytes());
        assert_eq!(bytes_transferred, bytes);
    }

    fn assert_expiry(err: ScsiError) {
        let ScsiError::TransportError {
            status,
            host_status,
            driver_status,
            info,
            sense,
        } = err
        else {
            panic!("expected simulated expiry, got {err:?}");
        };
        assert_eq!((status, host_status, driver_status, info), (0, 0x03, 0, 1));
        assert!(sense.is_empty());
    }

    fn position(model: &mut ModelTransport) -> [u8; 32] {
        let mut bytes = [0; 32];
        model
            .execute_in(&[0x34, 6, 0, 0, 0, 0, 0, 0, 32, 0], &mut bytes)
            .unwrap();
        bytes
    }

    fn assert_false_bop(model: &mut ModelTransport, actual: u64) {
        let bytes = position(model);
        assert_eq!(bytes[0], 0x80);
        assert_eq!(&bytes[8..24], &[0; 16]);
        assert_eq!(model.position, actual);
    }

    fn lost_tape(world: &SharedVirtualWorld) {
        let mut world = world.lock().unwrap();
        let tape = world.tapes.get_mut(TAPE).unwrap();
        tape.records = vec![
            Record::Block(vec![1; 4]),
            Record::Filemark,
            Record::Block(vec![2; 4]),
            Record::Filemark,
            Record::Block(vec![3; 4]),
        ];
        tape.durable_frontier = 0;
        recompute_written_bytes(tape);
        world.power_cut_during_write(BAY, 5).unwrap();
    }

    #[test]
    fn defaults_and_measured_reset_leave_first_tur_good_and_position_unknown() {
        assert_eq!(VirtualDriveState::default().profile, DriveProfile::Generic);
        assert_eq!(
            MeasuredTimings::default(),
            MeasuredTimings {
                read_at_short_erased_end_ms: 923_000,
                read_at_lost_mark_ms: 368_000,
                space_eod_missing_mark_ms: 310_000,
                space_filemarks_missing_mark_ms: 956_000,
            }
        );
        assert_eq!(VirtualTape::default().short_erased_end, None);
        let (world, mut model) = drive(DriveProfile::MeasuredHpLto6);
        lost_tape(&world);
        none(&mut model, &[0, 0, 0, 0, 0, 0]).unwrap();
        assert_eq!(position(&mut model)[0], 0x0c);
        assert_sense(read(&mut model, false, 12), (3, 0x15, 2), None, 0);
        locate(&mut model, 5);
        assert_sense(read(&mut model, false, 12), (3, 0x11, 0), Some(12), 0);
        assert_eq!(model.position, 5);
        assert!(!world.lock().unwrap().drive_states[&BAY].position_unknown);
        assert_sense(read(&mut model, true, 2), (3, 0x11, 0), Some(2), 0);
    }

    #[test]
    fn measured_fixed_read_keeps_transferred_bytes_motion_and_information() {
        let (world, mut model) = drive(DriveProfile::MeasuredHpLto6);
        lost_tape(&world);
        locate(&mut model, 4);
        let mut bytes = [0; 12];
        let err = model
            .execute_in(&[0x08, 1, 0, 0, 3, 0], &mut bytes)
            .unwrap_err();
        assert_sense(err, (3, 0x11, 0), None, 4);
        assert_eq!(&bytes[..4], &[3; 4]);
        assert_eq!(&bytes[4..], &[0; 8]);
        assert_eq!(model.position, 5);
        assert!(!world.lock().unwrap().drive_states[&BAY].position_unknown);
    }

    #[test]
    fn measured_short_erased_end_expiry_and_in_limit() {
        let (world, mut model) = drive(DriveProfile::MeasuredHpLto6);
        {
            let mut world = world.lock().unwrap();
            let tape = world.tapes.get_mut(TAPE).unwrap();
            tape.records = vec![Record::Block(vec![1; 4]), Record::Filemark];
            tape.short_erased_end = Some(2);
            tape.durable_frontier = 0;
        }
        // READ preparation flushes even when the response expires.
        model.position = 2;
        model.set_timeout_for(TimeoutClass::TapeStatus);
        assert_expiry(read(&mut model, false, 12));
        assert_eq!(model.position, 2);
        {
            let world = world.lock().unwrap();
            assert_eq!(world.tapes[TAPE].durable_frontier, 2);
            let state = &world.drive_states[&BAY];
            assert!(
                !state.reset_unit_attention
                    && !state.position_unknown
                    && !state.missing_mark_false_bop
            );
        }
        world
            .lock()
            .unwrap()
            .drive_states
            .get_mut(&BAY)
            .unwrap()
            .measured_timings
            .read_at_short_erased_end_ms = 60_000;
        model.set_timeout_for(TimeoutClass::TapeIo);
        for _ in 0..2 {
            assert_sense(read(&mut model, false, 12), (3, 0x14, 0), Some(12), 0);
            assert_eq!(model.position, 2);
        }
        assert_sense(read(&mut model, true, 3), (3, 0x14, 0), Some(3), 0);
        assert_eq!(position(&mut model)[0], 0);
        none(&mut model, &[0x11, 3, 0, 0, 0, 0]).unwrap();
        assert_eq!(model.position, 2);
    }

    /// A partial fixed READ reaches ordinary EOD without the first-record delay.
    #[test]
    fn measured_fixed_read_reaching_short_erased_end_keeps_partial_eod() {
        let (world, mut model) = drive(DriveProfile::MeasuredHpLto6);
        {
            let mut world = world.lock().unwrap();
            let tape = world.tapes.get_mut(TAPE).unwrap();
            tape.records = vec![Record::Block(vec![1; 4]), Record::Block(vec![2; 4])];
            tape.short_erased_end = Some(2);
        }
        locate(&mut model, 1);
        model.set_timeout_for(TimeoutClass::TapeIo);
        assert_eq!(
            world.lock().unwrap().drive_states[&BAY].measured_timings,
            MeasuredTimings::default()
        );
        let mut bytes = [0xa5; 8];
        let err = model
            .execute_in(&[0x08, 1, 0, 0, 2, 0], &mut bytes)
            .unwrap_err();
        assert_sense(err, (8, 0, 5), Some(1), 4);
        assert_eq!(bytes, [2, 2, 2, 2, 0xa5, 0xa5, 0xa5, 0xa5]);
        assert_eq!(model.position, 2);
        let world = world.lock().unwrap();
        assert!(!world.drive_states[&BAY].position_unknown);
        assert_eq!(world.tapes[TAPE].short_erased_end, Some(2));
    }

    #[test]
    fn measured_space_eod_sense_expiry_and_false_bop_lifetime() {
        for (class, expires) in [
            (TimeoutClass::Space, false),
            (TimeoutClass::TapeStatus, true),
        ] {
            let (world, mut model) = drive(DriveProfile::MeasuredHpLto6);
            lost_tape(&world);
            locate(&mut model, 3);
            world
                .lock()
                .unwrap()
                .tapes
                .get_mut(TAPE)
                .unwrap()
                .durable_frontier = 0;
            model.set_timeout_for(class);
            let err = none(&mut model, &[0x11, 3, 0, 0, 0, 0]).unwrap_err();
            if expires {
                assert_expiry(err);
                assert_eq!(position(&mut model)[0], 0x0c);
            } else {
                assert_sense(err, (3, 0x14, 0), None, 0);
                assert_false_bop(&mut model, 3);
                assert_sense(read(&mut model, false, 1), (3, 0x15, 2), None, 0);
                world
                    .lock()
                    .unwrap()
                    .drive_states
                    .get_mut(&BAY)
                    .unwrap()
                    .next_read_position_sense = Some((5, 0x24, 0));
                let mut buf = [0; 32];
                assert_sense(
                    model
                        .execute_in(&[0x34, 6, 0, 0, 0, 0, 0, 0, 32, 0], &mut buf)
                        .unwrap_err(),
                    (5, 0x24, 0),
                    None,
                    0,
                );
                assert_false_bop(&mut model, 3);
                none(&mut model, &[0x1b, 0, 0, 0, 0, 0]).unwrap();
                assert!(world.lock().unwrap().drive_states[&BAY].missing_mark_false_bop);
                assert_false_bop(&mut model, 0);
                none(&mut model, &[0x1b, 0, 0, 0, 1, 0]).unwrap();
                assert!(world.lock().unwrap().drive_states[&BAY].missing_mark_false_bop);
                assert_false_bop(&mut model, 0);
            }
            {
                let world = world.lock().unwrap();
                assert_eq!(world.tapes[TAPE].durable_frontier, 5);
                assert!(!world.drive_states[&BAY].reset_unit_attention);
            }
            locate(&mut model, 3);
            assert!(!world.lock().unwrap().drive_states[&BAY].missing_mark_false_bop);
            let bytes = position(&mut model);
            assert_eq!(bytes[0], 0);
            assert_eq!(u64::from_be_bytes(bytes[8..16].try_into().unwrap()), 3);
            assert_eq!(u64::from_be_bytes(bytes[16..24].try_into().unwrap()), 1);
            model.set_timeout_for(TimeoutClass::Space);
            assert_sense(
                none(&mut model, &[0x11, 3, 0, 0, 0, 0]).unwrap_err(),
                (3, 0x14, 0),
                None,
                0,
            );
            assert!(world.lock().unwrap().drive_states[&BAY].missing_mark_false_bop);
            none(&mut model, &[1, 0, 0, 0, 0, 0]).unwrap();
            assert!(!world.lock().unwrap().drive_states[&BAY].missing_mark_false_bop);
        }
    }

    #[test]
    fn measured_space_filemarks_count_information_motion_and_expiry() {
        for (count, class, expires) in [
            (1u64, TimeoutClass::Space, false),
            (3, TimeoutClass::Space, false),
            (u64::MAX >> 1, TimeoutClass::Space, false),
            (3, TimeoutClass::TapeStatus, true),
        ] {
            let (world, mut model) = drive(DriveProfile::MeasuredHpLto6);
            lost_tape(&world);
            locate(&mut model, if count == 1 { 4 } else { 0 });
            world
                .lock()
                .unwrap()
                .tapes
                .get_mut(TAPE)
                .unwrap()
                .durable_frontier = 0;
            model.set_timeout_for(class);
            let mut cdb = [0; 16];
            cdb[0] = 0x91;
            cdb[1] = 1;
            cdb[4..12].copy_from_slice(&count.to_be_bytes());
            let err = none(&mut model, &cdb).unwrap_err();
            if expires {
                assert_expiry(err);
                assert_eq!(position(&mut model)[0], 0x0c);
            } else {
                assert_sense(
                    err,
                    (3, 0x14, 0),
                    (count > 1).then_some(count.min(u64::from(u32::MAX)) as u32),
                    0,
                );
                assert_false_bop(&mut model, 4);
            }
            assert_eq!(
                model.position, 4,
                "motion over both real marks survives failure"
            );
            let world = world.lock().unwrap();
            assert_eq!(world.tapes[TAPE].durable_frontier, 5);
            assert!(world.drive_states[&BAY].position_unknown);
            assert!(!world.drive_states[&BAY].reset_unit_attention);
        }
    }

    #[test]
    fn measured_overrides_keep_precedence() {
        let (world, mut model) = drive(DriveProfile::MeasuredHpLto6);
        lost_tape(&world);
        locate(&mut model, 5);
        world
            .lock()
            .unwrap()
            .drive_states
            .get_mut(&BAY)
            .unwrap()
            .read_sense_at = Some((5, (5, 0x20, 0)));
        assert_sense(read(&mut model, false, 12), (5, 0x20, 0), None, 0);
        assert_sense(read(&mut model, false, 12), (3, 0x11, 0), Some(12), 0);
        locate(&mut model, 0);
        world
            .lock()
            .unwrap()
            .drive_states
            .get_mut(&BAY)
            .unwrap()
            .space_sense_at = Some((5, (5, 0x24, 0)));
        assert_sense(
            none(&mut model, &[0x11, 1, 0, 0, 3, 0]).unwrap_err(),
            (5, 0x24, 0),
            None,
            0,
        );
        assert_eq!(model.position, 4);
        assert!(!world.lock().unwrap().drive_states[&BAY].missing_mark_false_bop);
        world
            .lock()
            .unwrap()
            .drive_states
            .get_mut(&BAY)
            .unwrap()
            .normal_eod_spaces = 1;
        none(&mut model, &[0x11, 3, 0, 0, 0, 0]).unwrap();
        assert_eq!(model.position, 5);
        assert_sense(
            none(&mut model, &[0x11, 3, 0, 0, 0, 0]).unwrap_err(),
            (3, 0x14, 0),
            None,
            0,
        );
    }

    #[test]
    fn measured_erase_read_write_and_power_cut_marker_lifetime() {
        let (world, mut model) = drive(DriveProfile::MeasuredHpLto6);
        lost_tape(&world);
        locate(&mut model, 3);
        world
            .lock()
            .unwrap()
            .tapes
            .get_mut(TAPE)
            .unwrap()
            .durable_frontier = 0;
        none(&mut model, &[0x19, 0, 0, 0, 0, 0]).unwrap();
        {
            let world = world.lock().unwrap();
            let tape = &world.tapes[TAPE];
            assert_eq!(tape.records.len(), 3);
            assert_eq!(tape.durable_frontier, 3);
            assert_eq!(tape.written_bytes, 8);
            assert_eq!(tape.missing_eod_sense, None);
            assert_eq!(tape.short_erased_end, Some(3));
        }
        world
            .lock()
            .unwrap()
            .drive_states
            .get_mut(&BAY)
            .unwrap()
            .measured_timings
            .read_at_short_erased_end_ms = 60_000;
        assert_sense(read(&mut model, false, 12), (3, 0x14, 0), Some(12), 0);
        world.lock().unwrap().power_cut(BAY, 3).unwrap();
        assert_eq!(world.lock().unwrap().tapes[TAPE].short_erased_end, Some(3));
        none(&mut model, &[0, 0, 0, 0, 0, 0]).unwrap();
        locate(&mut model, 3);
        assert_sense(read(&mut model, false, 12), (3, 0x14, 0), Some(12), 0);
        write(&mut model, &[4; 4]).unwrap();
        assert_eq!(world.lock().unwrap().tapes[TAPE].short_erased_end, None);
        locate(&mut model, 3);
        none(&mut model, &[0x19, 0, 0, 0, 0, 0]).unwrap();
        world
            .lock()
            .unwrap()
            .power_cut_during_write(BAY, 3)
            .unwrap();
        assert_eq!(world.lock().unwrap().tapes[TAPE].short_erased_end, None);
        locate(&mut model, 3);
        assert_sense(read(&mut model, false, 12), (3, 0x11, 0), Some(12), 0);
    }

    #[test]
    fn measured_rejected_erases_do_not_flush_or_change_records() {
        // Validation order: LONG, unknown, readiness, write protection, range.
        for refusal in 0..7 {
            let (world, mut model) = drive(DriveProfile::MeasuredHpLto6);
            lost_tape(&world);
            locate(&mut model, 3);
            {
                let mut world = world.lock().unwrap();
                world.tapes.get_mut(TAPE).unwrap().durable_frontier = 0;
                let state = world.drive_states.get_mut(&BAY).unwrap();
                match refusal {
                    0 => {
                        state.position_unknown = true;
                        state.initializing_command_required = true;
                    }
                    1 => {
                        state.position_unknown = true;
                        state.initializing_command_required = true;
                    }
                    2 => state.initializing_command_required = true,
                    3 => state.no_medium_until_loads = 1,
                    4 => world.tapes.get_mut(TAPE).unwrap().write_protected = true,
                    5 => model.position = 6,
                    6 => state.reset_unit_attention = true,
                    _ => unreachable!(),
                }
            }
            let before = world.lock().unwrap().tapes[TAPE].clone();
            let err = none(&mut model, &[0x19, u8::from(refusal == 0), 0, 0, 0, 0]).unwrap_err();
            match refusal {
                0 | 5 => assert_sense(err, (5, 0x24, 0), None, 0),
                1 => assert_sense(err, (3, 0x15, 2), None, 0),
                2 => assert_sense(err, (2, 4, 2), None, 0),
                3 => assert_sense(err, (2, 0x3a, 0), None, 0),
                4 => assert!(matches!(err, ScsiError::InvalidInput(_))),
                6 => assert_sense(err, (6, 0x29, 0), None, 0),
                _ => unreachable!(),
            }
            let world = world.lock().unwrap();
            let after = &world.tapes[TAPE];
            assert_eq!(after.records, before.records);
            assert_eq!(after.durable_frontier, 0);
            assert_eq!(after.written_bytes, before.written_bytes);
            assert_eq!(after.missing_eod_sense, before.missing_eod_sense);
            assert_eq!(after.short_erased_end, before.short_erased_end);
        }
        let (world, mut model) = drive(DriveProfile::MeasuredHpLto6);
        world.lock().unwrap().tapes.remove(TAPE);
        assert_sense(
            none(&mut model, &[0x19, 0, 0, 0, 0, 0]).unwrap_err(),
            (2, 0x3a, 0),
            None,
            0,
        );
        world.lock().unwrap().drive_bays.insert(BAY, None);
        assert_sense(
            none(&mut model, &[0x19, 0, 0, 0, 0, 0]).unwrap_err(),
            (2, 0x3a, 0),
            None,
            0,
        );
    }

    /// Malformed ERASE requests must not flush or alter even a repair marker.
    #[test]
    fn measured_short_erase_cdb_leaves_media_unchanged() {
        let (world, mut model) = drive(DriveProfile::MeasuredHpLto6);
        {
            let mut world = world.lock().unwrap();
            let tape = world.tapes.get_mut(TAPE).unwrap();
            tape.records = vec![
                Record::Block(vec![1; 4]),
                Record::Filemark,
                Record::Block(vec![2; 4]),
            ];
            tape.durable_frontier = 0;
            tape.short_erased_end = Some(3);
            recompute_written_bytes(tape);
        }
        model.position = 1;
        for cdb in [&[0x19][..], &[0x19, 0, 0, 0, 0][..]] {
            let before = world.lock().unwrap().tapes[TAPE].clone();
            let error = none(&mut model, cdb).unwrap_err();
            let ScsiError::InvalidInput(message) = error else {
                panic!("expected malformed ERASE refusal, got {error:?}");
            };
            assert_eq!(message.as_bytes(), b"short ERASE(6) CDB");
            let world = world.lock().unwrap();
            let after = &world.tapes[TAPE];
            assert_eq!(after.records, before.records);
            assert_eq!(after.durable_frontier, before.durable_frontier);
            assert_eq!(after.short_erased_end, before.short_erased_end);
            assert_eq!(after.written_bytes, before.written_bytes);
            assert_eq!(after.missing_eod_sense, before.missing_eod_sense);
            assert_eq!(model.position, 1);
        }
    }

    #[test]
    fn measured_only_record_changing_writes_clear_the_marker_even_on_eom() {
        for filemarks in [false, true] {
            let (world, mut model) = drive(DriveProfile::MeasuredHpLto6);
            world
                .lock()
                .unwrap()
                .tapes
                .get_mut(TAPE)
                .unwrap()
                .short_erased_end = Some(0);
            write(&mut model, &[]).unwrap();
            none(&mut model, &[0x10, 1, 0, 0, 0, 0]).unwrap();
            assert_eq!(world.lock().unwrap().tapes[TAPE].short_erased_end, Some(0));
            if filemarks {
                none(&mut model, &[0x10, 1, 0, 0, 1, 0]).unwrap();
            } else {
                world
                    .lock()
                    .unwrap()
                    .tapes
                    .get_mut(TAPE)
                    .unwrap()
                    .write_protected = true;
                assert!(write(&mut model, &[1; 4]).is_err());
                assert_eq!(world.lock().unwrap().tapes[TAPE].short_erased_end, Some(0));
                world
                    .lock()
                    .unwrap()
                    .tapes
                    .get_mut(TAPE)
                    .unwrap()
                    .write_protected = false;
                world
                    .lock()
                    .unwrap()
                    .tapes
                    .get_mut(TAPE)
                    .unwrap()
                    .capacity_bytes = 0;
                let err = write(&mut model, &[1; 4]).unwrap_err();
                let ScsiError::CheckCondition {
                    sense,
                    bytes_transferred,
                } = err
                else {
                    panic!("{err:?}")
                };
                assert_eq!(
                    (sense[0], sense[2], sense[12], sense[13], bytes_transferred),
                    (0xf0, 0x40, 0, 0, 4)
                );
                assert_eq!(&sense[3..7], &[0; 4]);
            }
            assert_eq!(world.lock().unwrap().tapes[TAPE].short_erased_end, None);
        }
    }

    #[test]
    fn measured_overwrite_and_shorter_retention_clear_the_marker() {
        for filemarks in [false, true] {
            let (world, mut model) = drive(DriveProfile::MeasuredHpLto6);
            lost_tape(&world);
            locate(&mut model, 3);
            none(&mut model, &[0x19, 0, 0, 0, 0, 0]).unwrap();
            locate(&mut model, 2);
            if filemarks {
                none(&mut model, &[0x10, 1, 0, 0, 1, 0]).unwrap();
            } else {
                write(&mut model, &[4; 4]).unwrap();
            }
            assert_eq!(world.lock().unwrap().tapes[TAPE].short_erased_end, None);
        }
        let (world, mut model) = drive(DriveProfile::MeasuredHpLto6);
        lost_tape(&world);
        locate(&mut model, 3);
        none(&mut model, &[0x19, 0, 0, 0, 0, 0]).unwrap();
        let mut world = world.lock().unwrap();
        world.tapes.get_mut(TAPE).unwrap().durable_frontier = 0;
        world.power_cut(BAY, 2).unwrap();
        assert_eq!(world.tapes[TAPE].short_erased_end, None);
    }

    #[test]
    fn generic_control_keeps_reset_lost_mark_erase_and_untimed_answers() {
        let (world, mut model) = drive(DriveProfile::Generic);
        lost_tape(&world);
        assert_sense(
            none(&mut model, &[0, 0, 0, 0, 0, 0]).unwrap_err(),
            (6, 0x29, 0),
            None,
            0,
        );
        none(&mut model, &[0, 0, 0, 0, 0, 0]).unwrap();
        locate(&mut model, 5);
        assert_sense(read(&mut model, false, 12), (3, 0x14, 0), None, 0);
        assert!(world.lock().unwrap().drive_states[&BAY].position_unknown);
        locate(&mut model, 4);
        let mut bytes = [0; 12];
        let err = model
            .execute_in(&[0x08, 1, 0, 0, 3, 0], &mut bytes)
            .unwrap_err();
        assert_sense(err, (3, 0x14, 0), None, 4);
        assert_eq!(&bytes[..4], &[3; 4]);
        assert_eq!(model.position, 5);
        assert!(!world.lock().unwrap().drive_states[&BAY].position_unknown);
        locate(&mut model, 0);
        model.set_timeout_for(TimeoutClass::Positioning);
        assert_sense(
            none(&mut model, &[0x11, 3, 0, 0, 0, 0]).unwrap_err(),
            (3, 0x14, 0),
            None,
            0,
        );
        assert_eq!(position(&mut model)[0], 0x0c);
        locate(&mut model, 0);
        assert_sense(
            none(&mut model, &[0x11, 1, 0, 0, 3, 0]).unwrap_err(),
            (3, 0x14, 0),
            None,
            0,
        );
        assert_eq!(model.position, 4);
        locate(&mut model, 5);
        world
            .lock()
            .unwrap()
            .tapes
            .get_mut(TAPE)
            .unwrap()
            .durable_frontier = 0;
        assert!(matches!(
            none(&mut model, &[0x19, 0, 0, 0, 0, 0]),
            Err(ScsiError::InvalidInput(_))
        ));
        {
            let mut world = world.lock().unwrap();
            let tape = world.tapes.get_mut(TAPE).unwrap();
            assert_eq!(tape.records.len(), 5);
            assert_eq!(tape.durable_frontier, 0);
            tape.missing_eod_sense = None;
            tape.short_erased_end = Some(5);
        }
        model.set_timeout_for(TimeoutClass::TapeIo);
        assert_sense(read(&mut model, false, 12), (8, 0, 5), Some(12), 0);
        none(&mut model, &[0x11, 3, 0, 0, 0, 0]).unwrap();
        assert_eq!(model.position, 5);
        write(&mut model, &[1; 4]).unwrap();
    }
    /// Mirror missing_eod_model's standalone opening with this fixture's serial.
    fn open_handle(world: &SharedVirtualWorld) -> remanence_library::DriveHandle {
        remanence_library::DriveHandle::open_standalone_with_transport(
            std::path::Path::new("/virtual/measured-profile"),
            Box::new(ModelTransport::new(
                world.clone(),
                DeviceRole::Drive { bay: BAY },
            )),
            &remanence_library::StaticAllowlist::new(["DRIVE"]),
        )
        .unwrap()
    }

    fn read_requested(
        model: &mut ModelTransport,
        fixed: bool,
        count: u32,
        bytes: &mut [u8],
    ) -> Result<TransferOutcome, ScsiError> {
        let count = count.to_be_bytes();
        model.execute_in(
            &[8, u8::from(fixed), count[1], count[2], count[3], 0],
            bytes,
        )
    }

    /// W18: the partial failed block leaves relative I/O without a known position.
    #[test]
    fn torn_partial_read_residual_expiry_and_position_gate() {
        let (world, mut model) = drive(DriveProfile::MeasuredHpLto6);
        lost_tape(&world);
        world
            .lock()
            .unwrap()
            .tapes
            .get_mut(TAPE)
            .unwrap()
            .torn_read_bytes = Some(91_484);
        let mut bytes = vec![0xa5; 262_144];
        for _ in 0..2 {
            bytes.fill(0xa5);
            locate(&mut model, 5);
            let err = read_requested(&mut model, false, 262_144, &mut bytes).unwrap_err();
            assert_sense(err, (3, 0x11, 0), Some(170_660), 91_484);
            assert!(bytes[..91_484].iter().all(|&b| b == 0));
            assert!(bytes[91_484..].iter().all(|&b| b == 0xa5));
            assert_eq!(model.position, 5);
            assert_eq!(position(&mut model)[0], 0x0c);
            assert_sense(read(&mut model, false, 12), (3, 0x15, 2), None, 0);
            assert_sense(
                write(&mut model, &[1; 4]).unwrap_err(),
                (3, 0x15, 2),
                None,
                0,
            );
            assert_sense(
                none(&mut model, &[0x11, 1, 0, 0, 1, 0]).unwrap_err(),
                (3, 0x15, 2),
                None,
                0,
            );
        }
        locate(&mut model, 5);
        model.set_timeout_for(TimeoutClass::TapeStatus);
        assert_expiry(read_requested(&mut model, false, 262_144, &mut bytes).unwrap_err());
        assert!(world.lock().unwrap().drive_states[&BAY].position_unknown);
        none(&mut model, &[1, 0, 0, 0, 0, 0]).unwrap();
        assert!(!world.lock().unwrap().drive_states[&BAY].position_unknown);
    }

    /// None, fixed READ, equal/oversize partial counts, and Generic retain old answers.
    #[test]
    fn torn_partial_read_is_strictly_opt_in() {
        for (profile, partial, fixed, expected, info) in [
            (
                DriveProfile::MeasuredHpLto6,
                None,
                false,
                (3, 0x11, 0),
                Some(12),
            ),
            (
                DriveProfile::MeasuredHpLto6,
                Some(1),
                true,
                (3, 0x11, 0),
                Some(2),
            ),
            (
                DriveProfile::MeasuredHpLto6,
                Some(12),
                false,
                (3, 0x11, 0),
                Some(12),
            ),
            (
                DriveProfile::MeasuredHpLto6,
                Some(13),
                false,
                (3, 0x11, 0),
                Some(12),
            ),
            (
                DriveProfile::Generic,
                Some(91_484),
                false,
                (3, 0x14, 0),
                None,
            ),
            (DriveProfile::Generic, None, false, (3, 0x14, 0), None),
        ] {
            let (world, mut model) = drive(profile);
            lost_tape(&world);
            if profile == DriveProfile::Generic {
                assert_sense(
                    none(&mut model, &[0; 6]).unwrap_err(),
                    (6, 0x29, 0),
                    None,
                    0,
                );
            }
            world
                .lock()
                .unwrap()
                .tapes
                .get_mut(TAPE)
                .unwrap()
                .torn_read_bytes = partial;
            locate(&mut model, 5);
            model.set_timeout_for(TimeoutClass::TapeStatus);
            assert_sense(
                read(&mut model, fixed, if fixed { 2 } else { 12 }),
                expected,
                info,
                0,
            );
            assert_eq!(model.position, 5);
        }
    }

    /// Unreadable records preserve a fixed READ's good prefix in both profiles.
    #[test]
    fn unreadable_record_reads_and_overwrite_cleanup() {
        for profile in [DriveProfile::Generic, DriveProfile::MeasuredHpLto6] {
            let (world, mut model) = drive(profile);
            {
                let mut world = world.lock().unwrap();
                let tape = world.tapes.get_mut(TAPE).unwrap();
                tape.records = vec![
                    Record::Block(vec![7; 4]),
                    Record::ZeroBlock(4),
                    Record::Filemark,
                ];
                tape.unreadable_records = [1, 2, 20].into();
            }
            locate(&mut model, 1);
            assert_sense(read(&mut model, false, 4), (3, 0x11, 0), None, 0);
            assert_eq!(model.position, 1);
            locate(&mut model, 0);
            let mut bytes = [0xa5; 12];
            assert_sense(
                read_requested(&mut model, true, 3, &mut bytes).unwrap_err(),
                (3, 0x11, 0),
                None,
                4,
            );
            assert_eq!(
                bytes,
                [7, 7, 7, 7, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5]
            );
            assert_eq!(model.position, 1);
            none(&mut model, &[0x11, 0, 0, 0, 1, 0]).unwrap();
            assert_eq!(model.position, 2, "SPACE ignores unreadability");
            locate(&mut model, 0);
            none(&mut model, &[0x10, 0, 0, 0, 1, 0]).unwrap();
            assert!(world.lock().unwrap().tapes[TAPE]
                .unreadable_records
                .is_empty());
        }
    }

    /// Every existing truncation and a WRITE reporting EOM remove stale damage.
    #[test]
    fn unreadable_record_cleanup_on_write_erase_and_power_cut() {
        for action in 0..3 {
            let (world, mut model) = drive(DriveProfile::MeasuredHpLto6);
            {
                let mut world = world.lock().unwrap();
                let tape = world.tapes.get_mut(TAPE).unwrap();
                tape.records = vec![Record::ZeroBlock(4); 4];
                tape.unreadable_records = [0, 1, 2, 9].into();
                tape.capacity_bytes = 0;
            }
            locate(&mut model, 1);
            match action {
                0 => {
                    assert!(write(&mut model, &[7; 4]).is_err());
                }
                1 => {
                    none(&mut model, &[0x19, 0, 0, 0, 0, 0]).unwrap();
                }
                _ => {
                    world
                        .lock()
                        .unwrap()
                        .tapes
                        .get_mut(TAPE)
                        .unwrap()
                        .durable_frontier = 0;
                    world.lock().unwrap().power_cut(BAY, 1).unwrap();
                }
            }
            assert_eq!(
                world.lock().unwrap().tapes[TAPE].unreadable_records,
                [0].into()
            );
        }
    }

    /// LOAD's attention belongs to the next non-INQUIRY, even through DriveHandle.
    #[test]
    fn ready_transition_after_load_raw_and_handle() {
        for profile in [DriveProfile::Generic, DriveProfile::MeasuredHpLto6] {
            for enabled in [false, true] {
                let (world, mut model) = drive(profile);
                world
                    .lock()
                    .unwrap()
                    .drive_states
                    .get_mut(&BAY)
                    .unwrap()
                    .ready_transition_after_load = enabled;
                none(&mut model, &[0x1b, 0, 0, 0, 0, 0]).unwrap();
                none(&mut model, &[0x1b, 0, 0, 0, 1, 0]).unwrap();
                model
                    .execute_in(&[0x12, 0, 0, 0, 96, 0], &mut [0; 96])
                    .unwrap();
                if enabled {
                    assert_sense(
                        none(&mut model, &[0; 6]).unwrap_err(),
                        (6, 0x28, 0),
                        None,
                        0,
                    );
                }
                none(&mut model, &[0; 6]).unwrap();
                none(&mut model, &[0x1e, 0, 0, 0, 1, 0]).unwrap();
                assert_sense(
                    none(&mut model, &[0x1b, 0, 0, 0, 0, 0]).unwrap_err(),
                    (5, 0x53, 2),
                    None,
                    0,
                );
                none(&mut model, &[0x1e, 0, 0, 0, 0, 0]).unwrap();
                let mut handle = open_handle(&world);
                handle.unload().unwrap();
                handle.load().unwrap();
                if enabled {
                    let err = handle.test_unit_ready().unwrap_err();
                    let evidence = err.completion_evidence();
                    let sense = evidence.current_sense().unwrap();
                    assert_eq!((sense.key, sense.asc, sense.ascq), (6, 0x28, 0));
                }
                handle.test_unit_ready().unwrap();
            }
        }
    }

    #[test]
    fn reload_attention_reset_precedence_and_power_cut_clear() {
        let (world, mut model) = drive(DriveProfile::Generic);
        world
            .lock()
            .unwrap()
            .drive_states
            .get_mut(&BAY)
            .unwrap()
            .ready_transition_after_load = true;
        none(&mut model, &[0x1b, 0, 0, 0, 1, 0]).unwrap();
        world
            .lock()
            .unwrap()
            .drive_states
            .get_mut(&BAY)
            .unwrap()
            .reset_unit_attention = true;
        assert_sense(
            none(&mut model, &[0; 6]).unwrap_err(),
            (6, 0x29, 0),
            None,
            0,
        );
        assert_sense(
            none(&mut model, &[0; 6]).unwrap_err(),
            (6, 0x28, 0),
            None,
            0,
        );
        none(&mut model, &[0x1b, 0, 0, 0, 1, 0]).unwrap();
        world.lock().unwrap().power_cut(BAY, 0).unwrap();
        assert_sense(
            none(&mut model, &[0; 6]).unwrap_err(),
            (6, 0x29, 0),
            None,
            0,
        );
        none(&mut model, &[0; 6]).unwrap();
    }

    /// Pins for R2's normal write, including the cold short-erase READ.
    #[test]
    fn pins_r2_rewrites_torn_short_erased_and_whole_ends() {
        for profile in [DriveProfile::Generic, DriveProfile::MeasuredHpLto6] {
            for end in 0..3 {
                let (world, mut model) = drive(profile);
                let records = vec![
                    Record::Block(vec![1; 4]),
                    Record::ZeroBlock(4),
                    Record::Block(vec![3; 4]),
                    Record::Filemark,
                ];
                {
                    let mut world = world.lock().unwrap();
                    let tape = world.tapes.get_mut(TAPE).unwrap();
                    tape.records = records.clone();
                    tape.missing_eod_sense = (end == 0).then_some((3, 0x14, 0));
                    tape.short_erased_end = (end == 1).then_some(4);
                }
                locate(&mut model, 3);
                none(&mut model, &[0x10, 0, 0, 0, 1, 0]).unwrap();
                none(&mut model, &[1, 0, 0, 0, 0, 0]).unwrap();
                locate(&mut model, 3);
                assert_sense(read(&mut model, false, 12), (0x80, 0, 1), Some(12), 0);
                assert_sense(read(&mut model, false, 12), (8, 0, 5), Some(12), 0);
                assert_eq!(world.lock().unwrap().tapes[TAPE].records, records);
            }
        }
    }

    /// A fully retained measured cut raises no attention; whole EOD SPACE is a boundary.
    #[test]
    fn pins_retained_cut_short_erase_read_and_whole_end_space() {
        let (world, mut model) = drive(DriveProfile::MeasuredHpLto6);
        world.lock().unwrap().tapes.get_mut(TAPE).unwrap().records =
            vec![Record::ZeroBlock(4), Record::Filemark];
        world.lock().unwrap().power_cut(BAY, 2).unwrap();
        none(&mut model, &[0; 6]).unwrap();
        locate(&mut model, 2);
        assert_sense(read(&mut model, false, 12), (8, 0, 5), Some(12), 0);
        assert_sense(
            none(&mut model, &[0x11, 1, 0, 0, 1, 0]).unwrap_err(),
            (8, 0, 5),
            Some(1),
            0,
        );
        assert_eq!(model.position, 2);
        let mut handle = open_handle(&world);
        handle.locate(2).unwrap();
        let result = handle
            .space(1, remanence_library::SpaceKind::Filemarks)
            .unwrap();
        assert!(result.stopped_at_boundary);
        assert_eq!(result.position_after.lba, 2);
        assert_eq!(result.units_traversed, 0);
        world
            .lock()
            .unwrap()
            .tapes
            .get_mut(TAPE)
            .unwrap()
            .short_erased_end = Some(2);
        model.set_timeout_for(TimeoutClass::Space);
        assert_sense(read(&mut model, false, 12), (3, 0x14, 0), Some(12), 0);
    }
    const REPAIR_C: u32 = 14;

    /// One data-set-sized prefix ending in the filemark that R2 rewrites.
    fn repair_drive(profile: DriveProfile) -> (SharedVirtualWorld, ModelTransport) {
        let (world, model) = drive(profile);
        let mut locked = world.lock().unwrap();
        let tape = locked.tapes.get_mut(TAPE).unwrap();
        tape.records = (0..REPAIR_C - 1)
            .map(|i| Record::Block(vec![i as u8 + 1; 4]))
            .collect();
        tape.records.push(Record::Filemark);
        tape.missing_eod_sense = Some((3, 0x14, 0));
        recompute_written_bytes(tape);
        drop(locked);
        (world, model)
    }

    fn arm_rewrite(world: &SharedVirtualWorld, fault: RewriteFault) {
        world
            .lock()
            .unwrap()
            .drive_states
            .get_mut(&BAY)
            .unwrap()
            .rewrite_fault = Some(fault);
    }

    fn rewrite(model: &mut ModelTransport) -> Result<(), ScsiError> {
        locate(model, REPAIR_C - 1);
        none(model, &[0x10, 0, 0, 0, 1, 0])
    }

    fn read_record(model: &mut ModelTransport, record: &Record) {
        match record {
            Record::Filemark => assert_sense(read(model, false, 4), (0x80, 0, 1), Some(4), 0),
            Record::Block(block) => {
                let mut bytes = vec![0xa5; block.len()];
                assert_eq!(
                    read_requested(model, false, block.len() as u32, &mut bytes)
                        .unwrap()
                        .bytes_transferred,
                    block.len() as u32
                );
                assert_eq!(&bytes, block);
            }
            Record::ZeroBlock(n) => {
                let mut bytes = vec![0xa5; *n as usize];
                assert_eq!(
                    read_requested(model, false, *n, &mut bytes)
                        .unwrap()
                        .bytes_transferred,
                    *n
                );
                assert!(bytes.iter().all(|&b| b == 0));
            }
        }
    }

    fn read_torn_end(model: &mut ModelTransport, profile: DriveProfile) {
        if profile == DriveProfile::MeasuredHpLto6 {
            assert_sense(read(model, false, 4), (3, 0x11, 0), Some(4), 0);
        } else {
            assert_sense(read(model, false, 4), (3, 0x14, 0), None, 0);
        }
    }

    /// Each cut is a host timeout followed by the profile's reset and an unknown position.
    #[test]
    fn rewrite_four_cuts_have_distinct_media_and_reset_effects() {
        for profile in [DriveProfile::MeasuredHpLto6, DriveProfile::Generic] {
            for fault in [
                RewriteFault::CutBeforeWrite,
                RewriteFault::CutInsideStretch { damaged: 3 },
                RewriteFault::CutAfterStretch,
                RewriteFault::CutAfterBoth,
            ] {
                let (world, mut model) = repair_drive(profile);
                let original = world.lock().unwrap().tapes[TAPE].records.clone();
                world
                    .lock()
                    .unwrap()
                    .tapes
                    .get_mut(TAPE)
                    .unwrap()
                    .short_erased_end = Some(2);
                if fault == RewriteFault::CutBeforeWrite {
                    world
                        .lock()
                        .unwrap()
                        .tapes
                        .get_mut(TAPE)
                        .unwrap()
                        .unreadable_records
                        .insert(99);
                }
                arm_rewrite(&world, fault);
                assert_expiry(rewrite(&mut model).unwrap_err());
                {
                    let world = world.lock().unwrap();
                    let state = &world.drive_states[&BAY];
                    assert!(state.rewrite_fault.is_none());
                    assert_eq!(state.reset_unit_attention, profile == DriveProfile::Generic);
                    assert!(state.position_unknown);
                    assert!(!state.ready_transition_pending && !state.pending_rewrite_end);
                    assert_eq!(state.busy_remaining_ms, 0);
                    assert!(state.rewrite_read_view.is_none());
                    let tape = &world.tapes[TAPE];
                    assert_eq!(tape.records, original);
                    assert_eq!(tape.durable_frontier, REPAIR_C as usize);
                    assert_eq!(tape.written_bytes, 52);
                    if fault == RewriteFault::CutBeforeWrite {
                        assert_eq!(tape.unreadable_records, [99].into());
                    }
                    assert_eq!(
                        tape.short_erased_end,
                        (fault == RewriteFault::CutBeforeWrite).then_some(2)
                    );
                }
                if profile == DriveProfile::Generic {
                    assert_sense(
                        none(&mut model, &[0; 6]).unwrap_err(),
                        (6, 0x29, 0),
                        None,
                        0,
                    );
                }
                none(&mut model, &[0; 6]).unwrap();
                assert_sense(read(&mut model, false, 4), (3, 0x15, 2), None, 0);
                match fault {
                    RewriteFault::CutInsideStretch { .. } => {
                        locate(&mut model, 0);
                        for record in &original[..=(REPAIR_C - 5) as usize] {
                            read_record(&mut model, record);
                        }
                        for at in REPAIR_C - 4..REPAIR_C {
                            locate(&mut model, at);
                            assert_sense(read(&mut model, false, 4), (3, 0x11, 0), None, 0);
                            assert_eq!(model.position, u64::from(at));
                        }
                    }
                    _ => {
                        locate(&mut model, 0);
                        for record in &original {
                            read_record(&mut model, record);
                        }
                    }
                }
                locate(&mut model, REPAIR_C);
                if fault == RewriteFault::CutAfterBoth {
                    assert_sense(read(&mut model, false, 4), (8, 0, 5), Some(4), 0);
                } else {
                    read_torn_end(&mut model, profile);
                }
            }
        }
    }

    /// Rewrite cuts retain or discard a real tail, with matching durable byte counts.
    #[test]
    fn rewrite_four_cuts_with_records_after_the_rewrite_point() {
        for profile in [DriveProfile::MeasuredHpLto6, DriveProfile::Generic] {
            for fault in [
                RewriteFault::CutBeforeWrite,
                RewriteFault::CutInsideStretch { damaged: 3 },
                RewriteFault::CutAfterStretch,
                RewriteFault::CutAfterBoth,
            ] {
                let (world, mut model) = repair_drive(profile);
                let (original, written_bytes) = {
                    let mut world = world.lock().unwrap();
                    let tape = world.tapes.get_mut(TAPE).unwrap();
                    tape.records
                        .extend([Record::Block(vec![0xe1; 4]), Record::Block(vec![0xe2; 4])]);
                    recompute_written_bytes(tape);
                    (tape.records.clone(), tape.written_bytes)
                };
                arm_rewrite(&world, fault);
                assert_expiry(rewrite(&mut model).unwrap_err());
                {
                    let world = world.lock().unwrap();
                    let tape = &world.tapes[TAPE];
                    match fault {
                        RewriteFault::CutBeforeWrite => {
                            assert_eq!(tape.records, original);
                            assert_eq!(tape.written_bytes, written_bytes);
                        }
                        RewriteFault::CutInsideStretch { .. } | RewriteFault::CutAfterStretch => {
                            assert_eq!(tape.records, original[..REPAIR_C as usize]);
                            assert_eq!(tape.missing_eod_sense, Some((3, 0x14, 0)));
                        }
                        RewriteFault::CutAfterBoth => {
                            assert_eq!(tape.records.len(), REPAIR_C as usize);
                            assert_eq!(tape.records.last(), Some(&Record::Filemark));
                            assert_eq!(
                                tape.records[..(REPAIR_C - 1) as usize],
                                original[..(REPAIR_C - 1) as usize]
                            );
                        }
                        _ => unreachable!(),
                    }
                    assert_eq!(tape.durable_frontier, tape.records.len());
                    let data_bytes: u64 = tape
                        .records
                        .iter()
                        .map(|record| match record {
                            Record::Block(bytes) => bytes.len() as u64,
                            Record::ZeroBlock(len) => u64::from(*len),
                            Record::Filemark => 0,
                        })
                        .sum();
                    assert_eq!(tape.written_bytes, data_bytes);
                }
                if profile == DriveProfile::Generic {
                    assert_sense(
                        none(&mut model, &[0; 6]).unwrap_err(),
                        (6, 0x29, 0),
                        None,
                        0,
                    );
                }
                none(&mut model, &[0; 6]).unwrap();
                locate(&mut model, REPAIR_C);
                match fault {
                    RewriteFault::CutBeforeWrite => {
                        read_record(&mut model, &original[REPAIR_C as usize]);
                    }
                    RewriteFault::CutInsideStretch { .. } | RewriteFault::CutAfterStretch => {
                        read_torn_end(&mut model, profile);
                    }
                    RewriteFault::CutAfterBoth => {
                        assert_sense(read(&mut model, false, 4), (8, 0, 5), Some(4), 0);
                    }
                    _ => unreachable!(),
                }
            }
        }
    }

    /// Nonmatching filemark commands leave the armed fault for the intended rewrite.
    #[test]
    fn rewrite_fault_qualifier_and_damage_saturation() {
        let (world, mut model) = repair_drive(DriveProfile::MeasuredHpLto6);
        arm_rewrite(
            &world,
            RewriteFault::CutInsideStretch {
                damaged: usize::MAX,
            },
        );
        locate(&mut model, REPAIR_C);
        none(&mut model, &[0x10, 0, 0, 0, 1, 0]).unwrap();
        locate(&mut model, 0);
        none(&mut model, &[0x10, 0, 0, 0, 0, 0]).unwrap();
        none(&mut model, &[0x10, 0, 0, 0, 1, 0]).unwrap();
        locate(&mut model, 0);
        // A data-record rewrite and a count other than one do not consume it.
        none(&mut model, &[0x10, 0, 0, 0, 2, 0]).unwrap();
        assert_eq!(
            world.lock().unwrap().drive_states[&BAY].rewrite_fault,
            Some(RewriteFault::CutInsideStretch {
                damaged: usize::MAX
            })
        );
        locate(&mut model, 1);
        assert_expiry(none(&mut model, &[0x10, 0, 0, 0, 1, 0]).unwrap_err());
        let world = world.lock().unwrap();
        assert_eq!(world.tapes[TAPE].records.len(), 2);
        assert_eq!(world.tapes[TAPE].unreadable_records, [0, 1].into());
        assert!(world.drive_states[&BAY].rewrite_fault.is_none());
    }

    /// Guard for order 4: LOCATE keeps a false successful end; REWIND reveals it.
    #[test]
    fn rewrite_good_end_not_written_requires_rewind_to_verify() {
        for profile in [DriveProfile::MeasuredHpLto6, DriveProfile::Generic] {
            let (world, mut model) = repair_drive(profile);
            arm_rewrite(&world, RewriteFault::GoodButEndNotWritten);
            rewrite(&mut model).unwrap();
            assert_sense(read(&mut model, false, 4), (8, 0, 5), Some(4), 0);
            locate(&mut model, REPAIR_C - 1);
            read_record(&mut model, &Record::Filemark);
            assert_sense(read(&mut model, false, 4), (8, 0, 5), Some(4), 0);
            // Fixed READs also use the per-record view, preserving their good prefix.
            locate(&mut model, REPAIR_C - 2);
            let mut bytes = [0xa5; 12];
            assert_sense(
                read_requested(&mut model, true, 3, &mut bytes).unwrap_err(),
                (0x80, 0, 1),
                Some(2),
                4,
            );
            assert_eq!(&bytes[..4], &[13; 4]);
            none(&mut model, &[1, 0, 0, 0, 0, 0]).unwrap();
            locate(&mut model, REPAIR_C - 1);
            read_record(&mut model, &Record::Filemark);
            read_torn_end(&mut model, profile);
        }
    }

    /// Guard for order 4: cached data can conceal a changed block until REWIND.
    #[test]
    fn rewrite_good_block_changed_requires_rewind_to_verify() {
        for profile in [DriveProfile::MeasuredHpLto6, DriveProfile::Generic] {
            for sparse in [false, true] {
                let (world, mut model) = repair_drive(profile);
                if sparse {
                    world.lock().unwrap().tapes.get_mut(TAPE).unwrap().records[11] =
                        Record::ZeroBlock(4);
                }
                let original = world.lock().unwrap().tapes[TAPE].records.clone();
                arm_rewrite(&world, RewriteFault::GoodButBlockChanged { back: 2 });
                rewrite(&mut model).unwrap();
                locate(&mut model, REPAIR_C - 11);
                for record in &original[(REPAIR_C - 11) as usize..] {
                    read_record(&mut model, record);
                }
                assert_sense(read(&mut model, false, 4), (8, 0, 5), Some(4), 0);
                none(&mut model, &[1, 0, 0, 0, 0, 0]).unwrap();
                locate(&mut model, REPAIR_C - 11);
                for (i, record) in original.iter().enumerate().skip((REPAIR_C - 11) as usize) {
                    if i == 11 {
                        let expected = if sparse {
                            vec![1, 0, 0, 0]
                        } else {
                            vec![13, 12, 12, 12]
                        };
                        read_record(&mut model, &Record::Block(expected));
                    } else {
                        read_record(&mut model, record);
                    }
                }
                assert_sense(read(&mut model, false, 4), (8, 0, 5), Some(4), 0);
            }
        }
    }

    /// Filemarks, empty blocks and out-of-range block-change targets remain unchanged.
    #[test]
    fn rewrite_block_change_checks_target_and_view_start_saturates() {
        for record in [
            Record::Filemark,
            Record::Block(vec![]),
            Record::ZeroBlock(0),
            Record::ZeroBlock(4),
        ] {
            for back in [0, 1, 2, usize::MAX] {
                let (world, mut model) = drive(DriveProfile::MeasuredHpLto6);
                world.lock().unwrap().tapes.get_mut(TAPE).unwrap().records =
                    vec![record.clone(), Record::Filemark];
                arm_rewrite(&world, RewriteFault::GoodButBlockChanged { back });
                locate(&mut model, 1);
                none(&mut model, &[0x10, 0, 0, 0, 1, 0]).unwrap();
                let world = world.lock().unwrap();
                let expected = if back == 1 && record == Record::ZeroBlock(4) {
                    Record::Block(vec![1, 0, 0, 0])
                } else {
                    record.clone()
                };
                assert_eq!(world.tapes[TAPE].records, [expected, Record::Filemark]);
                assert_eq!(
                    world.drive_states[&BAY].rewrite_read_view.as_ref().unwrap(),
                    &(0, vec![record.clone(), Record::Filemark])
                );
            }
        }
    }

    /// A cut loses the deferred end; a motion before that cut would have landed it.
    #[test]
    fn rewrite_pending_end_power_cut_and_rewind() {
        for profile in [DriveProfile::MeasuredHpLto6, DriveProfile::Generic] {
            let (world, mut model) = repair_drive(profile);
            arm_rewrite(&world, RewriteFault::GoodButEndAtNextMotion);
            rewrite(&mut model).unwrap();
            world
                .lock()
                .unwrap()
                .power_cut(BAY, REPAIR_C as usize)
                .unwrap();
            if profile == DriveProfile::Generic {
                assert_sense(
                    none(&mut model, &[0; 6]).unwrap_err(),
                    (6, 0x29, 0),
                    None,
                    0,
                );
            }
            locate(&mut model, REPAIR_C);
            read_torn_end(&mut model, profile);
            let (world, mut model) = repair_drive(profile);
            arm_rewrite(&world, RewriteFault::GoodButEndAtNextMotion);
            rewrite(&mut model).unwrap();
            none(&mut model, &[1, 0, 0, 0, 0, 0]).unwrap();
            locate(&mut model, REPAIR_C - 1);
            read_record(&mut model, &Record::Filemark);
            assert_sense(read(&mut model, false, 4), (8, 0, 5), Some(4), 0);
        }
    }

    /// Only accepted motion settles the pending end, before SPACE inspects it.
    #[test]
    fn rewrite_pending_end_motion_validation_and_space_order() {
        for cdb in [
            vec![1, 0, 0, 0, 0, 0],
            vec![0x2b, 0, 0, 0, 0, 0, 14, 0, 0, 0],
            vec![0x92, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 14, 0, 0, 0, 0],
            vec![0x11, 3, 0, 0, 0, 0],
            vec![0x91, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            vec![0x1b, 0, 0, 0, 1, 0],
            vec![0x1b, 0, 0, 0, 0, 0],
        ] {
            let (world, mut model) = repair_drive(DriveProfile::MeasuredHpLto6);
            arm_rewrite(&world, RewriteFault::GoodButEndAtNextMotion);
            rewrite(&mut model).unwrap();
            assert!(none(&mut model, &[0x2b]).is_err());
            assert!(none(&mut model, &[0x11, 7, 0, 0, 0, 0]).is_err());
            none(&mut model, &[0x1e, 0, 0, 0, 1, 0]).unwrap();
            assert_sense(
                none(&mut model, &[0x1b, 0, 0, 0, 0, 0]).unwrap_err(),
                (5, 0x53, 2),
                None,
                0,
            );
            none(&mut model, &[0x1e, 0, 0, 0, 0, 0]).unwrap();
            world
                .lock()
                .unwrap()
                .drive_states
                .get_mut(&BAY)
                .unwrap()
                .load_senses
                .push_back((6, 0x28, 0));
            assert_sense(
                none(&mut model, &[0x1b, 0, 0, 0, 1, 0]).unwrap_err(),
                (6, 0x28, 0),
                None,
                0,
            );
            model
                .execute_in(&[0x12, 0, 0, 0, 96, 0], &mut [0; 96])
                .unwrap();
            assert!(world.lock().unwrap().tapes[TAPE]
                .missing_eod_sense
                .is_some());
            assert!(world.lock().unwrap().drive_states[&BAY].pending_rewrite_end);
            none(&mut model, &cdb).unwrap();
            assert!(world.lock().unwrap().tapes[TAPE]
                .missing_eod_sense
                .is_none());
            assert!(!world.lock().unwrap().drive_states[&BAY].pending_rewrite_end);
        }
        let (world, mut model) = repair_drive(DriveProfile::MeasuredHpLto6);
        arm_rewrite(&world, RewriteFault::GoodButEndAtNextMotion);
        rewrite(&mut model).unwrap();
        assert_sense(
            none(&mut model, &[0x11, 1, 0, 0, 1, 0]).unwrap_err(),
            (8, 0, 5),
            Some(1),
            0,
        );
    }

    /// Every invalidator drops the recent-write view and the deferred end as specified.
    #[test]
    fn rewrite_private_state_lifetimes() {
        for fault in [
            RewriteFault::GoodButEndNotWritten,
            RewriteFault::GoodButEndAtNextMotion,
        ] {
            for action in 0..9 {
                let (world, mut model) = repair_drive(DriveProfile::MeasuredHpLto6);
                arm_rewrite(&world, fault);
                rewrite(&mut model).unwrap();
                match action {
                    0 => {
                        none(&mut model, &[1, 0, 0, 0, 0, 0]).unwrap();
                    }
                    1 => {
                        none(&mut model, &[0x1b, 0, 0, 0, 1, 0]).unwrap();
                    }
                    2 => {
                        none(&mut model, &[0x1b, 0, 0, 0, 0, 0]).unwrap();
                    }
                    3 => {
                        world
                            .lock()
                            .unwrap()
                            .power_cut(BAY, REPAIR_C as usize)
                            .unwrap();
                    }
                    4 => {
                        let mut locked = world.lock().unwrap();
                        assert_eq!(take_from_element(&mut locked, BAY).unwrap(), TAPE);
                    }
                    5 | 6 => {
                        if action == 6 {
                            world
                                .lock()
                                .unwrap()
                                .tapes
                                .get_mut(TAPE)
                                .unwrap()
                                .capacity_bytes = 0;
                        }
                        let result = write(&mut model, &[8; 4]);
                        assert_eq!(result.is_err(), action == 6);
                    }
                    7 => {
                        none(&mut model, &[0x10, 0, 0, 0, 1, 0]).unwrap();
                    }
                    _ => {
                        none(&mut model, &[0x19, 0, 0, 0, 0, 0]).unwrap();
                    }
                }
                let world = world.lock().unwrap();
                assert!(world.drive_states[&BAY].rewrite_read_view.is_none());
                assert!(!world.drive_states[&BAY].pending_rewrite_end);
                if matches!(action, 3 | 4) {
                    assert!(world.tapes[TAPE].missing_eod_sense.is_some());
                }
            }
            // Zero-count writes and LOCATE/SPACE/READ keep the cached view.
            let (world, mut model) = repair_drive(DriveProfile::MeasuredHpLto6);
            arm_rewrite(&world, fault);
            rewrite(&mut model).unwrap();
            none(&mut model, &[0x10, 0, 0, 0, 0, 0]).unwrap();
            write(&mut model, &[]).unwrap();
            assert_eq!(
                world.lock().unwrap().drive_states[&BAY].pending_rewrite_end,
                fault == RewriteFault::GoodButEndAtNextMotion
            );
            if fault == RewriteFault::GoodButEndNotWritten {
                locate(&mut model, REPAIR_C - 2);
                none(&mut model, &[0x11, 0, 0, 0, 1, 0]).unwrap();
                read_record(&mut model, &Record::Filemark);
                assert_sense(read(&mut model, false, 4), (8, 0, 5), Some(4), 0);
                assert!(world.lock().unwrap().drive_states[&BAY]
                    .rewrite_read_view
                    .is_some());
            }
        }
    }

    /// A timed-out READ leaves 100 seconds of simulated work ahead of ALLOW.
    #[test]
    fn busy_after_read_expiry_charges_allow_and_power_cut_clears_it() {
        for enabled in [false, true] {
            let (world, mut model) = drive(DriveProfile::MeasuredHpLto6);
            world
                .lock()
                .unwrap()
                .tapes
                .get_mut(TAPE)
                .unwrap()
                .short_erased_end = Some(0);
            {
                let mut world = world.lock().unwrap();
                let state = world.drive_states.get_mut(&BAY).unwrap();
                state.busy_after_expiry = enabled;
                state.measured_timings.read_at_short_erased_end_ms = 3_700_000;
                state.removal_prevented = true;
            }
            model.set_timeout_for(TimeoutClass::TapeIo);
            assert_expiry(read(&mut model, false, 4));
            model.set_timeout_for(TimeoutClass::PreventAllow);
            if enabled {
                assert_expiry(none(&mut model, &[0x1e, 0, 0, 0, 0, 0]).unwrap_err());
                let locked = world.lock().unwrap();
                assert!(locked.drive_states[&BAY].removal_prevented);
                assert_eq!(locked.drive_states[&BAY].busy_remaining_ms, 40_000);
            }
            none(&mut model, &[0x1e, 0, 0, 0, 0, 0]).unwrap();
            assert!(!world.lock().unwrap().drive_states[&BAY].removal_prevented);
            model.set_timeout_for(TimeoutClass::TapeIo);
            assert_expiry(read(&mut model, false, 4));
            world.lock().unwrap().power_cut(BAY, 0).unwrap();
            model.set_timeout_for(TimeoutClass::PreventAllow);
            none(&mut model, &[0x1e, 0, 0, 0, 0, 0]).unwrap();
            assert_eq!(
                world.lock().unwrap().drive_states[&BAY].busy_remaining_ms,
                0
            );
        }
    }

    /// INQUIRY is charged, changer commands are not, and an exact limit runs normally.
    #[test]
    fn busy_charging_precedes_attention_and_covers_each_timed_answer() {
        for kind in 0..3 {
            let (world, mut model) = drive(DriveProfile::MeasuredHpLto6);
            {
                let mut world = world.lock().unwrap();
                let tape = world.tapes.get_mut(TAPE).unwrap();
                tape.missing_eod_sense = Some((3, 0x14, 0));
                if kind == 0 {
                    tape.torn_read_bytes = Some(1);
                }
                let state = world.drive_states.get_mut(&BAY).unwrap();
                state.busy_after_expiry = true;
            }
            model.set_timeout_for(TimeoutClass::TapeStatus);
            let err = match kind {
                0 => {
                    let mut bytes = [0; 4];
                    read_requested(&mut model, false, 4, &mut bytes).unwrap_err()
                }
                1 => none(&mut model, &[0x11, 3, 0, 0, 0, 0]).unwrap_err(),
                _ => none(&mut model, &[0x11, 1, 0, 0, 1, 0]).unwrap_err(),
            };
            assert_expiry(err);
            let expected = [368_000, 310_000, 956_000][kind] - 60_000;
            assert_eq!(
                world.lock().unwrap().drive_states[&BAY].busy_remaining_ms,
                expected
            );
            world
                .lock()
                .unwrap()
                .drive_states
                .get_mut(&BAY)
                .unwrap()
                .reset_unit_attention = true;
            let mut changer = ModelTransport::new(world.clone(), DeviceRole::Changer);
            none(&mut changer, &[0; 6]).unwrap();
            assert_eq!(
                world.lock().unwrap().drive_states[&BAY].busy_remaining_ms,
                expected
            );
            assert_expiry(
                model
                    .execute_in(&[0x12, 0, 0, 0, 96, 0], &mut [0xa5; 96])
                    .unwrap_err(),
            );
            assert!(world.lock().unwrap().drive_states[&BAY].reset_unit_attention);
            world
                .lock()
                .unwrap()
                .drive_states
                .get_mut(&BAY)
                .unwrap()
                .busy_remaining_ms = 60_000;
            assert_sense(
                none(&mut model, &[0; 6]).unwrap_err(),
                (6, 0x29, 0),
                None,
                0,
            );
            assert_eq!(
                world.lock().unwrap().drive_states[&BAY].busy_remaining_ms,
                0
            );
        }
    }

    /// Generic with all new fields default follows the same scripts without injected effects.
    #[test]
    fn generic_default_rewrite_reload_and_expiry_controls() {
        let (world, mut model) = repair_drive(DriveProfile::Generic);
        {
            let locked = world.lock().unwrap();
            let state = &locked.drive_states[&BAY];
            assert!(!state.ready_transition_after_load && !state.busy_after_expiry);
            assert!(state.rewrite_fault.is_none());
            assert!(locked.tapes[TAPE].torn_read_bytes.is_none());
            assert!(locked.tapes[TAPE].unreadable_records.is_empty());
        }
        let original = world.lock().unwrap().tapes[TAPE].records.clone();
        let mut bytes = vec![0xa5; 262_144];
        locate(&mut model, REPAIR_C);
        assert_sense(
            read_requested(&mut model, false, 262_144, &mut bytes).unwrap_err(),
            (3, 0x14, 0),
            None,
            0,
        );
        assert!(bytes.iter().all(|&b| b == 0xa5));
        assert_eq!(model.position, u64::from(REPAIR_C));
        assert_sense(read(&mut model, false, 4), (3, 0x15, 2), None, 0);
        locate(&mut model, REPAIR_C);
        assert_sense(
            read_requested(&mut model, false, 262_144, &mut bytes).unwrap_err(),
            (3, 0x14, 0),
            None,
            0,
        );
        locate(&mut model, REPAIR_C);
        model.set_timeout_for(TimeoutClass::TapeStatus);
        assert_sense(
            read_requested(&mut model, false, 262_144, &mut bytes).unwrap_err(),
            (3, 0x14, 0),
            None,
            0,
        );
        model.set_timeout_for(TimeoutClass::Inquiry);
        rewrite(&mut model).unwrap();
        assert_sense(read(&mut model, false, 4), (8, 0, 5), Some(4), 0);
        locate(&mut model, REPAIR_C - 11);
        for record in &original[(REPAIR_C - 11) as usize..] {
            read_record(&mut model, record);
        }
        assert_sense(read(&mut model, false, 4), (8, 0, 5), Some(4), 0);
        none(&mut model, &[1, 0, 0, 0, 0, 0]).unwrap();
        locate(&mut model, REPAIR_C - 11);
        for record in &original[(REPAIR_C - 11) as usize..] {
            read_record(&mut model, record);
        }
        assert_sense(read(&mut model, false, 4), (8, 0, 5), Some(4), 0);
        none(&mut model, &[0x1b, 0, 0, 0, 0, 0]).unwrap();
        none(&mut model, &[0x1b, 0, 0, 0, 1, 0]).unwrap();
        none(&mut model, &[0; 6]).unwrap();
        world
            .lock()
            .unwrap()
            .power_cut(BAY, REPAIR_C as usize)
            .unwrap();
        assert_sense(
            none(&mut model, &[0; 6]).unwrap_err(),
            (6, 0x29, 0),
            None,
            0,
        );
        locate(&mut model, REPAIR_C);
        assert_sense(read(&mut model, false, 4), (8, 0, 5), Some(4), 0);
        world
            .lock()
            .unwrap()
            .tapes
            .get_mut(TAPE)
            .unwrap()
            .short_erased_end = Some(REPAIR_C as usize);
        model.set_timeout_for(TimeoutClass::TapeStatus);
        assert_sense(read(&mut model, false, 4), (8, 0, 5), Some(4), 0);
        model.set_timeout_for(TimeoutClass::PreventAllow);
        none(&mut model, &[0x1e, 0, 0, 0, 0, 0]).unwrap();
    }

    /// A default Generic rewrite survives a cut before any intervening motion.
    #[test]
    fn generic_default_rewrite_power_cut_before_motion() {
        let (world, mut model) = repair_drive(DriveProfile::Generic);
        rewrite(&mut model).unwrap();
        world
            .lock()
            .unwrap()
            .power_cut(BAY, REPAIR_C as usize)
            .unwrap();
        assert_sense(
            none(&mut model, &[0; 6]).unwrap_err(),
            (6, 0x29, 0),
            None,
            0,
        );
        locate(&mut model, REPAIR_C);
        assert_sense(read(&mut model, false, 4), (8, 0, 5), Some(4), 0);
    }
}
