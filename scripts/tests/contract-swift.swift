import Foundation

private enum Play: RitornelIDKind { static let prefix = "play" }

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
        let id = RitornelID<Play>(rawValue: "play_" + hex)
        precondition(id?.description == "play_" + hex.lowercased())
        for bad in ["player_" + hex, "play__" + hex, "play_" + hex + "0", "play_" + hex.dropFirst() + "z"] {
            precondition(RitornelID<Play>(rawValue: bad) == nil)
        }

        let uuid = "01234567-89ab-cdef-8123-456789abcdef"
        let ids = #""deviceId":"\#(uuid)","idempotencyKey":"\#(uuid)""#
        for (member, expected) in [("", Patch<String>.omit), (#","iconKey":null"#, .clear),
                                    (#","iconKey":"cover""#, .set("cover"))] {
            let text = "{" + ids + member + "}"
            let params = try read(ToServer.SetSyncDeviceParams.self, text)
            let encoded = try json(params)
            let original = try read(JSONValue.self, text)
            precondition(params.iconKey == expected && encoded == original)
        }

        let sync = try read(ToServer.SyncDeviceSyncParams.self, "{" + ids + #","planRevision":0}"#)
        precondition(!sync.beginAgain && !sync.acceptCut && !sync.skipRetags)
        let future = try read(FromServer.ServerRole.self, #""future""#)
        let encodedRole = try json(future)
        precondition(future == .unrecognized("future") && encodedRole == .string("future"))
        precondition((try? read(FromServer.HealthStatus.self, #""future""#)) == nil)
        for text in [#"{"type":"release","id":"\#(uuid)"}"#, #"{"type":"future","items":[3,true]}"#] {
            let album = try read(FromServer.AlbumRef.self, text)
            let encoded = try json(album)
            let original = try read(JSONValue.self, text)
            precondition(encoded == original)
        }

        let peer = ContractPeer(version: CONTRACT_VERSION, minVersion: MIN_CONTRACT_VERSION,
                                capabilities: ["playback"], permissions: Set(PERMISSIONS))
        var older = peer
        older.version -= 1
        precondition(can(method: "list.open", on: .satellite(peer, hub: peer)))
        precondition(!can(method: "list.open", on: .satellite(peer, hub: older)))
        precondition(!can(method: "list.open", on: .satellite(peer, hub: nil)))
        precondition(!canFeature("playback", since: CONTRACT_VERSION, on: .satellite(peer, hub: older), forwarded: true))
    }
}
