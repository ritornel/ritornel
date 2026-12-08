//! The error model: a JSON-RPC error whose `data` is `{code, retryable,
//! details}`. See "Errors and capabilities" in docs/internals/contract.md.

use std::fmt;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

/// What went wrong. A client decides what to do by this and never by the
/// message.
///
/// The set is open: a newer server may send a code an older client does not
/// know, which that client reads as a failure it cannot act on rather than
/// failing to read the whole response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[cfg_attr(test, schemars(extend("x-ritornel-enum-class" = "open")))]
#[serde(rename_all = "snake_case", from = "String")]
pub enum ErrorCode {
    /// The call is wrong: its frame, its params, or its place in the
    /// session. The client fixes the call.
    Invalid,
    /// No such ID. The client drops it.
    NotFound,
    /// The call conflicts with what the server holds now: a stale
    /// `expectedRevision`, say, or something that already exists. `details`
    /// says what it holds where it can. The client reads again and decides
    /// again.
    Conflict,
    /// The plan is no longer valid. The client plans again.
    PlanStale,
    /// The thing exists but cannot be reached now. The client shows a calm
    /// state and tries later.
    Unavailable,
    /// The session lacks a permission the call needs. The client hides or
    /// explains.
    Forbidden,
    /// This server lacks the method or the capability. The client hides the
    /// feature.
    Unsupported,
    /// A `commandId` was reused with different params, or `link.observation`
    /// was sent a listen whose `observationId` another observation already
    /// holds: a bug in the client.
    IdempotencyMismatch,
    /// A bug in the server.
    Internal,
    /// A code this side does not know, from a newer server. It is read and
    /// never written: serializing it fails, and a frame carries it on as the
    /// code its `retryable` makes it most like. The client acts as on a
    /// failure it cannot fix.
    #[serde(skip_serializing)]
    #[cfg_attr(test, ts(untagged, type = "(string & {})"))]
    Unrecognized,
}

impl ErrorCode {
    /// Every code, in the order "Errors and capabilities" in
    /// docs/internals/contract.md lists them.
    pub const ALL: &[Self] = &[
        Self::Invalid,
        Self::NotFound,
        Self::Conflict,
        Self::PlanStale,
        Self::Unavailable,
        Self::Forbidden,
        Self::Unsupported,
        Self::IdempotencyMismatch,
        Self::Internal,
    ];

    /// The code as it is written on the wire, and `unrecognized`, which
    /// never is, for one this side does not know.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Invalid => "invalid",
            Self::NotFound => "not_found",
            Self::Conflict => "conflict",
            Self::PlanStale => "plan_stale",
            Self::Unavailable => "unavailable",
            Self::Forbidden => "forbidden",
            Self::Unsupported => "unsupported",
            Self::IdempotencyMismatch => "idempotency_mismatch",
            Self::Internal => "internal",
            Self::Unrecognized => "unrecognized",
        }
    }

    /// Whether the same call, sent again unchanged, may succeed later.
    /// Only `unavailable` is like that: every other code needs the client
    /// to change something or to give up.
    pub const fn retryable(self) -> bool {
        matches!(self, Self::Unavailable)
    }

    /// The JSON-RPC 2.0 number that goes beside this code. The contract's
    /// own failures share -32000, the first of the range JSON-RPC leaves to
    /// the application; the frame-level failures have their own numbers in
    /// [`RpcError`]'s constructors.
    pub(crate) const fn rpc_code(self) -> i32 {
        match self {
            Self::Invalid => INVALID_PARAMS,
            Self::Unsupported => METHOD_NOT_FOUND,
            Self::Internal => INTERNAL_ERROR,
            _ => APPLICATION_ERROR,
        }
    }
}

