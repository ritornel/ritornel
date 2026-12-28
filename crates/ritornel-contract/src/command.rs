//! Commands: the calls that change something lasting. See "Commands,
//! playback, and jobs" in docs/internals/contract.md.
//!
//! A command carries a `commandId`, an ID its client makes, and returns a
//! [`Receipt`]. Sending the same ID again with the same params returns the
//! same receipt and does the work no second time, so a client that does not
//! know what became of a command sends it again. The same ID with other
//! params fails with `idempotency_mismatch`.

use serde::{Deserialize, Serialize};

use crate::{CommandId, LibraryId};

/// What a command returns: that its intent was recorded, and what is known
/// of it so far. A command's own result has these fields and whatever else
/// the command returns.
///
/// The job a command started and the outcome of each item it covered join
/// with the first commands that have them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
#[cfg_attr(test, ts(optional_fields))]
pub struct Receipt {
    /// The command's ID, as it was sent.
    pub command_id: CommandId,
    /// How far the command has got.
    pub status: ReceiptStatus,
    /// The library revision the command was committed at. It is left out
    /// for a command that changes no library.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library_revision: Option<u64>,
    /// The catalog revision the command's change is projected at, for a
    /// command that changes what the catalog shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_revision: Option<u64>,
    /// Whether the catalog shows the change yet, for a command that changes
    /// what it shows: `false` when the decision is kept but its projection
    /// is still to come.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projected: Option<bool>,
}

impl Receipt {
    /// The receipt of a finished command that changed no catalog.
    pub const fn done(command_id: CommandId, library_revision: Option<u64>) -> Self {
        Self {
            command_id,
            status: ReceiptStatus::Done,
            library_revision,
            catalog_revision: None,
            projected: None,
        }
    }

    /// The receipt of a command whose work is still to do or under way.
    pub const fn accepted(command_id: CommandId, library_revision: Option<u64>) -> Self {
        Self {
            command_id,
            status: ReceiptStatus::Accepted,
            library_revision,
            catalog_revision: None,
            projected: None,
        }
    }
}

/// How far a command has got.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum ReceiptStatus {
    /// The intent is recorded and the work is still to do or under way.
    Accepted,
    /// The work is done.
    Done,
}

/// Implemented by every `MethodKind::Command` result so the method table can
/// require a [`Receipt`] at compile time.
pub trait CommandResult {
    /// The command's receipt.
    fn receipt(&self) -> &Receipt;
}

impl CommandResult for Receipt {
    fn receipt(&self) -> &Receipt {
        self
    }
}

macro_rules! impl_command_result {
    ($($ty:ident),* $(,)?) => {
        $(
            impl CommandResult for crate::$ty {
                fn receipt(&self) -> &Receipt {
                    &self.receipt
                }
            }
        )*
    };
}

impl_command_result!(
    Answered,
    ArtworkChosen,
    ArtworkLookResult,
    BackedUp,
    DiscJobStarted,
    DiscProfileSet,
    Dismissed,
    HistoryExported,
    HistoryRebuilt,
    ImportsJobStarted,
    ImportsStaged,
    JobCanceled,
    JobStarted,
    LastfmSyncStarted,
    LibraryCreated,
    LinkObserved,
    LinkManaged,
    LookupDone,
    MatchChosen,
    MatchRefused,
    MatchUndone,
    ImagesImported,
    PlaybackChanged,
    ProvidersSet,
    RatingSet,
    ScanStarted,
    ScrobblingSet,
    ServerSettingsSet,
    SignInFinished,
    SignedOut,
    SourceAdded,
    DeviceStarted,
    DeviceUpdated,
    WatchingSet,
    TimeZonesSet,
);

/// The params of `library.create`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LibraryCreateParams {
    /// The command's ID, made by the client.
    pub command_id: CommandId,
}

/// The result of `library.create`: the receipt, and the library that now
/// exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct LibraryCreated {
    /// The receipt. Its revision is the library's first.
    #[serde(flatten)]
    pub receipt: Receipt,
    /// The new library's ID.
    pub library_id: LibraryId,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_commands_result_is_its_receipt_and_what_else_it_returns_in_one_object() {
        let created = LibraryCreated {
            receipt: Receipt::done(CommandId::from_bytes([0xc0; 16]), Some(1)),
            library_id: LibraryId::from_bytes([0x1b; 16]),
        };
        let wire = json!({
            "commandId": "command_c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0",
            "status": "done",
            "libraryRevision": 1,
            "libraryId": "library_1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b",
        });
        assert_eq!(serde_json::to_value(created).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<LibraryCreated>(wire.clone()).unwrap(),
            created
        );
        // The receipt alone is the same object without the rest.
        assert_eq!(
            serde_json::from_value::<Receipt>(wire).unwrap(),
            created.receipt
        );
    }

    #[test]
    fn a_receipt_leaves_out_a_revision_it_has_none_of() {
        let receipt = Receipt::accepted(CommandId::from_bytes([0xc0; 16]), None);
        let wire = json!({
            "commandId": "command_c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0",
            "status": "accepted",
        });
        assert_eq!(serde_json::to_value(receipt).unwrap(), wire);
        assert_eq!(serde_json::from_value::<Receipt>(wire).unwrap(), receipt);
    }

    #[test]
    fn the_key_of_a_command_is_an_id_and_nothing_else_will_do() {
        let params = json!({ "commandId": "command_c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0" });
        assert_eq!(
            serde_json::from_value::<LibraryCreateParams>(params).unwrap(),
            LibraryCreateParams {
                command_id: CommandId::from_bytes([0xc0; 16])
            }
        );
        for wrong in [
            json!({}),
            json!({ "commandId": "again" }),
            json!({ "commandId": "c0c0c0c0-c0c0-c0c0-c0c0-c0c0c0c0c0c0" }),
            json!({ "commandId": "job_c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0c0" }),
            json!({ "commandId": 7 }),
        ] {
            assert!(serde_json::from_value::<LibraryCreateParams>(wrong).is_err());
        }
    }
}
