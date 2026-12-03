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
        let hex = String(repeating: "AB", count: 16)
        let id = RitornelID<PlayKind>(rawValue: "play_" + hex)
        precondition(id?.description == "play_" + hex.lowercased())
        for bad in ["player_" + hex, "play__" + hex, "play_" + hex + "0", "play_" + hex.dropFirst() + "z"] {
            precondition(RitornelID<PlayKind>(rawValue: bad) == nil)
        }

        let uuid = "01234567-89ab-cdef-8123-456789abcdef"
        let ids = #""deviceId":"\#(uuid)","idempotencyKey":"\#(uuid)""#
        let resets: [(String, Patch<String>, Patch<Int64>)] = [
            ("", .omit, .omit),
            (#","iconKey":null,"coverPx":null,"reserveBytes":null,"limitBytes":null,"remindAfterDays":null"#, .clear, .clear),
            (#","iconKey":"cover","coverPx":7,"reserveBytes":7,"limitBytes":7,"remindAfterDays":7"#, .set("cover"), .set(7)),
        ]
        for (members, icon, number) in resets {
            let text = "{" + ids + members + "}"
            let params = try read(SetSyncDeviceParams.self, text)
            precondition(params.iconKey == icon)
            precondition([params.coverPx, params.reserveBytes, params.limitBytes, params.remindAfterDays].allSatisfy { $0 == number })
            let encoded = try json(params)
            let original = try read(JSONValue.self, text)
            precondition(encoded == original)
        }

        let minimal = #"{"appearanceId":"\#(uuid)"}"#
        let summary = try read(ToServer.TrackSummary.self, minimal)
        precondition(!summary.loved)
        precondition((try? read(FromServer.TrackSummary.self, minimal)) == nil)
        let _: KeyPath<LinkPlayerEvent.Playback, ToServer.TrackSummary?> = \.state.track
        let _: KeyPath<Event.Playback, FromServer.TrackSummary?> = \.state.track

        let _: KeyPath<ToServer.PlaybackEvent, ToServer.PlaybackState> = \.state
        let _: KeyPath<FromServer.PlaybackEvent, FromServer.PlaybackState> = \.state

        let sync = try read(SyncDeviceSyncParams.self, "{" + ids + #","planRevision":0}"#)
        precondition(!sync.beginAgain && !sync.acceptCut && !sync.skipRetags)
        let future = try read(ServerRole.self, #""future""#)
        let encodedRole = try json(future)
        precondition(future == .unrecognized("future") && encodedRole == .string("future"))
        precondition((try? read(HealthStatus.self, #""future""#)) == nil)
        for text in [#"{"type":"release_group","id":"\#(uuid)"}"#, #"{"type":"future","items":[3,true]}"#] {
            let album = try read(AlbumRef.self, text)
            let encoded = try json(album)
            let original = try read(JSONValue.self, text)
            precondition(encoded == original)
        }

        let peer = ContractPeer(version: CONTRACT_VERSION, minVersion: MIN_CONTRACT_VERSION,
                                capabilities: ["playback"], permissions: Set(PERMISSIONS))
        var older = peer
        older.version -= 1
        precondition(can(method: .sourcesList, on: .satellite(peer, hub: peer)))
        precondition(!can(method: .sourcesList, on: .satellite(peer, hub: older)))
        precondition(!can(method: .sourcesList, on: .satellite(peer, hub: nil)))
        precondition(!canFeature(.playback, since: CONTRACT_VERSION, on: .satellite(peer, hub: older), forwarded: true))
    }
}
