# Contract

The contract is the single wire schema of RPC calls, server-pushed events, errors, and HTTP endpoints that every client uses to talk to `ritornel-server`. Wire types and the method table live in `crates/ritornel-contract`, generated TypeScript definitions live in [`contract/contract.ts`](../../contract/contract.ts) and the same contract as JSON Schema in [`contract/contract.json`](../../contract/contract.json), server handling lives in `apps/server/src/{listener,dispatch,session,media,ticket}.rs` (with `dispatch/lists.rs` serving stateless catalog reads), and the shared Rust client lives in `crates/ritornel-client`.

See [`docs/internals/server.md`](server.md) for server lifecycle, credentials, and receipts, and [`docs/internals/schema.md`](schema.md) for the underlying database tables.

## Schema definition and code generation

Every RPC call is defined once in `crates/ritornel-contract/src/methods.rs` as a type implementing `Method` (`NAME`, `KIND`, `NEEDS`, `LINK_ONLY`, `LINK_ACCESS`, `PLAYER_ROUTED`, `REQUIRES_HUB`, `REQUIRES_CAPABILITY`, `ON_SATELLITE`, `SINCE`, `Params`, `Result`). Both the server dispatcher (`apps/server/src/dispatch.rs`, via an exhaustive `match` over `MethodId`) and `ritornel-client` bind against those same `Method` types so names and payload types cannot drift.