impl From<String> for ErrorCode {
    /// The code a string names, and [`Unrecognized`](Self::Unrecognized)
    /// for one this side does not know. Only a string is a code.
    fn from(code: String) -> Self {
        let known = Self::ALL
            .iter()
            .copied()
            .find(|known| known.as_str() == code);
        known.unwrap_or(Self::Unrecognized)
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Declares [`ErrorReason`] from one line per reason: its variant and how
/// the wire spells it.
macro_rules! reasons {
    ($($(#[$doc:meta])* $reason:ident = $wire:literal,)*) => {
        /// Why a call was refused, finer than its code: what
        /// `details.reason` holds when an error has one.
        ///
        /// The set is open, as the codes are: a reason a newer server adds
        /// is read as one this side does not know, which a client treats as
        /// an error with no reason it can act on.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
        #[cfg_attr(test, schemars(extend("x-ritornel-enum-class" = "open")))]
        #[serde(rename_all = "snake_case", from = "String")]
        pub enum ErrorReason {
            $($(#[$doc])* $reason,)*
            /// A reason this side does not know, from a newer server. It is
            /// read and never written.
            #[serde(skip_serializing)]
            #[cfg_attr(test, ts(untagged, type = "(string & {})"))]
            Unrecognized,
        }

        impl ErrorReason {
            /// Every reason this side knows.
            pub const ALL: &[Self] = &[$(Self::$reason),*];

            /// The reason as the wire spells it, and `unrecognized`, which it
            /// never does, for one this side does not know.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$reason => $wire,)*
                    Self::Unrecognized => "unrecognized",
                }
            }
        }
    };
}

reasons! {
    /// The server was built without the feature the call needs.
    NotBuilt = "not_built",
    /// The session has not said `server.hello` yet.
    HelloRequired = "hello_required",
    /// The session has as many slow calls running as it may.
    TooManyCalls = "too_many_calls",
    /// A satellite leaves the call to its hub.
    HubOnly = "hub_only",
    /// The server holds no library yet.
    NoLibrary = "no_library",
    /// No player answers to the call.
    NoPlayer = "no_player",
    /// The player is busy with another move.
    PlayerBusy = "player_busy",
    /// The player is out of reach.
    PlayerUnreachable = "player_unreachable",
    /// The server holding the player is out of reach.
    ServerUnreachable = "server_unreachable",
    /// No such server is known.
    UnknownServer = "unknown_server",
    /// The satellite's hub does not answer.
    HubUnreachable = "hub_unreachable",
    /// The session a routed query was read through has closed.
    QuerySessionClosed = "query_session_closed",
    /// The output's volume is fixed.
    FixedVolume = "fixed_volume",
    /// The server is not a library's hub.
    NotAHub = "not_a_hub",
    /// The server is linked to no hub.
    NotLinked = "not_linked",
    /// The server listens on loopback only, so no other machine reaches it.
    LoopbackOnly = "loopback_only",
    /// The invite names this server's hub with another key.
    AnotherKey = "another_key",
    /// The server is linked to another hub.
    AnotherHub = "another_hub",
    /// The hub now holds another library.
    AnotherLibrary = "another_library",
    /// The hub refused the link.
    Refused = "refused",
    /// The link changed while the call was under way.
    LinkChanged = "link_changed",
    /// The hub has not yet confirmed a new token.
    RotationUnconfirmed = "rotation_unconfirmed",
    /// The renewal attempt was answered before.
    AttemptUsed = "attempt_used",
    /// A listen's send timestamps are outside any clock's range; they are
    /// stamped again on the next try.
    BadSendStamps = "bad_send_stamps",
    /// A sent record is malformed or implausible, and sending it again will
    /// never succeed.
    MalformedRecord = "malformed_record",
    /// The export folder is inside the data directory.
    ExportFolderInside = "export_folder_inside",
    /// The export folder does not exist.
    ExportFolderMissing = "export_folder_missing",
    /// Writing the export failed.
    ExportFailed = "export_failed",
    /// The import run is applied already.
    Applied = "applied",
    /// The import run needs a fresh dry run first.
    DryRun = "dry_run",
    /// Last.fm's credentials are not set.
    NoCredentials = "no_credentials",
    /// No Last.fm account is signed in.
    NotSignedIn = "not_signed_in",
    /// The machine has no ID to sign in with.
    NoMachineId = "no_machine_id",
    /// No time zones are set.
    NoTimeZones = "no_time_zones",
    /// A scan is running.
    ScanRunning = "scan_running",
    /// MusicBrainz lookups are turned off.
    LookupsOff = "lookups_off",
    /// No disc is there to look up.
    NoDiscs = "no_discs",
    /// The server syncs no devices.
    NoDevices = "no_devices",
    /// The device, or another on its disk, is busy.
    Busy = "busy",
    /// The device is not attached.
    NotAttached = "not_attached",
    /// The device's rules changed elsewhere.
    RulesStale = "rules_stale",
    /// The run's actions are no longer kept.
    ActionsExpired = "actions_expired",
    /// Another device uses the folder.
    FolderTaken = "folder_taken",
    /// The device's file is not the one that was shown.
    Signature = "signature",
    /// The device is ignored.
    Ignored = "ignored",
    /// The device has not been read yet.
    NotRead = "not_read",
    /// The device has never been read.
    NeverRead = "never_read",
    /// The device was forgotten.
    Forgotten = "forgotten",
    /// The device's family is not known.
    UnknownFamily = "unknown_family",
    /// The device is syncing.
    Syncing = "syncing",
    /// The library's volume levels are still being read.
    ReplayGainUnread = "replay_gain_unread",
    /// The device's play log is too long to read.
    LogTooLong = "log_too_long",
    /// The device is not removable.
    NotRemovable = "not_removable",
    /// The device cannot be ejected.
    NotEjectable = "not_ejectable",
    /// What else is on the device's disk is not known.
    DiskUnknown = "disk_unknown",
    /// The device may have been attached again since.
    AttachedAgain = "attached_again",
    /// Ejecting the device failed.
    EjectFailed = "eject_failed",
    /// No backup folder is set.
    NoBackupPlace = "no_backup_place",
    /// The backup folder is missing.
    BackupPlaceMissing = "backup_place_missing",
    /// The backup folder is inside the data directory.
    BackupPlaceInside = "backup_place_inside",
    /// The backup folder belongs to another data directory.
    BackupPlaceForeign = "backup_place_foreign",
    /// Whose the backup folder is cannot be told.
    BackupPlaceUnclear = "backup_place_unclear",
    /// Another backup is running.
    BackupRunning = "backup_running",
    /// The library is still settling.
    LibrarySettling = "library_settling",
    /// Writing the backup failed.
    BackupFailed = "backup_failed",
}

impl ErrorReason {
    /// The reason `reason` names, and [`Unrecognized`](Self::Unrecognized)
    /// for one this side does not know.
    pub fn parse(reason: &str) -> Self {
        let known = Self::ALL
            .iter()
            .copied()
            .find(|known| known.as_str() == reason);
        known.unwrap_or(Self::Unrecognized)
    }
}

impl From<String> for ErrorReason {
    /// The reason a string names, as [`parse`](Self::parse) reads it. Only a
    /// string is a reason.
    fn from(reason: String) -> Self {
        Self::parse(&reason)
    }
}

impl fmt::Display for ErrorReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Reads `details`, refusing a `reason` that is not a string.
fn details<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Map<String, Value>, D::Error> {
    let details = Map::<String, Value>::deserialize(deserializer)?;
    match details.get("reason") {
        Some(reason) if !reason.is_string() => Err(D::Error::custom("a reason is a string")),
        _ => Ok(details),
    }
}

/// `details` as JSON Schema: any members, `reason` among them.
#[cfg(test)]
fn details_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": "object",
        "properties": { "reason": generator.subschema_for::<ErrorReason>() },
        "additionalProperties": true,
    })
}

const PARSE_ERROR: i32 = -32700;
const INVALID_REQUEST: i32 = -32600;
const METHOD_NOT_FOUND: i32 = -32601;
const INVALID_PARAMS: i32 = -32602;
const INTERNAL_ERROR: i32 = -32603;
const APPLICATION_ERROR: i32 = -32000;

/// The `data` of an error: what a client acts on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub struct ErrorData {
    /// What went wrong.
    pub code: ErrorCode,
    /// Whether sending the same call again later may succeed.
    pub retryable: bool,
    /// What the client needs to act on the error, by code, with its reason
    /// as `reason` when it has one. It is an empty object when there is
    /// nothing to add.
    #[serde(deserialize_with = "details")]
    #[cfg_attr(test, schemars(schema_with = "details_schema"))]
    #[cfg_attr(
        test,
        ts(type = "{ reason?: ErrorReason, [key: string]: JsonValue | undefined }")
    )]
    pub details: Map<String, Value>,
}

