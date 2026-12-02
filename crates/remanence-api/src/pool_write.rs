//! Shared object encoding, capacity, checkpoint projection and replay primitives.
//!
//! The write-owner actor owns session and terminal orchestration. Generic sinks
//! keep the byte-writing primitives independently testable; production callers
//! enter through the daemon or the in-process mounted-drive adapter.

mod media;
pub(crate) mod overlap;
mod prepare;
pub(crate) use capacity::uuid_text;
pub(crate) use prepare::{write_fixed_blocks, ValidateCanonicalEntrySink};
mod staging;
#[cfg(test)]
pub(crate) use prepare::canonical_admission_format_error;
#[cfg(test)]
pub(crate) use prepare::{remove_canonical_block_fault, set_canonical_block_fault};
mod capacity;
pub(crate) use capacity::{
    batched_append_context_after_checkpoint, ensure_empty_checkpoint_matches_catalog_freshness,
    ensure_selected_tape_accepts_session_write, first_batched_append_context,
    next_batched_append_context, selected_tape_geometry, selected_tape_seal_reason_at_barrier,
};

pub use media::{
    can_read, can_write, check_writability_preconditions, lto_generation_from_density,
    lto_generation_from_drive_product, raw_capacity_bytes, tape_generation, LtoGen,
    MediaObservation,
};

const HASH_BUFFER_BYTES: usize = 1024 * 1024;
const NO_PARITY_BOOTSTRAP_BLOCKS: u64 = 1;
/// Fresh media begins with the one-block identity bootstrap and its trailing
/// filemark before any Object can be admitted.
const PARITY_INITIAL_BOOTSTRAP_PREFIX_BLOCKS: u64 = 2;
const TERMINAL_CAPACITY_SAFETY_MARGIN_BLOCKS: u64 = 4;
/// Unpooled media has no ordinary fill policy. Its close-only authority uses
/// the maximally conservative nonempty band `L=0, H=1`, reserving every block
/// above the first for a possible terminal close.
const UNPOOLED_TERMINAL_LOW_WATERMARK_BLOCKS: u64 = 0;
const UNPOOLED_TERMINAL_HIGH_WATERMARK_BLOCKS: u64 = 1;

/// Exact terminal-triple authority paired with its atomic parity-spool grant.
mod model;
pub use model::*;

mod selection;
pub use selection::*;

mod append;
mod replay;
#[cfg(test)]
mod test_support;

pub(crate) use append::{
    write_batched_parity_to_selected_tape_after_replay_check,
    write_batched_to_selected_tape_after_replay_check,
};
pub(crate) use capacity::authorize_terminal_close_only_plan;
pub(crate) use remanence_state::authority::AuthorityAgreementError as ResumeAuthorityRefusal;
pub use replay::replay_committed_pool_write_from_state;
pub(crate) use replay::replay_committed_pool_write_reconciled;
#[cfg(test)]
pub(crate) use test_support::{
    write_object_to_pool, write_to_selected_tape, write_to_selected_tape_with_live_counter,
};

mod no_parity;
pub(crate) use no_parity::maybe_replay_pool_write;

#[cfg(test)]
mod tests;

/// Use the catalog's attached authority; retain historical fixtures for raw callers until CU-1b.
#[cfg(test)]
fn test_fence_config(
    state: &remanence_state::CatalogIndex,
) -> crate::write_owner::TerminalWriteConfig {
    let (authority, checkpoint_journal_dir) = if let Some(runtime) = state.library_runtime() {
        let tape_root = runtime.manifest().tape_root().to_path_buf();
        (
            crate::write_owner::TerminalAuthority::Typed(runtime),
            tape_root,
        )
    } else {
        let root = state.path().parent().expect("catalog parent");
        (
            crate::write_owner::TerminalAuthority::fixture(
                None,
                root.join("audit"),
                true,
                &(std::sync::Arc::new(std::sync::Mutex::new(()))),
            ),
            root.join("tapes"),
        )
    };
    crate::write_owner::TerminalWriteConfig {
        authority,
        io_memory: crate::io_memory::IoMemoryReservation::new(1024 * 1024 * 1024).unwrap(),
        mounted_endpoint: None,
        checkpoint_journal_dir,
    }
}

pub(crate) use no_parity::requested_copy_identity;

pub(crate) use prepare::write_no_parity_bootstrap;

#[cfg(test)]
mod b3b_fix2_tests;
#[cfg(test)]
pub(crate) use b3b_fix2_tests::post_write_adapter_error;