- **Wire conventions:** JSON object fields use `camelCase`; enum values use `snake_case`. Timestamps are Unix milliseconds (`i64`), durations are milliseconds, and every integer fits within JavaScript's 53-bit safe integer range (`number`, never `bigint`). Public IDs serialize as `<prefix>_<32 lowercase hex>` (`EntityId<K>` in `crates/ritornel-contract/src/id.rs`, such as `track_…`, `recording_…`, `artist_…`, `queueentry_…`, `command_…`) in fields named for their kind (`trackId`, `recordingId`, `artistId`, `entryId`). A string with another kind's prefix, no prefix, upper-case hex or a bare UUID is refused as `invalid`, and Swift's `RitornelID` refuses the same strings rather than lower-casing one (`scripts/tests/contract-swift.swift`). A server leaves out a field it has no value for rather than writing `null`, and reads either as absent; a call's params require a field that may be `null` only where `null` clears what it sets (`EditMetadataParams.value`, `RatingSetParams.rating`), and nothing a server writes is both required and `null` (`only_a_param_null_clears_is_both_required_and_null` in `src/tests/wire_rules.rs`, which follows references and unions and takes an opaque payload's `{}` as any JSON). `server.settings` leaves out `backupDir.value` when there is no folder or the caller lacks `folders:manage`, and says what set it either way.
- **Wire rules:** `crates/ritornel-contract/src/tests/wire_rules.rs` checks six rules over the generated schema; the fifth, on enum classes, is under Swift generation below, and the sixth, on required nullable fields, is under Wire conventions above. Every call's params refuse a field they do not know (`#[serde(deny_unknown_fields)]`, `additionalProperties: false` in `$defs.toServer`), as does each variant of params that are an enum, while results and events stay tolerant: a type that would travel both ways is split, as `NoParams` and `Acknowledged`, `SetMediaTargetParams` and `MediaTarget`, and `OpsEntityParams` and `InspectedEntity` are. The rule reaches every object a client sends, however deep (`every_object_a_client_sends_refuses_unknown_fields`): a member or variant within params refuses a field it does not know as well, but for the definitions `TOLERANT_TO_SERVER` names, which are what a hello, `link.ping` and a relayed event carry, and for each relayed variant of `LinkPlayerEvent`, held open one topic at a time. A type a server also writes or keeps at rest, such as `Awake`, `DeviceFormat`, `PlayCursor`, `TimeZonePeriod` or `Filter`, stays tolerant as a type and is read strictly where params hold it, by a `deserialize_with` check (`strict_opt_with` in `crates/ritornel-contract/src/list.rs`, where `check_tagged` also refuses a tag that is not one of the variants' names, since serde would read a number as a variant's index), and is named in `STRICT_WITHIN_PARAMS` in `crates/ritornel-contract/src/json_schema.rs` so that its `toServer` definition refuses one too; a stored row or an answer is still read as the type reads itself (`stored_types_read_unknown_fields_and_params_refuse_numbered_tags`). By the same rule, a variant of params that relays an event (tagged by a `topic` in the contract's `topics`, as `LinkPlayerEvent`'s `playback`, `progress` and `queue` are) stays tolerant. `HelloParams`, the params of `server.hello`, is the one call's params that take a field they do not know, and the rule fails if it ever refuses one: a hello is read before either side knows the other's contract version, so a peer whose range this server shares is greeted whatever field a later contract added, and a peer whose range it does not share is told `unsupported` with this server's range, never `invalid` (`run_hello` in `apps/server/src/dispatch.rs` reads the range from the raw params before parsing them). `POST /v1/link` refuses a field its `LinkRequest` does not know too, but reads the satellite's range from a body it cannot parse before refusing it, so a satellite outside the hub's range is told which side to update (`409`) whatever field it sends, and one inside it is refused with `400` (`advertised_range` in `apps/server/src/link.rs`, and `handle_link` in the mixed-version peer, `crates/ritornel-conformance-server/src/lib.rs`). A time names its unit: an instant ends in `AtMs` (or `AtS` for seconds), a reading of a monotonic clock in `MonoMs`, a duration in milliseconds in `Ms` after what it measures (`durationMs`, `positionMs`), a local date in `Date` and a month in `Month`; a number named like an instant without its unit (`next`, `ended`, `startedAt`) is refused. A size in bytes is a number ending in `Bytes`, so a number ending in `Size` is refused. An entity ID carries a one-word lower-case prefix, and a field holding one, alone or in a list or map, is named `id` or ends in `Id` or `Ids` (`fromPlayerId`, `undoDecisionIds`). A MusicBrainz ID is a string with a UUID `pattern`, named `mb…Id` (`mbReleaseGroupId`, `mbReleaseId`), never an entity ID. A bare row number from `ops.*` ends in `RowId`, and no integer field takes a name an entity ID uses anywhere in the contract. A tagged enum is tagged by `type`, but for an enum of events (`Event`, `LinkPlayerEvent`), which is tagged by `topic` as each event is sent; that no plain field is named `type` is checked over the source by `src/tests/source_audit.rs`, since a schema cannot tell a field from a tag. Each exception is listed as `Type.field` in one `ExceptionClass`, which admits only what it says: `ForeignValue` for a value an outside system mints and Ritornel carries unchanged (a MusicBrainz disc ID, Spotify's `offline_timestamp`, whose unit varies by row), `HeuristicFalsePositive` for a field that already obeys the rule's meaning but not its reading of names (a count of files named `filesWithMusicbrainzId`, an `MM-DD` `day`), and `TemporaryDebt` for a breach that names its issue and fails the test once `CONTRACT_VERSION` reaches the contract it is due by. An exception that matches nothing fails too. The checks read names and JSON types only: a time field whose name has no time word in it, or a misnamed field behind a `$ref`, passes unseen.
- **Stored-at-rest shapes:** `src/tests/stored_at_rest.rs` lists every contract type whose JSON is kept in a database or a data-directory file (`STORED_AT_REST`: device formats, saved queries' `Predicate` and `Query`, `Awake`, `HandoffResult`, `TranscodeOutcome`, `SpotifyStream`, `ServerJson`, `PreparingJson`, `Receipt` and stored command results) and compares a SHA-256 digest of their schemas in both directions, with every type they are made of and without descriptions, to `EXPECTED_DIGEST`. A change to one of those shapes changes what is already on disk, so it fails until a storage migration or version decision is made and the digest is written again. The wire rules hold these types like any other: being kept at rest is no exception to them.
- **TypeScript generation:** `crates/ritornel-contract/src/typescript.rs` uses `ts-rs` (test-only dev-dependency, never linked into production binaries) and `visit_methods` to generate `contract/contract.ts`—constants (`CONTRACT_VERSION`, `MIN_CONTRACT_VERSION`, `ROUTES`, `TICKET_PARAM`, `NONCE_PARAM`, `MEDIA_TOKEN_PARAM`, `CAPABILITIES`, `CAPABILITY_INFO`, `PERMISSIONS`, `TOKEN_ROLES`, `METHODS`, `TOPICS`, `IMAGE_SIZES`, `FILTER_VERSION`), frame types, runtime compatibility helpers (`contractsCompatible`, `can`, `canFeature`, `knownEvent`, `applyServersEvent`), `MethodMap`, `EventMap`, and every reachable wire type. A unit test fails CI if `contract/contract.ts` is stale; `mise run contract` regenerates it. The source audit checks that TypeScript marks fields omitted by serde as optional. A struct, enum, or variant can use `ts(optional_fields)` when every `Option` field has `skip_serializing_if = "Option::is_none"`. Types that also serialize some keys as `null` mark omitted fields individually with `ts(optional)`. A second audit holds every declaration of `contract.ts` to the schema, alternative by alternative (matched by their tags where they have them), through the types an alternative is intersected with or refers to, and for each generic instance, such as `Page_of_TrackRow` against `Page<T>` (`presence_errors` in `src/tests/source_audit.rs`). A type the server writes is typed as `$defs.fromServer` has it, though it is also read, so a member it always writes is required (`TrackSummary.loved`). A type only read is typed as `$defs.toServer` has it, so a member serde may do without is optional: a field read with a `default` takes `ts(optional, as = "Option<T>")`. A plain `Option<T>` field is either optional or nullable, so that leaving it out never stands for `null`: only one named in `NULLABLE_INPUT`, today `LinkHandoffParams`' `load` `snapshot`, carries `ts(optional = nullable)`. A three-state `Patch<T>` field, such as `devices.set`'s `iconKey`, is apart from this rule: left out it keeps the value, and `null` resets it. `library.setRating`'s `RatingSetParams.rating` and `library.editMetadata`'s `EditMetadataParams.value` are required and nullable, read with `deserialize_with = "Option::deserialize"`: `null` takes the stars away or withdraws the edit, and a call that leaves either out is refused as `invalid`, never taken as a clear.
- **JSON Schema generation:** `crates/ritornel-contract/src/json_schema.rs` uses `schemars` (test-only dev-dependency like `ts-rs`, pinned to an exact version because the file's bytes follow it, and without its `preserve_order` feature, which would change `serde_json`'s map for every crate built beside it) and `visit_methods` to generate `contract/contract.json`, for a client in a language other than TypeScript. It holds the constants `contract.ts` has (`contractVersion`, `minContractVersion`, `routes`, `capabilities`, `capabilityInfo`, `permissions`, `tokenRoles`, `imageSizes`, `filterVersion` and the rest), a `methods` row for each call (`kind`, `needs`, `linkOnly`, `linkAccess`, `playerRouted`, `requiresHub`, `requiresCapability`, `onSatellite`, `since`, and `params` and `result` as references), a `topics` row for each topic (`needsAny`, `perPlayer`), references to `Event` and `RpcError`, and every reachable wire type under `$defs`. The types are defined twice, because serde does not read a type as it writes it: `$defs.toServer` holds params and request bodies as the server reads them, where an `Option` or a field with a `default` may be left out, and `$defs.fromServer` holds results, events, errors and response bodies as the server writes them, where only a `skip_serializing_if` field may be. A type that travels both ways is in both. Every ID is a typed `EntityId<Kind>`, inlined as a string with its `pattern` and `x-ritornel-id-prefix` (`<prefix>_<32 hex digits>`); the bare `Id` has no schema, so a wire field cannot hold one. Each `Setting<T>` is named for what it holds (`Setting_of_boolean`), so no name depends on the order the types are met in, the members of every object are in the order of their names, and a description is its doc comment with each paragraph on one line. In `$defs.toServer`, the schema of a field that may be left out also allows `null` where its Rust type is an `Option`: a server reads `null` there as left out (or as the reset, for the `devices.set` fields that tell the two apart). In `$defs.fromServer` it does not, since a server leaves such a field out and never writes `null` there (`without_optional_null` in `json_schema.rs`); only that field's own schema changes, so an array's items that may be `null`, as in `LinkTracks.tracks`, stay so. Swift compares the two directions of a type without that difference, so a model both directions share keeps one declaration. An open word list is written as Draft 2020-12 reads it, so a standard validator takes a word a newer peer adds: `{ "anyOf": [<its words>, { "type": "string" }], "x-ritornel-enum-class": "open" }`, where the first branch is what schemars writes of the words (a `oneOf` of each word's `const` with its description, or a plain `enum`) and the second takes any other string. A closed list is its words alone (`open_words` in `json_schema.rs`; `every_open_word_list_takes_any_word_and_a_closed_one_only_its_own` in `src/tests/wire_rules.rs` evaluates each list against its words, a future word and a number). A generator reads the words from the first branch, as the Swift generator does, and `scripts/contract_schema.py` compares an open list as its words (`named_words`), so a new word is held to the list's class as before. A tagged union open where a server writes it, `Event`, is the exception: an event on a topic this contract does not name fails a standard validator, though every reader here passes over one. A unit test fails CI if `contract/contract.json` is stale, and `mise run contract` regenerates it with `contract.ts`. The wire digest in `contract/contract.version` is taken from `contract.ts` alone, up to the helpers a client runs (`ts-support.ts`: `contractsCompatible`, `can`, `canFeature`, `knownEvent`, `applyServersEvent`), which come last and are not the wire. The frame types (`ts-frames.ts`: `RequestId`, `RequestFrame`, `ResponseFrame`, `EventFrame`, `ServerFrame`) are in it: they are the JSON-RPC envelope, which `frame.rs` writes by hand and the schema does not define.
- `mise run contract` also generates `request_shape_table.rs` from `toServer`. Typed RPC and link-body readers use this static table to require JSON objects and string discriminators in declared properties and array items. Serde and the strict param readers check field names and values. Opaque JSON and raw calls forwarded by a satellite pass through as received. The hello and link readers check version compatibility first.
- **Swift generation:** The same schema produces `contract/RitornelContract.swift`. Swift omits `ops.*` methods and models used only by those methods. It keeps models shared with other calls, events, errors, and HTTP or support types. Rust, `contract.ts`, and `contract.json` carry the full inspection API. Shared models have one declaration. Direction-specific shapes live in `ToServer` and `FromServer`. Fields annotated `x-ritornel-patch: true` use `Patch` for omission, explicit null and a value, and fields annotated `x-ritornel-secret: true` use redacted `SecretString`. An enum or tagged union is closed unless its schema is annotated `x-ritornel-enum-class: "open"`: a closed one is a Swift enum that fails to decode an unknown value, and an open one keeps it as `unrecognized`, with tagged unions retaining the full object. TypeScript types an open enum's values with `(string & {})` beside them, and a closed one with its values alone. `Topic` and `Event` are the exception: TypeScript has one type for both directions, and an open arm on `Event` would stop `switch (event.topic)` narrowing it, so both stay the closed known set that params take and `EventMap` indexes. What a server writes is open instead: `Subscriptions.topics` holds `Open<Topic>`, `EventFrame.params` is an `Event` or an event on a topic the client does not know, and the helper `knownEvent` narrows it to `Event`. The Rust readers agree with the schema: a closed enum's refuses an unknown value and an open one's reads it (`every_enums_class_is_what_its_rust_reader_does` in `src/tests/wire_rules.rs`, over every enum and tagged union, fails on one unlisted, in disagreement in either direction, read as another value of its own, or open in `toServer` but for `ClientKind`, named in `OPEN_IN_TO_SERVER`, which a hello carries). An open word list is declared with `open_enum!` (`crates/ritornel-contract/src/open.rs`): a word this side does not know is read as `Unrecognized` holding the word, and written back exactly as it came, so a value printed (`ritornelctl --json`) or relayed loses nothing. `is_known` tells the two apart, and a server refuses an unknown word where it reads params by it. `Event`, a tagged union, still reads an event on a topic it does not know as one it never writes. The open enums, each with the reason it is open: `ErrorCode`, because a newer server may answer a call with a code an older client does not know, which that client should take as a failure it cannot act on rather than fail to read the response; `ErrorReason`, for the same reason, a level finer; `Event`, with `Topic` where a server writes it, because a client passes over an event on a topic a newer server adds; the greeting's word lists, where a server writes them, because a client reads what a newer server says it supports and passes over what it does not know: `Permission` (a client acts on a permission it knows and passes over one it does not), `TokenRole` (a client shows a role it does not know by its name, and acts on the permissions beside it), and `ListKind`, `SortKey` and `PredicateName` (a client offers only a list, an order or a filter it knows); `ClientKind`, the one list open in what a server reads, because a hello is read before either side knows the other's contract: a server greets a newer client of a kind it does not know, takes it for no kind it knows, and holds it to the bounds of the client's name; the kind is written only to the hello's log line, escaped, and never to a session or a library record (`hello` in `apps/server/src/dispatch.rs`); and the word lists only a server writes that a client shows, passes over, or reads as a hint to read again, deciding nothing else by: `AnswerVerb`, `AutoTrigger`, `BackupReason`, `CoverageUnit`, `CredentialState`, `DeviceAttentionCode` (its `level` carries the severity), `DeviceChange`, `DeviceFamily`, `DeviceMode`, `DeviceNotSent`, `DeviceProbeNote`, `DeviceProblemReason`, `DeviceSpeed`, `FactKind`, `HealthProblemKind` (`HealthProblem.failed` says whether it is a failure), `ImportProblem`, `LayoutMethod`, `LibraryChange` (a client takes one it does not know for a change to what it lists), `ListenNetwork`, `PlayOutcome`, `PlayerKind` (a client claims nothing of how a player of a kind it does not know plays), `SetBy` and `SourceKind` (a client shows a setting's origin or a source's kind it does not know by its word, as `ritornelctl settings` does), `ProviderCapability`, `ProviderWaitCause`, `RequestPriority`, `Shelf` (a client shows an album on a shelf it does not know under a heading of its own), `StreamTier`, `SyncActionErrorCode`, `SyncActionReason`, `SyncRunErrorCode`, `SyncStepName`, `TranscodeBlocked`, `WatchState` and `WatchedKind`. A list a client acts on stays closed, as does one only `ops.*` calls carry (`ActorKind`, `DecisionOrigin`, `OpsDb`, `ReviewCause`, `TableLayer`, `TableObjectKind`), whose mismatch costs only an inspection view; each other closed list a server writes is under "Closed word lists" below, with its reason. A server writes an open word, to a column or to stored JSON, only if it knows it: each place that stores one refuses `Unrecognized` (`known_word` in `crates/ritornel-engine/src/sync/records.rs` for the sync columns; a backup's reason, an automatic scan's trigger, an import's report, an encode's outcome and a link session's role, each where it is written). It reads a stored one back as it is, with no check: `server.db` and `library.db` only roll forward, since a server refuses a database whose migrations it does not know, so a word it does not know is passed on as `Unrecognized`, as one from a newer peer is. Two places do more than pass one on: `server.hello` leaves out a session's role it does not know (see ["Local credentials, sessions, and tokens" in `docs/internals/linking.md`](linking.md#local-credentials-sessions-and-tokens)), and a sync that retries a track whose old file is gone takes an unknown action error code for a cut off, so the play count and rating saved with that action are kept (`pending_replace_carry` and `close_sync_run`). A stored value whose JSON does not read is still an error: the call fails where that value is the answer, and where it is one optional part of a larger answer (`server.status`, a toggle's echo, a list of many), that part is left out and a warning logged, as `watch_status` in `apps/server/src/dispatch/watch.rs` does with a music folder's last automatic rescan. A word list params take as well as answers carry is declared `open_enum!(in_params …)` and named in `OPEN_IN_ANSWERS` in `crates/ritornel-contract/src/json_schema.rs`: `CoverageMeasure`, `CoverageState`, `ListKind`, `Permission`, `SortKey`, `TokenRole` and `Topic`. It is open in `fromServer` and closed in `toServer`, and every params that take it refuse a word the server does not know, by `known` or `check_known` in `crates/ritornel-contract/src/open.rs` (in a saved query's sort and a rule's list, beside the strict reading of params). `every_open_word_in_params_is_refused_when_unknown` in `src/tests/open_params.rs` reads the committed `contract/contract.json`, finds every call whose params reach such an enum, and proves each place it sits takes a known word and refuses an unknown one. An unknown `Permission` grants nothing: `PermissionSet` holds no word it does not know, so no check passes by one and none is stored, and one in a stored session's permissions is ignored. A sync rule's saved query is stored only with words the server knows (`SavedQuery` in `crates/ritornel-engine/src/sync/store.rs`). One read back with another list or order is shown as it is, and planning refuses it rather than choose tracks by it. A filter is a closed type, so a stored rule whose filter does not read fails its own device's answers, and `devices.list`, which reads each device alone by its ID (`sync_target_ids`), leaves that device out. What needs only where a device is and what it is, noticing a device come or go and keeping a new device folder or music source apart from every device's folder, reads only what each device is and where, without its rules, counts or last run (`sync_target_places`), so a rule or run it cannot read holds up no other device. In Swift an open word list is one type in both directions, open, so a model that holds one, such as `Query`, is one model both ways; the server enforces the closed `toServer` params. TypeScript keeps the closed type and opens it as `Open<T>`, which is `T | (string & {})`, on each field only a server writes, such as `Descriptor.permissions` and `ListSupport.sorts` (`ts(as = …)` on the field). A type that goes both ways takes those words as type parameters that default to the closed types, `Sort<K = SortKey>`, `Query<K = SortKey>` and `SyncRuleSpec<L = ListKind, K = SortKey>`, so params stay closed; `SyncRule`, which only a server writes, is generated over them with `Open<ListKind>` and `Open<SortKey>` (bound with ts-rs's `concrete`), so it always has `SyncRuleSpec`'s members and opens only its words (`sync_rule_reads_open_the_words_its_spec_takes_closed` in `src/tests/source_audit.rs`). Generated Swift `Codable` decoders ignore unknown keys (so response shapes stay additive-tolerant and shared types such as `AlbumRef` stay unified); strict unknown-field rejection for requests is enforced by the server's Rust deserializers and `toServer` JSON Schema.
- **Open values:** Five places in answers hold a whole value of a tagged type that a newer server may write in a way an older client cannot read, as `OpenValue<T>` (`crates/ritornel-contract/src/open.rs`): `ArtworkOffers.target` (`ArtworkTarget`), `Job.target` (`JobTarget`), `Profile.target` (`Target`, in `server.status` and `server.settings`), `DeviceSettings.format` and `DeviceFormatOffer.format` (`DeviceFormat`), and each of `DeviceDetail.rules` (`SyncRule`). The reading rule: only a JSON object is read; it is read as `T` where `T` reads it, and is otherwise kept whole as `Unrecognized`, whether its tag is one this side does not know or its body is one it cannot read under a tag it does; anything but an object is refused. It is written back as it came, so `ritornelctl --json` and a relay lose nothing, though a known value still drops a member its type does not name. `T` itself stays closed, as params and storage read it: `SetDeviceParams.format` is `DeviceFormat` and `SetDeviceParams.rules` is `SyncRuleSpec`, a stored `format_json` or saved query is read as the closed type, and the server's own answers only ever hold `Known`. `DeviceDetail::rule_specs` gives the rules to send back with `devices.set` only when every one is read, because the list is replaced whole; a client holding a rule it cannot read changes no rule (`ritornelctl devices set --rules` refuses, the desktop app shows the rule in its place as one it cannot show and locks adding, editing, moving and removing), while every other setting still changes. In the schema an `OpenValue` is inline where it sits, as `anyOf` the closed definition's `$ref` and `{ "type": "object" }`, marked `x-ritornel-enum-class: "open"`, with no definition of its own; the closed definitions stay unmarked. TypeScript writes `OpenValue<T> = T | { readonly [member: string]: unknown }`. For each tagged union an `OpenValue` holds, `OPEN_TAGS` (written by `open_tags` in `crates/ritornel-contract/src/typescript.rs` from the schema) says what this version reads of it: each `type` it knows, and within each, every required member that is itself a tagged union, however deep, or a closed list of words. The guard `known(value, OPEN_TAGS.DeviceFormat)` checks a value against that and narrows it, so a known tag holding a codec or an MP3 mode this version does not know is not narrowed; members of other kinds are not checked. Swift's `OpenValue<Known>` (`crates/ritornel-contract/src/swift-support.swift`) reads by the same rule as Rust, and its `JSONValue` keeps a whole number above `Int64.max` exactly, as `unsigned`. Why the inner types stay closed: a type reached in an answer only through an `OpenValue` takes a new variant or word from a newer server without breaking an older client, since that client keeps the whole value it cannot read; marking the inner type open would instead let a new value through a closed `match` deep inside a value the client believes it read. `src/tests/open_values.rs` fails if any type held at these positions (`ArtworkTarget`, `JobTarget`, `Target`, `DeviceFormat`, `DeviceLossyTarget`, `Mp3`, `SyncRule`, `Query`, `Filter`, `Predicate`, `Sort`, `DeviceRole`, `DeviceUnit`, `Vbr`, `DeviceHiRes`) is reached in an answer any other way, or if an `OpenValue` sits anywhere but these positions, and reads answers a later server writes (`src/tests/later-answers.json`, read in Swift by `scripts/tests/contract-swift.swift` too); `src/tests/open_params.rs` proves that every params path to a tagged union refuses one tagged with a `type` the server does not know.
- **Closed word lists:** Every word list a server writes outside `ops.*` that stays closed, and why. A word added to one breaks every client at the floor, so it waits for the floor to be raised past it.
  - *A choice a client sends back:* a client offers the words as choices and a server refuses one it does not know in params, so a client that read a word it cannot send would offer what no server takes. `DeviceChoice` (a conflict's resolution), `DeviceLogClock`, `DeviceOnConnect`, `DeviceOnLibraryChange`, `DevicePurpose` and `DeviceWhenFull` (a device's settings), `RecordType` (a filter's predicate, MusicBrainz's primary types), `Repeat` (`playback.set`, and a handoff's snapshot), `SyncActionKind` and `SyncActionState` (the filters of `devices.actions`) and `LogLevel` (`ops.logs`' filter, and the setting a client shows).
  - *Beneath an open value:* a list or union an answer holds only beneath an `OpenValue` position stays marked closed, as params and storage read it, and may still grow: a client that does not know a word there keeps the whole value as one it cannot read and sends none of it back (see Open values above). `DeviceRole` and `DeviceUnit` are a sync rule's, wrapped whole as `OpenValue<SyncRule>`, so a rule of a role or unit a client does not know is one it shows as unreadable and leaves its rules unchanged over; `DeviceHiRes` and `Vbr` are a device's format's, wrapped whole as `OpenValue<DeviceFormat>`, so a format of one is one it shows as unknown and replaces only with one it reads.
  - *A satellite sends it to its hub:* a hub reads the words in a satellite's hello, its pings and the player events it relays, so a hub at the floor must know every word a satellite writes. `OutputMode`, `OutputProblemReason` and `PlaybackStatus`. A new reason for an output's problem is written as `reason` left out and said in `detail` until the floor is raised past it.
  - *A state a client waits on or acts by:* the next step is the client's, and a state it does not know leaves it unable to tell waiting from done. `JobState` (whether a job is still to end), `ReceiptStatus` (whether a command's work is done or still to wait for), `SyncRunState` and `SyncStepState` (whether a run or a step goes on), `DeviceActivity` (what a device is busy with, and so what a client may start on it), `DeviceSetup` (whether a client offers to set a device up), `DeviceOutcome` (whether a run succeeded, failed or stopped), `ObservationTaken` (whether a satellite's listen leaves its outbox: a hub's answer it must not guess), and `LookupOutcome` (whether a disc is settled or may be asked about again).
  - *A severity:* an unknown one would be shown as no more serious than one a client knows. `DeviceAttentionLevel` (whether a device waits for a person, or failed), `HealthStatus` (`/v1/health`'s one word, always `ok`, which a monitor reads as up only when it is) and `ProposalChange` (how much a yes to a candidate changes, from adding an ID to moving files: a client could not say what a yes to one it does not know would do).
  - *Fixed by nature:* the words are all there can be. `CopyRole` (the master, or a copy made from it), `DeviceBasis` (measured now, or as last seen), `DeviceHow` (a file's audio as it is, encoded, or resampled), `DeviceKind` (a portable player, or a folder: a client offers what is particular to a folder, such as finding it again, by it), `DeviceLogging` (on, off, or not said), `ReplayGain` (none, the track's or the album's, as the tags give) and `ServerRole` (unassigned, hub or satellite: which calls a server answers itself follows from it).
- **Compatibility checks:** `contract/version.toml` records the minimum supported version (`min_contract_version`, mirrored by `MIN_CONTRACT_VERSION`) and release floor commit. Generation leaves this file untouched. The checker computes the digest of the schema, TypeScript wire fingerprint and replica DDL for each revision. `mise run contract-version` compares the current contract with the trunk merge-base and with the pinned release when present. Every enum and union is closed unless annotated `x-ritornel-enum-class: "open"` (`enum_class` in `scripts/contract_schema.py`, which refuses any annotation but the strings `"open"` and `"closed"`): in `fromServer`, adding a value to a closed one breaks every supported client and only an open one takes a new value, as does a `fromServer` definition an answer reaches only through an `OpenValue` in the old contract (`open_only_refs` in `scripts/contract_schema.py`, which takes each support or route body in `SUPPORT` as a root of its own), while removing a value, changing a type or requiring a member still breaks it, and one also reached elsewhere, such as `AlbumRef` or `RecordType`, stays as it is marked; in `toServer`, a new value stamped with `x-ritornel-since` keeps the floor whether the enum is open or closed, because a client sends it only to a server at that version, and an unstamped one breaks. A plain `enum` is compared as the union of its values, as schemars writes it once a value is documented or stamped (`schema` in `scripts/contract_schema.py`). Opening or closing an enum is itself a breaking change. Every method row in `methods!` carries its introduction `since` version, and optional input fields added above the floor carry `x-ritornel-since`. New routes use `{ "path": ..., "since": N }`. Routes present at the floor stay plain strings. A wire change confined to `ops.*` methods (including metadata such as `needs`, `linkOnly`, and `onSatellite`) or their exclusive types follows the same `CONTRACT_VERSION` bump rule. It can keep `MIN_CONTRACT_VERSION` in place because a mismatch affects only the corresponding console inspection view. For other breaking changes, including changes that break a shared type, raise `min_contract_version` in `contract/version.toml` above the incompatible version.
- **Decoupled from engine types:** Contract types live in `ritornel-contract` (which has zero workspace dependencies) rather than exposing `ritornel-engine` structs directly, so internal refactors do not break wire compatibility.

`server.status` and `server.settings` report the effective profiles, encoder capabilities and cache usage under `transcode`. A session with `server:manage` on the hub can encode tracks into the cache or prune it. Command receipts identify durable jobs, and `jobs.get` returns what came of each track. See [Transcoding](transcoding.md).

## Transport, routes, and authentication

The server exposes a single HTTP/1.1 listener (`apps/server/src/listener.rs`), on loopback or, with `--listen private:<port>`, on the private network (see ["Process lifecycle" in `docs/internals/server.md`](server.md#process-lifecycle)), with bounded concurrent connections (`Bounds::max_connections`), header read timeout (`Bounds::header_wait`), and a 16 KiB request header cap (`MAX_HEAD_BYTES`). A socket write or flush that stays blocked for 60 seconds ends the connection. While Hyper serves HTTP this releases the listener admission slot. A successful track GET from an external renderer at `/v1/stream/{token}/{name}` may stay paused while its grant is live. Revocation ends even a blocked write. Covers, rejected requests, and satellite master pulls use the ordinary deadline. After a WebSocket upgrade the transport owns the socket and its separate session limit. Its writes retain the 60-second bound, alongside the session heartbeat and shutdown rules.

| Route | Method | Auth | Purpose |
|---|---|---|---|
| `/v1/descriptor` | `GET`, `HEAD` | None | Returns `PublicDescriptor` so a client can verify server identity before sending a credential. It carries the server's Ed25519 `publicKey`, its `(contractVersion, minContractVersion)` range, and with `?nonce=` (16 to 64 bytes as hex) a `proof`: the signature of `descriptor_proof(serverId, contractVersion, minContractVersion, nonce)`, so a caller that pinned the key knows the holder answered and signed its advertised range. |
| `/v1/health` | `GET`, `HEAD` | Bearer (`status:read`), loopback or TLS | Returns `{ "status": "ok" }`. |
| `/v1/ticket` | `POST` | Bearer (no `Origin`), loopback or TLS | Exchanges a credential for a single-use `SocketTicket` (`Cache-Control: no-store`). |
| `/v1/ws` | `GET` | Bearer or `?ticket=` (no `Origin`), loopback or TLS | WebSocket upgrade carrying JSON-RPC 2.0 text frames. |
| `/v1/images/{imageId}/{size}` | `GET`, `HEAD` | Bearer (`library:read`, loopback or TLS) or `?token=` | Immutable JPEG cover art at a fixed size bucket. |
| `/v1/audio/{trackId}/{sourceItemId}/{revision}` | `GET`, `HEAD` | Bearer, link session with `library:read` only, over TLS | A master, for a satellite to play, as `link.copies` named it. |
| `/v1/cache/derivative/{key}` | `GET`, `HEAD` | Bearer, link session with `library:read` only, over TLS | Encoded audio with its exact byte count. |
| `/v1/link` | `POST` | Invite secret in the body, over TLS (no `Origin`) | A server joining this hub as a satellite: trades a `LinkRequest` for a `LinkGranted` link-session token. |
| `/v1/stream/{token}/{name}` | `GET`, `HEAD` | Renderer capability token (+ IP match for `track.*`) | Serves audio and cover art to LAN UPnP renderers over plain HTTP while the grant is live. |

Every route is served over plain HTTP or over TLS pinned to the server's identity key, which the connection's first byte chooses (see ["Listener and transport boundaries" in `docs/internals/linking.md`](linking.md#listener-and-transport-boundaries)). One shared credential-transport gate (`apps/server/src/listener/auth.rs`) guards every route and fallback path: owner credentials and `/v1/ws?ticket=` are accepted strictly over loopback or TLS, while link session tokens and `POST /v1/link` require TLS everywhere (including loopback). Over plain HTTP, a link token on any route in a header or query slot (including percent-encoded query names or values) is revoked immediately before responding (`401` on loopback or on off-loopback media-token query slots, `403` on off-loopback credential slots, and `409` or `403` on `POST /v1/link`); `POST /v1/link` over plain HTTP withdraws any live invite secret in its bounded body and returns `409` (or `403` when carrying an `Origin`). Plain HTTP off loopback admits only `GET`/`HEAD /v1/descriptor`, session-scoped media-token fetches on `GET`/`HEAD /v1/images/…` (`401` without `WWW-Authenticate: Bearer` when missing or invalid), and capability-scoped renderer streams on `GET`/`HEAD /v1/stream/…`; bearer headers, socket tickets, and all other routes return `403` (spending any socket ticket sent in cleartext off loopback in any credential slot).

All routes except `GET`/`HEAD /v1/descriptor`, `POST /v1/link`, and capability-scoped `GET`/`HEAD /v1/stream/…` require authentication (`401 Unauthorized` with `WWW-Authenticate: Bearer` on failure over loopback or TLS, including unknown paths and unsupported methods with `Allow` stripped so unauthenticated callers learn nothing about what exists). Credentials are checked in memory against loaded verifiers in constant time (`subtle::ConstantTimeEq`), never touching disk or SQLite on async worker threads. Every read-only HTTP route accepts `GET` and `HEAD` with matching status and headers and an empty body on `HEAD`.

On both cache routes the key is a 64-digit hexadecimal digest. A valid link receives `400` for a malformed key and `404` for a missing entry in that layer. A valid local credential receives `403`. A single satisfiable byte range returns `206` with `Content-Range` and the selected `Content-Length`. An invalid or unsatisfiable range returns `416` with `Content-Range: bytes */<size>`.

### Query-string credentials and origin checks

Native clients (`ritornel-desktop-gpui`, `ritornelctl`) authenticate with `Authorization: Bearer <token>`. Clients that cannot attach headers to WebSocket upgrades or `<img>` requests use scoped, memory-only query-string credentials instead of ever placing the session token in a URL:

- **Socket tickets (`apps/server/src/ticket.rs`):** `POST /v1/ticket` issues 32 random bytes (64 lowercase hex digits) valid for one `GET /v1/ws?ticket=<ticket>` upgrade within `Bounds::ticket_life` (default 10 s), capped at 64 waiting tickets (oldest evicted when full). Redeeming a ticket consumes it immediately regardless of whether the upgrade succeeds. `POST /v1/ticket` rejects any request carrying an `Origin` header (`403 Forbidden`), and no route answers CORS preflight (`OPTIONS`), so arbitrary web pages cannot obtain tickets.
- **Origin check on `/v1/ws`:** A WebSocket upgrade with no `Origin` header (native clients) is allowed. An authenticated upgrade carrying an `Origin` header is rejected (`403 Forbidden`), whether it authenticated with a bearer header or a ticket, so no browser page opens a socket; an unauthenticated one gets `401` first. When the ticket is what authenticated the refused upgrade, it is spent all the same; a valid `Authorization` header is tried first, and leaves any ticket beside it unused. `POST /v1/ticket` and ticket authentication on `/v1/ws` stay available to clients that send no `Origin`.
- **Media tokens (`apps/server/src/media.rs`):** `media.token` returns a session-scoped 64-hex-digit token valid only on `GET` and `HEAD /v1/images/...?token=<token>` for the lifetime of that WebSocket session, revoked when the session closes.

### Link sessions

A hub links a satellite with a one-time invite (`link.invite`): an `InviteLink` (`ritornel://link/<hubId>?key=<publicKey>&route=<host:port>…#<secret>`) valid for ten minutes and kept in memory only. `link.invite` defaults to `TokenRole::Satellite` and may name a different `role` or explicit `permissions` subset, requiring both `library:read` and `status:read` while refusing any permission the caller does not hold as well as hub-machine administration permissions (`folders:manage`, `server:manage`, `services:connect`, `access:manage`). The joining server (`link.manage` with `type: "join"`) dials only private routes, over TLS pinned to the invite's key, checks the hub's descriptor `proof` against that key and checks symmetric contract compatibility `(contractVersion, minContractVersion)`, and posts a `LinkRequest` to `POST /v1/link` on another such connection with the secret, its server ID, its public key, both `contractVersion` and `minContractVersion`, and a signature of `link_request_proof(hubId, serverId, contractVersion, minContractVersion, secret)`, so a join read on its way cannot be sent again as another server or another contract range. The secret is what lets a server join, so it travels only inside TLS, and a hub withdraws an invite whose secret came to it over plain HTTP, from the moment it has the request. The hub serializes link grants and refuses an invalid or incompatible contract range (before redeeming the invite), saying which side is older and so which to update, a missing or wrong proof, a server ID already linked under another key (checked before consuming the invite), a spent or expired secret, and a request that names an `Origin`; otherwise it registers the satellite in the library and issues a link session (`apps/server/src/dispatch/link.rs`).

A link session knows its satellite (`Session::peer`) and holds the `SessionGrant` carried by its invite (persisted in `server.db`'s `session` table as `role` and `permissions_json`). It authenticates on the socket upgrade with the bearer token, over TLS, never with a ticket. It may call only what the registry permits across a link (`LinkAccess` and `from_a_link`, see "What a link carries" in [`docs/internals/linking.md`](linking.md#hub-and-satellites)): satellite link sessions holding the required permissions may call satellite-to-hub `link_only` methods (`link.tracks`, `link.copies`, `link.observation`, `link.event`, `link.ping`, `link.renew`, `link.confirm`) or fetch `/v1/audio/*` and `/v1/cache/*`, while `link.handoff` is accepted only from the verified hub on the satellite's presence connection. Once a satellite that joined again uses its new session, the sockets of the one before close.

A link changes with `link.manage` (`type: "join" | "unlink" | "rotate"`), needing `access:manage`, refused on a link session, and answering with a `Receipt` plus the server's `LinkStatus` (`LinkManaged`). Sent again with the same key, each action answers with the link as it then is and changes nothing.

- **`join`** on a satellite of the invite's hub replaces its link. It answers `conflict` with the reason `another_hub`, `another_key` or `another_library` when the invite is not of the hub and library this server is linked to, with `link_changed` when this server's link changed while the hub answered, and with `refused` when the hub does not take it.
- **`unlink`** takes `serverId` on a hub (`invalid` without it, `not_found` when no such satellite is linked), and on a satellite none or its hub's ID (`not_found` for any other). It answers `conflict` with the reason `not_linked` on a server with no link.
- **`rotate`** on a satellite calls `link.renew` on its hub with a new `commandId` and `proof`, the signature of `link_renew_proof(hubId, serverId, sha256(token), commandId)` by the key it joined with, and gets a `token` it keeps; then `link.confirm` on a connection opened with that token. It answers `unavailable` with the reason `rotation_unconfirmed` when the new token is kept and the hub did not answer the confirmation. It answers `conflict` when the link ends or is made again meanwhile. `link.renew` answers `forbidden` for a wrong proof and for a session that has been revoked, and `conflict` with the reason `attempt_used` for a `commandId` it answered before.

See ["Ending and renewing a link" in `docs/internals/linking.md`](linking.md#ending-and-renewing-a-link) for what each revokes, closes and keeps.

A satellite forwards library reads and writes (including `library.scan` on existing hub roots) to the hub, and every `devices.*` call but `devices.addFolder`, while refusing calls that manage hub folders, transcode caches, or Last.fm credentials with `unsupported` (`hub_only`).

A satellite sends `link.event` on its current player presence connection. The params name a `topic` of `playback`, `progress`, `queue`, or `began`. The first three carry the same fields as the corresponding client event. The hub takes the player ID from the authenticated session and overwrites any player ID in the payload. A `began` report carries `trackId` and `durationMs` for each track start, including repeat-one. `link.event` is internal to the link. Presence summaries continue to travel in `link.ping`. On connection and after the live buffer overflows, the satellite sends its current playback state, queue revision and current entry's position before continuing with new reports. Missed track starts are lost. A refresh never creates a `began` report.

### Satellites

A satellite (`apps/server/src/uplink.rs`) answers its own status, settings, events, player and queue, link and backups, and forwards every other call to its hub unchanged, on a hub connection of the client session's own, with the client's request IDs. That connection is opened on the session's first forwarded call or subscription, subscribed to those of the hub's `library`, `jobs`, `players`, `devices` and `providers` topics (`HUB_TOPICS`) that the session holds, and closed with the session; the hub's events on them go to that session alone. Unsubscribing from those topics unsubscribes the connection at the hub too. When the hub closes the connection, as it does when it stops, the satellite lets it go; if the session still follows any of those topics or has something in [focus](#focus), a new connection is opened and subscribed when the hub begins to answer again, before the satellite's `servers` event says it is back, or at the next ten-second check if the hub was back before it was missed, after which the satellite sends a `servers` event to the restored sessions (and likewise after a link-token rotation) so clients subscribed to `servers` reconcile state missed during the gap. A session that subscribes while the hub is away, or whose subscription at the hub fails on its connection, is subscribed the same way. Where each call is answered is the `ON_SATELLITE` column of the method table (`OnSatellite`: `Local`, `Forward` or `Refused`), which every method fills in, so a new call cannot go unplaced. Calls that are about something on the hub's machine (`HubOnly`: the library's folders, the transcode cache, a folder to sync to, the Last.fm account) are refused with `unsupported` and the reason `hub_only`. Covers are fetched from the hub with the link session, over TLS on the route where the hub last proved its key, and kept in the satellite's cover cache.

Each connection resolves the hub's routes again (at most eight; a route may be a name), tries what they give this network first and a tailnet last (see ["Hub and satellites" in `docs/internals/linking.md`](linking.md#hub-and-satellites)), over TLS pinned to the hub's key at each address, and presents the link session only once the handshake has proved it; `server.hello` on that connection then confirms the hub's ID, that it is a hub, and its contract version. A connection gets three seconds to resolve a name, four at each address and a call eight; a lost connection is replaced once at once, but after a wait ran out only for a `playback.pause` or a `playback.stop`, which is then sent again. While the hub does not answer, a forwarded call fails with `unavailable`, reason `hub_unreachable`, the hub's name and `sinceAtMs`, and for two seconds after a failed try without trying again. `server.status` on a satellite reports the hub's library ID as its `library`, with a revision of 0, since a status answers without waiting on the hub (`ritornelctl status` leaves the revision out there), and a `hub` (`HubStatus`) with `answers`, `sinceAtMs`, `route` and `problem`. A satellite says hello to its hub with `ClientKind::Server`. It tells its own clients each time the hub begins or stops answering, with a `servers` event, on which they read `server.status` again for its `hub`, and pings the hub every ten seconds with `link.ping`, saying whether it plays, so that a hub that went while nothing was asked of it is found out (`uplink::follow`). Whether it plays is read from a flag each call and tick sets as it lets the player go (`Core::playing`), never by waiting on the player: the ping runs on the async runtime, and a call that holds the player may itself be waiting on that runtime for the hub.

A satellite's listens reach the hub with `link.observation`, keyed on the satellite's player endpoint and the listen's ID, so a resend is `duplicate` and a differing one is `conflict` and kept beside the first in `history_ingest_conflict`. The hub takes them from a link session only, for that satellite's own player, of the current `LISTEN_RECORD_VERSION`, and with every number within 2^50. A record of a later or an older version is `unsupported`, which the satellite keeps to send once the two share a version. A hub stores the record as it read it, with a capture or platform word it does not know as `other`, so a new `CaptureHardwareKind`, `CapturePlayedVia` or `Platform` word raises `LISTEN_RECORD_VERSION` (`capture_context_words` in `crates/ritornel-store/src/history_record.rs` pins them).

### Player presence

`players.list` lists the local player, the linked satellites that last announced a player, and the hub's external players ("Hub and satellites" in docs/internals/linking.md). Each row has an opaque `playerId`, its `kind`, the driving `serverId`, a name, `isLocal`, `reachable` and the Unix timestamp `sinceAtMs` for that reachability. A reachable row has its playback status, the title while a track is playing, paused or buffering, and the output after it opens. An away row keeps its identity and name, and an external player's keeps its status and output too. On a satellite the call returns the hub's list with the local row marked. When the hub cannot answer it returns just the local player, if any.

- **`kind` (`PlayerKind`)** says what drives the player: `server` for a Ritornel server through an output of its own, whether it is a hub, a satellite or linked to none, and `external` for a network device a hub drives. It is the same whichever server is asked, where `isLocal` marks the row of the server called.
- **`fixedVolume`** is true for a player whose volume cannot be set, and left out otherwise. A `playback.set` with a `volume` for such a player is refused whole with `invalid` and reason `fixed_volume`; one with `muted`, `shuffle` or `repeat` alone is not. **`externalSource`** names what a device plays that Ritornel did not send it. Both are for external players.
- **`output`** holds a `mode`: `shared` for an output of the driving server's, `direct` for a device that fetches each file and renders it itself. Its `problem` has `beganAtMs` and `detail`, a `reason` (`lost`, `taken_over` or `unreachable`) where that is known, and for `taken_over` the `source` the device names. `playback.get` and `playback` events carry the same `output`.

The satellite's presence connection identifies itself in `server.hello` with `presence.hasPlayer`, `presence.sendsNowPlaying` and its initial `presence.player` summary. Subsequent state changes travel in `link.ping.player`. The hub takes identity from the authenticated link. Each change to the visible places or their state sends a `players` event, a hint to read the list again. Every hub in this contract advertises the `players` capability. A linked satellite includes it in its first descriptor, even when the hub is away and only the local fallback is available.

### Routing playback and queue calls

Single-player playback and queue methods accept an optional `playerId` from `players.list`. Omitting it uses the player on the server the client connects to. A satellite sends calls for another player up to the hub. The hub handles its own target, and an external player it runs, locally. For a linked satellite with a player, it removes `playerId` and sends the call with its original `commandId` on that player's current presence connection. Receipts belong to the player, so a retry there returns the same receipt. Any session with `playback:control` may route these calls.

For a remote `playback.play` or `queue.edit` `add` with `PlaySource::Query`, the hub resolves the query in order, omits gone songs, resolves `startTrackId` to a start index (or returns `not_found` if absent), defaults the context to `query`, and sends `player.loadTracks` (marked `linkOnly`, `hub_to_satellite`) carrying `commandFingerprint` (the normalized original command fingerprint) to the satellite player. For a query over 20,000 rows, the hub still forwards the original command to the satellite first so an already-stored command receipt can replay idempotently across reconnects; if the satellite has no matching receipt it returns the hub's `invalid` error, or `unavailable` if the satellite is unreachable. Rewritten requests whose resolved JSON payload exceeds the 1 MiB message limit fail with `invalid` directly before forwarding. The hub caches rewritten calls on `Core` for three minutes per `(player, commandId)` (up to 32 entries and 2 MiB) so retries across session reconnects send the exact resolved `player.loadTracks` payload without drift, while `commandFingerprint` lets the satellite match the same command receipt even after cache eviction or track retirement; reusing a command ID with different params returns `idempotency_mismatch`.

For a remote `PlaySource::Tracks` call whose tracks all exist in the hub library, the hub similarly rewrites to `player.loadTracks` so the satellite can load the known IDs in one write without re-validating them over the link. Only authenticated hub-to-satellite link calls may call `player.loadTracks`; ordinary client sessions are refused with `forbidden`.

The hub releases its stores before waiting up to four seconds for the player's answer, within the satellite's eight-second wait for its hub. The satellite handles the request separately from its socket reader so it can read track details back from the hub while answering. It accepts the declared single-player playback and queue methods and rejects a forwarded call containing `playerId`. A missing player returns `unsupported` with reason `no_player`. An away player or a missed answer returns `unavailable` with reason `player_unreachable`, its `name` and `sinceAtMs`. A missed answer leaves the outcome unknown. Retry a command with the same `commandId`. A full request queue refuses the call with `unavailable` and reason `player_busy`.

### Moving playback

`playback.move` takes `fromPlayerId` and `toPlayerId` from `players.list`, the current `entryId` at the source, and a `commandId`. Either server accepts it from any session with `playback:control`. The hub coordinates it even when both players are satellites. Equal targets, a stopped source, a stale entry or a snapshot too large for a single frame return `invalid`. An overlapping move may return `unavailable`. Retry with the original `commandId`.

The hub gives the source three seconds to pause and the destination three seconds to accept the queue. The `done` receipt means the destination has written the queue. Sound can start later. The hub then releases the source in the background, including after a reconnect or hub restart. A refused load leaves the source paused with its queue. If the load answer was lost, the hub checks the destination's receipt before releasing anything.

`link.handoff` carries the internal `take`, `load` and `release` steps on the satellite's verified connection to its hub. Ordinary client calls are forbidden. The hub calls its own player directly. See [Queue and session](playback.md#queue-and-session) for the snapshot and listen recording.

### Media target

`playback.setMediaTarget` says which player the OS media controls of the server's own machine show and control: a `playerId` from `players.list`, or none for the server's own. It needs `playback:control`, is always answered by the server called, and is never forwarded: a satellite answers it itself. A session that does not hold that machine's local credential, such as a link session, gets `forbidden`. A hub returns `not_found` for a player that is neither linked to it nor one of its external players. Both checks are the same on a server with no media session. The result holds the `playerId` the controls follow after the call, which is none on a server with no media session. Nothing is written, so the call takes no `commandId` and the choice ends with the server. See [OS integration](playback.md#os-integration) for the calls that set it implicitly and what ends it.

### Transport-neutral dispatcher

`Core::receive` enforces `MAX_MESSAGE_BYTES` (1 MiB) and full JSON text decoding (`Frame::decode`) on every transport—both the WebSocket transport (`listener.rs`) and the in-memory transport (`apps/server/src/memory.rs`)—handling malformed replies, notifications, and replies to hub calls immediately and returning requests to `Core::dispatch_request_async`, which answers each `Request` without knowing anything about sockets. Embedded clients and contract tests can connect over channels.

Handlers await satellite uplink forwarding, remote player and diagnostic routing, outbound HTTP, session-turn calls, `events.subscribe`/`unsubscribe`, and `players.list` natively on Tokio, while running SQLite, disk, device, and local player handlers on Tokio's blocking pool; outbound replies, pushed events, and outbound pings keep flowing throughout. Ordinary requests on a session run one at a time in arrival order among themselves. Because the server pauses reading incoming socket frames while an ordered call is running, while a call waits for the reads beside it (below: a hub's heavy reads, and any read on a satellite) and while its queue of those is full, clients must not expect a Pong to their own Ping during these; instead, the server sends no pings before `server.hello`, pings every greeted non-presence session every 15 seconds, and pings presence sessions every 5 seconds (disconnecting presence sessions after 15 seconds of silence). Once a session has greeted, slow calls (`dispatch::is_slow_call`: `devices.eject`, `devices.forget`, `devices.formats`, `curation.lookup`, `identification.choose`, `identification.compare`, `identification.editions`, `identification.search`, `lastfm.signInFinish`, `link.manage`, `playback.move`, `players.list`, `server.backup`, `history.export`, `history.rebuild`, `ops.runtime`, `ops.logs`) start only after any earlier ordered call has finished, but later calls may overtake them and two slow calls have no defined ordering between them; clients must await a slow call's reply before sending a call that depends on its effect. Slow calls are bounded per session (`MAX_SESSION_SLOW_CALLS`) and across the server (`MAX_SERVER_SLOW_CALLS`), including calls detached when a session closes; exceeding either limit returns retryable `unavailable` with reason `too_many_calls`.

Heavy reads (`dispatch::is_heavy_read`: `library.stats`, `library.coverage`, `library.coverageSubjects`, `library.search`, `ops.identityReview`, `history.songs`, `history.artists`, `history.albums`, `history.span`, `history.search`) can take tens of milliseconds or more on a large library, so once a session has greeted they run beside its other calls too:

- **Start:** One starts only after every ordered call sent before it has finished, so it sees what they wrote.
- **Overtaking:** The replies to later calls may come before its reply, those to playback commands above all. Clients match replies by `id`.
- **Order kept:** They run one at a time (on a satellite see below) and are answered in the order they were sent, so an answer to a repeated read is never older than the one before it. On a hub a command that is not for a player (`dispatch::waits_for_reads`: every `Command` without `playback:control`) waits for the heavy reads sent before it, so none of them is answered after it.
- **Bounds:** They are queued and never refused with `too_many_calls`. On a hub one runs beside at most one ordered call, so a session can hold two of a database's four read connections where ordered calls alone hold one. When 32 of a session's wait (`MAX_WAITING_READS`), the server reads no more of its frames until one starts. When a session closes, those that wait are dropped, and those that run go on to their end. A satellite has up to eight of a session under way at the hub (`MAX_READS_AT_HUB`). That bounds neither the answers that wait to be sent to a slow client nor the size of one.
- **On a satellite:** Any read may wait for the hub, and so may a call that changes only the session, such as `events.subscribe`, so each `Query` and `Session` call that is not a slow call takes the place of a heavy one (`Core::reads_beside`). A subscription so keeps its place among the reads: what was sent before it is answered before it, and what is read after it was read once it was in force. Up to eight that go to the hub unchanged are under way at once (`MAX_READS_AT_HUB`), sent and answered in the order they came. At the hub an ordinary one may overtake a heavy one, but none overtakes another of the same method. One that the satellite answers itself, or a subscription, is under way alone. A read is given up after eight seconds (`HUB_CALL_WAIT`) if the hub has answered nothing on the connection meanwhile. Otherwise it waits eight more, as it may be waiting its turn at the hub. Any other call is given up after its eight seconds, whatever the hub has answered. The first call to be given up lets the connection go, and a read is sent again on a new one unless it was that call. Each read has its own eight seconds, so one sent 7.9 seconds after the first on a dead connection is sent again after 15.9, and a command that waits for it is carried out no sooner. Reads sent again after a connection was lost may reach the hub in another order, so there alone an answer to a repeated read can be older than the one before it. A session that follows `servers` and the hub's events is sent a `servers` event once the hub answers again, as after any lost connection. Every other call waits for the reads before it, except one that only pauses or stops a player, or sets only its volume or muting (`dispatch::passes_reads`), as none of these starts a song. One for a player other than the satellite's own may so go out on a connection that has died with a read on it. If its answer does not come in time, a pause or a stop is sent once more on a new connection, and its `commandId` keeps it from being carried out twice. A volume or a mute fails instead, as it could undo what was set at the player since. Whether it arrived is not known then: only its answer may have been lost. Where neither a pause or stop nor its answer got through, the second copy is the first to arrive, and also pauses or stops what somebody has started at that player in the meantime. Once another connection has taken the place of one that died, a call that times out on the old one says nothing more about the hub: it fails by itself, and the hub is not held lost for it (`Uplink::call_with_retry`).

On a hub a new method is ordered unless it is put on a list. Only a `Query` that answers from the library or the history belongs on this one, where a client waits for something else meanwhile. On a satellite no list is asked: a new `Query` or `Session` call is a read beside the ordered calls unless it is a slow call, and a new `Command` is ordered. It waits for the reads before it unless it is made one of those that pass them (`dispatch::passes_reads`). On a hub a new `Command` waits for the heavy reads before it unless it needs `playback:control`.

## Session and frames

Frames follow JSON-RPC 2.0 (`crates/ritornel-contract/src/frame.rs`), one text message per frame:

- **Requests, responses, notifications:** Calls are requests (`id`, `method`, optional `params`) receiving exactly one response (`id`, `result` or `error`). Server-pushed events are notifications (`method: "event"`, `params`, no `id`). JSON-RPC batches (arrays) are refused, and binary WebSocket messages close the connection.
- **Strict request framing:** `RequestId` accepts only a JSON string or whole integer (`i64`). `null` and fractional/exponent numbers (`1.0`, `1.5`, `1e2`) are rejected as `-32600` invalid requests (matching MCP conventions), and duplicate keys in any JSON object on an incoming request frame are rejected as `-32600` invalid requests (preserving `id` when parsed). Unknown top-level members are ignored.
- **Frame size cap:** Messages larger than `MAX_MESSAGE_BYTES` (1 MiB) are rejected before decoding and close the connection.
- **Handshake:** The first call on every session must be `server.hello` with `{ name, kind, version, contractVersion, minContractVersion }` (`name` and `version` 1–`MAX_CLIENT_TEXT` = 100 chars, as is a `kind` this server does not know). Any other call before a successful handshake fails with `invalid` (`details.reason = "hello_required"`). Both sides apply symmetric range compatibility (`ContractRange::overlaps`): the peer's `(contractVersion, minContractVersion)` must overlap this server's `(CONTRACT_VERSION, MIN_CONTRACT_VERSION)`, or `server.hello` fails with `unsupported` carrying both `contractVersion` and `minContractVersion` (pre-v14 peers omitting `minContractVersion` with a `contractVersion` below the floor receive the same `unsupported` refusal). The number changes whenever the wire does: `contract/contract.version` records it with a digest of `contract.ts` (comments and the client helpers left out), a test fails when that file is not this build's, and `scripts/check-contract.py` (`mise run contract-version`) compares it against the trunk merge-base and pinned floor. On success, `server.hello` returns `Descriptor` (`PublicDescriptor` plus `permissions`, optional `tokenRole`, and on a satellite optional `hubPermissions`, `hubContractVersion`, `hubMinContractVersion`, and `hubCapabilities`). Clients that subscribe to the local `servers` topic receive a current `ServersEvent` snapshot in the `events.subscribe` result (`Subscriptions.server`) plus subsequent `servers` events so their cached `Descriptor` stays fresh without calling `server.hello` again.
- **Scoped permissions (`crates/ritornel-contract/src/permissions.rs`):** Every method declares `NEEDS: &'static [Permission]` and `LINK_ONLY: bool` (`needs` and `linkOnly` in `METHODS`). The eight `area:action` permissions are `library:read`, `library:write`, `playback:control`, `status:read`, `folders:manage`, `server:manage`, `services:connect`, and `access:manage`, bundled into five named `TokenRole` presets (`owner`, `personal`, `satellite`, `guest`, `monitor`). Dispatch enforces `session.has_all(row.needs)` (and `session.peer().is_some()` when `row.link_only` is true) before reading params. Sessions lacking `folders:manage` receive `server.status`, `server.settings`, `server.backup`, `sources.list`, `jobs.list`, `jobs.get`, and `jobs` events with host filesystem paths and error strings that may carry paths (`logPath`, `backup.place`, `backup.last.path`, `backup.failed.message`, `backupDir.value`, `Source.path`, `Job.error`, `Job.label`, and `JobDetail.failedItems`) omitted, in every reply that carries a job. `jobs.cancel` needs, beyond `library:write`, what starting that kind of job needs, so a session without `server:manage` cannot cancel a transcode. See `METHODS` in `methods.rs` for the authoritative permission requirements per method.

## Entities and identifiers

Clients address library entities by opaque IDs, never file paths (paths appear only in source/picture-folder management, backup/export, and identity diagnostics):

- **Polymorphic references:** An Albums tile uses tagged `AlbumRef` (`{"type": "release_group", "id": "..."}` when collapsed or `{"type": "release", "id": "..."}` when expanded). `albums.get` accepts either variant. Its `coverSource` (contract 23) says which service a downloaded cover is from, whether it may be another edition's, and the credit to print where the service asks for one. It is left out for a cover of the album's own files. Contract 27 adds `discs`, the number and title of each disc of a release that the hub put together of discs filed apart, while that is why they are one, and leaves it out of every other release. A client shows the title in the disc's heading and offers `curation.apply` with `type: split`. `split`, `merge`, the `artistIds` of `keep_apart`, and `mergeArtistIds` and `mergeReleaseIds` of `curation.preview` are also of contract 27. A hub of before refuses them. `keep_apart` has always `releaseIds`, which is empty for artists.
- **Copies and reachability:** `TrackRow.copies` lists `TrackCopy` entries (`server`, `role: master | derived`, and structured `Format`: `codec`, `lossless`, `bitDepth`, `sampleRateHz`, `bitrateKbps`) without embedding reachability per row. Clients join `server` against `servers.list` (`reachable`) so a server state change updates one small resource rather than every row.
- **Play counts and ratings:** `TrackRow` carries recording-level `playCount`, `lastPlayedAtMs`, `rating` (0–100, left out when there is none), and `loved`. Loose files have no `releaseId` and appear in Songs and on artist pages rather than in Albums.
- **Redirects:** Calls naming a merged or emptied recording (such as `library.setRating`) follow `entity_successor` and return the canonical ID in the response.

## Large lists

Browsing `artists`, `albums`, and `tracks` uses stateless, single-call reads (`crates/ritornel-contract/src/list.rs`, `apps/server/src/dispatch/lists.rs`, `crates/ritornel-catalog/src/list/`):

1. **List (`artists.list`, `albums.list`, `tracks.list`):** Accepts `ListParams` (`text`, `filter`, single `sort`, `offset`, `limit` up to `MAX_PAGE_ROWS` = 500, `includeSections`, and `asOfAtMs`) inside one short SQLite read transaction (`read_snapshot`) and returns `Page<T>` (`items`, `total`, `offset`, `catalogRevision`, `libraryRevision`, and optional `sections`). Reading both `catalogRevision` (`projected_catalog_revision`) and `libraryRevision` in the same snapshot lets clients and satellites detect revision drift across pages (including mutable rating/play filters) and refresh cleanly.
2. **Locate (`artists.locate`, `albums.locate`, `tracks.locate`):** Accepts typed targets (`artistId` / `AlbumRef` / `trackId` or folded `prefix` text) with the same `text`/`filter`/`sort`/`asOfAtMs` and returns `Located { index, total, catalogRevision, libraryRevision }`.
3. **Querying and sorting:** `text` matches title, artist, and album case- and accent-insensitively (FTS5 trigram for 3+ characters; word-prefix matching for 1–2 characters). `filter` is a versioned predicate tree (`FILTER_VERSION = 1`: `by_artist`, `with_artist`, `no_record`, `rated_at_least`, `added_within`, `played_within`, `plays`, `played_during`, `released`, `of_kind`, `artists`, `albums`, `tracks`, `match`, `all`). A record satisfies `rated_at_least` or `played_within` when any song of it does, and came in with the oldest of its songs; a set holds at most `MAX_FILTER_IDS` (1,000) IDs. Paginated clients pin `asOfAtMs` once per relative-time query (`AddedWithin`, `PlayedWithin`), using `asOfAtMs` (or the hub clock when omitted) as the cutoff while `PlayedWithin` additionally gates on a snapshot token (`HistorySnapshotToken`) captured alongside the read transaction so pending history rebuilds are never read half-built. `SortKey` (`name`, `artist`, `title`, `year`, `added`, `album`, `discography`, `plays`) applies library filing rules (ignoring leading articles, accents, and case) with a fixed tiebreak so every order is total. Supported sorts and predicates per collection are advertised in `PublicDescriptor.lists`.
4. **Sections:** When `includeSections` is set, returns letter, year, time-range, or discography `Shelf` (`albums`, `singles`, `live`, `collections`, `appears_on`) section offsets. `artist_tile_shelf` keeps each shelf as a fixed code (`rank` in `crates/ritornel-catalog/src/list/discography.rs`), the records of others above every other so an artist's own are the codes below it, and its column takes any code from 0 up, so a replica from a newer server keeps a shelf this one does not know. Such a shelf is never read as the albums: each code is a section of its own headed "Other records" with `shelf` left out, and a warning logged.

Contract 19 adds three conditions for Albums and Tracks. Artists accepts `plays`, `played_during` and their conjunctions with `all`. It also accepts play order. Earlier hubs advertise name order alone for Artists. The filter language stays at version 1. Clients check `PublicDescriptor.lists` and the version of the server and any linked hub before sending the new conditions. Older clients can still send every version 18 query. Device rules reject these conditions at validation and serialization, including inside `all`. This preserves the stored query shape and keeps calendar reads off replicas, which have no play events.

- **`plays`** compares lifetime counted plays with inclusive `atLeast` and `atMost` bounds. At least one bound is required. A missing date still contributes to lifetime plays. Only a zero count matches `atMost: 0`.
- **`played_during`** takes a local `year`, an optional `month` and an optional positive `atLeast`, defaulting to one. A list can use one period. It scopes both the returned play count and play order. A separate `plays` condition remains lifetime. Only counted, non-excluded events with a date in that period contribute. A track’s `lastPlayedAtMs` still covers its lifetime.
- **`released`** takes inclusive `fromYear` and `throughYear` bounds. Albums and Songs both use the year shown on the album tile. A group uses its first release year. Separate editions use their own years. On a reissue, `TrackRow.year` still names the edition year. Unknown years match no range.

Contract 24 adds `match` for Albums, with a `state` of `matched`, `review`, `looking` or `unmatched` ([`docs/internals/identification.md`](identification.md#match-state), "Match state"). A tile matches when any release of its group is in the state, and then shows such a release: `shownReleaseId`, its title, its cover and its tracks are of that one, and `ref` still names the group. Without the filter `shownReleaseId` is the release that the group's page shows. It is since contract 24, and an older server leaves it out. A match can change while `catalogRevision` stays, so a client that reads such a list in pages holds `libraryRevision` still as well, as for a rating, and reads it again on a `library` event with the word `identification`. A list can use one state, as it can one period. Device rules reject it, as they do the conditions of contract 19.

A playback query resolves the same order on the hub. It sends the resolved track IDs to an older player. If resolution fails and a retry would require sending an unknown predicate to check a receipt, the hub returns the resolution error without sending the query. Rust and TypeScript clients update the available predicates when the linked hub changes. If the satellite uses a newer contract than the client, the client keeps its advertised list until the next hello.

An artist gets one play for each counted listen matched to their library credit. The credit on the track as heard takes precedence over the recording credit. A duet counts once for each artist. Totals across artists can therefore exceed the number of plays. A name-only import does not count toward a library artist, even if History can associate it with a unique name. The list and the artist page use the same matched credits. `ArtistRow.playCount` is present for play filters and play order. A period scopes the count and order, with ties broken by filed name and ID.

A song uses its recording’s plays. An album tile counts each recording once across the editions it represents. A play can therefore contribute to both an album and a compilation. History’s album view can give a different answer because it identifies the record played. `AlbumTile.playCount` is present on lists ordered by plays or filtered by count or calendar period. Play filters check the history snapshot before resolving membership, including when looking for unplayed music.

List and locate use the same SQL filing order. Filters restrict which rows count toward positions, sections and page offsets. Song lists admit only tracks with `listed = 1`, so filtering out a shown track also leaves its hidden duplicates out. A `tracks` predicate that names a hidden appearance selects the listed copy of that recording in the same release group. Album tiles, group pages and album playback use the release listed for the tile. Looking up an expanded group by its group ID selects its displayed release if listed, then falls back to the oldest listed edition by year and ID. A direct release page can still open a different edition.

Three other read paths serve narrower reads:

- **`library.search`** — Stateless single-call dropdown search returning top matching `artists`, `albums`, and `tracks` (with album `imageId`) plus `top` kind (default 5 per kind, max `MAX_SEARCH_RESULTS` = 20), stamped with both `libraryRevision` and `catalogRevision`. (`artists.get` and `albums.get` are similarly stamped with both revisions.)
- **`queue.window`** — Direct revision-stamped reads of the playback queue (`offset`, `limit` up to 500, `order: queue | play | up_next`) returning `queueRevision`, `total`, `currentIndex`, and `entries`.
- **History reads** — the `history.*` queries answer listening-history reads directly, each in one call. ["History reads"](#history-reads) covers them.

## History reads

The `history.*` queries read the listener's plays directly: each is one call, with no list view to open. Their types are in `crates/ritornel-contract/src/history.rs`, and the server answers them in `apps/server/src/dispatch/history.rs`. `history.rebuild`, `history.timeZones`, `history.setTimeZones` and `history.export` are not reads of this kind; [`docs/internals/history.md`](history.md) covers them.

Each rule is stated once, in one of three places:

- **A field's own rule** is in its doc comment, which `contract/contract.ts` carries: its range, its default, what it refuses and what its absence means.
- **What holds across reads** is in this section: what each read answers, the scope and subjects they share, paging, answer size and compatibility. Where a table here names a field's limit, it does so to set the reads side by side, and the field's doc comment is the authority.
- **How the server computes an answer**, and what that costs, is under ["Queries" in `docs/internals/history.md`](history.md#queries).

### Reads

| Read | Answers | Params and result | Since |
|---|---|---|---|
| `history.span` | The totals of a scope and its plays in buckets: by year, month, day, hour of each day, or hour of the day. Optionally the buckets in layers, each bucket's top subjects, and a description of the scope's subject | `HistorySpanParams`, `HistorySpan` | 20 |
| `history.artists`, `history.albums` | Every artist or album heard in a scope, ranked, with how often and when | `HeardListParams`, `HeardArtists` or `HeardAlbums` | 18 |
| `history.songs` | Every song heard in a scope, ranked, with the albums it was heard from | `HeardListParams`, `HeardSongs` | 20 |
| `history.plays` | The plays in a scope, in the order they were played | `HistoryPlaysParams`, `HistoryPlays` | 20 |
| `history.sessions` | The listening sessions in a scope, each with its plays, or with the plays around each play of a subject | `HistorySessionsParams`, `HistorySessions` | 20 |
| `history.session` | One listening session, a page at a time | `HistorySessionParams`, `HistorySessionPage` | 20 |
| `history.neighbors` | The songs played next after one song, or just before it, in the same session | `HistoryNeighborsParams`, `NeighborSongs` | 20 |
| `history.search` | The artists, albums and songs heard in a scope whose names match a text | `HistorySearchParams`, `HistorySearchResults` | 20 |
| `history.recent` | The newest plays, newest first | `HistoryRecentParams`, `RecentPlays` | 18 |
| `history.onThisDay` | The counted plays on one day of the year, in every year | `OnThisDayParams`, `OnThisDay` | 18 |
| `history.artist`, `history.album` | What a library page says of one artist or album: a sentence, the plays by year, and an artist's records played most | `HistoryArtistParams` or `HistoryAlbumParams`, `HistoryOf` | 18 |
| `history.recording` | Facts about the song that is playing and its record | `RecordingHistoryParams`, `RecordingHistory` | 18 |
| `history.stream` | The whole history by month, in layers by the year each artist was first heard. Kept for installed clients: see ["Compatibility"](#compatibility) | `NoParams`, `HistoryStream` | 18 |

"Since" is the contract version a call arrived in. `MIN_CONTRACT_VERSION` is later than all of them, so every supported server has these calls.

### Counting

Every total, ranking, bucket and date in a History read is of plays that count.

- A play **counts** when the play rule judged it a listen (`Play.counts`) and no correction excludes it (`Play.excluded`). A play that does not count, or is excluded, is in no total and no ranking. It still appears, marked by those two fields, in the play logs: `history.recent`, `history.plays`, `history.sessions` and `history.session`.
- A counted play is **dated** when it has an instant at or before the server's now and a local date, which it has when its time zone is known. A counted play with no instant, with no zone, or stamped after now by a wrong clock is **undated**.
- An all-time total counts every counted play, dated or not, and no day has a cap on its plays. Whatever goes by date counts dated plays only: buckets, listening days, first and last dates, and any read under a date bound or `timeOfWeek`. `HistorySpan.undated` says how many of an unbounded span's plays are undated.
- A **local** date, weekday or hour is in the zone the play was heard in. Two plays at one instant can therefore have different local dates.

### Scope

A `HistoryScope` narrows a read to part of the history. Each of its parts is optional, and a scope with none of them, like no scope, is all music over all time.

| Part | Narrows to |
|---|---|
| `fromDate`, `toDate` | Plays whose local date is in the range, both ends included |
| `timeOfWeek` | Plays on the local weekdays and between the local hours that a `TimeOfWeek` names |
| `subject` | Plays of one artist, album or song, named by a `HistorySubject` (["Subjects"](#subjects)) |

| Read | Dates | `timeOfWeek` | `subject` |
|---|---|---|---|
| `history.span` | Yes | Yes | Any |
| `history.artists`, `history.albums`, `history.songs` | Yes | Yes, but refused with `filter: "came_back"` | Any |
| `history.plays` | Yes | Yes | Any |
| `history.sessions` | Yes: they choose where the first page lands | Yes | Any |
| `history.neighbors` | Yes | Yes | Required, and a song |
| `history.search` | Yes | Yes | Refused as `invalid` |
| `history.session` | No scope | No scope | Takes a `subject` of its own, which marks plays and narrows nothing |
| `history.recent`, `history.onThisDay`, `history.artist`, `history.album`, `history.recording`, `history.stream` | No scope | No scope | No scope |

A subject narrows the plays first, and what a read lists is then grouped from those plays. `history.artists` under an artist subject therefore lists that artist and every artist credited with them on a play, and a span's `top` of the same kind as its subject does the same.

`HistoryScope`, `TimeOfWeek`, and a `HistorySubject` or `AlbumRef` inside params refuse a field or a `type` they do not know (`STRICT_WITHIN_PARAMS`, `strict_history_subject_opt`). In answers `HistorySubject` and `AlbumRef` stay tolerant, so that a client ignores a field a later contract adds.

### Subjects

A `HistorySubject` names one artist, album or song in History, whether or not the library has files for it. A **library subject** carries the library's ID, and a **key subject** carries the keys of a name that was heard. The doc comment on `HistorySubject` gives both forms and what makes one malformed.

A play is **bound** when it is tied to a recording in the library. It is **unbound** otherwise: an imported play of music the library does not have, or a listen to a file not yet matched to a track.

- **Passed back as it came.** The server writes a subject on every row that names music: the rows of the ranked lists, `PlayedTrack`, `SpanSeries`, `SpanTopItem`, `SubjectSummary`, `SongAlbum` and `NeighborSong`. Every read that takes a subject accepts every subject the server writes, unchanged.
- **Only a subject says whether music is in the library.** Music in the library is always named by a library subject. A key subject names only what is linked to nothing in the library: an unlinked `heard_artist` row, an unlinked `heard_album` row, or the unbound plays with that `(artistKey, titleKey)`. It never resolves to a library artist, album or song of the same name.
- **Merged recordings.** A song subject by `recordingId` takes the plays of every recording merged into that one, in every read.
- **Plays with no subject.** An unbound play is a subject only where its keys are not empty. An imported play with a title and an empty artist, and any unbound artist or album whose normalised key is empty, cannot be named. Such plays stay in the totals and logs (`history.stream`, `history.span`, `history.plays`, `history.sessions`, `history.session`) and are left out wherever a row needs a subject: `history.songs`, `history.search`, `history.neighbors`, a span's `top` and its album and song layers, and the subject fields of `PlayedTrack`.
- **An album's artist.** A row for an album (`HeardAlbum`, `SongAlbum`, `SpanTopItem`, `SubjectSummary`) carries `artistSubject` only when the album's credited artist has at least one counted play on that album. A compilation, or a record credited to an artist none of whose plays are on it, keeps its `subject` and its artist's name and has no `artistSubject`. A narrowed `history.albums`, or a span's `top`, can also leave it out for an album whose artist does have a play on it (["Known limits" in `docs/internals/history.md`](history.md#known-limits)).

What a read answers for a subject depends on what is wrong with it, if anything:

| The subject | The read answers |
|---|---|
| Is malformed: an ID and keys together, neither, an empty key, or an unknown field or `type` | `invalid` |
| Carries an `artistId`, `ref` or `recordingId` the library does not have | `not_found` |
| Is well formed and has no plays in scope, or names a key nothing was heard under | An empty answer: no rows and zero plays |

`history.artist` and `history.album` take the same names without the wrapper: `HistoryArtistParams` takes the `artistId` or `key` of an artist subject, and `HistoryAlbumParams` the `ref` or `(artistKey, key)` of an album subject. No page read takes a song. The two page reads count only bound plays of a library artist or album, where a read under a scope counts every play linked to it, so their totals can differ.

### Pictures and colours

`imageId`, `portrait` and `dominantColor` appear on `HeardArtist`, `HeardAlbum`, `HeardSong`, `NeighborSong`, `SongAlbum`, `SpanSeries`, `SpanTopItem`, `SubjectSummary` and `PlayedTrack`, and mean the same on each.

- **They say nothing about the library.** They say that the hub has a picture for the row, and a colour stored for that picture. Whether the music is in the library is told by its subject alone.
- **An artist's picture may be a cover.** An artist's `imageId` is their portrait, or else a record cover standing in for one. `portrait` is `true` only for a portrait, and nothing says which record's cover stands in.
- **Cache by `imageId`.** The `imageId` of one subject can differ between reads, because a picture can be replaced. A client keys its picture cache on `imageId` and never on the subject.
- **A failed load is no picture.** A row can briefly name an image whose bytes are not available.
- **A colour is never computed for a read.** `dominantColor` is given only when it is already stored: a History read decodes no image. It is left out when the picture has none stored yet or is close to grey.

A list row does not repeat its parent's picture. A client that steps from an album or a song to its artist reads the artist's portrait and colour from `HistorySpan.about` of the artist's own span.

### Tie order

Rows of equal rank come in one order everywhere: in the ranked lists (`history.artists`, `history.albums`, `history.songs`, `history.neighbors`), in `HeardSong.albums`, in a span bucket's `top`, and in `history.search`. The order is by normalised name or title key ascending, then for albums and songs by normalised artist key ascending, then by an ID the server holds for the entity. The order is total, so a page never repeats or skips a tie. A client cannot compute the keys or the ID and takes the order as given; ["Ranked lists" in `docs/internals/history.md`](history.md#ranked-lists) names them.

The series of a layered span are not ranked this way: ["Answer size"](#answer-size) gives their order.

### Paging

| Read | `limit` counts | Default | Most | `limit: 0` | Read on with | There is more while |
|---|---|---|---|---|---|---|
| `history.artists`, `history.albums` | Rows | `DEFAULT_HEARD` (100) | `MAX_HEARD` (1,000); more is read as that | An empty page with `total` | `offset` | `offset` and the rows received come to less than `total` |
| `history.songs`, `history.neighbors` | Rows | `DEFAULT_HEARD` (100) | `MAX_SONGS` (500); more is refused | Refused | `offset` | As above |
| `history.plays` | Plays | 50 | `MAX_PLAYS` (500); more is refused | Refused | `before` or `after`, a `PlayCursor` | `older` or `newer` is there |
| `history.sessions` | Sessions | `DEFAULT_SESSIONS` (20) | `MAX_SESSIONS` (50); more is refused. An answer also holds at most `MAX_PLAYS` (500) plays | Refused | `before` or `after`, a `PlayCursor` | `older` or `newer` is there |
| `history.session` | Plays | `MAX_PLAYS` (500) | `MAX_PLAYS` (500); more is refused | Refused | `beforePlayId` or `afterPlayId`, a play's ID | `olderPlayId` or `newerPlayId` is there |
| `history.search` | Rows of each kind | `DEFAULT_HISTORY_SEARCH` (5) | `MAX_HISTORY_SEARCH` (20); more is refused | Refused | Nothing: it has no next page | `totals` counts more of a kind than came |
| `history.recent` | Plays | 20 | `MAX_PLAYS` (500); more is read as that | Read as 1 | `before`, the `next` of the page before | `next` is there |
| `history.onThisDay` | It has no `limit` | | | | Nothing: it gives every play | Never |
| `history.span` | It has no `limit` | | | | Nothing: one answer | Never; ["Answer size"](#answer-size) says which series a layered span keeps |

Every refusal in this table is `invalid`. `top.limit` on `history.span` is refused at `0` as well.

- **A short page is not the end.** A page can hold fewer rows than its `limit` while there are more (["Answer size"](#answer-size)), so a client reads the last column and never the page's length.
- **Offsets.** Advance `offset` by the number of rows received, never by `limit`. `history.artists`, `history.albums`, `history.songs` and `history.neighbors` page this way, and any page of theirs may hold fewer rows than `limit`, so a client that adds `limit` skips rows.
- **Cursors.** A `PlayCursor` is opaque: a client sends back the one it was given. `history.plays` and `history.sessions` give one for each direction, and `history.session` names a place by a play's ID instead.
- **Where a first page lands.** `history.plays` and `history.sessions`, called with no cursor, give the newest page, or the oldest page of the range when `scope.fromDate` is set. Either way a page's rows come oldest first.
- **`seriesBy` lowers the most.** A ranked list asked for `seriesBy` refuses a `limit` over `MAX_SERIES_LIMIT` (100).

### Request bounds

Some requests are refused as `invalid` for what they could ask of the server, whatever the history holds. Each bound is checked from the request alone, before any play is read, so the same request is refused on every library.

| Request | Needs |
|---|---|
| `by: "day"` on `history.span`, `seriesBy: "day"` on a ranked list | `scope.fromDate` and `scope.toDate`, a range of at most 366 days with both ends counted (`MAX_SPAN_DAYS`, `MAX_SERIES_DAYS`) |
| `by: "day_hour"`, `seriesBy: "day_hour"` | Both dates, a range of at most 64 days with both ends counted (`MAX_SPAN_DAY_HOUR_DAYS`) |
| `by` or `seriesBy` of `year`, `month` or `hour` | No dates |
| `top` with `by: "day"` | Both dates, a range of at most 64 days (`MAX_SPAN_TOP_BUCKETS`) |
| `top` with `by: "month"` | Both dates, a range of at most 64 calendar months |
| `top` with `by: "day_hour"` | Both dates, a range of at most 2 days, which is 48 buckets |
| `top` with `by: "year"` or `by: "hour"` | No dates |
| `seriesBy` of any kind | `limit` at most `MAX_SERIES_LIMIT` (100) |
| `history.songs`, `history.plays`, `history.sessions`, `history.session`, `history.neighbors`, `history.search` | `limit`, when given, from 1 to the maximum on that field. The reads older than contract 20 take one out of range as their fields say |

### Answer size

The server keeps the answer of a History read within one message of `MAX_MESSAGE_BYTES` (1 MiB) by returning fewer of whatever repeats in it: the rows of a list, the series of a layered span, or the entries of every bucket's `top`. It never cuts an item short, and it returns fewer only when all would not fit (`crates/ritornel-history/src/answer.rs`). An answer can still be larger than a message in four cases:

- **One item is that large by itself.** Names have no longest length, and a list that has a row gives at least one. In `history.sessions` the item is a session, with up to 200 plays.
- **What a span always has is that large.** `about`, every bucket, and the first entry of each bucket's `top` are never left out. `by: "year"`, and `by: "month"` without `top`, have as many buckets as the history is long, and with names of 400 bytes they pass 1 MiB at about 430 years (`year` with `top`) and 480 years (`month`). Any other span has at most 1,536 buckets, or 64 with `top` (["Request bounds"](#request-bounds)).
- **`history.onThisDay`** gives every play, however many. It has no `limit`, `total` or cursor, so it could not say that plays were left out or give the rest, and a client that counts a year's plays would count wrong. A play takes about 0.6 to 1.2 KB with ordinary names, so it takes about 900 to 1,700 plays on one calendar date, over all years, to pass 1 MiB.
- **`history.stream`** gives every month and cohort, for the installed clients that draw the whole picture at once and could not tell that part of it was missing. It grows with the years and not with the plays: nineteen years take about 40 KB.

**What a client can count on.** While no name, and no key made from one, takes more than 400 bytes as JSON writes it, no play has more than three `captures`, and the history covers at most 200 years, every answer but those two reads' fits one message, at any `limit` and with every optional field. Plain ASCII takes a byte a character, and other writing two to four. The tightest is a session of 200 plays that the library does not have, each of which repeats its names and their keys eight times. A client that reads `history.onThisDay` must be ready for a larger one. `crates/ritornel-engine/src/history_size/answers.rs` tests each read at that length.

**What is measured** is the whole message, `{"jsonrpc":"2.0","id":…,"result":…}`. The response repeats the request's ID, which a read is not told, so it leaves 256 bytes for that. What this section promises therefore holds for a request whose ID takes at most 256 bytes as JSON writes it, quotes included. A number always does. An answer is therefore shortened when its `result` alone would take more than 1 MiB less 289 bytes.

**Lists.** A list has at most `limit` rows, and stops before the row that would take its answer past the size. A page may therefore hold fewer rows than `limit` while there are more. A client of a read paged by `offset` advances it by the number of rows received, never by `limit`, and ["Paging"](#paging) says how each read tells a client that there is more.

- A cursor, or a play ID, goes on from the last row that was given.
- A page centred on a play (`aroundPlayId`, or a `history.session` page centred on its `playId`) is shortened from both ends.
- `history.search` takes the first row of each kind in turn, then the second of each, and so on, and ends a kind at its first row that does not fit. A kind that matched can have no rows, which `totals` shows, but only when its first row does not fit beside the first rows of the kinds before it. A row's size is its bytes as JSON writes them, and a song's row repeats the names of up to ten albums, so long names reach this soonest in songs. It has no next page, so a client that wants what was left out asks with a longer text.

**A span's `top` and layers.** The totals of a span and of its buckets always count everything. A `history.span` answer that would be too large gives up its layers first, from the series with the fewest plays, and shortens `top` only when the answer would not fit with no layers at all. A bucket's `top` is a few named rows that a page shows, while the last of up to a thousand series are slivers that a chart draws as a remainder.

- **`top`** has up to `top.limit` entries in each bucket. When it is shortened, every bucket's is shortened to the same length, the longest that fits and at least one, so that a client can compare them. With names of ordinary length the largest `top` takes about an eighth of a message, and is never shortened.
- **Layers** keep the series with the most plays in the request's scope that fit what is left, whatever `layers` asks for: at most `MAX_SPAN_SERIES` (1,000), with at most `MAX_SPAN_LAYER_CELLS` (16,384) entries in all buckets' `layers` together, and fewer where long names would take the answer past the size.
- Series of equal plays are ordered by name and then by a stable ID. A series is there whole, with every bucket it has plays in, or not at all, and none that is left out has more plays than one that is kept.
- The plays of a series that is left out stay in each bucket's `plays` and in the totals with no layer, as the plays with no album do. A client draws `plays` less the layers it draws as one remainder.

### Spans

`history.span` gives a scope's totals and its buckets that have plays. The doc comments on `HistorySpanParams`, `HistorySpan` and `SpanBucket` say what each field holds, and ["Request bounds"](#request-bounds) which dates each `by` needs.

A bucket is split into layers only when the request asks, and each value of `layers` goes with one kind of scope:

| `layers` | Valid with | A series is | Series come | Plays that get no layer |
|---|---|---|---|---|
| Left out | Any scope | Nothing: `series` and every bucket's `layers` are empty | | |
| `artist_first_played_year` | No `scope.subject` | A cohort: the calendar year in which a play's first-credited artist was first played, over all time | Oldest year first | None. A play credited to several artists is in its first-credited artist's layer alone, so a bucket's layers sum to its `plays` |
| `albums` | An artist subject | An album | Most plays first | Plays with no album |
| `songs` | An album subject | A song | Most plays first | Unbound plays with an empty artist or title key |

Any other pairing, and any `layers` with a song subject, is refused as `invalid`. A series left out for size also leaves its plays with no layer (["Answer size"](#answer-size)).

`HistorySpan.about` describes `scope.subject`. It is there whenever the subject resolves, even with no plays in the scope, and is left out when there is no subject or when a key subject names nothing that was heard.

### Ranked lists

A row of `history.artists`, `history.albums` or `history.songs` carries facts of two kinds. Some are of the plays in the request's scope, and some are of all the entity's own plays, whatever `scope.subject` and `scope.timeOfWeek` say. The doc comment on `Heard` says which field is which, and those on `HeardFilter` give each filter's rule: every filter measures the entity's own plays.

A client must therefore not work a filter out again from a row. Take a song on two albums, played from album A in June 2024, from album B in February 2025, and from album A again in September 2025. `history.songs` for 2025 under album A gives the row `lastPlayedBeforeScope` in June 2024 and `firstPlayedDate` in September 2025, which are more than a year apart. `filter: "came_back"` still leaves the song out, because the song itself was played in February 2025 and was not away for a year.

### Sessions

A **listening session** is a run of plays in which each began less than 30 minutes after the one before it ended. Midnight never ends a session. Every play is in a session, whether or not it counts. A play with no instant is a session by itself, and comes at the oldest end of a read with no date bound.

Three reads show sessions. `history.plays` lists plays and marks where sessions begin (`sessionStart`, `sessionStartPlayId`). `history.sessions` lists sessions, each with a header and some of its plays. `history.session` reads one session to its ends.

#### What a session holds

| `history.sessions` | Sessions returned | Plays in each | `matched`, `matchedCount` |
|---|---|---|---|
| With `scope.subject` | Those with a play of the subject | Each play of the subject and the `SESSION_MATCH_CONTEXT` (2) plays on either side of it. Windows that touch or overlap are joined | On every play, and in the header |
| Without | Every session in scope | The session's first plays | Left out |

- **`matched` means one thing.** It says that the play is of the subject, in `history.sessions` and `history.session` alike. Dates and `timeOfWeek` choose which sessions come back and never which plays in one are marked, and `matchedCount` counts the subject's plays in the whole session.
- **A session holds at most `MAX_SESSION_PLAYS` (200) plays.** Where `matchedCount` is there, the matches that were left out are `matchedCount` less the plays returned with `matched: true`.
- **An answer holds at most `MAX_PLAYS` (500) plays** over all its sessions, and stops between sessions. It always holds at least one session.

#### Gaps

A client draws a collapsed session from three counts of the plays that were left out, and from nothing else:

| Field | Counts the plays left out | When it is absent |
|---|---|---|
| `HistorySession.omittedBefore` | Before the first play returned | The session's start was not reached (["Long sessions"](#long-sessions)) |
| `HistorySessionPlay.omittedBefore` | Between the window before and this play | None were left out there. It is never on a session's first play |
| `HistorySession.omittedAfter` | After the last play returned | The session's end was not reached |

The two counts on `HistorySession` are there whenever they are known, and `0` says that nothing was left out. A client draws an absent one as a gap of unknown length. `position` is for information where it is known, and is not what a client draws from.

#### Cursors

- `older` and `newer` on `history.sessions` fall between sessions and run over all dates, whatever dates the first page landed on. They keep the request's `subject` and `timeOfWeek`.
- A cursor is given only when a session lies beyond it, so none leads to an empty page.
- A first page whose date range holds no session gives the cursors of the nearest session on each side. Where both sides reach one session that spans the range, `older` opens it and `newer` goes on to the next session after it, or is left out when there is none. No session is reached twice from one landing.

#### Filing a session under a day

A session that began one evening and ran past midnight is on both days' first pages. So that every client files it under the same day, the header carries the first play's own date and offset: a client files the session, and labels it as continued from the day before, by `startedDate`, and formats `startedAtMs` with `startedUtcOffsetMinutes`. Both come from the session's first play even when that play is not among those returned, so they are exact across midnight and a change of daylight-saving time.

#### Opening one session

`history.session` reads one session, or fills a gap of a collapsed one in place. The doc comments on `HistorySessionParams` say how a request names a place and which combinations are refused.

- **Opening** (`playId`). The first page starts at the session's first play when that is within `MAX_SESSION_WALK` plays of `playId`, so `playId` itself can be on a later page. Otherwise the page is centred on `playId`: `(limit - 1) / 2` plays before it and the rest after, with a side that has fewer giving its room to the other. `playCount` and `matchedCount` come on this page only, and only when both ends of the session were reached.
- **Paging** (`beforePlayId` or `afterPlayId`, with or without `untilPlayId`). A page has no totals. A session of any length is read to both its ends this way, and a gap is filled from either side without repeating a play a client already shows.

#### Long sessions

The server walks at most `MAX_SESSION_WALK` (4,096) plays from a play to find where its session starts or ends.

A session of at most 4,097 plays is therefore exact everywhere: every read, page and direction reports it as one session, and leaves nothing out because of its length. A field can still be absent for a reason its doc comment gives. The main ones are that `matchedCount` needs a subject, that `history.session` gives `playCount` and `matchedCount` on the page that opens a session and on no other, and may give neither `endedAtMs` nor `omittedAfter` on a page that does not look as far as the session's end, that a session of one play with no instant has no `startedAtMs` or `endedAtMs`, and that `startedDate` and `startedUtcOffsetMinutes` need the time zone of the session's first play.

In a longer session a field is left out when the walk did not reach what it needs, so a field that is present is never wrong:

- **On a play.** `sessionStart` is always exact. `sessionStartPlayId` and `position` are left out on a play more than 4,096 plays after its session's start. The server never gives a `sessionStartPlayId` that names a play whose `sessionStart` is `false`.
- **On a session.** Each field of the header that needs the session's start, its end, or both is left out when the walk did not reach them, as the field's doc comment says. A client files a session with no `startedDate` under the local date of the first play it has, and files it again if paging reaches the start.
- **Without a subject.** `history.sessions` gives up to 200 plays from the session's start when the start was reached. Otherwise it gives up to 200 plays from the earliest play the walk reached, or from `aroundPlayId` when that was given.
- **With a subject.** `history.sessions` builds each entry by walking 4,096 plays each way from a play of the subject. The same session can then look different from different matches, or appear more than once:
  - A session of 4,098 to 8,193 plays with matches near both ends has its start fields when it is reached from a match within 4,096 plays of the start, and lacks them when reached from a later match.
  - Two matches 4,097 to 8,192 plays apart are each in a view that does not reach the other. Their walks overlap, and a page leaves the second out so that it repeats no play. A client that pages such a session from one end is never told of a match more than 4,096 plays away, and cannot take `older` and `newer` running out to mean that it has seen every match.
  - Two matches 8,193 or more plays apart have walks that do not overlap. Each is an entry of its own, with unreached ends and totals left out.

`history.session` reads a session of any length to both ends, and leaves out `omittedBefore` or `omittedAfter` while that end is more than 4,096 plays away.

### Compatibility

Contract 20 adds reads and optional fields to History and changes no shape that contract 19 has.

**A client of contract 18 or 19, on a server of contract 20:**

- Every read it knows takes the params it sends and answers in the shape it expects. `history.artists` and `history.albums` read `limit: 0` as an empty page and a `limit` over 1,000 as 1,000, and `history.recent` reads `limit: 0` as 1, where the reads that contract 20 adds refuse a `limit` of `0` or over their maximum.
- The answers carry optional fields it does not know, which it ignores: `songSubject`, `artistSubject`, `albumSubject`, `imageId` and `dominantColor` on the `PlayedTrack` of `history.recent` and `history.onThisDay`; `subject`, `imageId`, `portrait` and `dominantColor` on `HeardArtist`; `subject`, `artistSubject`, `imageId` and `dominantColor` on `HeardAlbum`; and `days`, `lifetimePlays`, `lifetimeFirstPlayedDate` and `lifetimeLastPlayedDate` on both.
- A page of `history.recent`, `history.artists` or `history.albums` can be shorter than its `limit` while there are more (["Answer size"](#answer-size)). `next` and `total` say so, as they do for a full page.
- `history.stream` keeps its shape. Its latest month is included for a listener whose time zone is ahead of the server's and who has played something in a month the server's clock has not reached. A server before contract 20 leaves that month off until its clock reaches it.

**A client of contract 20, on a server of contract 18 or 19, or on a satellite whose hub is one:**

- `history.span`, `history.songs`, `history.plays`, `history.sessions`, `history.session`, `history.neighbors` and `history.search` are not there. `Descriptor::can` says so before a call, and a call made anyway is refused as `unsupported`.
- On `history.artists` and `history.albums` it must not send `scope`, `filter`, `seriesBy` or `order: "days"`, each marked `x-ritornel-since: 20`. An older server refuses params it does not know as `invalid`.
- The optional fields above are absent from every answer, and the doc comment on each says so.

**`history.stream` is legacy.** It is the picture of the whole history by month that clients before contract 20 draw, and it keeps its wire shape for them. A contract 20 client draws the same picture from `history.span` with `by: "month"` and `layers: "artist_first_played_year"`, which gives the months, the cohort years, the plays of each month and cohort, and through `todayDate` the range of the calendar. That span agrees with `history.stream` to the play. It does not give the leading artists of each cohort (`StreamLayer.most`, `HistoryStream.artists`), which only `history.stream` has, so a client calls `history.stream` only where it shows those names.

### Example call sequences

The calls below use no cursor or ID that a client builds itself: each comes from an earlier answer.

Landing on a subject, at a date that may hold no session, and drawing each session collapsed:

```text
page = call("history.sessions", {
  scope: { subject, fromDate: date, toDate: date },
  limit: 20,
})
for session in page.sessions:
  drawHeader(session.startedAtMs, session.endedAtMs, session.playCount)
  if session.omittedBefore === undefined:
    drawCollapsedGap(unknown)
  else if session.omittedBefore > 0:
    drawCollapsedGap(session.omittedBefore)
  for row in session.plays:
    if row.omittedBefore:
      drawCollapsedGap(row.omittedBefore)
    drawPlay(row, matched = row.matched)
  if session.omittedAfter === undefined:
    drawCollapsedGap(unknown)
  else if session.omittedAfter > 0:
    drawCollapsedGap(session.omittedAfter)
  if session.matchedCount !== undefined:
    omittedMatches = session.matchedCount - count(session.plays, r => r.matched)
    if omittedMatches > 0:
      drawNote(`${omittedMatches} more matches in full session`)
```

Scrolling both ways from that page, whether or not it held a session:

```text
olderPage = page.older && call("history.sessions", { scope: { subject }, before: page.older, limit: 20 })
newerPage = page.newer && call("history.sessions", { scope: { subject }, after:  page.newer, limit: 20 })
```

Opening a session in full:

```text
function openSession(session, subject):
  anchor = session.sessionStartPlayId ?? session.plays[0].playId
  first  = call("history.session", { playId: anchor, subject, limit: 500 })
  earlier = []
  id = first.olderPlayId
  while id:
    p = call("history.session", { subject, beforePlayId: id, limit: 500 })
    earlier.unshift(...p.plays)
    id = p.olderPlayId
  later = []
  id = first.newerPlayId
  while id:
    p = call("history.session", { subject, afterPlayId: id, limit: 500 })
    later.push(...p.plays)
    id = p.newerPlayId
  return [...earlier, ...first.plays, ...later]
```

Filling the gap between two plays a client already shows, a page at a time from either side:

```text
function expandMiddleGapFromLeft(leftPlay, rightPlay, subject, pageSize):
  p = call("history.session", {
    afterPlayId: leftPlay.playId,
    untilPlayId: rightPlay.playId,
    subject,
    limit: pageSize,
  })
  // p.plays are strictly between the two. p.omittedAfter is what is left of the gap.
  // While p.newerPlayId is there, it is the next afterPlayId, with the same untilPlayId.

function expandMiddleGapFromRight(leftPlay, rightPlay, subject, pageSize):
  p = call("history.session", {
    beforePlayId: rightPlay.playId,
    untilPlayId: leftPlay.playId,
    subject,
    limit: pageSize,
  })
  // p.omittedBefore is what is left of the gap.
  // While p.olderPlayId is there, it is the next beforePlayId, with the same untilPlayId.
```

Scrolling a day of all music, which is `history.sessions` with no subject:

```text
dayPage = call("history.sessions", {
  scope: { fromDate: day, toDate: day },
  limit: 20,
})
// A session with omittedBefore === 0 starts at its first play.
// openSession(session, undefined) reads the rest of one whose omittedBefore or
// omittedAfter is undefined, or whose omittedAfter is over 0.
```

A ranked list with a filter and a series on each row:

```text
yearNew = call("history.artists", {
  scope: { fromDate: "2025-01-01", toDate: "2025-12-31" },
  filter: "new",
  seriesBy: "month",
  order: "plays",
  limit: 20,
})
// A row's series is [{ period: "2025-01", plays: ... }, ...].

allTimeQuiet = call("history.artists", {
  filter: "gone_quiet",
  seriesBy: "year",
  limit: 20,
})
```

What was played after and before a song:

```text
playedNext   = call("history.neighbors", { scope: { subject: songSubject }, direction: "next",     limit: 10 })
playedBefore = call("history.neighbors", { scope: { subject: songSubject }, direction: "previous", limit: 10 })
```

Searching, then describing the subject that was chosen:

```text
found = call("history.search", { query: "moss low", scope: { fromDate: "2026-01-01", toDate: "2026-12-31" }, limit: 5 })
span = call("history.span", { scope: { subject: chosenSubject, fromDate: "2026-01-01", toDate: "2026-12-31" }, by: "month" })
if span.about:
  drawSubjectHeader(span.about.name, span.about.artistName, span.about.albumName,
                    span.about.imageId, span.about.portrait, span.about.dominantColor)
```

A list of periods with a layered chart on each row, one call for each level and none for each row:

```text
layersFor(undefined) = "artist_first_played_year"
layersFor(artist)    = "albums"
layersFor(album)     = "songs"
layersFor(song)      = undefined

// All time: a row for each year, with its twelve months.
yearsSpan = call("history.span", {
  scope: subject ? { subject } : undefined,
  by: "month",
  layers: layersFor(subject),
})
for [year, monthBuckets] of groupBy(yearsSpan.buckets, b => b.period.slice(0, 4)):
  drawTimeRow(year, sum(monthBuckets, b => b.days) + " days", monthBuckets, yearsSpan.series)

// A year: a row for each month, with its days.
monthsSpan = call("history.span", {
  scope: { fromDate: `${year}-01-01`, toDate: `${year}-12-31`, subject },
  by: "day",
  layers: layersFor(subject),
})
for [month, dayBuckets] of groupBy(monthsSpan.buckets, b => b.period.slice(0, 7)):
  drawTimeRow(month, dayBuckets.length + " days", dayBuckets, monthsSpan.series)

// A month: a row for each day, with its hours and its first and last play.
daysSpan = call("history.span", {
  scope: { fromDate: `${month}-01`, toDate: lastDayOfMonth(month), subject },
  by: "day_hour",
  layers: layersFor(subject),
})
for [day, hourBuckets] of groupBy(daysSpan.buckets, b => b.period.slice(0, 10)):
  first = minBy(hourBuckets, b => b.firstPlayedAtMs)
  last  = maxBy(hourBuckets, b => b.lastPlayedAtMs)
  drawTimeRow(day, `${formatAtOffset(first.firstPlayedAtMs, first.firstUtcOffsetMinutes)} – ${formatAtOffset(last.lastPlayedAtMs, last.lastUtcOffsetMinutes)}`, hourBuckets, daysSpan.series)

// A day: daySpan.previousDate and daySpan.nextDate are the nearest days with plays
// under the same subject and timeOfWeek, however far away.
daySpan = call("history.span", { scope: { fromDate: day, toDate: day, subject, timeOfWeek }, by: "hour" })
```

## Events and subscriptions

Sessions opt into server-pushed notifications via `events.subscribe` and `events.unsubscribe`. Unsubscribing drops any queued unsent events for those topics immediately so no event on an unsubscribed topic follows the response.

| Topic | Payload | Coalescing key | Client action |
|---|---|---|---|
| `servers` | Full `ServerInfo` snapshot | `serverId` | Replace server entry (keep higher `revision`). |
| `players` | Change hint | Singleton | Read `players.list` again. |
| `jobs` | Full `Job` summary (`target` included) | `jobId` | Replace job entry (requires `status:read`). |
| `library` | `libraryRevision` + `catalogRevision` + `changed` (`membership`, `metadata`, `stats`, `ratings`, `identification`, `credits`, `artwork`) | Singleton | Re-read catalog walls/pages when `catalogRevision` advances, or history/ratings when `libraryRevision` advances. `identification` alone concerns only `identification.list` and `albums.credits`, and `credits` alone only `albums.credits`. `artwork` (contract 23) says that another downloaded cover shows for some album: read again every `imageId` that is on screen, whatever `catalogRevision` says, and forget which pictures were missing. |
| `playback` | Full `PlaybackState` snapshot | Player | Replace playback state (keep `revision >=` current). |
| `progress` | `entryId`, `positionMs`, `playing` | Player | Anchor position and extrapolate locally between ~1 s ticks. |
| `queue` | `queueRevision` | Player | Re-read visible queue windows. |
| `devices` | `deviceId`, `deviceRevision`, `changed`, and the run under way | `deviceId` | Read `devices.get` again, the visible rows of `devices.actions` when `actions` changed, and the visible rows of `devices.music` when `music` changed. |
| `providers` | Change hint | Singleton | Read `providers.list` and `library.coverage` again. |

For `playback`, `progress` and `queue`, `events.subscribe` and `events.unsubscribe` accept a `playerId` from `players.list`. The reply echoes the requested player and lists the topics held for that player. Without a target the reply lists the local session topics. Remote player subscriptions coexist with local topics. A satellite restores its clients' remote subscriptions when their hub connections return, and drops them when the client disconnects. Delivered player events carry `playerId` only for another server's player.

A server refuses a call that names a topic it does not know, and every other topic of the call with it. So a client asks for a topic only from the version that has it (`Topic::since`), and on a satellite the hub's version decides. A satellite does the same for its clients. It takes a subscription to any topic it knows, and leaves out of the calls to its hub those that are newer than the version in the hub's `server.hello` on that connection (`knows` in `apps/server/src/uplink.rs`). The other topics are subscribed as usual, and once the hub is updated the new connection asks for all of them.

Events never carry deltas and are never replayed across disconnects. Each session maintains an ordered outbound queue (`apps/server/src/session.rs`) that never drops responses and holds at most one unsent event per `(topic, key)`. Merging a newer event into an unsent slot preserves its queue position while taking the highest revision and the union of `LibraryChange` or `DeviceChange` values. After reconnecting, clients re-handshake, resubscribe, and re-read visible state.

## Commands, playback, and jobs

Every mutating call (`MethodKind::Command`) carries a client-generated `commandId` (`command_…`) and returns a `Receipt` (`commandId`, `status: accepted | done`, optional `libraryRevision`, and for a command that changes what the catalog shows, `catalogRevision` and `projected`) flattened into its result object:

- **Idempotency:** Library commands (`library_revision` in `library.db`) and server/job/playback commands (`command_receipt` in `server.db` or the player's recent-command buffer) replay the original receipt when retried with the same key and request fingerprint, and fail with `idempotency_mismatch` if the same key is reused with different parameters. `lastfm.signInFinish` stores its receipt with the session it keeps, so a retry after a restart is answered from it, and a key reused for another sign-in is refused as `idempotency_mismatch` with no session or receipt kept (at most the approved account is left in `library.db`, signed out), even when the other sign-in finished while this one waited and dropped it; an `accepted` answer (not yet approved) is not stored, and the call is made again. Five commands intentionally return a fresh non-stored receipt instead: `server.backup` and `history.export` (each invocation writes a new timestamped folder), `health.dismiss` (idempotent by current library revision), `imports.stage` (idempotent by its run, piece number and streams), and `artwork.look` (sent again, it joins the look under way).
- **Optimistic concurrency:** Queue edits (`queue.edit` with `type` `add`, `remove`, `move` or `clear`) accept optional `expectedRevision` and return `conflict` with `details.currentRevision` if the queue moved. `history.setTimeZones` takes the `revision` `history.timeZones` gave the same way. A command already carried out replays its receipt before its `expectedRevision` is looked at.
- **Retry-safe playback:** There is no play/pause toggle; `playback.set` takes absolute `volume` (0–1), `muted`, `shuffle`, and `repeat`; `playback.seek` and `playback.skip` name the target `entryId` / `fromEntryId` so late retries cannot seek or skip a different track; queue mutations address entries by `entryId`, never by index. `playback.play` and a `queue.edit` `add` accept `PlaySource` (`tracks`, `release`, or `query` resolving into concrete track IDs before loading); an `add` supports `playIfEmpty`. When a hub routes a `query` or `tracks` load to a satellite player, it forwards `player.loadTracks` over the link (`LoadTracksAction::{Play, Add}`) rather than forwarding the query back to the hub. A server without an audio output omits the `playback` capability and refuses calls for its own player with `unsupported` and reason `no_player`. See [Routing playback and queue calls](#routing-playback-and-queue-calls) for remote targets.
- **Durable jobs:** Long-running work (`library.scan`, `transcode.run`, `lastfm.sync`, `imports.run`) creates or returns a durable `Job` in `server.db` (`queued`, `running`, `canceling`, `succeeded`, `failed`, `canceled`) with counters (`done`, `total`, `bytes`, `failed`, `skipped`), `label`, `error`, and kind-specific summaries (`scan`, `sync`). Starting a scan for a root already being scanned returns the running job. `jobs.list` returns the newest 100 jobs, and the last scan of each folder where that is older (of the 100 scanned last), so that no number of other jobs hides how a folder's scan went; `jobs.get` returns a job, its failed `JobItem` rows in order as far as one message has room and, for an encode batch that has ended, what came of each track in request order (`transcodes`: `encoded` with its key, size and hashes, `passed_through`, `blocked` or `failed` with a reason); `jobs.cancel` requests cooperative cancellation before the next library transaction begins, and once acknowledged the job never ends `succeeded` (ending `canceled` even if a transaction already in flight committed, or `failed` if an in-flight step errored), so clients read what was applied from the library or import run rather than inferring it from the job's terminal state.

## Devices

Portable players and folders the library is synced to have one capability, `devices`, one topic, `devices`, and thirteen calls, with wire types in `sync_device.rs` named `Device…`; what a listen was played on is a `HardwareKind`. Reads need `library:read` and commands `library:write`; `devices.addFolder` takes a path on the server called and needs `folders:manage` as well, so a satellite refuses it rather than forwarding it. A satellite forwards the other twelve calls and the topic to its hub.

- **Two revisions (plus rules):** `deviceRevision` moves with anything said of a device, a run's progress included. `planRevision` moves only when a plan's inputs do (the library, the settings, the inventory, or first-sync play-log inputs), and a call naming one that is no longer the plan is refused as `plan_stale`. `rulesRevision` moves whenever the device's rule list changes, and `devices.set` accepts `expectedRulesRevision` to guard whole-list rule edits with `conflict`. An attached device with no live read gets no new preview from what was last seen of it. A preview saved before a failed read that no run has consumed can still be returned.
- **A rule is a saved list query:** `list` (`albums` or `tracks`) and a `Query` (as saved on `sync_rule`), with a `limit` of rows beside it, since a query has none of its own.
- **A format is settings by value:** `DeviceFormat` is one tagged choice (`lossless` with `hiRes`, or `encode` with `DeviceLossyTarget` encoder settings) rather than a profile's name. A lossy master is only ever sent as it is.
- **Beginning again:** `beginAgain` in `devices.sync` begins a new epoch of a device's storage, treating every file already on it as unmanaged (existing files at matching paths block until moved or removed, raising `paths_blocked`). It is how a new device is set up, and the way out for one whose marker is gone or whose record the library is behind (`record_behind`); its settings and rules stay.
- **A choice is on what was shown:** a conflict carries the device file's `signature`, and `devices.resolve` names it, so a choice reaches that file and no other.
- **Typed reasons and start eligibility:** attention reasons (`DeviceAttentionCode`, each with its own `level`), probe notes (`DeviceProbeNote`), and action error codes (`SyncActionErrorCode`) are closed enums in the contract. `devices.get` carries `start` (`canSync`, `requiresBeginAgain`, `requiresAcceptCut`) so clients do not re-derive start preconditions from attention codes. A picture's key is a word path, and a client draws the default for one it does not know.
- **List summary (`Device`):** `devices.list` carries `toCopyBytes` and `counts` (`DeviceCounts`, including `retag` for zero-byte out-of-band metadata updates) whenever a current plan exists so clients can distinguish an up-to-date device from one with removals, retags, conflicts, or blocked tracks without issuing `devices.get` per row; both are omitted when no plan exists or the pre-run plan is spent.
- **On-device music:** `devices.music` pages the tracks Ritornel wrote that are on the device (one row per canonical appearance, flat or grouped by album, artist, or current claiming rule; expanding a group always returns its tracks), stamped with `deviceRevision`, with optional `pending` summaries of remaining `add`/`replace`/`retag`/`remove` actions from the run under way or current plan. `devices.actions` accepts `excludeDone` to omit completed actions before grouping during a run.
- **Clean ejects and non-mounted devices:** `connection.ejectedAtMs` records when a removable device was cleanly ejected and persists across hub restarts until the device attaches again; it is omitted while attached and when a device disconnects without being ejected. USB MTP players (such as `DeviceFamily::Zune` in `DeviceMode::Mtpz`) report `capabilities.eject = false` and refuse `devices.eject` with `invalid` (`reason: "not_ejectable"`).
- **Play logs, counters, and clocks:** logging devices (`capabilities.plays = true`, `capabilities.scrobble = true`) carry `settings.logClock` (`local` or `utc`), seeded from the first probe that reports one (defaulting to `local` if a logging device records an endpoint before any probe reports one) and never overwritten by later probes. Re-adding a forgotten device starts a fresh endpoint with its own clock setting. Changing `logClock` via `devices.set` retroactively re-dates the device's logged plays using their recorded file lifetimes (emitting `library` `Stats` when plays re-derive), and refreshes never-tried pending deliveries while leaving already-tried deliveries as they were. When `scrobblePlays` is enabled, plays from reads that report no device clock pass; plays from reads whose device clock was checked and disagreed with the host are withheld with `DeviceNotSent::ClockWrong` (`clock_wrong`); and plays from a `local` read with neither a covering listener zone period nor a host zone cannot be dated or clock-checked and are `undated`. On `probe.clock`, `deviceAtMs` is the raw reading encoded as though UTC and `skewMs` is the hub-resolved signed difference (`interpreted_device_ms - host_ms`, omitted when no zone resolves a `local` reading). Counter-based players (`capabilities.plays = true`, `capabilities.scrobble = false`, `capabilities.id3v1 = false`, `capabilities.embeddedCover = false`, `settings.logClock = null`) record undated plays bounded by `notBeforeAtMs` and `notAfterAtMs` on `DevicePlay`, always report `DeviceNotSent::Undated`, and refuse `scrobblePlays: true` and `id3v1: true` on `devices.set`.
- **Clearing a setting:** in `devices.set` a field left out is kept; a nullable setting clears on `null`, while settings that cannot be cleared (such as `whenFull`, `onConnect`, and `logClock`) treat an explicit `null` the same as omitted. What is set while something is done with the device is planned for once that is over. A `folderPurpose` other than the one kept brings its own format and picture size unless the same call gives them, decided inside the write; the one kept, sent again, changes neither.
- **Optimistic rule locking:** `devices.get` returns `rulesRevision`, incremented on each `devices.set` call that updates `rules`. Callers may pass `expectedRulesRevision` on `devices.set` when updating `rules`; a mismatch fails with `conflict` (`reason: "rules_stale"`, `currentRevision`).
- **One thing at a time:** `devices.sync`, `devices.eject` and `devices.forget` are refused as `conflict` with the reason `busy` while the device is read, synced or ejected, and after a run was stopped until its writer has. `devices.eject` is refused so while any device on the same disk is, since they go together.
- **A path on the server** is in `facts.path` alone, of a folder, for a session that holds `folders:manage`, which no link does. What the system said of an action that failed (`error.detail`) is for the same sessions; its `code` is for all.
- **Rows:** `devices.actions` reads a plan's preview or a run's frozen actions, with one set of filters and groups. A group's ID is made from what it is of. A run's rows have IDs of their own, and once a later run's have taken their place a call for them is `not_found` with the reason `actions_expired`.
- **Receipts:** `devices.set`, `devices.addFolder` and `devices.forget` are library commands; `devices.resolve` commits durable `skip` changes (adding or clearing `device_skip_choice`) as a library command returning `revision` and keeps ephemeral-only conflict receipts in `server.db`; `devices.eject` has its receipt in `server.db`, and `devices.sync` the receipt of its job. A command sent again answers with the device as it is now. A job of a sync names no target.

The `devices` event names the device, its revision, the kinds of change (`state`, `settings`, `plan`, `actions`, `music`, `plays`) and, during a run, the run whole. Events are coalesced by device, at most four a second.

## Media

Cover art and artist portraits are served over plain HTTP at `GET /v1/images/{imageId}/{size}`:

- **Fixed buckets and immutability:** `{size}` must be one of `IMAGE_SIZES` (`[64, 96, 128, 192, 256, 384, 512, 768, 1024, 2048]`, longest edge in pixels), also advertised in `PublicDescriptor.imageSizes`. A client asks for one of those that its server advertises: 2,048 came with contract 23, and a later server may add another, but takes none away (`scripts/contract_schema.py`). A satellite asks its hub for the largest size up to the wanted one that the hub advertises (`Uplink::served_size`), so for 1,024 in place of 2,048 where that is the largest. A picture is never scaled up. Responses are `image/jpeg` with `Cache-Control: private, max-age=31536000, immutable`; a changed image gets a new `imageId`. Invalid IDs, non-bucket sizes, or missing covers return `404 Not Found`.
- **Masters for satellites:** `GET /v1/audio/{trackId}/{sourceItemId}/{revision}` serves a master to a link session with `library:read` alone, whole or one byte range of it (`206 Partial Content`, or `416` past its end), streamed in 256 KiB chunks. Each request is answered only while the catalog still holds the revision `link.copies` offered (`404 Not Found` otherwise) and the file's size and modification time are what the scan recorded (`409 Conflict` otherwise). A satellite pulls it in ranges into `cache/audio/` in its data directory, refusing one that is not of the offered `sizeBytes`, plays it as it comes, and takes a `200` with the whole from a hub that does not take ranges (`apps/server/src/masters.rs`). The cache keeps the newest 2 GiB, or what the `cache_budget` setting says, and is tidied as the server starts.
- **On-demand rendering (`apps/server/src/media.rs`):** Cache hits are read via `spawn_blocking`. Cache misses run on a dedicated 4-thread `CoverPool` in LIFO (newest-first) order so covers currently scrolled into view render before stale off-screen requests. Dropping the request removes its waiting job immediately. Each worker applies readable EXIF orientation before scaling and catches panics so a bad image cannot shrink the pool. A size below 512 is made from a cached copy of 512 or more that is square and at least twice as large, if a file of the library has the picture, so also while that file cannot be read. Sizes from 512 up are always made from the original, so no copy is made from a copy of a copy. A picture that only a download has is always read whole, by which the hub knows that it is used or lost (["The picture cache" in `docs/internals/artwork.md`](artwork.md#the-picture-cache)). Previously cached JPEGs keep their rendered pixels. Below cover renders and on-demand page-open colour requests, a single lowest-priority backfill slot fills missing `image.dominant_color` values one picture at a time after startup, scans, and portrait imports.

## Errors and capabilities

Every RPC failure returns a JSON-RPC error object `{ code, message, data: { code, retryable, details } }` (`crates/ritornel-contract/src/error.rs`). Clients branch strictly on `data.code`, never on `message` or the JSON-RPC integer `code`. The set of codes is open: a client reads one it does not know (`ErrorCode::Unrecognized` in Rust, holding the code as it came, and `unrecognized` in Swift) as a failure it cannot act on, and only a string is a code. A frame writes such a code back as it came, with its JSON-RPC number, message and details, so a satellite relays one from a newer hub unchanged, as it does `details.reason` (`error_value` in `crates/ritornel-contract/src/frame.rs`). Local code still interprets an unknown code by its `retryable` (`RpcError::known_kind`). A handoff whose peer answers an unknown code ends only when that code is not retryable (`permanent` in `apps/server/src/dispatch/handoff.rs`). An error may say why, finer than its code, as `details.reason`, a word of the open set `ErrorReason` (`RpcError::with_reason` and `RpcError::reason`). Only a string is a reason: an error whose `reason` is anything else is refused, in Rust and in Swift. A client reads a reason it does not know as none it can act on, a satellite relays it unchanged, since `details` is carried whole, and `with_reason` writes one this side does not know as it came. `malformed_record` is a listen sent to `link.observation` that no hub of this contract will take: one holding a number no clock or track reaches, or one that is not a listen. A record version the hub does not read, later or older, is `unsupported` instead, and the satellite sends it again once the two share a version.

| `data.code` | JSON-RPC `code` | `retryable` | Meaning |
|---|---|---|---|
| `invalid` | `-32602` (`-32700` parse, `-32600` frame) | `false` | Malformed frame, bad params, or missing `server.hello`. |
| `not_found` | `-32000` | `false` | Referenced ID does not exist. |
| `conflict` | `-32000` | `false` | State or `expectedRevision` conflict (`details.currentRevision` when applicable). |
| `plan_stale` | `-32000` | `false` | A previously computed plan is no longer valid. |
| `unavailable` | `-32000` | `true` | Resource exists or server is healthy, but cannot serve now (for example no library yet, stopping, or missing export folder). |
| `forbidden` | `-32000` | `false` | Call, topic, or table requires a permission or link session the caller does not hold. |
| `unsupported` | `-32601` | `false` | Unknown method, contract version mismatch, unsupported filter version, or missing server capability (such as no audio output). |
| `idempotency_mismatch` | `-32000` | `false` | Same `commandId` reused with different parameters, or a `link.observation` listen whose `observationId` another observation already holds. |
| `internal` | `-32603` | `false` | Unexpected server failure (logged by server). |

Connection drops and RPC timeouts are client-side errors (`Error::Transport` and `Error::Timeout`); the server never emits a `transport` code. `ritornel-client` bounds outbound calls and inbound events, enables TCP keepalive on sockets it opens, checks WebSocket liveness with Ping/Pong (sending a Ping after 30 seconds without inbound traffic—satisfied by any inbound frame, including the server's 15-second greeted-session pings during long ordered calls—and closing 15 seconds later if nothing arrives, while also bounding stalled WebSocket writes to 30 seconds; callers should therefore avoid pipelining writes larger than socket buffer capacity while a long ordered call runs), defaults RPC calls to a finite timeout, surfaces event lag and malformed frames on the event stream while passing over unknown future topics, and accepts RFC 9110 EOF-clamped `206 Partial Content` range responses. When a connection ends, it hands over the replies and buffered events it can still read, fails every call left waiting, and ends the event stream (`crates/ritornel-client/tests/conformance/` plays scripted connections against it).

Clients gate optional behavior on `PublicDescriptor.capabilities` rather than version numbers. Every server serves the `servers` and `library` topics, `media.token`, and `GET /v1/images/{imageId}/{size}` (supported sizes in `imageSizes`), so those carry no flag. The flags are for what a build or a role may lack:

- `link` — `link.invite`, `link.manage`, and `link.status`.
- `devices` — portable players and synced folders: the `devices.*` calls and the `devices` event topic. A hub advertises it when built with the `portable-sync` feature. A satellite advertises it unless its hub has answered without it, forwards reads such as `devices.list` to the hub, and refuses `devices.addFolder` as `unsupported` with the reason `on_the_hub`. An unassigned server, holding no library, answers every call `unsupported` with the reason `no_devices` in a `portable-sync` build, and `not_built` in one without it.
- `players` — player discovery, the `players` topic, and routing playback and queue calls on a hub or a linked satellite.
- `playback` — `playback.*` and `queue.*` calls and `playback`, `progress`, `queue` topics (advertised only when the server has a player).
- `curation.lookup` — `curation.lookup`, the MusicBrainz lookup, which the hub carries out. A hub advertises it only when built with the `musicbrainz` feature and while neither lookups nor MusicBrainz are off. Without the feature it refuses the call `unsupported` with the reason `not_built`, and while they are off `unavailable` with `lookups_off`. A satellite forwards the call whatever its own build, so a client of a satellite reads the hub's flag (`hubCapabilities`).
- `lastfm` — Last.fm scrobbling and history import, the `lastfm.*` calls, advertised only by a hub built with the `lastfm` feature. A hub built without it answers `lastfm.status` with `available: false` and refuses the other calls with the reason `not_built`. A satellite forwards `lastfm.status`, `lastfm.sync` and `lastfm.report` to its hub, and refuses sign-in, sign-out and `lastfm.setScrobbling` as `unsupported` with the reason `on_the_hub`; a client of a satellite reads the hub's flag (`hubCapabilities`).

## Database inspection

Developer tools inspect `library.db` and `server.db` through six read-only RPCs (`crates/ritornel-contract/src/inspect.rs`, `crates/ritornel-engine/src/inspect.rs`, `apps/server/src/dispatch/inspect.rs`) without exposing arbitrary SQL over the wire. They are only sure to work between a client and a server of the same contract version:

- **`ops.db`** (`status:read`, `server:manage`): returns file/WAL sizes, SQLite page stats, applied migrations with SHA-256 checksums, every table and view grouped by durability layer (`evidence`, `decision`, `bookkeeping`, `rebuildable`) with row counts, columns (omitting all five `secret_*` columns and indexes referencing them on `server.db`, driven by `schema/tables.toml`), foreign keys, indexes, triggers, and operational queue depths (`observation_outbox` pending and open, `history_delivery`, `history_ingest_conflict`). On a satellite, answers locally for the satellite's own `server.db` (`library` is omitted).
- **`ops.table`** (`server:manage`, `library:read`): returns paged rows (up to `MAX_INSPECT_ROWS` = 200, stopping early with `truncated: true` if a page reaches the 512 KiB response budget) and optional single-column exact equality filtering for every table and view in `library.db` (which holds no `secret_*` column) but the FTS5 search index, its shadow tables, and SQLite's own internal tables (`sqlite_*`), and all 14 manifest tables in `server.db`. On `server.db`, every page query runs in `ServerStore::ops_table` (`crates/ritornel-store/src/ops.rs`) over a private read-only connection executing fixed-template `ORDER BY rowid` queries over explicit `ops_public_columns` (preventing covering-index sort-order leaks as well as `EXPLAIN` and `SELECT *`), backed by a SQLite `SQLITE_DENY` public-column allowlist compiled from `schema/tables.toml` that blocks all five `secret_*` columns (`server_identity.secret_signing_key`, `session.secret_token_hash`, `session.secret_media_token_hash`, `hub_link.secret_token`, `service_session.secret_session_key`). Large binary blobs are summarized as `{ "blobBytes": N }`, and path-bearing or error-bearing columns in `server.db` (`root.abs_path`, `service_session.scrobbling_place_json`, `server_setting.value_json` for path-carrying keys, path-carrying `command_receipt.result_json`, `job.params_json`/`current_label`/`error`/`checkpoint_json`, `job_item.item_ref`/`detail_json`, and `observation_outbox.last_error`) are redacted to `null` (and refused as filter targets) unless the session holds `folders:manage`. On a satellite, `db: "server"` reads the satellite's `server.db` and `db: "library"` returns `unsupported` (`reason: "hub_only"`).
- **`ops.entity`** (`library:read`): traces a `recording`, `track`, `release`, `source_item`, or `audio_asset` through its `source_item`, `source_item_revision`, `audio_asset`, identifier/metadata claims, and active `exclude` rows in `curation_decision`. Current bindings are available through `ops.table` on `placement`. Exclusions carry their `decisionOrigin` (`actor`, `resolver`, `rule`) and, for one an actor made, its `actorKind` (`person`, `agent`, `server`) and, when made through one, the `actorSessionId` they were made through. Absolute host paths (`absPath`) are included only when the session holds `folders:manage` and the root lives on this server. On a satellite, forwarded to the hub.
- **`ops.play`** (`library:read`): returns a derived `play_event` alongside its raw `history_observation` rows, join/dedupe reasons, `history_delivery` rows, and the `adjustments` that target it (both by `history_adjustment_target` and by endpoint window) with the `actorSessionId` each was made through. On a satellite, forwarded to the hub.
- **`ops.conflicts`** (`status:read`, `library:read`): pages `history_ingest_conflict`, stuck/refused/unknown `history_delivery` rows, and waiting `observation_outbox` items (`lastError` omitted without `folders:manage`). On a satellite, forwarded to the hub (inspect a satellite's own `observation_outbox` via `ops.table` on `db: "server"`).
- **`ops.revisions`** (`status:read`): pages the `library_revision` write log newest first, each with the `actorSessionId` and `actorKind` of the session it was made through, if any. On a satellite, forwarded to the hub.

## Runtime and log diagnostics

Two separate read-only RPCs report live process/pipeline diagnostics and bounded log tails (`apps/server/src/dispatch/inspect.rs`, `apps/server/src/logs.rs`):

- **`ops.runtime`** (`status:read`, `server:manage`): returns an on-demand runtime snapshot (`RuntimeSnapshot` in `crates/ritornel-contract/src/inspect.rs`) with monotonic process uptime, version, contract version, outbox depths (`pending`, `ready`, `quarantined`), bounded data-directory storage breakdown (`StorageStatus`: `availableBytes`, `totalBytes`, `libraryDbBytes`, `serverDbBytes`, `cacheUsedBytes`, `localBackupsBytes` covering `<data-dir>/backups` only, `logsBytes`, and `truncated`), local audio pipeline counters, active output spec, and output problem when the server has a player, and satellite link/master-pull metrics when linked to a hub. On a hub, `serverId` routes the snapshot to a connected satellite over its presence socket. Refused from satellite link sessions.
- **`ops.logs`** (`status:read`, `server:manage`, `folders:manage`): returns a bounded chronological tail of structured JSONL log entries (`OpsLogs` in `crates/ritornel-contract/src/server.rs`, default `limit` 100, max 500, optional `minLevel` and `sinceAtMs`, bounded disk scan, per-entry size cap, and payload caps). Requires `folders:manage` because log lines can carry host filesystem paths. On a hub, `serverId` routes the read to a connected satellite over its presence socket. Refused from satellite link sessions.

## Method summary

The methods registered in `crates/ritornel-contract/src/methods.rs`, by area (see `contract/contract.ts` for exact field types):

| Area | Methods |
|---|---|
| Session & server | `server.hello`, `server.status`, `ops.logs`, `servers.list`, `players.list`, `events.subscribe`, `events.unsubscribe`, `server.backup`, `health.dismiss`, `server.settings`, `server.setSettings` |
| Transcoding | `transcode.run` |
| Linking | `link.invite`, `link.manage`, `link.status`, `link.tracks`, `link.copies`, `link.observation`, `link.event`, `link.ping`, `link.renew`, `link.confirm`, `link.handoff` |
| Library & sources | `library.create`, `sources.list`, `sources.add`, `sources.items`, `library.scan`, `library.stats`, `sources.setWatching`, `library.coverage`, `library.coverageSubjects`, `images.import`, `images.folders` |
| Jobs & identity | `jobs.list`, `jobs.get`, `jobs.cancel`, `ops.identityReview` |
| Browse & media | `artists.list`, `artists.locate`, `albums.list`, `albums.locate`, `tracks.list`, `tracks.locate`, `library.search`, `albums.get`, `albums.credits`, `artists.get`, `tracks.get`, `media.token` |
| Playback & queue | `playback.get`, `playback.play`, `playback.pause`, `playback.resume`, `playback.stop`, `playback.seek`, `playback.skip`, `playback.jump`, `playback.set`, `playback.move`, `playback.setMediaTarget`, `queue.window`, `queue.edit`, `player.loadTracks` |
| History & ratings | `history.recent`, `history.onThisDay`, `history.artist`, `history.album`, `history.artists`, `history.albums`, `history.songs`, `history.neighbors`, `history.search`, `history.recording`, `history.stream`, `history.span`, `history.plays`, `history.sessions`, `history.session`, `history.rebuild`, `history.timeZones`, `history.setTimeZones`, `history.export`, `library.setRating` |
| Last.fm | `lastfm.status`, `lastfm.signInStart`, `lastfm.signInFinish`, `lastfm.signOut`, `lastfm.sync`, `lastfm.setScrobbling`, `lastfm.report` |
| Imports | `imports.stage`, `imports.run`, `imports.get`, `imports.list` |
| Curation | `curation.discs`, `curation.lookup`, `curation.list`, `curation.get`, `curation.preview`, `curation.apply`, `curation.answers`, `curation.answer`, `library.editMetadata` |
| Identification | `identification.list`, `identification.compare`, `identification.search`, `identification.editions`, `identification.choose`, `identification.refuse`, `identification.undo` |
| Covers | `artwork.offers`, `artwork.look`, `artwork.choose`, `artwork.undo` |
| Online lookups | `providers.list`, `providers.set`, `focus` |
| Devices | `devices.list`, `devices.get`, `devices.formats`, `devices.actions`, `devices.music`, `devices.unmanaged`, `devices.plays`, `devices.set`, `devices.addFolder`, `devices.resolve`, `devices.sync`, `devices.eject`, `devices.forget` |
| Inspection | `ops.db`, `ops.table`, `ops.entity`, `ops.play`, `ops.conflicts`, `ops.runtime`, `ops.revisions` |

## Identification calls

Contract 21 adds five calls, and changes no shape that contract 20 has. Contract 24 adds three more, `state` on each row, and the `match` filter of `albums.list` (["Picking an album"](#picking-an-album) below). What four of the calls are about is in [`docs/internals/identification.md`](identification.md), and `albums.credits` in [`docs/internals/album-credits.md`](album-credits.md).

- **`identification.list`** (query, `library:read`, forwarded) gives the decisions about which album at an online service each release is, that about the release that came into the library last first. `releaseId` asks about one release, which is given also when nothing was found or decided about it, and `outcome` for one outcome. Releases that nothing was found or decided about are given for the outcome `pending`, and left out when no outcome is asked for. `limit` is from 1 to 500, 50 when left out, and one out of range is refused as `invalid`. `beforeReleaseId`, the `nextReleaseId` of the page before, gives the next page. A release's place does not change when it is decided about again, so a list read in pages misses none that was there from the start. A decision that cannot be read counts as none, so its release is given as `pending` where those are asked for. `automaticLookups` says whether the hub looks albums up by itself in this run. It is `false` as well when the hub cannot ask MusicBrainz. No call changes it: it is a setting of the hub's `config.toml` (["Online lookups" in `docs/internals/identification.md`](identification.md#online-lookups)).
  - `seen` stands for all that the row shows and that a decision about the release would rest on. The two commands below take it, so that a listener decides about what they were shown. It is opaque: a client compares it with nothing and keeps it with the row.
  - `release` is what the library shows the release as, with the number of tracks that its files are of (`trackCount`) and how many of those have no file that is there (`missingTrackCount`), and `matched` what it is at the service: a release (`edition`), the album (`album`), or both, with what tells two pressings of one name apart: the title, artist, year, country, formats, number of tracks and the service's page (`link`). A client shows those, and needs no ID and no other call to show a row. For a `tie`, `tied` has the same about each that fits, one of each album when a disc named them, and ten at most.
  - In contract 26 a `nothing` row can carry `near` (`RejectedRelease`). Its `candidate` is a `MatchedRelease` summary and its `delta` describes the difference. A positive time means the file is longer. Neither accept nor refuse takes this candidate. A suggestion’s open `reason` names the difference or the check that prevented attachment. Clients can use `identification_reason` for English labels.
  - `choiceDecisionId` is the listener's choice when the outcome is `chosen`. `dormantChoices` are those made for other files than the release has now, or refused since, and `refusals` the releases that were refused for any of its files. Each has its `decisionId` and the `release` it is about.
  - A row lists ten dormant choices and ten refusals at most, the last ones, and `moreDormantChoices` and `moreRefusals` count the others. The row of a release that was asked for by its `releaseId` lists as many as come to 200 KiB of each, which is some hundreds, so that every one can be undone. A name of more than 200 characters is cut and ends in an ellipsis. So no other row is larger than 170 KB.
  - `state` says how the release stands with its match: `matched`, `review`, `looking` or `unmatched` (["Match state" in `docs/internals/identification.md`](identification.md#match-state)). The hub works it out from the outcome and from whether it is yet to look the release up, so a client groups and filters by it and makes none of its own. It is since contract 24, and an older server leaves it out.
  - The outcome `pending` is of a release that the hub has yet to look up, or to look up again. It is listed for its refusals or its dormant choices, when it was asked for by its ID, and when the list is of this outcome. Its `decidedAtMs` is 0 when nothing was decided about it, and `state` tells one that the hub will look up from one that it will not.
  - A page ends early, with a `nextReleaseId`, once its rows are 512 KiB. A hundred rows are usually about 75 KB.
- **`identification.choose`** (command, `library:write`, forwarded) says that a release is `named`: what a service calls the album, as a scheme and a value. It takes the `seen` of the release's row, and answers `plan_stale` when anything that stands for is another by now, `conflict` with the reason `already_chosen` when that album is chosen already, and `invalid` for a release without files. By its `mode`:
  - `accept` takes an album that is listed for the release, as `matched` or among `tied`, by its `edition`, or by its `album` when it has no edition, and sends no request. One that the row does not show is `invalid`.
  - `look_up` has the hub look the release up at MusicBrainz, waiting its turn behind a `curation.lookup`. The hub answers `unsupported` (`not_built`) without MusicBrainz in the build, `unavailable` (`lookups_off`) when lookups or MusicBrainz are off, `invalid` for another scheme or a malformed release ID, `unavailable` when the lookup fails (with the reason `busy` and `retryAfterMs` as below, when asking again may do), and `not_found` when MusicBrainz has no such release. `seen` is compared before the lookup and again once it has returned.
  - The result has the choice's `decisionId` and the `release`, by the ID that MusicBrainz has for it now. For one that was looked up, `misfit` says why it does not fit the files, if it does not.
- **`identification.refuse`** (command, `library:write`, forwarded) says that a release is not `named`, which its row shows as `matched` or among `tied`, and is named as `accept` does. It takes the row's `seen` as `identification.choose` does. The result has the refusal's `decisionId` and the `release` that was refused.
- **`identification.undo`** (command, `library:write`, forwarded) takes back a choice or a refusal by its `decisionId`, and no other decision. As in the result of `curation.apply`, `decisionId` is the undo's own and `undoesDecisionId` that of what it undid.

- **`albums.credits`** (query, `library:read`, forwarded) says who made one album. It takes a `ref` as `albums.get` does, and answers `not_found` for an album the library does not have. It waits for no service.
  - `identification` is the row that a page of `identification.list` gives for the release, so an album's page needs one call. The album has credits while a match is in force, which is the outcomes `attached` and `chosen`. `identification.refuse` and `identification.undo` take what the row says.
  - `providers` has each service, in the order they are asked: its `key`, which never changes (`musicbrainz`, `discogs`), its `name`, its `state`, and the `pages` that the entries in this answer are from, with an address for each. There are no services without a match. A client that shows credits names each service that has pages, as in "Data provided by Discogs.", and links to them.
  - The states are `fetched` (what it said counts here), `waiting`, `failed` (for now, and asked again within the hour), `blocked` (it is asked by what the service before it says, which has failed or gave nothing that can be read), `lookups_off` (all of them, or the service's own switch), `no_token`, `token_refused`, `absent` (the service has no such album, or nothing leads to one there) and `unreadable`.
  - `sections` has the headings in order, those of less interest marked `secondary`, and none that is empty. An entry has a `name`, the `tracks` they are on and their `roles`, each with its own tracks. A role is `implied` when nobody says what they did and its text is only the server's word for the heading. Tracks are spans of places in `trackIds`, which is in the order of `albums.get` and is there when `sections` has any. No tracks means that it is not known which. Two entries of one name under one heading are two people.
  - Since contract 23 an entry has an `imageId` where a portrait of them is known, a square that clients show in a circle. `portraitSources` has the credits that the portraits in this answer require, each once: the `source`, its `credit` line and the `creditUrl` that this links to. A source that asks for none is not in it. A client that shows the portraits prints these in one line. While an album is in focus, missing portraits are looked for, and one that lands or goes sends a `library` event with the word `credits`, upon which a client reads the credits that it shows again. Both fields are left out where there is nothing to say, and always by an earlier server.
  - Names and roles of more than 200 characters are cut, an entry has 50 roles at most, and the whole answer 512 KiB. `moreRoles` counts the roles that are left out of an entry, and `moreEntries` the entries that are left out at the end of the page.

The three commands take a `commandId` and answer with a receipt, as every command does. An ID is compared as its service writes it: those of MusicBrainz and AcoustID are taken in either case, and an ISRC too, while any other ID keeps the case it has.

Every change to what `identification.list` gives sends a `library` event with the word `identification`, once for each write: a command's, and by the hub itself one for each batch of decisions and each check that took something back. The word stands alone unless the same write changed something else, and a client that shows no matches and filters no list by them passes over it. The `providers` events tell how far the hub has come.

Whatever changes the answer of `albums.credits` for any album sends a `library` event with the word `credits`: credits that were fetched, and a service that fails, refuses the token or may be asked again. It is sent at once for the album whose credits were last read, while something is left to ask about it, and otherwise every half a minute at most. It does not say which albums it is about, and how far a service is moves no `libraryRevision`. So a client reads the credits that it shows again on the word, whatever the revision, and once it is connected again. A change of an album's match, told by `identification`, changes its credits too.

A client on an older server, or on a satellite whose hub is one, finds none of the calls there that the server does not have: `Descriptor::can` says so before a call.

### Picking an album

Contract 24 adds three queries for a listener who wants to see what fits, or to match another album. None of them stores anything, takes a `commandId` or sends an event. Each answers `not_found` for a release that the library does not have.

- **`identification.compare`** (query, `library:read`, forwarded) takes a `releaseId` and gives its files beside the tracks of what the hub holds for it: its match or its choice, each release of a tie, the closest rejected release, or otherwise the releases named by the files. New ties carry their own track lists. Since contract 26, `nearDelta` repeats the difference on the list row. It asks no service, so it answers with lookups off. `comparisons` is empty when nothing is held. Beside them it has what explains the row: `step` and `reason` as `identification.list` has them, `localArtist`, who the files say the album is by, to show beside the `artist` of a candidate, and `localHasDiscLayout`, whether a rip log or CUE sheet shows files of the release to be the tracks of a CD, to show beside its `formats`. Each may be left out.
- **`identification.search`** (query, `library:write`, forwarded) searches MusicBrainz for the albums that a release may be, the likeliest first. `artist` and `title` are those of the files when left out, and one may be empty. With both empty it is `invalid`, as is a name of more than 200 characters. Each album has its `album` ID, title, artist, first `year`, `kinds`, the `trackCounts` of its editions, and how many `editions` were found.
- **`identification.editions`** (query, `library:write`, forwarded) takes a `releaseId` and an `album`, a `musicbrainz:release-group`, and gives the files beside the editions of that album, those that fit first. It reads one page, from `offset` or from the first. `nextOffset` is the `offset` of the next, and is left out on the last. A page has as many editions as MusicBrainz gives, 25 at most, so a client takes `nextOffset` as it comes and does not work it out. Of pressings with one track list the one that is the release's match is the `candidate`, where it is on the page. An ID in another scheme or form is `invalid`, and an album that MusicBrainz does not have `not_found`.

`identification.compare` and `identification.editions` answer alike (`MatchComparisons`). Each comparison has the `candidate`, whose `edition` `identification.choose` takes with the mode `look_up`, how many `pressings` have its track list, `misfit` when it does not fit, and `rows`:

- A row has the `local` file, the `candidate`'s track, or both. A file alone has no place on that edition, and a track alone has no file. `rows` is empty when the hub has no track list of the candidate, or when the answer has no room for them. `trackCount` of the candidate and `misfit` are given all the same.
- `lengthDeltaMs` is the file's length less the track's, and is left out when either is not known. `lengthDiffers` is then `false`: an unknown length is no difference.
- An answer is 512 KiB at most. The last comparisons lose their `rows` before any is left out, so every edition of a page is given. `more` counts the editions on the pages after, and any comparison that there is no room for even so.

The last two wait for MusicBrainz, before all background work and for 20 seconds at most until their request is sent. They run beside a session's other calls, and a satellite waits for them as for `curation.lookup`. They answer `unsupported` (`not_built`) and `unavailable` (`lookups_off`) as `identification.choose` does. When MusicBrainz is busy or does not answer in time, that is `unavailable` with the reason `busy`, and `retryAfterMs` in the details says how long it rests, where that is known.

## Choosing a picture

Contract 23 adds four calls by which a listener chooses the cover of one album, or the portrait or the header of one artist. What they are about is in ["The chooser" in `docs/internals/artwork.md`](artwork.md#the-chooser). All are forwarded by a satellite, whose link needs `library:write` for the last three.

- **`artwork.offers`** (query, `library:read`) takes a `subject`: its `type`, and what goes with that. For `album_cover` that is the `album`, a reference as `albums.get` takes, and for `artist_portrait` and `artist_header` the `artistId`. It gives the `target` that it is about, which has the same `type` and the `releaseId` or the `artistId`, and which the next two calls take. A client that cannot read it keeps it whole and makes neither call. It asks nobody.
  - `tiles` are the pictures, its own first (`kind` is `own`): that of the files, or the portrait in the picture folder. Those of an artist are shown and measured as they are cropped. Each has a `tileId`, which only means something to `artwork.choose`, and the `sources` that have it, with the credit line of each that asks for one. `imageId`, `width` and `height` are there once the picture was downloaded. `isAutomatic` is what shows without a choice, and `isChosen` what the listener picked. The `own` tile is not `isAutomatic` where it is a cover of fewer than 300 pixels, even while `inForce` says that it shows: a better one may still be found, so picking it is a choice.
  - `keys` has each service with what it is asked by and its `state`: `not_asked`, `asking`, `there`, `not_there`, `not_now` (it failed, or is left alone for now), `off`, `no_token` or `token_refused`. What a service said before is given also while it is switched off.
  - `inForce` is `own`, `automatic`, `picked` or `none`, with the `decisionId` of the choice behind the last two, and behind `own` where the listener chose the small cover of the files. `pickState` is there while the server does not have the picked picture, and says why, in the words of `state`. Nothing shows until it does.
  - `seen` stands for all of this. `artwork.choose` takes it, and answers `plan_stale` when it is another by now.
- **`artwork.look`** (command, `library:write`) takes the `target`, and has every service asked for its pictures that has yet to say which it has. It answers at once, with `looking` false when nobody has anything to add, and also while lookups are off. Looking is over once neither the `state` of a key nor `pickState` is `asking`.
- **`artwork.choose`** (command, `library:write`) takes the `target`, the `seen` and a `choice`: a `tile`, `none` or `automatic`. The `own` tile is the same as `automatic`, unless it is a cover of fewer than 300 pixels: that is a choice, as without one a better cover that was found shows. It answers `conflict` with the reason `already_chosen` when that is what is in force, and `invalid` for a tile that is not there.
- **`artwork.undo`** (command, `library:write`) takes the `decisionId` that `artwork.choose` gave, and answers with the receipt alone. It puts back what that choice replaced, whatever was found since. It answers `plan_stale` once another choice was made for any of the same files, or for the same picture of the artist, and `invalid` for a choice that is undone already.

The three commands take a `commandId` and answer with a receipt. `artwork.look` keeps none: sent again, it joins the look under way.

A choice sends a `library` event with the word `artwork`, as every change of a downloaded album cover, artist portrait, or artist header that shows does (credited-person portraits use `credits`). While a listener looks, each answer of a service sends one with the word `artwork_offers`. That is about what `artwork.offers` gives and nothing else, so a client that shows no chooser passes over it. As with `credits`, a client that does reads again whatever the revision.

`artists.get` gives what shows. Contract 27 adds `alsoTaggedAs`, the other names that lead to the artist, each with the `artistId` to keep it apart by. The artist's `imageId` is their portrait as before, with `portrait` false where a cover stands in. A listener who wants none gets no `imageId` at all. Three more fields came with contract 23, each left out where there is nothing to say: `headerImageId`, three times as wide as it is high, and `portraitSource` and `headerSource`, which name the service that a downloaded one comes from, with the credit line and link where it asks for them. A client shows that line with the picture. Without a `headerImageId` it draws the page from the portrait, as it does with an earlier server.

## Providers

Contract 25 replaces `lookups.status` and `library.settings` with the calls of this section and the next two. A provider is an online service that the hub asks for what the library lacks. What each does is in ["The registry" in `docs/internals/plugins.md`](plugins.md#the-registry). Both calls are forwarded by a satellite, and `ritornelctl providers list` and `ritornelctl providers set` make them.

**`providers.list`** (query, `library:read`) says how each provider is set and what keeps it from being asked:

- **`enabled`** is the switch of all of them, and `globalPause` whether all are paused.
- **`providers`** has those of the build in the order they are asked, also those that are off or lack a credential. Last.fm comes last.
  - `capabilities` says what a provider is asked for: `identification`, `credits`, `covers`, `portraits`, `headers`, `history` or `scrobbling`.
  - `on` is its switch, and `options.searchByNames` that of iTunes for artists and titles. Each has a `setBy`, as in `server.settings`.
  - `credential` is there for a provider that takes one, with its `state`: `none`, `set`, `unusable` (a file that cannot be used, with the reason in the server's log) or `refused`. Its `setBy` is `environment`, `file` (a file that the listener made), `call` or `default` (the one of the build). The credential itself is in no answer.
  - `url` is the address that is asked. Its `value` is there only for a session with `folders:manage`, as `[musicbrainz] url` may name a server on the listener's own network. A link session never holds that, so a satellite's client gets `setBy` alone.
  - `paceMs` is the least time between the starts of two requests.
  - `pause` is the provider's own pause, whatever `globalPause` is.
  - `waits` has what holds requests back, each with its `endsAtMs`: `global` (the provider said to wait), `search` (that holds for searches alone) and `hub` (it is left alone for an hour after five requests in a row without a usable answer).
  - `active` has the requests under way, each with its `priority` (`asked`, `in_view` or `background`) and `startedAtMs`.

**`providers.set`** (command, `services:connect`) changes what it names and answers with a receipt and the `list` as it is then. `enabled` and `globalPause` are for all providers, and `providers` has a change for each `key`: `on`, `pause`, `options` and `credential`, where `null` removes the credential that a call set.

- **It holds at once.** The hub makes the providers again, goes on with those that did not change, breaks off what is under way with a credential that is replaced, or by a name once `searchByNames` is off, and wakes [the reconciler](plugins.md#the-reconciler). All that can fail comes before the receipt is stored, so a change that was acknowledged is in force. Turning providers off also ends the lookup that a listener waits for. Where that makes the hub gain or lose the capability `curation.lookup`, a `servers` event says so.
- **What was set elsewhere stays.** A change of what a flag, the environment or a file in the data directory sets is refused as `conflict` with the reason `set_elsewhere`. Nothing of the call is done then.
- **A credential is written to a file.** It goes to `<provider>.token` in the data directory (["Credentials" in `docs/internals/plugins.md`](plugins.md#credentials)) before anything else is stored, so a call that is cut off and sent again does the rest. It is never in `server.db`, in a log or in a backup. A new one ends a refusal.
- **All else is kept in `server.db`,** in one transaction with the receipt.
- **Last.fm is not set here.** Its `on` is whether it scrobbles, which `lastfm.setScrobbling` changes, and neither `enabled` nor `globalPause` holds for it.

A pause differs from a switch in what is said of it and not in what is sent: a paused provider is asked nothing, whoever asks, and what waits for it stays outstanding.

## Coverage

**`library.coverage`** (query, `library:read`, forwarded) says how much of the library has what the hub looks for. `ritornelctl coverage` prints it. Its `scope` is an album, an artist or a release (`{"type": "album", "id": …}`), and the whole library when it is left out. An artist's scope has the artist and the releases credited to them, and an album's has its releases and their artists.

There are five `measures`. `identification`, `credits` and `covers` count releases, and `portraits` and `headers` artists, as `unit` says. For each:

- **`total`** is every release or artist that has a tile on the wall, also those that nobody can be asked about. `states` adds up to it.
- **`covered`** counts those whose state is `local` (the listener's files have it), `chosen` (the listener said what holds) or `fetched`.
- **`outstanding`** counts those about whom something is still to be asked. It overlaps with `covered`: a cover that shows may still have a better one to look for, and an album may have the credits of one provider and wait for those of another.
- **`earliestRetryAtMs`** is when the first of those that failed is asked about again. It promises no answer, and is left out while only the listener can have them asked about, as during a pause.
- **`providers`** has the same counts for each provider of credits. The other measures leave it empty, as their providers are asked in turn, and the next only for what the last did not have.

| State | Meaning |
|---|---|
| `local`, `chosen`, `fetched` | Covered |
| `review` | Matches were found, and the listener has to say which one holds |
| `waiting` | Still to be asked about |
| `failed` | The last try failed or the provider is left alone, and it is asked again later |
| `paused` | It waits for a provider that is paused |
| `blocked` | There is nothing to ask by, such as credits for an album without a match |
| `no_credential`, `credential_refused` | The provider needs a credential, or a new one |
| `off` | Nobody is asked, by the settings |
| `unreadable` | The provider's reply cannot be read |
| `absent` | Everybody who can be asked had nothing |

**Why nobody is asked goes by the measure.** A picture that nobody can be asked for is `credential_refused`, `no_credential` or `off`, by those of the providers that have its kind (`Providers::why_nobody`). Nothing is outstanding then, whatever is still to be found out about the release or the artist, and a picture that is there still counts as covered. So headers are `off` once Fanart.tv, TheAudioDB and Wikimedia Commons are, whatever is asked for covers. An album that has no match yet says the same of each provider of credits, before that it waits for one.

An album's credits are in the state of the provider that says most, in the order of `MOST_TELLING` in `apps/server/src/dispatch/coverage.rs`.

`provisional` is true while a scan runs or is queued, as the totals grow until it is done.

**`library.coverageSubjects`** (query, `library:read`, forwarded) lists the releases or artists behind one count: those in a `state` by a `measure`, in a `scope`, and for credits also by one `provider`. What came last to the library comes first. `limit` is 50 when it is left out and 500 at most. `nextCursor` is there while there are more, and is the `cursor` of the next page. Each subject has its `title`, its `artist` for a release, and the last `failure` that is kept about it, with the provider, when it failed and when it is asked again. The `reason` is there only for a session with `folders:manage`.

**Both are passive.** They are worked out from what is stored and from what the reconciler holds in memory. They ask nobody, wake nothing and put nothing first.

## Focus

**`focus`** (session call, `library:read`, forwarded) says what a client has on screen: a `subject` as a `scope` names it, or none when it is left out or `null`. The hub asks about that before all that it looks up by itself, and after what somebody waits for (["Focus" in `docs/internals/plugins.md`](plugins.md#focus)). It takes no `commandId`, as sending it again changes nothing. A client sends it as it opens the page of an album or an artist, and as it leaves.

Opening a page is no focus: `albums.get`, `artists.get` and `albums.credits` read and put nothing first.

A session has one focus. It ends with the session, and nothing keeps it. A satellite has a session at the hub for each of its clients, so one client that leaves ends its own focus, and a satellite that goes ends those of all its clients. When a satellite opens the hub connection of a client again, which it does for a client that has a focus and follows nothing too, it says the client's focus again.

### When it is told

The `providers` event carries nothing. It says that `providers.list` or `library.coverage` may have another answer, and one sender (`apps/server/src/provider_hints.rs`) sends it. The first change is told at once. What changes in the five seconds after an event is told together when they are over, so the last change of a burst is always told. It is sent:

- when `providers.set` or `lastfm.setScrobbling` changes anything, or the account of Last.fm does, a stage of the reconciler does something else, a provider is left alone or may be asked again, or a credential is refused,
- when a scan is queued or ends, whatever it found, and when an album could not be identified,
- with a commit that touches the library's releases, their tags, their covers or a decision, also while lookups are off,
- with each album that credits were asked about and each step of the search for a picture.

What it tells is not stored and has no revision, so a client reads again whenever it connects as well.

## Decisions

- **JSON-RPC 2.0 over one WebSocket plus plain HTTP for media.** One socket orders calls and pushed events without a proxy; plain HTTP lets cover art use standard caching and `Cache-Control: immutable`.
- **Stateless revision-stamped list queries.** `{artists,albums,tracks}.list` and `.locate` resolve pages inside a single SQLite snapshot read transaction and stamp both `catalogRevision` and `libraryRevision` on `Page<T>` and `Located`, avoiding server-side view state, idle eviction, and cross-page snapshot drift without blocking WAL checkpointing.
- **Events carry no deltas and no replay log.** Coalescing per `(topic, key)` bounds server memory for slow clients and keeps reconnect recovery simple (re-handshake, resubscribe, and re-read visible state).
- **A satellite restores its clients' hub subscriptions itself.** A client that only listens makes no call that would find the hub's connection gone, so the satellite opens and subscribes a new one when the hub answers again, and does so before its `servers` event says the hub is back: a client told the hub is back hears its events from then on. When a periodic ten-second check or link-token rotation restores subscriptions without a reachability transition, the satellite sends a `servers` event to the restored sessions so clients reconcile missed hub state. It never redials the moment a connection closes, so a hub that closes each new connection is not dialled in a loop.
- **Providers have a topic of their own.** A client takes a word of the `library` event that it does not know for any change, and would read its lists again at every step of a lookup. A client that does not subscribe to `providers` is sent nothing.
- **Reading puts nothing first.** What a listener looks at goes first by `focus` alone, so a client that reads ahead, prints a page once or keeps one in the background does not change what the hub asks.
- **A command ID on every command, retry-safe playback by design.** Commands carry a `commandId` and replay stored receipts (except the four commands noted under "Commands, playback, and jobs" whose semantics do not store receipts), so clients can safely retry timed-out commands without duplicating side effects, and late playback commands targeting a previous entry become no-ops rather than skipping ahead twice.

## Later

A wire type already carries variants reserved for upcoming work:

- `ClientKind` already includes `browser`, `phone`, and `agent` alongside `desktop` and `cli`.