/// A JSON-RPC error object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS, schemars::JsonSchema))]
pub struct RpcError {
    /// The JSON-RPC number. It says less than `data.code` and nothing
    /// should be decided by it.
    pub code: i32,
    /// For logs and for a person reading them. Never for parsing.
    pub message: String,
    /// What a client acts on.
    pub data: ErrorData,
}

impl RpcError {
    /// An error with this code and message, and no details.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self::numbered(code.rpc_code(), code, message)
    }

    fn numbered(rpc_code: i32, code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code: rpc_code,
            message: message.into(),
            data: ErrorData {
                code,
                retryable: code.retryable(),
                details: Map::new(),
            },
        }
    }

    /// The text was not JSON.
    pub fn parse_error() -> Self {
        Self::numbered(PARSE_ERROR, ErrorCode::Invalid, "the frame is not JSON")
    }

    /// The JSON was not a frame of this contract.
    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::numbered(INVALID_REQUEST, ErrorCode::Invalid, message)
    }

    /// The refusal of a call that needs an optional feature this server was
    /// built without, such as `"Last.fm"`: `unsupported`, never retryable,
    /// with the reason `not_built`.
    pub fn not_built(feature: &str) -> Self {
        Self::new(
            ErrorCode::Unsupported,
            format!("this server was built without {feature}"),
        )
        .with_reason(ErrorReason::NotBuilt)
    }

    /// Adds one entry to `details`. A reason is added by [`with_reason`](Self::with_reason).
    #[must_use]
    pub fn with_detail(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.data.details.insert(key.to_owned(), value.into());
        self
    }

    /// Sets `details.reason`. [`ErrorReason::Unrecognized`] is never
    /// written, so it takes the reason away.
    #[must_use]
    pub fn with_reason(mut self, reason: ErrorReason) -> Self {
        if reason == ErrorReason::Unrecognized {
            self.data.details.remove("reason");
        } else {
            let reason = reason.as_str().into();
            self.data.details.insert("reason".to_owned(), reason);
        }
        self
    }

    /// `details.reason`, if the error has one.
    pub fn reason(&self) -> Option<ErrorReason> {
        let reason = self.data.details.get("reason")?.as_str()?;
        Some(ErrorReason::parse(reason))
    }

    /// The contract's code: what a client acts on.
    pub fn kind(&self) -> ErrorCode {
        self.data.code
    }

    /// [`kind`](Self::kind), with a code this side does not know, from a
    /// newer peer, read as the known code its `retryable` makes it most
    /// like: [`Unavailable`](ErrorCode::Unavailable) when it may pass later,
    /// [`Internal`](ErrorCode::Internal) when it will not. Decide by this,
    /// and relay by it, so a newer code is never mistaken for a refusal.
    pub fn known_kind(&self) -> ErrorCode {
        match self.data.code {
            ErrorCode::Unrecognized if self.data.retryable => ErrorCode::Unavailable,
            ErrorCode::Unrecognized => ErrorCode::Internal,
            code => code,
        }
    }
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.data.code, self.message)
    }
}

