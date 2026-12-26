import Foundation

private enum PlayKind: RitornelIDKind { static let prefix = "play" }

@main
struct ContractChecks {
    static func main() throws {
        let decoder = JSONDecoder()
        let encoder = JSONEncoder()

        func read<T: Decodable>(_ type: T.Type, _ text: String) throws -> T {
            try decoder.decode(type, from: Data(text.utf8))
        }
        func json<T: Encodable>(_ value: T) throws -> JSONValue {
            try decoder.decode(JSONValue.self, from: encoder.encode(value))
        }
        // An ID is read as Rust reads it: lowercase hex alone, kept as sent.
        let hex = String(repeating: "ab", count: 16)
        let id = RitornelID<PlayKind>(rawValue: "play_" + hex)
        precondition(id?.description == "play_" + hex)
        let decoded = try read(RitornelID<PlayKind>.self, #""play_\#(hex)""#)
        precondition(decoded == id)
        let upper = hex.uppercased()
        for bad in ["play_" + upper, "play_A" + hex.dropFirst(), "player_" + hex, "play__" + hex, "play_" + hex + "0", "play_" + hex.dropFirst() + "z"] {
            precondition(RitornelID<PlayKind>(rawValue: bad) == nil)
            precondition((try? read(RitornelID<PlayKind>.self, "\"" + bad + "\"")) == nil)
        }

        let raw = "0123456789abcdef8123456789abcdef"
        let ids = #""deviceId":"device_\#(raw)","commandId":"command_\#(raw)""#
        let resets: [(String, Patch<String>, Patch<Int64>)] = [
            ("", .omit, .omit),
            (#","iconKey":null,"coverPx":null,"reserveBytes":null,"limitBytes":null,"remindAfterDays":null"#, .clear, .clear),
            (#","iconKey":"cover","coverPx":7,"reserveBytes":7,"limitBytes":7,"remindAfterDays":7"#, .set("cover"), .set(7)),
        ]
        for (members, icon, number) in resets {
            let text = "{" + ids + members + "}"
            let params = try read(SetDeviceParams.self, text)
            precondition(params.iconKey == icon)
            precondition([params.coverPx, params.reserveBytes, params.limitBytes, params.remindAfterDays].allSatisfy { $0 == number })
            let encoded = try json(params)
            let original = try read(JSONValue.self, text)
            precondition(encoded == original)
        }

        let minimal = #"{"trackId":"track_\#(raw)"}"#
        let summary = try read(ToServer.TrackSummary.self, minimal)
        precondition(!summary.loved)
        precondition((try? read(FromServer.TrackSummary.self, minimal)) == nil)
        let _: KeyPath<LinkPlayerEvent.Playback, ToServer.TrackSummary?> = \.state.track
        let _: KeyPath<Event.Playback, FromServer.TrackSummary?> = \.state.track

        let _: KeyPath<ToServer.PlaybackEvent, ToServer.PlaybackState> = \.state
        let _: KeyPath<FromServer.PlaybackEvent, FromServer.PlaybackState> = \.state

        let sync = try read(DeviceSyncParams.self, "{" + ids + #","planRevision":0}"#)
        precondition(!sync.beginAgain && !sync.acceptCut && !sync.skipRetags)
        // An enum not annotated open is closed, as the server's own readers are.
        precondition((try? read(ServerRole.self, #""future""#)) == nil)
        precondition((try? read(HealthStatus.self, #""future""#)) == nil)
        precondition((try? read(PlayedVia.self, #""future""#)) == nil)
        // An open one keeps a value it does not know, and writes it back.
        let code = try read(ErrorCode.self, #""future""#)
        let written = try json(code)
        precondition(code == .unrecognized("future") && written == .string("future"))
        let reasons = try [#""future""#, #""malformed_record""#].map { try read(ErrorReason.self, $0) }
        precondition(reasons == [.unrecognized("future"), .malformedRecord])
        let data = { (reason: String) in #"{"code":"invalid","retryable":false,"details":{"reason":\#(reason)}}"# }
        let later = try read(ErrorData.self, data(#""quota_spent""#))
        precondition(later.reason == .unrecognized("quota_spent"))
        let (relayed, sent) = (try json(later), try read(JSONValue.self, data(#""quota_spent""#)))
        precondition(relayed == sent)
        precondition((try? read(ErrorData.self, data("3"))) == nil)
        // A word list open where a server writes it is one type both ways,
        // and keeps a word it does not know; the server refuses one in params.
        let topic = try read(Topic.self, #""future""#)
        precondition(topic == .unrecognized("future"))
        let event = #"{"topic":"future","temp":72}"#
        guard case .unrecognized(let kept) = try read(Event.self, event) else {
            preconditionFailure("an event on an unknown topic is kept")
        }
        precondition(kept["temp"] == .integer(72) && kept["topic"] == .string("future"))
        let permission = try read(Permission.self, #""future""#)
        precondition(permission == .unrecognized("future"))
        let support = #"{"kind":"future","sorts":["future","name"],"predicates":["future","all"]}"#
        let lists = try read(ListSupport.self, support)
        precondition(lists.kind == .unrecognized("future"))
        precondition(lists.sorts == [.unrecognized("future"), .name])
        precondition(lists.predicates == [.unrecognized("future"), .all])
        let (listed, offered) = (try json(lists), try read(JSONValue.self, support))
        precondition(listed == offered)
        let satellite = #"{"linkedAtMs":1,"name":"desk","permissions":["future","library:read"],"#
            + #""reachable":true,"serverId":"server_\#(raw)"}"#
        let status = try read(SatelliteStatus.self, satellite)
        precondition(status.permissions == [.unrecognized("future"), .libraryRead])
        let (shown, linked) = (try json(status), try read(JSONValue.self, satellite))
        precondition(shown == linked)
        // A newer server of a range this client shares names a role, a
        // setting's origin and a source's kind this client does not know.
        let descriptor = #"{"serverId":"server_\#(raw)","name":"desk","role":"hub","revision":1,"#
            + #""contractVersion":19,"minContractVersion":18,"capabilities":[],"#
            + #""limits":{"maxMessageBytes":1048576,"maxPageRows":500},"lists":[],"#
            + #""imageSizes":[64],"permissions":["library:read"],"tokenRole":"curator"}"#
        let greeted = try read(Descriptor.self, descriptor)
        precondition(greeted.tokenRole == .unrecognized("curator") && greeted.contractVersion == 19)
        let (descriptorShown, descriptorSent) = (try json(greeted), try read(JSONValue.self, descriptor))
        precondition(descriptorShown == descriptorSent)
        let setting = #"{"setBy":"policy","value":"on"}"#
        let given = try read(OptionalSetting.self, setting)
        precondition(given.setBy == .unrecognized("policy"))
        let (shownSetting, sentSetting) = (try json(given), try read(JSONValue.self, setting))
        precondition(shownSetting == sentSetting)
        let source = #"{"kind":"network","name":"shared","sourceId":"source_\#(raw)"}"#
        let added = try read(Source.self, source)
        precondition(added.kind == .unrecognized("network"))
        let (shownSource, sentSource) = (try json(added), try read(JSONValue.self, source))
        precondition(shownSource == sentSource)
        // A hello names a kind of client its server may not know: it greets it.
        let hello = #"{"name":"tv","kind":"tv","version":"1","contractVersion":19,"minContractVersion":18}"#
        let tv = try read(HelloParams.self, hello)
        precondition(tv.kind == .unrecognized("tv"))
        // A saved query read from the server keeps an order this client does
        // not know, and is written back unchanged.
        let query = #"{"sort":[{"key":"future"}],"text":"x"}"#
        let saved = try read(Query.self, query)
        precondition(saved.sort?.first?.key == .unrecognized("future"))
        let (rewritten, stored) = (try json(saved), try read(JSONValue.self, query))
        precondition(rewritten == stored)
        // Stars are never left out: null takes them away, a number sets them.
        let rate = #"{"commandId":"command_\#(raw)","recordingId":"recording_\#(raw)""#
        for (rating, text) in [(nil, "null"), (4, "4")] as [(Int64?, String)] {
            let sent = rate + #","rating":"# + text + "}"
            let params = try read(RatingSetParams.self, sent)
            let (written, expected) = (try json(params), try read(JSONValue.self, sent))
            precondition(params.rating == rating && written == expected)
        }
        precondition((try? read(RatingSetParams.self, rate + "}")) == nil)
        // An edit's value is never left out either: null withdraws it, a string sets it.
        let target = #""target":{"type":"track","trackId":"track_\#(raw)"}"#
        let edit = #"{"commandId":"command_\#(raw)","# + target + #","field":"title""#
        for (value, text) in [(nil, "null"), ("Title", #""Title""#)] as [(String?, String)] {
            let sent = edit + #","value":"# + text + "}"
            let params = try read(EditMetadataParams.self, sent)
            let (written, expected) = (try json(params), try read(JSONValue.self, sent))
            precondition(params.value == value && written == expected)
        }
        var cleared = try read(EditMetadataParams.self, edit + #","value":"Title"}"#)
        cleared.value = nil
        let clearedText = String(decoding: try encoder.encode(cleared), as: UTF8.self)
        precondition(clearedText.contains(#""value":null"#))
        do {
            _ = try read(EditMetadataParams.self, edit + "}")
            preconditionFailure("an edit without its value was read")
        } catch DecodingError.keyNotFound(let key, _) {
            precondition(key.stringValue == "value")
        }
        precondition((try? read(AlbumRef.self, #"{"type":"future","items":[3,true]}"#)) == nil)
        let text = #"{"type":"release_group","id":"releasegroup_\#(raw)"}"#
        let album = try read(AlbumRef.self, text)
        let encoded = try json(album)
        let original = try read(JSONValue.self, text)
        precondition(encoded == original)

        // What a later server answers holds a kind of picture, a codec, an MP3
        // mode, a predicate, a rule's role and a job's target this client does
        // not know. Each is kept whole in its place, the rest is read, and every
        // answer is written back as it came.
        let laterPath = "crates/ritornel-contract/src/tests/later-answers.json"
        let laterAnswers = try read([String: JSONValue].self, try String(contentsOfFile: laterPath, encoding: .utf8))
        func answer<T: Codable>(_ type: T.Type, _ method: String) throws -> T {
            let sent = laterAnswers[method]!
            let answered = try decoder.decode(type, from: encoder.encode(sent))
            let written = try json(answered)
            precondition(written == sent, "\(method) is written back whole")
            return answered
        }
        let offers = try answer(ArtworkOffers.self, "artwork.offers")
        precondition(offers.target.value == nil)
        let device = try answer(DeviceDetail.self, "devices.get")
        precondition(device.settings.format.value == nil)
        precondition(device.rules.map { $0.value != nil } == [true, false, false])
        let jobs = try answer(JobsList.self, "jobs.list")
        precondition(jobs.jobs.map { $0.target?.value != nil } == [true, false])
        let settings = try answer(ServerSettings.self, "server.settings")
        precondition(settings.transcode?.profiles.value["car"]?.target.value == nil)
        precondition(settings.transcode?.profiles.value["lossless"]?.target.value == .flac)
        let serverStatus = try answer(ServerStatus.self, "server.status")
        precondition(serverStatus.transcode?.profiles.value["phone"]?.target.value == nil)
        precondition(serverStatus.transcode?.profiles.value["portable"]?.target.value != nil)
        // A credit's artists are not a parse of its text: they may be none,
        // or fewer than it names, one of them twice.
        let creditsPath = "crates/ritornel-contract/src/tests/credits.json"
        let credits = try read([String: JSONValue].self, try String(contentsOfFile: creditsPath, encoding: .utf8))
        func credited<T: Codable>(_ type: T.Type, _ name: String) throws -> T {
            let sent = credits[name]!
            let answered = try decoder.decode(type, from: encoder.encode(sent))
            let written = try json(answered)
            precondition(written == sent, "\(name) is written back whole")
            return answered
        }
        let tile = try credited(AlbumTile.self, "AlbumTile")
        precondition(tile.artistCredit?.artistIds == [])
        let row = try credited(TrackRow.self, "TrackRow")
        let duo = RitornelID<IDKinds.artist>(rawValue: "artist_" + String(repeating: "62", count: 16))!
        precondition(row.artistCredit?.artistIds == [duo, duo])
        // A whole number past Int64 is kept exactly in a value kept whole.
        let counted = #"{"type":"aac","counter":9223372036854775809}"#
        guard case .unrecognized(let aac) = try read(OpenValue<DeviceFormat>.self, counted) else {
            preconditionFailure("an unknown format is kept whole")
        }
        precondition(aac["counter"] == .unsigned(9_223_372_036_854_775_809))
        let rewrittenCounter = try json(OpenValue<DeviceFormat>.unrecognized(aac))
        let sentCounter = try read(JSONValue.self, counted)
        precondition(rewrittenCounter == sentCounter)
        let counter = try decoder.decode(UInt64.self, from: encoder.encode(aac["counter"]))
        precondition(counter == 9_223_372_036_854_775_809)
        // Only an object is read at an open position.
        for text in ["42", #""lossless""#, "[]", "null", "true"] {
            precondition((try? read(OpenValue<DeviceFormat>.self, text)) == nil)
        }

        let peer = ContractPeer(version: CONTRACT_VERSION, minVersion: MIN_CONTRACT_VERSION,
                                capabilities: ["playback"], permissions: Set(PERMISSIONS))
        let headless = ContractPeer(version: CONTRACT_VERSION, minVersion: MIN_CONTRACT_VERSION,
                                    capabilities: ["players"], permissions: Set(PERMISSIONS))
        let hubWithLookup = ContractPeer(version: CONTRACT_VERSION, minVersion: MIN_CONTRACT_VERSION,
                                         capabilities: ["curation.lookup"], permissions: Set(PERMISSIONS))
        let hubWithLastfm = ContractPeer(version: CONTRACT_VERSION, minVersion: MIN_CONTRACT_VERSION,
                                         capabilities: ["lastfm"], permissions: Set(PERMISSIONS))
        var older = peer
        older.version -= 1
        var belowFloor = peer
        belowFloor.version = MIN_CONTRACT_VERSION - 1
        var inverted = peer
        inverted.minVersion = CONTRACT_VERSION + 1
        var overflow = peer
        overflow.version = Int(UInt32.max) + 1
        precondition(NONCE_PARAM == "nonce")
        precondition(can(method: .sourcesList, on: .satellite(peer, hub: peer)))
        precondition(!can(method: .sourcesList, on: .satellite(peer, hub: belowFloor)))
        precondition(!can(method: .sourcesList, on: .satellite(peer, hub: inverted)))
        precondition(!can(method: .sourcesList, on: .satellite(peer, hub: overflow)))
        precondition(!can(method: .sourcesList, on: .satellite(peer, hub: nil)))
        precondition(!can(method: .linkHandoff, on: .hub(peer), link: true))
        precondition(can(method: .linkHandoff, on: .satellite(peer, hub: peer), link: true))
        precondition(!can(method: .linkHandoff, on: .satellite(headless, hub: peer), link: true))
        precondition(!can(method: .serverStatus, on: .hub(peer), link: true))
        precondition(can(method: .linkPing, on: .hub(peer), link: true))
        precondition(!can(method: .linkPing, on: .unassigned(peer), link: true))
        precondition(can(method: .linkInvite, on: .hub(peer)))
        precondition(!can(method: .linkInvite, on: .satellite(peer, hub: peer)))
        precondition(!can(method: .linkInvite, on: .unassigned(peer)))
        precondition(!can(method: .playbackGet, on: .hub(headless)))
        precondition(can(method: .playbackGet, on: .hub(headless), link: true))
        precondition(can(method: .playbackGet, on: .hub(peer)))
        precondition(!can(method: .lastfmSignInStart, on: .hub(peer)))
        precondition(can(method: .lastfmSignInStart, on: .hub(hubWithLastfm)))
        precondition(canFeature(.playback, on: .satellite(peer, hub: older)))
        precondition(!can(method: .artistsList, on: .satellite(peer, hub: nil)))
        precondition(can(method: .artistsList, on: .satellite(peer, hub: peer)))
        precondition(can(method: .albumsLocate, on: .hub(peer)))
        precondition(!can(method: .linkTracks, on: .hub(peer)))
        precondition(can(method: .linkTracks, on: .hub(peer), link: true))
        precondition(canFeature(.curationLookup, on: .satellite(peer, hub: hubWithLookup)))
        precondition(!canFeature(.curationLookup, on: .satellite(peer, hub: peer)))
        precondition(!canFeature(.curationLookup, on: .satellite(peer, hub: nil)))

        let ticket = try read(SocketTicket.self, #"{"ticket":"SENTINEL_SWIFT_TICKET","expiresInMs":60000}"#)
        precondition(ticket.ticket.rawValue == "SENTINEL_SWIFT_TICKET")
        precondition(!String(describing: ticket).contains("SENTINEL_SWIFT_TICKET"))
        precondition(!String(reflecting: ticket).contains("SENTINEL_SWIFT_TICKET"))
        var dumped = ""
        dump(ticket, to: &dumped)
        precondition(!dumped.contains("SENTINEL_SWIFT_TICKET"))

        let pageJson = #"{"items":[],"total":0,"offset":0,"catalogRevision":3,"libraryRevision":5}"#
        let listPage = try read(Page_of_ArtistRow.self, pageJson)
        precondition(listPage.catalogRevision == 3 && listPage.libraryRevision == 5)
        let locatedJson = #"{"index":null,"total":0,"catalogRevision":3,"libraryRevision":5}"#
        let located = try read(Located.self, locatedJson)
        precondition(located.catalogRevision == 3 && located.libraryRevision == 5)
        let searchJson = #"{"artists":[],"albums":[],"tracks":[],"top":null,"libraryRevision":5,"catalogRevision":3}"#
        let search = try read(SearchResults.self, searchJson)
        precondition(search.catalogRevision == 3 && search.libraryRevision == 5)
        let artistJson = #"{"artistId":"artist_\#(raw)","name":"N","sortName":null,"albumCount":0,"trackCount":0,"imageId":null,"portrait":false,"dominantColor":null,"libraryRevision":5,"catalogRevision":3}"#
        let artistPage = try read(ArtistPage.self, artistJson)
        precondition(artistPage.catalogRevision == 3 && artistPage.libraryRevision == 5)
    }
}
