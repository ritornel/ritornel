//! Syncing a part of the library to a player or a folder: what is wanted, what
//! a plan does about it, and the folder target. See "Portable sync" in
//! docs/internals/playback.md.
//!
//! The plan is a pure function of three states: what the target's rules
//! want, what its inventory saw, and what the library recorded it wrote.
//! What identifies a file on a device is that record and never a tag. The
//! library's side of it is read in `store`, and nothing here writes to a
//! device: a run asks a session for each action of a plan, once it has
//! written down what that action may destroy and what it must leave.

mod estimate;
mod folder;
mod names;
mod plan;
mod policy;
mod preview;
mod records;
mod recover;
mod store;
mod subset;

pub use estimate::{FileSize, MasterFacts, NominalRatio, Speed, nominal_bytes};
pub use folder::{
    BoundRoot, FolderDriver, FolderRefused, KnownFolder, Overlaps, check_folder, find_folder,
    folders_overlap, root_here,
};
pub use names::{Names, Naming, clean};
pub use plan::{
    Action, Baseline, Breaker, Choice, Closing, Conflict, Destination, EndReason, Figures, Inputs,
    Made, Master, Plan, Seen, Settings, Track, Unmade, breakers, delete_first, reads_needed,
    signature_text,
};
pub use policy::{BadFormat, Policy, PurposeDefaults, purpose_defaults};
pub(crate) use preview::SyncRuntimeState;
pub use preview::{
    ChooseSyncError, Eject, PlanPreview, PlanRow, RowConflict, RowDetail, StoredPlan, TargetCache,
    group_key,
};
pub use records::{
    FrozenAction, FrozenRun, Issue, MtpIdentity, NewIdentity, NewTarget, OpenRun, ReadRecord,
    StoredProbe, SyncLabel, SyncMusicItem, SyncRunRecord, SyncTarget, TargetChanges,
    TargetIdentity, WindowResult, run_row_id,
};
pub use recover::{
    BadAdopt, Found, Issued, IssuedKind, KnownRun, MarkerState, Settled, check_adopt, marker_state,
    settle,
};
pub use store::{
    Doubt, DoubtFound, DoubtTarget, KnownEncode, SYNC_METHOD, SavedQuery, SettledRun, SyncInputs,
    SyncSettings, SyncSnapshot, TrackMetadataRecipe,
};
pub use subset::{Rule, Unit, claim};

#[cfg(test)]
mod tests;