impl std::error::Error for RpcError {}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_codes_are_snake_case_and_an_unknown_one_is_read_only() {
        let written: Vec<_> = ErrorCode::ALL
            .iter()
            .map(|code| serde_json::to_value(code).unwrap())
            .collect();
        assert_eq!(
            written,
            [
                "invalid",
                "not_found",
                "conflict",
                "plan_stale",
                "unavailable",
                "forbidden",
                "unsupported",
                "idempotency_mismatch",
                "internal"
            ]
        );
        for code in ErrorCode::ALL {
            assert_eq!(json!(code.as_str()), serde_json::to_value(code).unwrap());
            assert_eq!(
                serde_json::from_value::<ErrorCode>(json!(code.as_str())).unwrap(),
                *code
            );
        }
        // A code a newer server adds is read, and never written.
        let later = serde_json::from_value::<ErrorCode>(json!("transport")).unwrap();
        assert_eq!(later, ErrorCode::Unrecognized);
        assert!(serde_json::to_value(later).is_err());
        assert!(serde_json::from_value::<ErrorCode>(json!({ "future": null })).is_err());
    }

    #[test]
    fn known_kind_reads_an_unknown_code_by_retryable() {
        for code in ErrorCode::ALL {
            assert_eq!(RpcError::new(*code, "").known_kind(), *code);
        }
        let mut later = RpcError::new(ErrorCode::Unrecognized, "later");
        later.data.retryable = true;
        assert_eq!(later.known_kind(), ErrorCode::Unavailable);
        later.data.retryable = false;
        assert_eq!(later.known_kind(), ErrorCode::Internal);
    }

    #[test]
    fn reasons_are_snake_case_and_an_unknown_one_is_read_only() {
        for reason in ErrorReason::ALL {
            assert_eq!(
                serde_json::to_value(reason).unwrap(),
                json!(reason.as_str())
            );
            let error = RpcError::new(ErrorCode::Invalid, "").with_reason(*reason);
            assert_eq!(error.data.details["reason"], json!(reason.as_str()));
            assert_eq!(error.reason(), Some(*reason));
        }
        let later = serde_json::from_value::<ErrorReason>(json!("quota_spent")).unwrap();
        assert_eq!(later, ErrorReason::Unrecognized);
        assert!(serde_json::to_value(later).is_err());
        assert!(serde_json::from_value::<ErrorReason>(json!(3)).is_err());
        let error = RpcError::new(ErrorCode::Invalid, "").with_reason(ErrorReason::Busy);
        assert!(
            error
                .with_reason(ErrorReason::Unrecognized)
                .data
                .details
                .is_empty()
        );
    }

    #[test]
    fn an_error_is_code_retryable_and_details_under_data() {
        let error = RpcError::new(ErrorCode::Conflict, "the queue moved")
            .with_detail("currentRevision", 42);
        assert_eq!(
            serde_json::to_value(&error).unwrap(),
            json!({
                "code": -32000,
                "message": "the queue moved",
                "data": {
                    "code": "conflict",
                    "retryable": false,
                    "details": { "currentRevision": 42 },
                },
            })
        );
        assert_eq!(error.kind(), ErrorCode::Conflict);
        assert_eq!(error.to_string(), "conflict: the queue moved");
    }

    #[test]
    fn only_unavailable_is_worth_sending_again() {
        for code in ErrorCode::ALL {
            assert_eq!(
                RpcError::new(*code, "").data.retryable,
                *code == ErrorCode::Unavailable,
                "{code}"
            );
        }
    }

    #[test]
    fn the_json_rpc_number_follows_the_code() {
        let number = |code| RpcError::new(code, "").code;
        assert_eq!(number(ErrorCode::Invalid), -32602);
        assert_eq!(number(ErrorCode::Unsupported), -32601);
        assert_eq!(number(ErrorCode::Internal), -32603);
        assert_eq!(number(ErrorCode::Forbidden), -32000);
        assert_eq!(number(ErrorCode::Unavailable), -32000);
        assert_eq!(RpcError::parse_error().code, -32700);
        assert_eq!(RpcError::parse_error().kind(), ErrorCode::Invalid);
        assert_eq!(RpcError::invalid_request("no method").code, -32600);
    }
}
