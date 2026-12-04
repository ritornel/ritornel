// The Ritornel contract as TypeScript: every call, event, error and route a
// client uses to talk to a server.
//
// Generated from the Rust types and the method table in
// crates/ritornel-contract. Do not edit it: change those, then run
// `mise run contract`.
//
// Fields are camelCase and enum values are snake_case. An ID is an opaque
// string. Instants are Unix milliseconds and durations are milliseconds.
// Every integer fits in 53 bits, so each is a `number`.

/** The version of the contract these types are. */
export const CONTRACT_VERSION = 14;

/** The oldest contract version this build accepts from a peer. */
export const MIN_CONTRACT_VERSION = 14;

/** The HTTP routes. Each is a `GET` but `ticket` and `link`, which are `POST`s. */
export const ROUTES = {
  ws: "/v1/ws",
  ticket: "/v1/ticket",
  descriptor: "/v1/descriptor",
  health: "/v1/health",
  art: "/v1/art",
  link: "/v1/link",
  audio: "/v1/audio",
  cacheDerivative: "/v1/cache/derivative",
} as const;

/**
 * The name of the query parameter that carries a ticket on the socket's
 * route.
 */
export const TICKET_PARAM = "ticket";

/** The name of the query parameter that carries a nonce on the descriptor route. */
export const NONCE_PARAM = "nonce";

/** The capability flags a server may list in its descriptor. */
export const CAPABILITIES = {
  eventsServers: "events.servers",
  eventsLibrary: "events.library",
  lists: "lists",
  mediaArt: "media.art",
  link: "link",
  playback: "playback",
  players: "players",
  devices: "devices",
  correctionsLookup: "corrections.lookup",
  lastfm: "lastfm",
} as const;

/** A known capability flag from {@link CAPABILITIES}. */
export type Capability = (typeof CAPABILITIES)[keyof typeof CAPABILITIES];

/** Version floor and hub-forwarding metadata for each capability flag. */
export const CAPABILITY_INFO = {
  "events.servers": { since: 14, forwarded: false },
  "events.library": { since: 14, forwarded: true },
  "lists": { since: 14, forwarded: true },
  "media.art": { since: 14, forwarded: false },
  "link": { since: 14, forwarded: false },
  "playback": { since: 14, forwarded: false },
  "players": { since: 14, forwarded: false },
  "devices": { since: 14, forwarded: true },
  "corrections.lookup": { since: 14, forwarded: true },
  "lastfm": { since: 14, forwarded: true },
} as const;

/** The method of every event notification. */
export const EVENT_METHOD = "event";

/** The longest a client's name or version may be, in characters. */
export const MAX_CLIENT_TEXT = 100;

/**
 * The name of the query parameter that carries a media token on a media
 * route.
 */
export const MEDIA_TOKEN_PARAM = "token";

/**
 * The sizes a cover is served at, in pixels on its longer side. The
 * descriptor lists the ones a server serves.
 */
export const ART_SIZES = [64, 96, 128, 192, 256, 384, 512, 768, 1024] as const;

/** The version of the filter language a filter is written in. */
export const FILTER_VERSION = 1;

/** Every permission a token may hold, in canonical order. */
export const PERMISSIONS = ["library:read", "library:write", "playback:control", "status:read", "folders:manage", "server:manage", "services:connect", "access:manage"] as const;

/** Default permission sets for each named token role. */
export const TOKEN_ROLES = {
  "owner": ["library:read", "library:write", "playback:control", "status:read", "folders:manage", "server:manage", "services:connect", "access:manage"],
  "personal": ["library:read", "library:write", "playback:control", "status:read"],
  "player": ["library:read", "status:read"],
  "guest": ["library:read", "playback:control"],
  "monitor": ["status:read"],
} as const;

/**
 * Every method, in the order of the method table: what kind of call it is,
 * which permissions it needs, whether it is restricted to link sessions,
 * where a satellite answers it, and the contract version it was added in.
 */
export const METHODS = {
  "server.hello": { kind: "session", needs: [], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 14 },
  "server.status": { kind: "query", needs: ["status:read"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 14 },
  "servers.list": { kind: "query", needs: [], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 14 },
  "players.list": { kind: "query", needs: [], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 14 },
  "events.subscribe": { kind: "session", needs: [], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 14 },
  "events.unsubscribe": { kind: "session", needs: [], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 14 },
  "library.create": { kind: "command", needs: ["server:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "refused", since: 14 },
  "sources.list": { kind: "query", needs: ["status:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "sources.add": { kind: "command", needs: ["folders:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "refused", since: 14 },
  "scan.start": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "transcode.start": { kind: "command", needs: ["server:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "refused", since: 14 },
  "transcode.prune": { kind: "command", needs: ["server:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "refused", since: 14 },
  "jobs.list": { kind: "query", needs: ["status:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "jobs.get": { kind: "query", needs: ["status:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "jobs.cancel": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "library.stats": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "identity.dryRun": { kind: "query", needs: ["folders:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "refused", since: 14 },
  "identity.review": { kind: "query", needs: ["folders:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "refused", since: 14 },
  "list.open": { kind: "session", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "lists", onSatellite: "forward", since: 14 },
  "list.window": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "lists", onSatellite: "forward", since: 14 },
  "list.sections": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "lists", onSatellite: "forward", since: 14 },
  "list.locate": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "lists", onSatellite: "forward", since: 14 },
  "list.close": { kind: "session", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "lists", onSatellite: "forward", since: 14 },
  "library.search": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "album.get": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "artist.get": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "media.token": { kind: "session", needs: ["library:read"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 14 },
  "playback.get": { kind: "query", needs: ["playback:control"], linkOnly: false, linkAccess: "bidirectional", playerRouted: true, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 14 },
  "playback.move": { kind: "command", needs: ["playback:control"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "players", onSatellite: "forward", since: 14 },
  "playback.setMediaTarget": { kind: "session", needs: ["playback:control"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 14 },
  "playback.play": { kind: "command", needs: ["playback:control"], linkOnly: false, linkAccess: "bidirectional", playerRouted: true, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 14 },
  "playback.pause": { kind: "command", needs: ["playback:control"], linkOnly: false, linkAccess: "bidirectional", playerRouted: true, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 14 },
  "playback.resume": { kind: "command", needs: ["playback:control"], linkOnly: false, linkAccess: "bidirectional", playerRouted: true, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 14 },
  "playback.stop": { kind: "command", needs: ["playback:control"], linkOnly: false, linkAccess: "bidirectional", playerRouted: true, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 14 },
  "playback.seek": { kind: "command", needs: ["playback:control"], linkOnly: false, linkAccess: "bidirectional", playerRouted: true, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 14 },
  "playback.skip": { kind: "command", needs: ["playback:control"], linkOnly: false, linkAccess: "bidirectional", playerRouted: true, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 14 },
  "playback.jump": { kind: "command", needs: ["playback:control"], linkOnly: false, linkAccess: "bidirectional", playerRouted: true, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 14 },
  "playback.set": { kind: "command", needs: ["playback:control"], linkOnly: false, linkAccess: "bidirectional", playerRouted: true, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 14 },
  "queue.window": { kind: "query", needs: ["playback:control"], linkOnly: false, linkAccess: "bidirectional", playerRouted: true, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 14 },
  "queue.add": { kind: "command", needs: ["playback:control"], linkOnly: false, linkAccess: "bidirectional", playerRouted: true, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 14 },
  "queue.remove": { kind: "command", needs: ["playback:control"], linkOnly: false, linkAccess: "bidirectional", playerRouted: true, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 14 },
  "queue.move": { kind: "command", needs: ["playback:control"], linkOnly: false, linkAccess: "bidirectional", playerRouted: true, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 14 },
  "queue.clear": { kind: "command", needs: ["playback:control"], linkOnly: false, linkAccess: "bidirectional", playerRouted: true, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 14 },
  "sources.tracks": { kind: "query", needs: ["folders:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "refused", since: 14 },
  "history.recent": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "history.onThisDay": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "history.artist": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "history.album": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "history.artists": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "history.albums": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "history.track": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "history.stream": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "history.rebuild": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "history.zones": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "history.setZones": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "tracks.get": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "ratings.set": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "lastfm.status": { kind: "query", needs: ["status:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "lastfm.signInStart": { kind: "session", needs: ["services:connect"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: "lastfm", onSatellite: "refused", since: 14 },
  "lastfm.signInFinish": { kind: "command", needs: ["services:connect"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: "lastfm", onSatellite: "refused", since: 14 },
  "lastfm.signOut": { kind: "command", needs: ["services:connect"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: "lastfm", onSatellite: "refused", since: 14 },
  "lastfm.sync": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "lastfm", onSatellite: "forward", since: 14 },
  "lastfm.setScrobbling": { kind: "command", needs: ["services:connect"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: "lastfm", onSatellite: "refused", since: 14 },
  "lastfm.report": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "lastfm", onSatellite: "forward", since: 14 },
  "imports.stage": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "imports.dryRun": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "imports.apply": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "imports.undo": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "imports.get": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "imports.list": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "artists.importPictures": { kind: "command", needs: ["folders:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "refused", since: 14 },
  "artists.pictureFolders": { kind: "query", needs: ["folders:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "refused", since: 14 },
  "library.setWatching": { kind: "command", needs: ["folders:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "refused", since: 14 },
  "library.settings": { kind: "query", needs: ["status:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "library.setSettings": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "server.backup": { kind: "command", needs: ["server:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 14 },
  "history.export": { kind: "command", needs: ["folders:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "refused", since: 14 },
  "record.dismiss": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "link.invite": { kind: "session", needs: ["access:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: true, requiresCapability: null, onSatellite: "local", since: 14 },
  "link.manage": { kind: "command", needs: ["access:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 14 },
  "link.status": { kind: "query", needs: ["status:read"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 14 },
  "link.tracks": { kind: "query", needs: ["library:read"], linkOnly: true, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 14 },
  "link.copies": { kind: "query", needs: ["library:read"], linkOnly: true, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 14 },
  "link.listen": { kind: "command", needs: ["library:read", "status:read"], linkOnly: true, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 14 },
  "link.event": { kind: "session", needs: ["library:read", "status:read"], linkOnly: true, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 14 },
  "link.handoff": { kind: "session", needs: ["playback:control"], linkOnly: true, linkAccess: "hub_to_satellite", playerRouted: false, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 14 },
  "link.ping": { kind: "session", needs: ["status:read"], linkOnly: true, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 14 },
  "link.renew": { kind: "session", needs: [], linkOnly: true, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 14 },
  "link.confirm": { kind: "session", needs: [], linkOnly: true, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 14 },
  "server.settings": { kind: "query", needs: ["server:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 14 },
  "server.setSettings": { kind: "command", needs: ["server:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 14 },
  "corrections.discs": { kind: "query", needs: ["folders:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "refused", since: 14 },
  "corrections.lookup": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "corrections.lookup", onSatellite: "forward", since: 14 },
  "corrections.summary": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "corrections.list": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "corrections.get": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "corrections.preview": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "corrections.confirm": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "corrections.undo": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "corrections.decline": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "corrections.keepApart": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "corrections.answers": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "corrections.answer": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "inspect.db": { kind: "query", needs: ["status:read", "server:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 14 },
  "inspect.table": { kind: "query", needs: ["server:manage", "library:read"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 14 },
  "inspect.entity": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "inspect.play": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "inspect.conflicts": { kind: "query", needs: ["status:read", "library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "library.revisions": { kind: "query", needs: ["status:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 14 },
  "inspect.runtime": { kind: "query", needs: ["status:read", "server:manage"], linkOnly: false, linkAccess: "hub_to_satellite", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 14 },
  "server.logs": { kind: "query", needs: ["status:read", "server:manage", "folders:manage"], linkOnly: false, linkAccess: "hub_to_satellite", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 14 },
  "devices.list": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "devices", onSatellite: "forward", since: 14 },
  "devices.get": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "devices", onSatellite: "forward", since: 14 },
  "devices.formats": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "devices", onSatellite: "forward", since: 14 },
  "devices.actions": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "devices", onSatellite: "forward", since: 14 },
  "devices.music": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "devices", onSatellite: "forward", since: 14 },
  "devices.unmanaged": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "devices", onSatellite: "forward", since: 14 },
  "devices.plays": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "devices", onSatellite: "forward", since: 14 },
  "devices.set": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "devices", onSatellite: "forward", since: 14 },
  "devices.addFolder": { kind: "command", needs: ["library:write", "folders:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: "devices", onSatellite: "refused", since: 14 },
  "devices.resolve": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "devices", onSatellite: "forward", since: 14 },
  "devices.sync": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "devices", onSatellite: "forward", since: 14 },
  "devices.eject": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "devices", onSatellite: "forward", since: 14 },
  "devices.forget": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "devices", onSatellite: "forward", since: 14 },
} as const;

/** Every topic a client can subscribe to. */
export const TOPICS = ["servers", "players", "jobs", "library", "list", "playback", "progress", "queue", "devices"] as const;

/** The params and the result of each method. */
export type MethodMap = {
  "server.hello": { params: HelloParams; result: Descriptor };
  "server.status": { params: NoParams; result: ServerStatus };
  "servers.list": { params: NoParams; result: ServersList };
  "players.list": { params: NoParams; result: PlayersList };
  "events.subscribe": { params: TopicsParams; result: Subscriptions };
  "events.unsubscribe": { params: TopicsParams; result: Subscriptions };
  "library.create": { params: LibraryCreateParams; result: LibraryCreated };
  "sources.list": { params: NoParams; result: SourcesList };
  "sources.add": { params: SourcesAddParams; result: SourceAdded };
  "scan.start": { params: ScanStartParams; result: ScanStarted };
  "transcode.start": { params: TranscodeParams; result: JobStarted };
  "transcode.prune": { params: TranscodePruneParams; result: JobStarted };
  "jobs.list": { params: NoParams; result: JobsList };
  "jobs.get": { params: JobGetParams; result: JobDetail };
  "jobs.cancel": { params: JobCancelParams; result: JobCancelled };
  "library.stats": { params: NoParams; result: LibraryStats };
  "identity.dryRun": { params: DryRunParams; result: DryRun };
  "identity.review": { params: NoParams; result: ReviewList };
  "list.open": { params: ListOpenParams; result: ListOpened };
  "list.window": { params: ListWindowParams; result: ListWindow };
  "list.sections": { params: ViewParams; result: ListSections };
  "list.locate": { params: ListLocateParams; result: ListLocated };
  "list.close": { params: ViewParams; result: ListClosed };
  "library.search": { params: SearchParams; result: SearchResults };
  "album.get": { params: AlbumGetParams; result: AlbumPage };
  "artist.get": { params: ArtistGetParams; result: ArtistPage };
  "media.token": { params: NoParams; result: MediaToken };
  "playback.get": { params: PlaybackGetParams; result: PlaybackState };
  "playback.move": { params: PlaybackMoveParams; result: Receipt };
  "playback.setMediaTarget": { params: MediaTarget; result: MediaTarget };
  "playback.play": { params: PlaybackPlayParams; result: PlaybackChanged };
  "playback.pause": { params: PlaybackCommandParams; result: PlaybackChanged };
  "playback.resume": { params: PlaybackCommandParams; result: PlaybackChanged };
  "playback.stop": { params: PlaybackCommandParams; result: PlaybackChanged };
  "playback.seek": { params: PlaybackSeekParams; result: PlaybackChanged };
  "playback.skip": { params: PlaybackSkipParams; result: PlaybackChanged };
  "playback.jump": { params: PlaybackJumpParams; result: PlaybackChanged };
  "playback.set": { params: PlaybackSetParams; result: PlaybackChanged };
  "queue.window": { params: QueueWindowParams; result: QueueWindow };
  "queue.add": { params: QueueAddParams; result: PlaybackChanged };
  "queue.remove": { params: QueueRemoveParams; result: PlaybackChanged };
  "queue.move": { params: QueueMoveParams; result: PlaybackChanged };
  "queue.clear": { params: QueueClearParams; result: PlaybackChanged };
  "sources.tracks": { params: SourcesTracksParams; result: SourceTracks };
  "history.recent": { params: HistoryRecentParams; result: RecentPlays };
  "history.onThisDay": { params: OnThisDayParams; result: OnThisDay };
  "history.artist": { params: HistoryArtistParams; result: HistoryOf };
  "history.album": { params: HistoryAlbumParams; result: HistoryOf };
  "history.artists": { params: HeardListParams; result: HeardArtists };
  "history.albums": { params: HeardListParams; result: HeardAlbums };
  "history.track": { params: TrackHistoryParams; result: TrackHistory };
  "history.stream": { params: NoParams; result: HistoryStream };
  "history.rebuild": { params: HistoryRebuildParams; result: HistoryRebuilt };
  "history.zones": { params: NoParams; result: ZonePeriods };
  "history.setZones": { params: SetZonesParams; result: ZonesSet };
  "tracks.get": { params: TrackGetParams; result: TrackDetail };
  "ratings.set": { params: RatingSetParams; result: RatingSet };
  "lastfm.status": { params: NoParams; result: LastfmStatus };
  "lastfm.signInStart": { params: NoParams; result: SignInStarted };
  "lastfm.signInFinish": { params: SignInFinishParams; result: SignInFinished };
  "lastfm.signOut": { params: KeyParams; result: SignedOut };
  "lastfm.sync": { params: LastfmSyncParams; result: LastfmSyncStarted };
  "lastfm.setScrobbling": { params: ScrobblingParams; result: ScrobblingSet };
  "lastfm.report": { params: LastfmReportParams; result: LastfmReport };
  "imports.stage": { params: ImportsStageParams; result: ImportsStaged };
  "imports.dryRun": { params: ImportsRunParams; result: ImportsJobStarted };
  "imports.apply": { params: ImportsRunParams; result: ImportsJobStarted };
  "imports.undo": { params: ImportsRunParams; result: ImportsJobStarted };
  "imports.get": { params: ImportsGetParams; result: ImportRun };
  "imports.list": { params: NoParams; result: ImportRuns };
  "artists.importPictures": { params: ImportPicturesParams; result: PicturesImported };
  "artists.pictureFolders": { params: NoParams; result: PictureFolders };
  "library.setWatching": { params: WatchingParams; result: WatchingSet };
  "library.settings": { params: NoParams; result: LibrarySettings };
  "library.setSettings": { params: SetLibrarySettingsParams; result: LibrarySettingsSet };
  "server.backup": { params: BackupParams; result: BackedUp };
  "history.export": { params: HistoryExportParams; result: HistoryExported };
  "record.dismiss": { params: DismissParams; result: Dismissed };
  "link.invite": { params: LinkInviteParams; result: LinkInvite };
  "link.manage": { params: LinkManageParams; result: LinkManaged };
  "link.status": { params: NoParams; result: LinkStatus };
  "link.tracks": { params: LinkTracksParams; result: LinkTracks };
  "link.copies": { params: LinkCopiesParams; result: LinkCopies };
  "link.listen": { params: LinkListenParams; result: LinkListened };
  "link.event": { params: LinkPlayerEvent; result: NoParams };
  "link.handoff": { params: LinkHandoffParams; result: HandoffResult };
  "link.ping": { params: LinkPingParams; result: LinkPinged };
  "link.renew": { params: LinkRenewParams; result: LinkRenewed };
  "link.confirm": { params: NoParams; result: NoParams };
  "server.settings": { params: NoParams; result: ServerSettings };
  "server.setSettings": { params: SetServerSettingsParams; result: ServerSettingsSet };
  "corrections.discs": { params: DiscsParams; result: DiscList };
  "corrections.lookup": { params: LookupParams; result: LookupDone };
  "corrections.summary": { params: NoParams; result: CorrectionsSummary };
  "corrections.list": { params: NoParams; result: ProposalList };
  "corrections.get": { params: ProposalGetParams; result: ProposalGot };
  "corrections.preview": { params: PreviewParams; result: PreviewShown };
  "corrections.confirm": { params: ConfirmParams; result: Answered };
  "corrections.undo": { params: UndoParams; result: Answered };
  "corrections.decline": { params: DeclineParams; result: Answered };
  "corrections.keepApart": { params: KeepApartParams; result: Answered };
  "corrections.answers": { params: AnswersParams; result: AnswerList };
  "corrections.answer": { params: AnswerParams; result: AnswerGot };
  "inspect.db": { params: NoParams; result: DbInspection };
  "inspect.table": { params: InspectTableParams; result: TablePage };
  "inspect.entity": { params: InspectEntityParams; result: EntityProvenance };
  "inspect.play": { params: InspectPlayParams; result: PlayProvenance };
  "inspect.conflicts": { params: InspectConflictsParams; result: ConflictsReport };
  "library.revisions": { params: LibraryRevisionsParams; result: LibraryRevisionsPage };
  "inspect.runtime": { params: InspectRuntimeParams; result: RuntimeSnapshot };
  "server.logs": { params: ServerLogsParams; result: ServerLogs };
  "devices.list": { params: NoParams; result: SyncDevicesList };
  "devices.get": { params: SyncDeviceParams; result: SyncDeviceDetail };
  "devices.formats": { params: SyncDeviceParams; result: SyncDeviceFormats };
  "devices.actions": { params: SyncDeviceActionsParams; result: SyncDeviceActions };
  "devices.music": { params: SyncDeviceMusicParams; result: SyncDeviceMusic };
  "devices.unmanaged": { params: SyncDevicePageParams; result: SyncDeviceUnmanaged };
  "devices.plays": { params: SyncDevicePageParams; result: SyncDevicePlays };
  "devices.set": { params: SetSyncDeviceParams; result: SyncDeviceUpdated };
  "devices.addFolder": { params: AddSyncFolderParams; result: SyncDeviceUpdated };
  "devices.resolve": { params: ResolveSyncDeviceParams; result: SyncDeviceUpdated };
  "devices.sync": { params: SyncDeviceSyncParams; result: SyncDeviceStarted };
  "devices.eject": { params: SyncDeviceCommandParams; result: SyncDeviceDone };
  "devices.forget": { params: SyncDeviceCommandParams; result: SyncDeviceDone };
};

/** The name of a method. */
export type MethodName = keyof MethodMap;

/**
 * What an event on each topic carries: the params of its notification. Its
 * keys are the topics, as `Topic` is.
 */
export type EventMap = {
  "servers": Extract<Event, { topic: "servers" }>;
  "players": Extract<Event, { topic: "players" }>;
  "jobs": Extract<Event, { topic: "jobs" }>;
  "library": Extract<Event, { topic: "library" }>;
  "list": Extract<Event, { topic: "list" }>;
  "playback": Extract<Event, { topic: "playback" }>;
  "progress": Extract<Event, { topic: "progress" }>;
  "queue": Extract<Event, { topic: "queue" }>;
  "devices": Extract<Event, { topic: "devices" }>;
};

/**
 * What a client names a request by, and a response names its request by: a
 * whole number or a string.
 */
export type RequestId = number | string;

/**
 * A call: a JSON-RPC 2.0 request. It gets exactly one response, which
 * carries its `id`. A method that takes no params is sent `{}`.
 */
export type RequestFrame<M extends MethodName = MethodName> = {
  [K in M]: { jsonrpc: "2.0"; id: RequestId; method: K; params: MethodMap[K]["params"] };
}[M];

/**
 * The answer to a call: its result, or why there is none. The `id` is the
 * request's, and is `null` only when the request was too broken to read one
 * from.
 */
export type ResponseFrame<M extends MethodName = MethodName> =
  | { jsonrpc: "2.0"; id: RequestId; result: MethodMap[M]["result"]; error?: never }
  | { jsonrpc: "2.0"; id: RequestId | null; error: RpcError; result?: never };

/**
 * An event: a notification, which gets no response. A client ignores one
 * whose topic it does not know.
 */
export type EventFrame = { jsonrpc: "2.0"; method: typeof EVENT_METHOD; params: Event };

/** A frame a server sends a client. */
export type ServerFrame = ResponseFrame | EventFrame;

const MAX_CONTRACT_VERSION = 0xffff_ffff;

function isValidContractVersion(value: number): boolean {
  return Number.isInteger(value) && value >= 1 && value <= MAX_CONTRACT_VERSION;
}

/** Whether two peers share an overlapping supported contract version range. */
export function contractsCompatible(
  aVersion: number,
  aMin: number,
  bVersion: number,
  bMin: number,
): boolean {
  return (
    isValidContractVersion(aVersion) &&
    isValidContractVersion(aMin) &&
    isValidContractVersion(bVersion) &&
    isValidContractVersion(bMin) &&
    aMin <= aVersion &&
    bMin <= bVersion &&
    aVersion >= bMin &&
    bVersion >= aMin
  );
}

/**
 * Whether this client can call `method` against a server described by `descriptor`.
 *
 * For single-player `playback.*` and `queue.*` calls (`playerRouted: true`),
 * this checks local playback capability (`"playback"`); callers targeting a
 * remote player via `params.player` gate on `canFeature(descriptor, "players")`.
 */
export function can(descriptor: Descriptor, method: MethodName, link = false): boolean {
  const row = METHODS[method];
  if (!row) return false;
  if (row.linkOnly && !link) return false;
  if (link) {
    if (descriptor.role === "hub") {
      if (row.linkAccess !== "satellite_to_hub" && row.linkAccess !== "bidirectional") return false;
    } else if (descriptor.role === "satellite") {
      if (row.linkAccess !== "hub_to_satellite" && row.linkAccess !== "bidirectional") return false;
    } else {
      return false;
    }
  }
  if (row.requiresHub && descriptor.role !== "hub") return false;
  const supports = (version: number, minVersion: number, permissions: readonly Permission[]) =>
    contractsCompatible(CONTRACT_VERSION, MIN_CONTRACT_VERSION, version, minVersion) &&
    version >= row.since &&
    row.needs.every((need) => permissions.includes(need));
  const requiredCapability =
    link && descriptor.role === "hub" && row.playerRouted ? CAPABILITIES.players : row.requiresCapability;
  const hasCapability = (capabilities: readonly string[]) =>
    requiredCapability === null || capabilities.includes(requiredCapability);
  if (!supports(descriptor.contractVersion, descriptor.minContractVersion, descriptor.permissions)) {
    return false;
  }
  if (descriptor.role !== "satellite") return hasCapability(descriptor.capabilities);
  if (row.onSatellite === "local") return hasCapability(descriptor.capabilities);
  if (row.onSatellite === "refused") return false;
  return (
    descriptor.hubContractVersion !== undefined &&
    descriptor.hubMinContractVersion !== undefined &&
    descriptor.hubPermissions !== undefined &&
    descriptor.hubCapabilities !== undefined &&
    supports(descriptor.hubContractVersion, descriptor.hubMinContractVersion, descriptor.hubPermissions) &&
    hasCapability(descriptor.hubCapabilities)
  );
}

/** Whether a server described by `descriptor` (and its hub, when hub-served) supports `capability`. */
export function canFeature(descriptor: Descriptor, capability: Capability): boolean {
  const info = CAPABILITY_INFO[capability];
  if (!info) return false;
  if (
    !contractsCompatible(
      CONTRACT_VERSION,
      MIN_CONTRACT_VERSION,
      descriptor.contractVersion,
      descriptor.minContractVersion,
    ) ||
    descriptor.contractVersion < info.since
  ) {
    return false;
  }
  if (descriptor.role !== "satellite" || !info.forwarded) {
    return descriptor.capabilities.includes(capability);
  }
  return (
    descriptor.hubContractVersion !== undefined &&
    descriptor.hubMinContractVersion !== undefined &&
    descriptor.hubCapabilities !== undefined &&
    contractsCompatible(
      CONTRACT_VERSION,
      MIN_CONTRACT_VERSION,
      descriptor.hubContractVersion,
      descriptor.hubMinContractVersion,
    ) &&
    descriptor.hubContractVersion >= info.since &&
    descriptor.hubCapabilities.includes(capability)
  );
}

/** Applies a `servers` event for this server, returning an updated descriptor. */
export function applyServersEvent(descriptor: Descriptor, event: ServersEvent): Descriptor {
  if (event.server.serverId !== descriptor.serverId || event.server.revision < descriptor.revision) {
    return descriptor;
  }
  const next: Descriptor = {
    ...descriptor,
    revision: event.server.revision,
    name: event.server.name,
    role: event.server.role,
    capabilities: [...event.capabilities],
  };
  if (event.hubPermissions !== undefined) next.hubPermissions = event.hubPermissions;
  else delete next.hubPermissions;
  if (event.hubContractVersion !== undefined) next.hubContractVersion = event.hubContractVersion;
  else delete next.hubContractVersion;
  if (event.hubMinContractVersion !== undefined) {
    next.hubMinContractVersion = event.hubMinContractVersion;
  } else {
    delete next.hubMinContractVersion;
  }
  if (event.hubCapabilities !== undefined) next.hubCapabilities = event.hubCapabilities;
  else delete next.hubCapabilities;
  return next;
}

/**
 * Live audio output specification and ring fill when an output is open.
 */
export type ActiveOutputRuntime = {
  /**
   * Output name (`default`, `null`, or the hardware device name).
   */
  name: string,
  /**
   * Output sample rate in Hz.
   */
  sampleRateHz: number,
  /**
   * Output channel count.
   */
  channels: number,
  /**
   * Whether the active decoder is resampling to match the output rate.
   */
  resampling: boolean,
  /**
   * Ring buffer capacity between decoder and callback, in frames.
   */
  ringCapacityFrames: number,
  /**
   * Current frames buffered in the ring.
   */
  ringFillFrames: number,
};

/**
 * The params of `devices.addFolder`. The folder is on the server called.
 */
export type AddSyncFolderParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * The folder's absolute path.
   */
  path: string,
  /**
   * What to call it.
   */
  name: string,
  /**
   * What it is for.
   */
  purpose?: SyncDevicePurpose,
};

/**
 * The params of `album.get`.
 */
export type AlbumGetParams = {
  /**
   * The album: a release group, which gives the release the group is
   * set to show, or one release.
   */
  ref: AlbumRef,
};

/**
 * The result of `album.get`: one release, with what an album's page
 * shows of it.
 */
export type AlbumPage = {
  /**
   * The release shown: for a group, the one the group is set to show.
   */
  releaseId: string,
  /**
   * The release group it is a version of.
   */
  releaseGroupId: string,
  /**
   * What kind of record it is, where that is known.
   */
  recordType: RecordType | null,
  /**
   * The shelf its artist's discography files it on.
   */
  shelf: Shelf,
  /**
   * Its tracks, in disc and track order.
   */
  tracks: Array<SongRow>,
  /**
   * The other versions of the record: every other release of its group,
   * oldest first.
   */
  versions: Array<AlbumVersion>,
  /**
   * The colour of its cover. `null` when it has none, or it is close to
   * grey.
   */
  artColor: ArtColor | null,
  /**
   * The library revision this was read at.
   */
  libraryRevision: number,
  /**
   * What the tile is.
   */
  ref: AlbumRef,
  /**
   * The title of the release it shows. `null` until the library has one.
   */
  title: string | null,
  /**
   * Who it is by.
   */
  artistCredit: Credit | null,
  /**
   * The year it first came out, for a group shown as one tile, or the
   * release's own year.
   */
  year: number | null,
  /**
   * How many tracks the release it shows has.
   */
  trackCount: number,
  /**
   * How long they are together.
   */
  durationMs: number,
  /**
   * How many versions its group has. 1 for a record with one.
   */
  versionCount: number,
  /**
   * Its cover, for `GET /v1/art/{artId}/{size}`. `null` when it has none.
   */
  artId: string | null,
  /**
   * The best copy across its tracks. `null` when none of its tracks has
   * a copy the library has read.
   */
  quality: Quality | null,
};

/**
 * What an Albums tile points at.
 */
export type AlbumRef = { "type": "release_group",
  /**
   * The release group.
   */
  id: string, } | { "type": "release",
  /**
   * The release.
   */
  id: string,
};

/**
 * One album as a preview shows it.
 */
export type AlbumShape = {
  /**
   * The title its tile shows.
   */
  title?: string,
  /**
   * The credit its tile shows.
   */
  artist?: string,
  /**
   * Its kind.
   */
  primaryType?: string,
  /**
   * The year it first came out.
   */
  firstYear?: number,
  /**
   * How many releases it holds.
   */
  releases: number,
  /**
   * How many discs its fullest release has.
   */
  discs: number,
  /**
   * How many songs are on it.
   */
  songs: number,
};

/**
 * One tile of the Albums list.
 */
export type AlbumTile = {
  /**
   * What the tile is.
   */
  ref: AlbumRef,
  /**
   * The title of the release it shows. `null` until the library has one.
   */
  title: string | null,
  /**
   * Who it is by.
   */
  artistCredit: Credit | null,
  /**
   * The year it first came out, for a group shown as one tile, or the
   * release's own year.
   */
  year: number | null,
  /**
   * How many tracks the release it shows has.
   */
  trackCount: number,
  /**
   * How long they are together.
   */
  durationMs: number,
  /**
   * How many versions its group has. 1 for a record with one.
   */
  versionCount: number,
  /**
   * Its cover, for `GET /v1/art/{artId}/{size}`. `null` when it has none.
   */
  artId: string | null,
  /**
   * The best copy across its tracks. `null` when none of its tracks has
   * a copy the library has read.
   */
  quality: Quality | null,
};

/**
 * One version of a record: a release of its group.
 */
export type AlbumVersion = {
  /**
   * The release, for `album.get`.
   */
  releaseId: string,
  /**
   * Its title.
   */
  title: string | null,
  /**
   * The year it came out.
   */
  year: number | null,
  /**
   * How many tracks it has.
   */
  trackCount: number,
  /**
   * The best copy across its tracks. `null` when none has a copy the
   * library has read.
   */
  quality: Quality | null,
  /**
   * Whether it is the one the group is set to show.
   */
  shown: boolean,
};

/**
 * One answer in the ledger.
 */
export type Answer = {
  /**
   * Its ID.
   */
  answerId: string,
  /**
   * What it said.
   */
  verb: AnswerVerb,
  /**
   * For a yes or a no to a proposal: the proposal it answered.
   */
  proposalId?: string,
  /**
   * For a yes, or a no to a candidate: the album, by its release group
   * ID.
   */
  releaseGroup?: string,
  /**
   * What a yes or a no to a proposal was about: `album` or `edition`.
   */
  kind?: string,
  /**
   * For a yes or a no to an edition: the release, by its ID.
   */
  release?: string,
  /**
   * For a yes or a no to a candidate: the album's title, as it was
   * shown.
   */
  title?: string,
  /**
   * For an undo: the answer it undid.
   */
  undoes?: string,
  /**
   * For an answer that was undone: the undo.
   */
  undoneBy?: string,
  /**
   * How many files it is about: those it put values on, or a no's.
   */
  files: number,
  /**
   * When it was given, as Unix milliseconds.
   */
  answeredAtMs: number,
};

/**
 * What an answer rested on and said, kept by value when it was given.
 */
export type AnswerEvidence = {
  /**
   * For a yes or a no to a candidate: the candidate, as it was shown.
   */
  candidate?: AnsweredCandidate,
  /**
   * For a yes: the albums it was chosen among, in the order shown.
   */
  candidates: Array<AnsweredCandidate>,
  /**
   * For a yes: each disc it rested on, with its reply.
   */
  replies: Array<AnsweredReply>,
  /**
   * For a yes: each layout of those discs.
   */
  layouts: Array<AnsweredLayout>,
  /**
   * For a yes: the values it put on the files, each with the file as it
   * is named now.
   */
  values: Array<FileValue>,
  /**
   * For an undo of an answer that rested on others: the answers it was
   * undone with.
   */
  restsOn: Array<string>,
};

/**
 * The result of `corrections.answer`: one answer, and what it rested on.
 */
export type AnswerGot = {
  /**
   * The library revision it read.
   */
  libraryRevision: number,
  /**
   * The answer.
   */
  answer: Answer,
  /**
   * What it rested on and said.
   */
  evidence: AnswerEvidence,
};

/**
 * The result of `corrections.answers`: one page of the ledger, newest
 * first.
 */
export type AnswerList = {
  /**
   * The library revision it read.
   */
  libraryRevision: number,
  /**
   * Each answer, newest first.
   */
  answers: Array<Answer>,
  /**
   * The `before` that reads the next page, while there is one.
   */
  next?: string,
};

/**
 * The params of `corrections.answer`.
 */
export type AnswerParams = {
  /**
   * The answer.
   */
  answerId: string,
};

/**
 * What an answer said.
 */
export type AnswerVerb = "confirm" | "decline" | "stop_asking" | "keep_apart" | "undo";

/**
 * One answer a command wrote.
 */
export type AnswerWritten = {
  /**
   * The answer's ID.
   */
  answerId: string,
  /**
   * The proposal a yes or a no to one answered.
   */
  proposalId?: string,
  /**
   * The answer an undo undid.
   */
  undoes?: string,
};

/**
 * The result of `corrections.confirm`, `corrections.undo`,
 * `corrections.decline` and `corrections.keepApart`.
 */
export type Answered = {
  /**
   * Each answer written.
   */
  answers: Array<AnswerWritten>,
  /**
   * Whether anything shown changed: an album, a song or an artist.
   */
  moved: boolean,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * An album a yes was given among, as it was shown: all of it for the one
 * said yes to, its ID and title for the others.
 */
export type AnsweredCandidate = {
  /**
   * Its release group ID.
   */
  releaseGroup: string,
  /**
   * For an edition: the release, by its ID.
   */
  release?: string,
  /**
   * Its title.
   */
  title?: string,
  /**
   * Who it is credited to.
   */
  artist?: string,
  /**
   * Its kind: `album`, `single`, `ep`.
   */
  primaryType?: string,
  /**
   * When it first came out.
   */
  firstDate?: string,
  /**
   * How many of the replies' releases were of it.
   */
  releases?: number,
};

/**
 * A layout of a disc a yes rested on, as it was then.
 */
export type AnsweredLayout = {
  /**
   * The disc ID it gives.
   */
  discId: string,
  /**
   * The folder it is of, by its path under its root.
   */
  folder: string,
  /**
   * Each way it was found, in the order found.
   */
  methods: Array<LayoutMethod>,
  /**
   * Whether it may not be the disc's.
   */
  provisional: boolean,
};

/**
 * A disc a yes rested on: its disc ID, and when the reply it was read
 * from came.
 */
export type AnsweredReply = {
  /**
   * The disc ID.
   */
  discId: string,
  /**
   * When MusicBrainz replied, as Unix milliseconds.
   */
  repliedAtMs: number,
};

/**
 * The params of `corrections.answers`: one page of the ledger.
 */
export type AnswersParams = {
  /**
   * The answers older than this one; from the newest when left out.
   */
  before?: string,
  /**
   * How many at most: 50 when left out, and never more than 500.
   */
  limit?: number,
};

/**
 * A run the library holds: one archive applied.
 */
export type AppliedRun = {
  /**
   * The run.
   */
  runId: string,
  /**
   * The streams its archive held.
   */
  streams: number,
  /**
   * Of those, the ones it stored: an earlier run stored the rest.
   */
  newStreams: number,
  /**
   * Whether it is in force. A stream is in force while any run that
   * held it is.
   */
  inForce: boolean,
  /**
   * When it was applied.
   */
  appliedAt: number,
  /**
   * When it was last undone.
   */
  undoneAt?: number,
  /**
   * What read its archive.
   */
  reader: string,
};

/**
 * The colour a picture is mostly made of: the hue it has most of,
 * counting each pixel by how coloured it is, and how strong the colour
 * is there. It is a hue and not a colour to paint with: a client sets its
 * lightness for its own palette, so that it reads on a dark window and a
 * light one alike. `null` where it is given is a picture that is close to
 * grey all over, or one that could not be read.
 */
export type ArtColor = {
  /**
   * The hue, in degrees from 0 to 359.
   */
  hue: number,
  /**
   * How strong the colour is where it is that hue, from 0 to 100.
   */
  saturation: number,
};

/**
 * The params of `artist.get`.
 */
export type ArtistGetParams = {
  /**
   * The artist.
   */
  artistId: string,
};

/**
 * The result of `artist.get`: one artist, as the Artists list has them,
 * and the colour of their picture.
 */
export type ArtistPage = {
  /**
   * The colour of that picture. `null` when it has none, or it is close
   * to grey.
   */
  artColor: ArtColor | null,
  /**
   * The library revision this was read at.
   */
  libraryRevision: number,
  /**
   * The artist.
   */
  artistId: string,
  /**
   * Their name, as displayed. `null` until the library has one.
   */
  name: string | null,
  /**
   * The name they are filed under, where it differs from how it is
   * written, such as "Beatles, The".
   */
  sortName: string | null,
  /**
   * How many records name them in their credit, counted as the Albums
   * list shows them.
   */
  albumCount: number,
  /**
   * How many songs on those records there are, and loose songs of
   * theirs.
   */
  trackCount: number,
  /**
   * Their picture: their portrait where the library has one, else the
   * cover of their earliest record that has one. `null` when neither.
   */
  artId: string | null,
  /**
   * Whether `artId` is their portrait, not a cover.
   */
  portrait: boolean,
};

/**
 * One artist.
 */
export type ArtistRow = {
  /**
   * The artist.
   */
  artistId: string,
  /**
   * Their name, as displayed. `null` until the library has one.
   */
  name: string | null,
  /**
   * The name they are filed under, where it differs from how it is
   * written, such as "Beatles, The".
   */
  sortName: string | null,
  /**
   * How many records name them in their credit, counted as the Albums
   * list shows them.
   */
  albumCount: number,
  /**
   * How many songs on those records there are, and loose songs of
   * theirs.
   */
  trackCount: number,
  /**
   * Their picture: their portrait where the library has one, else the
   * cover of their earliest record that has one. `null` when neither.
   */
  artId: string | null,
  /**
   * Whether `artId` is their portrait, not a cover.
   */
  portrait: boolean,
};

/**
 * Audio pipeline since-boot diagnostic counters and active output state.
 */
export type AudioRuntime = {
  /**
   * Ring buffer underrun callbacks since boot.
   */
  underruns: RuntimeCounter,
  /**
   * Missing frames filled with silence during underruns since boot.
   */
  underrunFrames: RuntimeCounter,
  /**
   * Audio callbacks arriving past their expected deadline since boot.
   */
  lateCallbacks: RuntimeCounter,
  /**
   * Backend audio stream errors reported since boot.
   */
  streamErrors: RuntimeCounter,
  /**
   * Corrupt packets skipped by the decoder since boot.
   */
  badPackets: RuntimeCounter,
  /**
   * Callback-to-control events dropped because the event ring was full.
   */
  droppedCallbackEvents: RuntimeCounter,
  /**
   * Active output specification and ring fill when open. Left out while the
   * output is closed.
   */
  output?: ActiveOutputRuntime,
  /**
   * Active output failure, when the output could not be opened or went away.
   */
  problem?: OutputProblem,
};

/**
 * A rescan or an import the server started on its own.
 */
export type AutoRun = {
  /**
   * What started it.
   */
  trigger: AutoTrigger,
  /**
   * When it started, or was queued, as Unix milliseconds.
   */
  startedAt: number,
  /**
   * When it ended, once it has.
   */
  finishedAt?: number,
  /**
   * Where it is. An import that found nothing to change succeeded.
   */
  state: JobState,
  /**
   * The rescan's job. An import is no job, and has none.
   */
  jobId?: string,
};

/**
 * What starts a rescan or an import on its own.
 */
export type AutoTrigger = "change" | "lost" | "returned" | "start" | "timer";

/**
 * When a hub keeps its machine from sleeping for its linked servers: a
 * preference of the server's own, set with `server.setSettings` and kept
 * with it. The display may sleep in every mode.
 */
export type Awake = { "mode": "while_active",
  /**
   * How long after a linked server's last call.
   */
  minutes: number, } | { "mode": "always" } | { "mode": "never" };

/**
 * The result of `server.backup`: the receipt, and the backup.
 */
export type BackedUp = {
  /**
   * The backup that was written.
   */
  backup: BackupMade,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * A backup that could not be written.
 */
export type BackupFailure = {
  /**
   * When it failed, as Unix milliseconds.
   */
  at: number,
  /**
   * What went wrong, as a person reads it. Left out when the session lacks
   * `folders:manage`, since OS errors may carry filesystem paths.
   */
  message?: string,
};

/**
 * A backup that was written.
 */
export type BackupMade = {
  /**
   * When it was taken, as Unix milliseconds.
   */
  at: number,
  /**
   * Its folder, on the server's own disk. Left out when the session lacks
   * `folders:manage`.
   */
  path?: string,
  /**
   * Why it was taken.
   */
  reason: BackupReason,
  /**
   * Whether its folder is still there.
   */
  present: boolean,
};

/**
 * The params of `server.backup`.
 */
export type BackupParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
};

/**
 * Why a backup was taken.
 */
export type BackupReason = "on_demand" | "before_migration";

/**
 * Where a server writes its backups, and the last it wrote. A backup is a
 * copy of the server's databases in a folder of its own, written to a
 * place outside the data directory that has to be named: with none named
 * there is no backup. See "Backups and pre-migration snapshots" in
 * docs/internals/server.md.
 */
export type BackupStatus = {
  /**
   * The folder backups are written to, on the server's own disk. Left
   * out when none is named.
   */
  place?: string,
  /**
   * The last backup written. Left out when there has been none.
   */
  last?: BackupMade,
  /**
   * The last backup that could not be written, when none has been
   * written since.
   */
  failed?: BackupFailure,
};

/**
 * One side of a dry run's comparison: what an item is bound to, and how
 * that was decided.
 */
export type Binding = {
  /**
   * The recording, after redirects. Left out for one the run would
   * create.
   */
  recordingId?: string,
  /**
   * How it was decided: `user`, `same_audio`, `identifier`,
   * `tags_duration` or `new`. Left out where nothing was decided.
   */
  method?: string,
  /**
   * The distance it was decided at: 0 for an exact method.
   */
  score?: number,
  /**
   * Whether it is marked for review.
   */
  needsReview: boolean,
  /**
   * The release it is on. Left out for a loose track, and for one the
   * run would create.
   */
  releaseId?: string,
  /**
   * That release's title.
   */
  releaseTitle?: string,
  /**
   * The disc it is on there.
   */
  disc?: number,
  /**
   * The candidate it was nearest to, for a decision by tags.
   */
  nearest?: Nearest,
};

/**
 * One album a reply names.
 */
export type CatalogueAlbum = {
  /**
   * Its MusicBrainz release group ID.
   */
  releaseGroup: string,
  /**
   * Its title.
   */
  title: string,
  /**
   * Who it is credited to, as written.
   */
  artist: string,
  /**
   * The year it was first released, when the catalogue knows.
   */
  firstYear?: number,
  /**
   * How many of the releases the reply names are of this album.
   */
  releases: number,
};

/**
 * One proposal with the candidate to preview it with.
 */
export type Choice = {
  /**
   * The proposal.
   */
  proposalId: string,
  /**
   * The candidate, by its release group ID. Left out, the likeliest.
   */
  releaseGroup?: string,
  /**
   * For an edition: the candidate release, by its ID. Left out, the
   * likeliest of the album's.
   */
  release?: string,
};

/**
 * What sort of program a client is. It is for logs and for display, and
 * never decides access: the session does.
 */
export type ClientKind = "desktop" | "browser" | "phone" | "cli" | "agent" | "server";

/**
 * One column in a SQLite table or view.
 */
export type ColumnSchema = {
  /**
   * The column's name.
   */
  name: string,
  /**
   * The declared SQLite column type (`INTEGER`, `TEXT`, `BLOB`, `REAL`, ...).
   */
  colType: string,
  /**
   * Whether the column is declared `NOT NULL`.
   */
  notNull: boolean,
  /**
   * Whether the column participates in the primary key.
   */
  pk: boolean,
  /**
   * SQL default expression, if any.
   */
  defaultValue?: string,
  /**
   * Referenced foreign-key table, if any.
   */
  fkTable?: string,
  /**
   * Referenced foreign-key column, if any.
   */
  fkColumn?: string,
};

/**
 * The params of `corrections.confirm`.
 */
export type ConfirmParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * Each yes, all kept in one write or none.
   */
  answers: Array<Confirmation>,
};

/**
 * A yes to one proposal's candidate, naming the proposal as it was shown.
 */
export type Confirmation = {
  /**
   * The proposal.
   */
  proposalId: string,
  /**
   * The candidate, by its release group ID: for an edition, the album's.
   */
  releaseGroup: string,
  /**
   * For an edition: the candidate release, by its ID.
   */
  release?: string,
  /**
   * The proposal's fingerprint as it was shown. A proposal that has
   * changed since is refused, and nothing is written.
   */
  fingerprint: string,
};

/**
 * The result of `inspect.conflicts`.
 */
export type ConflictsReport = {
  /**
   * Total rows in `history_ingest_conflict`.
   */
  ingestConflictsTotal: number,
  /**
   * Paged rows from `history_ingest_conflict`, newest first.
   */
  ingestConflicts: Array<InspectedIngestConflict>,
  /**
   * Total stuck, refused, or unknown rows in `history_delivery`.
   */
  stuckDeliveriesTotal: number,
  /**
   * Paged stuck, refused, or unknown rows in `history_delivery`, newest first.
   */
  stuckDeliveries: Array<InspectedDelivery>,
  /**
   * Total rows waiting in this server's `outbox`.
   */
  outboxTotal: number,
  /**
   * Paged rows from this server's `outbox`, oldest due first.
   */
  outbox: Array<InspectedOutboxItem>,
};

/**
 * Why tracks were queued: a kind, and what it refers to.
 */
export type ContextKind = "manual" | "album" | "artist" | "playlist" | "query" | "agent";

/**
 * The copy the player has open for the current entry.
 */
export type CopyInUse = {
  /**
   * The server the copy is on.
   */
  serverId: string,
  /**
   * What it is to the track: currently `master`.
   */
  role: string,
  /**
   * Its codec.
   */
  codec: string,
  /**
   * Its sample rate.
   */
  sampleRateHz: number,
  /**
   * Its channels.
   */
  channels: number,
  /**
   * Its bit depth, where the codec has one.
   */
  bitDepth?: number,
};

/**
 * Which copy of a track a copy is.
 */
export type CopyRole = "master" | "derived";

/**
 * The result of `corrections.summary`.
 */
export type CorrectionsSummary = {
  /**
   * The library revision it read.
   */
  libraryRevision: number,
  /**
   * Whether the library may be asked about at MusicBrainz.
   */
  lookups: boolean,
  /**
   * Open proposals.
   */
  open: number,
  /**
   * How many groups they make.
   */
  groups: number,
  /**
   * Of the open proposals, those whose likeliest candidate moves files.
   */
  moves: number,
  /**
   * Those that add a kind or a first year.
   */
  gains: number,
  /**
   * Those that add only an ID.
   */
  knows: number,
};

/**
 * One named count.
 */
export type Count = {
  /**
   * What was counted.
   */
  name: string,
  /**
   * How many.
   */
  count: number,
};

/**
 * An artist credit as it is written, and the artists it names.
 */
export type Credit = {
  /**
   * The whole credit as one string, such as "Simon & Garfunkel".
   */
  text: string,
  /**
   * The artists it names, in order.
   */
  artistIds: Array<string>,
};

/**
 * The result of `inspect.db`: schema, sizes, migrations, and queue depths.
 */
export type DbInspection = {
  /**
   * This server's `server.db` summary.
   */
  server: DbSummary,
  /**
   * This hub's `library.db` summary. Left out on satellites or unassigned servers.
   */
  library?: DbSummary,
  /**
   * Current `library_meta.rev`, when a library is open on this server.
   */
  libraryRevision?: number,
  /**
   * Queue and conflict counts.
   */
  queues: QueueDepths,
};

/**
 * Storage, migration, and schema summary for one SQLite database.
 */
export type DbSummary = {
  /**
   * Which database this describes.
   */
  db: InspectDb,
  /**
   * Current migration version.
   */
  schemaVersion: number,
  /**
   * Size of the main database file on disk in bytes. Left out for in-memory databases.
   */
  fileBytes?: number,
  /**
   * Size of the `-wal` file on disk in bytes (0 when absent). Left out for in-memory databases.
   */
  walBytes?: number,
  /**
   * SQLite page size in bytes.
   */
  pageSize: number,
  /**
   * Total SQLite pages allocated.
   */
  pageCount: number,
  /**
   * Unused pages on SQLite's freelist.
   */
  freelistCount: number,
  /**
   * Applied migrations in version order.
   */
  migrations: Array<MigrationSummary>,
  /**
   * Tables and views with their columns, indexes, triggers, and counts.
   */
  tables: Array<TableSchema>,
};

/**
 * The params of `corrections.decline`: no to a proposal, as it was shown.
 */
export type DeclineParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * The proposal.
   */
  proposalId: string,
  /**
   * Its fingerprint as it was shown. A proposal that has changed since
   * is refused, and nothing is written.
   */
  fingerprint: string,
  /**
   * The candidate not to offer these files again, by its release group
   * ID; with `stop_asking`, none.
   */
  releaseGroup?: string,
  /**
   * For an edition: the release not to offer them again.
   */
  release?: string,
  /**
   * Ask no more about these files, by any proposal of this one's kind
   * (and, for an album, its editions), in place of naming a candidate.
   */
  stopAsking: boolean,
};

/**
 * How many scrobbles are in one state.
 */
export type DeliveryCount = {
  /**
   * The state.
   */
  state: string,
  /**
   * How many.
   */
  count: number,
};

/**
 * The descriptor: the result of `server.hello`. It is the public
 * descriptor, and what the server says to this session alone.
 */
export type Descriptor = {
  /**
   * The permissions this session holds.
   */
  permissions: Array<Permission>,
  /**
   * The named role this session's permissions match, when unchanged from it.
   */
  tokenRole?: TokenRole,
  /**
   * On a satellite, the permissions its hub link holds when known.
   */
  hubPermissions?: Array<Permission>,
  /**
   * On a satellite, the contract version its hub speaks when known.
   */
  hubContractVersion?: number,
  /**
   * On a satellite, the minimum contract version its hub accepts when known.
   */
  hubMinContractVersion?: number,
  /**
   * On a satellite, the capability flags its hub advertises when known.
   */
  hubCapabilities?: Array<string>,
  /**
   * The server's ID: made on first start and never changed.
   */
  serverId: string,
  /**
   * The server's display name. Text from another machine: display only.
   */
  name: string,
  /**
   * The server's role.
   */
  role: ServerRole,
  /**
   * Monotonic server status revision matching [`ServerInfo::revision`].
   */
  revision: number,
  /**
   * The [contract version](crate::CONTRACT_VERSION) the server speaks.
   */
  contractVersion: number,
  /**
   * The minimum [contract version](crate::MIN_CONTRACT_VERSION) the server
   * accepts.
   */
  minContractVersion: number,
  /**
   * The capability flags: what this server can do beyond the calls
   * every server has. A client gates a feature on its flag, never on a
   * version, and ignores a flag it does not know. See
   * [`capability`](crate::capability).
   */
  capabilities: Array<string>,
  /**
   * The limits a client must stay within.
   */
  limits: Limits,
  /**
   * What each kind of list supports: its orders and the predicates a
   * filter on it may use. Empty from a server that has no lists.
   */
  lists: Array<ListSupport>,
  /**
   * The sizes a cover is served at, in pixels on its longer side: what
   * `{size}` in `GET /v1/art/{artId}/{size}` may be. Empty from a server
   * that serves no covers.
   */
  artSizes: Array<number>,
  /**
   * The server's Ed25519 public key, as 64 hex digits: what a client or
   * a peer pins. Left out by a server that has none to give.
   */
  publicKey?: string,
  /**
   * The signature, as 128 hex digits, of [`descriptor_proof`] for the
   * nonce the caller sent as `?nonce=`: proof that the answer came from
   * the holder of `public_key`. Left out when no nonce was sent.
   */
  proof?: string,
};

/**
 * The hardware the sound came out of.
 */
export type DeviceKind = "computer" | "phone" | "tablet" | "watch" | "speaker" | "tv" | "car" | "console" | "group" | "other";

/**
 * One layout of one folder's files: one CD, as its sidecars give it.
 */
export type Disc = {
  /**
   * The root the folder is in, by its name.
   */
  root: string,
  /**
   * The folder, by its path under its root: empty for the root.
   */
  folder: string,
  /**
   * The MusicBrainz disc ID the layout gives.
   */
  discId: string,
  /**
   * How many tracks it has.
   */
  tracks: number,
  /**
   * How long it is, in CD sectors.
   */
  sectors: number,
  /**
   * Each way it was found, in the order found.
   */
  methods: Array<LayoutMethod>,
  /**
   * Whether the layout may not be the disc's: a CUE sheet that disagrees
   * with the CDDB ID it prints.
   */
  provisional: boolean,
  /**
   * Whether one file holds the whole disc.
   */
  wholeFile: boolean,
  /**
   * Whether every track was matched to one file by its length.
   */
  matched: boolean,
  /**
   * The file at each position, when one folder was asked for. Empty
   * otherwise.
   */
  files: Array<DiscFile>,
};

/**
 * One file at one position of a disc.
 */
export type DiscFile = {
  /**
   * The track's position on the disc, from 1, or 0 for a file that holds
   * the whole disc.
   */
  position: number,
  /**
   * The file, by its path under its root.
   */
  path: string,
};

/**
 * The result of `corrections.discs`.
 */
export type DiscList = {
  /**
   * The library revision it read.
   */
  libraryRevision: number,
  /**
   * How many folders hold audio, of those asked about.
   */
  folders: number,
  /**
   * How many of those have at least one layout that is not provisional.
   */
  withLayout: number,
  /**
   * Each layout, by root, folder and disc ID.
   */
  discs: Array<Disc>,
};

/**
 * One disc a lookup was about, and what its current reply says.
 */
export type DiscLookup = {
  /**
   * The disc ID asked about.
   */
  discId: string,
  /**
   * What became of it.
   */
  outcome: LookupOutcome,
  /**
   * Why asking failed: one line that can be shown.
   */
  failure?: string,
  /**
   * The albums its current reply names, if it has one.
   */
  albums: Array<CatalogueAlbum>,
};

/**
 * The params of `corrections.discs`.
 */
export type DiscsParams = {
  /**
   * One folder, by its path under its root, with `/` between its parts.
   * Its discs come with the file at each position. Left out, every
   * disc of the library comes, without its files.
   */
  folder?: string,
};

/**
 * The params of `record.dismiss`.
 */
export type DismissParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
};

/**
 * The result of `record.dismiss`: the receipt, and the record as the
 * status now says it.
 */
export type Dismissed = { record: RecordStatus,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * A scrobbled track the matcher was not sure of.
 */
export type DoubtfulTrack = {
  /**
   * The artist, as Last.fm spells it.
   */
  artist: string,
  /**
   * The album.
   */
  album?: string,
  /**
   * The title.
   */
  title: string,
  /**
   * How often it was played.
   */
  plays: number,
  /**
   * Why it was not bound: `several`, when the artist and title name
   * several recordings the album cannot tell apart; `album`, when they
   * name one and the album is none it is on, so the play may be of
   * another version; or `near`, when nothing matches exactly but
   * something does without accents and bracketed notes.
   */
  doubt: string,
  /**
   * What it nearly matched.
   */
  candidates: Array<NearlyMatched>,
};

/**
 * The result of `identity.dryRun`: the resolver run again over the stored
 * revisions, compared with the assignments in force. Nothing is written.
 */
export type DryRun = {
  /**
   * The policy it decided by.
   */
  policy: PolicyValues,
  /**
   * The library revision it read.
   */
  libraryRevision: number,
  /**
   * Whether the claims it read were made by another version of the
   * extractor, which the next scan rebuilds before it resolves.
   */
  claimsStale: boolean,
  /**
   * Whether applying the result would write anything at all, what the
   * catalog shows included.
   */
  wouldWrite: boolean,
  /**
   * Files the library has, retired ones included.
   */
  items: number,
  /**
   * Of them, those whose result is the assignment they have. A file
   * that cannot be read, or is retired, is one.
   */
  unchanged: number,
  /**
   * Those whose result differs.
   */
  wouldChange: number,
  /**
   * Of those, the ones bound to another recording. The rest keep their
   * recording and move on a release.
   */
  recordingsChanged: number,
  /**
   * Those the owner's own assignment holds.
   */
  pinned: number,
  /**
   * Those an owner's exclusion kept from a candidate.
   */
  blocked: number,
  /**
   * Recordings that would be joined to another: for each recording of
   * the result, the recordings its files have now, less one.
   */
  merges: number,
  /**
   * Recordings that would be parted: for each recording files have now,
   * the recordings of the result they would have, less one.
   */
  splits: number,
  /**
   * Files whose binding in force is marked for review.
   */
  reviewsNow: number,
  /**
   * Files the run's decisions mark for review.
   */
  reviewsAfter: number,
  /**
   * Files marked now and not by the run.
   */
  reviewsCleared: number,
  /**
   * Files marked by the run and not now.
   */
  reviewsAdded: number,
  /**
   * Releases with a file on them now.
   */
  releasesNow: number,
  /**
   * Releases the run's files would be on.
   */
  releasesAfter: number,
  /**
   * With `detail`, every item that is not unchanged, in first-seen
   * order.
   */
  changes: Array<ItemChange>,
};

/**
 * The params of `identity.dryRun`.
 */
export type DryRunParams = {
  /**
   * What to decide by: the policy scans use, unless it names another
   * or puts values in place of its own.
   */
  policy: PolicyOverrides,
  /**
   * Whether to list every item that is not unchanged. Without it the
   * answer is counts alone.
   */
  detail: boolean,
};

/**
 * Sample processing applied before encoding.
 */
export type Dsp = {
  /**
   * Gain tag applied to the samples.
   */
  replayGain: ReplayGain,
  /**
   * Sample-rate ceiling in Hz, or null to use the encoder default.
   */
  maxRateHz: number | null,
  /**
   * Bit-depth ceiling for FLAC, or null to keep the master's.
   */
  maxBits: number | null,
};

/**
 * An external encoder detected at server startup.
 */
export type EncoderCapability = {
  /**
   * Encoder program name.
   */
  family: string,
  /**
   * Detected encoder build.
   */
  version: string,
  /**
   * Output formats supported by this encoder.
   */
  formats: Array<string>,
};

/**
 * The result of `inspect.entity`.
 */
export type EntityProvenance = {
  /**
   * Requested entity kind.
   */
  kind: InspectEntityKind,
  /**
   * Requested entity public ID.
   */
  id: string,
  /**
   * Canonical entity public ID when the requested entity was merged/redirected.
   */
  canonicalId?: string,
  /**
   * Display title of the entity, when applicable.
   */
  title?: string,
  /**
   * Display artist credit of the entity, when applicable.
   */
  artist?: string,
  /**
   * Underlying source items and their provenance chains.
   */
  sourceItems: Array<InspectedSourceItem>,
  /**
   * Entity-level merge/unmerge `identity_decision` rows naming this entity or
   * its canonical target, newest first.
   */
  entityDecisions: Array<InspectedIdentityDecision>,
};

/**
 * What went wrong, from a closed set. A client decides what to do by this
 * and never by the message.
 */
export type ErrorCode = "invalid" | "not_found" | "conflict" | "plan_stale" | "view_expired" | "unavailable" | "forbidden" | "unsupported" | "idempotency_mismatch" | "internal";

/**
 * The `data` of an error: what a client acts on.
 */
export type ErrorData = {
  /**
   * What went wrong.
   */
  code: ErrorCode,
  /**
   * Whether sending the same call again later may succeed.
   */
  retryable: boolean,
  /**
   * What the client needs to act on the error, by code. It is an empty
   * object when there is nothing to add.
   */
  details: { [key in string]: JsonValue },
};

/**
 * The params of an event notification: the topic, and what it carries.
 */
export type Event = { "topic": "servers" } & ServersEvent | { "topic": "players" } | { "topic": "jobs" } & JobsEvent | { "topic": "library" } & LibraryEvent | { "topic": "list" } & ListEvent | { "topic": "playback" } & PlaybackEvent | { "topic": "progress" } & ProgressEvent | { "topic": "queue" } & QueueEvent | { "topic": "devices" } & SyncDevicesEvent;

/**
 * One thing worth saying about what is playing, as Lean back sets it: a
 * line in large type and a smaller one under it.
 */
export type Fact = {
  /**
   * What it is about.
   */
  kind: FactKind,
  /**
   * The line in large type, with what it turns on set apart.
   */
  head: Array<Phrase>,
  /**
   * The line under it. Left out when there is none.
   */
  more?: string,
};

/**
 * What a fact Lean back shows is about, so that a client can tell them
 * apart.
 */
export type FactKind = "song_plays" | "first_heard" | "its_year" | "time_of_day" | "on_this_day" | "played_most" | "not_since";

/**
 * A file as the owner judges it: where it is and what its tags say.
 */
export type FileFacts = {
  /**
   * The source item's ID.
   */
  itemId: string,
  /**
   * The file's path under its root.
   */
  path: string,
  /**
   * The title its tags give, or its file name gives.
   */
  title?: string,
  /**
   * The artist its tags give.
   */
  artist?: string,
  /**
   * The album its tags give.
   */
  album?: string,
  /**
   * The disc number its tags give.
   */
  disc?: number,
  /**
   * The track number its tags give.
   */
  track?: number,
  /**
   * Its length in milliseconds, from the audio read.
   */
  durationMs?: number,
};

/**
 * One tag value a yes would put on one file.
 */
export type FileValue = {
  /**
   * The file's ID.
   */
  fileId: string,
  /**
   * The root the file is in, by its name.
   */
  root: string,
  /**
   * The file, by its path under its root.
   */
  path: string,
  /**
   * The field, named as tags are read: `album`, `album_artist`,
   * `mb_album_artist`, `disc_number`, `track_number`, `mb_release_group`,
   * `mb_release`, `primary_type` or `original_date`.
   */
  field: string,
  /**
   * Its position among the field's values, from 0.
   */
  ordinal: number,
  /**
   * The value, or nothing when the yes clears the field.
   */
  value?: string,
  /**
   * What the file says for it now, as the catalog reads it. Only from
   * `corrections.preview`.
   */
  now?: string,
};

/**
 * A filter: a versioned query tree ("Large lists" in
 * docs/internals/contract.md). Version 1 supports the [`Predicate`] variants
 * below.
 */
export type Filter = {
  /**
   * The version of the filter language it is written in. A server
   * refuses a version it does not read with `unsupported`.
   */
  version: number,
  /**
   * What a row must satisfy.
   */
  where: Predicate,
};

/**
 * A format, as a copy of a track has it.
 */
export type Format = {
  /**
   * The codec, such as `flac` or `mp3`.
   */
  codec: string,
  /**
   * Whether it is lossless.
   */
  lossless: boolean,
  /**
   * Bits a sample, for a format that has them.
   */
  bitDepth: number | null,
  /**
   * Samples a second.
   */
  sampleRateHz: number,
  /**
   * The bit rate, for a lossy format.
   */
  bitrateKbps: number | null,
};

/**
 * Free disk space, in bytes.
 */
export type FreeDisk = {
  /**
   * What this server may still write on the disk that holds its data
   * directory. It is left out when the system would not say.
   */
  dataBytes?: number,
};

/**
 * A row the library no longer has.
 */
export type GoneRow = {
  /**
   * Always `true`.
   */
  gone: boolean,
};

/**
 * An entry in queue order. Shuffle positions preserve the separate play order.
 */
export type HandoffEntry = {
  /**
   * Stable ID of the current entry.
   */
  entryId: string,
  /**
   * Track appearance to play.
   */
  appearanceId: string,
  /**
   * How this track was queued.
   */
  context: PlayContext,
  /**
   * Position in the shuffled play order, when enabled.
   */
  shufflePosition: number | null,
};

/**
 * The durable outcome of a step, or a load whose receipt is still absent.
 */
export type HandoffResult = { "step": "taken", snapshot: HandoffSnapshot, } | { "step": "loaded" } | { "step": "notLoaded" } | { "step": "released" };

/**
 * The source at the instant it paused. The listen key follows the music.
 */
export type HandoffSnapshot = {
  /**
   * All entries in ordinary queue order.
   */
  entries: Array<HandoffEntry>,
  /**
   * Stable ID of the current entry.
   */
  entryId: string,
  /**
   * Playback position within the current entry.
   */
  positionMs: number,
  /**
   * Whether to start playback when the queue arrives.
   */
  playing: boolean,
  /**
   * Whether to use the stored shuffle positions.
   */
  shuffle: boolean,
  /**
   * Repeat mode to carry with the queue.
   */
  repeat: Repeat,
  /**
   * Source listen to continue when audio starts.
   */
  listen: string | null,
  /**
   * Library listener for the continued listen.
   */
  listener: string | null,
  /**
   * Source revision used to guard a delayed release.
   */
  queueRevision: number,
};

/**
 * The body of [`HEALTH`].
 */
export type Health = {
  /**
   * Always `ok`: a server that is not answers nothing.
   */
  status: HealthStatus,
};

/**
 * What a health check reports.
 */
export type HealthStatus = "ok";

/**
 * One album heard, with files or not.
 */
export type HeardAlbum = {
  /**
   * Its artist's key and its own, which `history.album` takes.
   */
  artistKey: string, key: string,
  /**
   * Its artist's name and its own.
   */
  artistName: string, name: string,
  /**
   * The library's record, when it is one.
   */
  albumId?: string,
  /**
   * The plays.
   */
  plays: number,
  /**
   * The local date of the first, as `YYYY-MM-DD`, when one has a date.
   */
  firstPlayed?: string,
  /**
   * The local date of the last, as `YYYY-MM-DD`, when one has a date.
   */
  lastPlayed?: string,
};

/**
 * The result of `history.albums`: every album heard, as asked.
 */
export type HeardAlbums = {
  /**
   * This page of them.
   */
  albums: Array<HeardAlbum>,
  /**
   * How many there are in all.
   */
  total: number,
  /**
   * The library revision this was read at.
   */
  libraryRevision: number,
};

/**
 * One artist heard, with files or not.
 */
export type HeardArtist = {
  /**
   * Their name's key, which `history.artist` takes.
   */
  key: string,
  /**
   * Their name: the library's, or as their plays spell it most.
   */
  name: string,
  /**
   * The library's artist, when they are one.
   */
  artistId?: string,
  /**
   * The plays.
   */
  plays: number,
  /**
   * The local date of the first, as `YYYY-MM-DD`, when one has a date.
   */
  firstPlayed?: string,
  /**
   * The local date of the last, as `YYYY-MM-DD`, when one has a date.
   */
  lastPlayed?: string,
};

/**
 * The result of `history.artists`: every artist heard, as asked.
 */
export type HeardArtists = {
  /**
   * This page of them.
   */
  artists: Array<HeardArtist>,
  /**
   * How many there are in all.
   */
  total: number,
  /**
   * The library revision this was read at.
   */
  libraryRevision: number,
};

/**
 * The params of `history.artists` and `history.albums`.
 */
export type HeardListParams = {
  /**
   * The order. Played most first when left out.
   */
  order?: HeardOrder,
  /**
   * How many to give, at most [`MAX_HEARD`]. [`DEFAULT_HEARD`] when left
   * out.
   */
  limit?: number,
  /**
   * How many to pass over first. None when left out.
   */
  offset?: number,
};

/**
 * How `history.artists` and `history.albums` order what they list.
 */
export type HeardOrder = "plays" | "first" | "last";

/**
 * The params of `server.hello`: who is calling.
 */
export type HelloParams = {
  /**
   * The program's name, such as `ritornelctl`. At most
   * [`MAX_CLIENT_TEXT`] characters, and not empty.
   */
  name: string,
  /**
   * What sort of program it is.
   */
  kind: ClientKind,
  /**
   * The program's own version. At most [`MAX_CLIENT_TEXT`] characters,
   * and not empty.
   */
  version: string,
  /**
   * The [contract version](crate::CONTRACT_VERSION) the program was
   * built with.
   */
  contractVersion: number,
  /**
   * The minimum [contract version](crate::MIN_CONTRACT_VERSION) the program
   * accepts.
   */
  minContractVersion: number,
  /**
   * Present only on the satellite server's own link.
   */
  presence?: PresenceHello,
};

/**
 * The params of `history.album`: the library's album, by its record or
 * one release, or an album heard, by its artist's key and its own, as
 * `history.albums` gives them. Keys that name exactly one of the library's
 * records answer with that record.
 */
export type HistoryAlbumParams = {
  /**
   * The library's album.
   */
  ref?: AlbumRef,
  /**
   * An album heard: its artist's key.
   */
  artistKey?: string,
  /**
   * An album heard: its own key, under its artist.
   */
  key?: string,
};

/**
 * The params of `history.artist`: the library's artist, by its ID, or
 * an artist heard, by their name's key as `history.artists` gives it. A
 * key that names exactly one of the library's artists a name can be (one
 * with a record, one a bound song's credit names, or one credited on a
 * record heard from) answers with that artist, so a key kept from before
 * their record was bought still arrives.
 */
export type HistoryArtistParams = {
  /**
   * The library's artist.
   */
  artistId?: string,
  /**
   * An artist heard, by their name's key.
   */
  key?: string,
};

/**
 * The params of `history.export`.
 */
export type HistoryExportParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * The folder, on the server's own disk, an absolute path, that the
   * export's own folder is made in. It must be there.
   */
  folder: string,
};

/**
 * The result of `history.export`: where the record was written, and how
 * much of it.
 */
export type HistoryExported = {
  /**
   * The export's folder, on the server's own disk.
   */
  path: string,
  /**
   * The format's version, in its `manifest.json` too.
   */
  version: number,
  /**
   * How many observations: listens, import records and corrections.
   */
  observations: number,
  /**
   * How many ratings and loves, each one said or cleared.
   */
  ratings: number,
  /**
   * How many plays sent, or to be sent, to a service such as Last.fm.
   */
  deliveries: number,
  /**
   * How many plays in the table derived from them.
   */
  plays: number,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * The result of `history.artist` and `history.album`: what a page says of
 * the listener's history with an artist or an album.
 *
 * It counts the plays that count and are not excluded. Of the library's
 * artist or album, they are of songs the library has bound them to: an
 * artist's are the plays of their songs, by the credit of the appearance
 * each was heard from or else its recording's; an album's are those heard
 * from one of its versions. Of a name heard that is none of the
 * library's, they are the plays heard under it ("Queries" in
 * docs/internals/history.md). It is read again whenever plays change: a
 * binding made later moves them here.
 */
export type HistoryOf = {
  /**
   * The plays, dated or not.
   */
  plays: number,
  /**
   * The local date of the first play, as `YYYY-MM-DD`. Left out when the
   * first play has no local date, though a later one has. A play whose
   * instant is after now, by a clock that was wrong, is neither the
   * first nor the last, so both are left out when every play is.
   */
  firstPlayed?: string,
  /**
   * The local date of the last play, as `YYYY-MM-DD`. Left out when the
   * last play has no local date, though an earlier one has.
   */
  lastPlayed?: string,
  /**
   * The plays in the 365 days before now.
   */
  lastYear: number,
  /**
   * The dated plays by year, oldest first. A year with none is left out,
   * and so is a play whose instant is after now.
   */
  years: Array<YearPlays>,
  /**
   * The years the listener's whole history runs over. Left out while
   * there is no dated play at all, of anything.
   */
  span?: YearSpan,
  /**
   * For an artist, the records played most, most first, at most six. For
   * an album, none.
   */
  records: Array<RecordPlayed>,
  /**
   * The one sentence a page says of it, in its banner. Empty when there
   * is nothing true to say, which is when there are no plays.
   */
  sentence: Array<Phrase>,
  /**
   * The library revision this was read at.
   */
  libraryRevision: number,
};

/**
 * The params of `history.rebuild`.
 */
export type HistoryRebuildParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * Say what would change, and change nothing.
   */
  dryRun: boolean,
};

/**
 * The result of `history.rebuild`.
 */
export type HistoryRebuilt = {
  /**
   * Whether nothing was changed.
   */
  dryRun: boolean,
  /**
   * Plays before.
   */
  before: number,
  /**
   * Plays after.
   */
  after: number,
  /**
   * Plays that are new, gone or different.
   */
  changed: number,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * The params of `history.recent`.
 */
export type HistoryRecentParams = {
  /**
   * How many plays, at most 500. The default is 20.
   */
  limit?: number,
  /**
   * Only plays after this one, newest first: the `next` of the page
   * before.
   */
  before?: PlayCursor,
};

/**
 * The result of `history.stream`: the listener's whole history as the
 * History tab draws it, a stream across the months in layers by the year
 * each artist was first heard ("History tab and Lean back" in
 * docs/internals/desktop.md).
 *
 * It counts every dated play that counts and is not excluded, bound to the
 * library or not: History is the record of all of it. A play is the
 * artist's its source named, and an artist is known by their name,
 * whatever its case. A day of more than 300 plays is a device catching up,
 * not listening, and is left out.
 */
export type HistoryStream = {
  /**
   * The first month, as `YYYY-MM`. Left out while there is no history.
   */
  from?: string,
  /**
   * How many months there are, from the first to this one.
   */
  months: number,
  /**
   * All the plays in each month.
   */
  total: Array<number>,
  /**
   * The layers, the oldest year first.
   */
  layers: Array<StreamLayer>,
  /**
   * The artists the layers name.
   */
  artists: Array<string>,
  /**
   * The days left out, as devices catching up.
   */
  daysLeftOut: number,
  /**
   * The library revision this was read at.
   */
  libraryRevision: number,
};

/**
 * One master a hub holds of a track.
 */
export type HubCopy = {
  /**
   * The master's source item: what a listen names.
   */
  sourceItemId: string,
  /**
   * The revision of it the scan last read.
   */
  revision: number,
  /**
   * The audio asset it plays as.
   */
  assetId: string,
  /**
   * Its length, as the scan read it. 0 when unknown.
   */
  durationMs: number,
  /**
   * Its size in bytes.
   */
  sizeBytes: number,
  /**
   * The file's extension, in lower case, which a decoder may go by.
   */
  extension: string,
};

/**
 * A satellite's hub, as the satellite knows it.
 */
export type HubStatus = {
  /**
   * The hub's server ID.
   */
  serverId: string,
  /**
   * The hub's name. Text from another machine: display only.
   */
  name: string,
  /**
   * The library the hub holds.
   */
  libraryId: string,
  /**
   * The hub epoch the satellite last saw.
   */
  epoch: number,
  /**
   * Where the hub is reached, in the order they are tried.
   */
  routes: Array<string>,
  /**
   * When the satellite joined, as Unix milliseconds.
   */
  linkedAtMs: number,
  /**
   * Whether the hub answered the last time the satellite tried it. Left
   * out until it has tried, which it does when it is first asked for
   * something only the hub has.
   */
  answers?: boolean,
  /**
   * Since when it has, or has not, as Unix milliseconds.
   */
  sinceMs?: number,
  /**
   * How the satellite last reached it: the route as the link names it,
   * and the address it resolved to where that differs, such as
   * `studio-mac.local:4747 (192.168.1.20:4747)`.
   */
  route?: string,
  /**
   * Why the last try failed, while it does not answer.
   */
  problem?: string,
};

/**
 * The params of `artists.importPictures`.
 */
export type ImportPicturesParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * The picture folder's name, as a root's: 1 to 100 characters, with
   * no `/`.
   */
  name: string,
  /**
   * The folder's absolute path on the server. The server only ever
   * reads it.
   */
  path: string,
};

/**
 * What stands in the way of applying a run, and what to do about it.
 */
export type ImportProblem = "no_zone";

/**
 * What a dry run found: what the run holds, and what applying it would
 * do, by year. Nothing was written to find it.
 */
export type ImportReport = {
  /**
   * When it was worked out.
   */
  madeAt: number,
  /**
   * The grouper's version, which the stream matcher is part of. An
   * apply is refused when it has changed since the dry run.
   */
  grouperVersion: number,
  /**
   * The play rule's version. An apply is refused when it has changed
   * since the dry run.
   */
  playRuleVersion: number,
  /**
   * Streams in the run, repeats included.
   */
  streams: number,
  /**
   * Listens they report: each repeat counted once.
   */
  events: number,
  /**
   * Streams stored already whose record this archive spells otherwise.
   * The stored record is kept.
   */
  respelled: number,
  /**
   * Scrobbles offered to the streams: Last.fm's, less those set aside
   * and those that are this library's own listens come back.
   */
  scrobbles: number,
  /**
   * Scrobbles set aside, which no stream may take.
   */
  scrobblesExcluded: number,
  /**
   * Scrobbles that are this library's own listens come back.
   */
  scrobblesEchoes: number,
  /**
   * What each tier joins.
   */
  tiers: Array<TierJoins>,
  /**
   * By year.
   */
  years: Array<ImportYear>,
  /**
   * Streams played offline, and of those, the ones with the time
   * offline mode was used.
   */
  offline: number,
  /**
   * See `offline`.
   */
  offlineTimestamped: number,
  /**
   * Of those, the ones whose offline time reads as seconds near the
   * stream's end, and as milliseconds near it; the rest are neither.
   */
  offlineSeconds: number,
  /**
   * See `offline_seconds`.
   */
  offlineMilliseconds: number,
  /**
   * Scrobbles no stream took, stamped between the stream before and the
   * worked-out start of a stream of the same names that has no
   * scrobble: where a pause would put them.
   */
  paused: number,
  /**
   * What stands in the way of applying.
   */
  problems: Array<ImportProblem>,
  /**
   * A sample of the joins of tiers B and C, for judging them.
   */
  samples: Array<JoinSample>,
};

/**
 * A run of streams staged on the hub. It is removed a day after it was
 * begun, and when the hub starts.
 */
export type ImportRun = {
  /**
   * The run.
   */
  runId: string,
  /**
   * How many pieces it has.
   */
  pieces: number,
  /**
   * How many of them the hub holds.
   */
  received: number,
  /**
   * The streams in those pieces.
   */
  streams: number,
  /**
   * When the hub removes it.
   */
  expiresAt: number,
  /**
   * The last report, once a dry run or an apply has finished: an
   * apply works its report out again in the write that applies it, and
   * that one is what applying did.
   */
  report?: ImportReport,
  /**
   * The run as the library holds it, once it has been applied.
   */
  applied?: AppliedRun,
};

/**
 * The result of `imports.list`: every run the library holds, newest
 * first.
 */
export type ImportRuns = {
  /**
   * The runs.
   */
  runs: Array<AppliedRun>,
};

/**
 * When the account's history is imported. Only the library's hub imports:
 * when it starts, when a client such as the desktop app opens and the
 * last import ended more than an hour before, and six hours after the
 * last import ended. A sync by hand counts as an import.
 */
export type ImportSchedule = {
  /**
   * The last sync of the history to end, started by hand or on its own.
   */
  last?: LastImport,
  /**
   * Whether a sync is queued or running now.
   */
  running: boolean,
  /**
   * When the server next starts one on its own. Left out while one runs
   * and while none will start on its own.
   */
  next?: number,
  /**
   * From this time on, a client opening starts one. Left out as `next`
   * is.
   */
  onOpenAfter?: number,
  /**
   * Why none starts on its own, when none will: this server is not the
   * hub, has no API key, is not signed in, was refused its session, or
   * the listener has no zones.
   */
  off?: string,
};

/**
 * What a dry run found for one year, by each stream's worked-out start in
 * UTC. The joins and the plays after are by the tiers in force.
 */
export type ImportYear = {
  /**
   * The year.
   */
  year: number,
  /**
   * Listens in force once the run is applied, the run's and those in
   * force now: streams, each repeat counted once.
   */
  streams: number,
  /**
   * The run's own listens of the year that are stored already, whoever's
   * they stay: one of another listener's is not among `streams`.
   */
  alreadyStored: number,
  /**
   * Of those, the ones joined to a scrobble by tier A.
   */
  joinedStart: number,
  /**
   * By tier B.
   */
  joinedDuring: number,
  /**
   * By tier C.
   */
  joinedRenamed: number,
  /**
   * By a correction that joins them.
   */
  joinedPinned: number,
  /**
   * With no scrobble, and counted by the play rule.
   */
  aloneCounted: number,
  /**
   * With no scrobble, and not counted: skipped or partial.
   */
  aloneNotCounted: number,
  /**
   * With no scrobble, and no length for its track to judge it by.
   */
  aloneUnknown: number,
  /**
   * Scrobbles of the year that no stream took, of those offered.
   */
  scrobblesAlone: number,
  /**
   * Plays of the year now, by their start in UTC.
   */
  playsBefore: number,
  /**
   * Plays of the year once applied.
   */
  playsAfter: number,
  /**
   * Of the plays now, the ones that count.
   */
  countedBefore: number,
  /**
   * Of the plays once applied, the ones that count.
   */
  countedAfter: number,
  /**
   * Streams that start where no zone the listener was in covers, so
   * that their local date is unknown.
   */
  noZone: number,
};

/**
 * The params of `imports.get`.
 */
export type ImportsGetParams = {
  /**
   * The run.
   */
  runId: string,
};

/**
 * The result of `imports.dryRun`, `imports.apply` and `imports.undo`.
 */
export type ImportsJobStarted = {
  /**
   * The job that does it. A dry run's report, and an apply's, is the
   * run's, from `imports.get`, once the job has succeeded.
   */
  job: Job,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * The params of `imports.dryRun`, `imports.apply` and `imports.undo`.
 */
export type ImportsRunParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * The run.
   */
  runId: string,
};

/**
 * The params of `imports.stage`: one piece of a run of streams read from
 * an archive, which the hub keeps until the run is dry run.
 */
export type ImportsStageParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * The run, made by the client for its first piece and named by every
   * piece after.
   */
  runId: string,
  /**
   * Which piece this is, from 0.
   */
  piece: number,
  /**
   * How many pieces the run has.
   */
  pieces: number,
  /**
   * What read the archive, by name and version, such as
   * `ritornelctl 0.1.0`, at most [`MAX_CLIENT_TEXT`](crate::MAX_CLIENT_TEXT)
   * characters. The same in every piece.
   */
  reader: string,
  /**
   * Its streams, at most [`MAX_STREAMS_PER_PIECE`].
   */
  streams: Array<SpotifyStream>,
};

/**
 * The result of `imports.stage`.
 */
export type ImportsStaged = {
  /**
   * The run as the hub now holds it.
   */
  run: ImportRun,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * One index on a SQLite table.
 */
export type IndexSchema = {
  /**
   * The index's name.
   */
  name: string,
  /**
   * Whether the index enforces uniqueness.
   */
  unique: boolean,
  /**
   * Whether the index carries a `WHERE` filter.
   */
  partial: boolean,
  /**
   * Indexed column names in index order.
   */
  columns: Array<string>,
};

/**
 * The params of `inspect.conflicts`.
 */
export type InspectConflictsParams = {
  /**
   * Offset into each list (defaults to 0).
   */
  offset: number,
  /**
   * Page size (1..=[`MAX_INSPECT_ROWS`], defaults to 50).
   */
  limit?: number,
};

/**
 * Which SQLite database an inspection call addresses.
 */
export type InspectDb = "library" | "server";

/**
 * Which entity kind `inspect.entity` resolves provenance for.
 */
export type InspectEntityKind = "recording" | "appearance" | "release" | "source_item" | "audio_asset";

/**
 * The params of `inspect.entity`.
 */
export type InspectEntityParams = {
  /**
   * The kind of entity `id` names.
   */
  kind: InspectEntityKind,
  /**
   * The entity's public UUID.
   */
  id: string,
};

/**
 * Row sort order for `inspect.table`.
 */
export type InspectOrder = "asc" | "desc";

/**
 * The params of `inspect.play`.
 */
export type InspectPlayParams = {
  /**
   * Public ID of the `play_event` to inspect.
   */
  playId: string,
};

/**
 * The params of `inspect.runtime`.
 */
export type InspectRuntimeParams = {
  /**
   * Target satellite server ID when asking a hub to inspect a linked
   * satellite. Omitting it (or naming this server) inspects this server.
   */
  serverId?: string,
};

/**
 * The params of `inspect.table`: paged read of one allowlisted table.
 */
export type InspectTableParams = {
  /**
   * Which database holds the table.
   */
  db: InspectDb,
  /**
   * Exact allowlisted table or view name.
   */
  table: string,
  /**
   * Row offset (defaults to 0).
   */
  offset: number,
  /**
   * Page size (1..=[`MAX_INSPECT_ROWS`], defaults to 50).
   */
  limit?: number,
  /**
   * Row order by primary key / rowid.
   */
  order?: InspectOrder,
  /**
   * Optional column name to filter by exact equality (paired with `equals`).
   */
  column?: string,
  /**
   * Exact value to match when `column` is given (matches integers, text, or UUID hex/strings).
   */
  equals?: string,
};

/**
 * One insert-only binding row from `assignment`.
 */
export type InspectedAssignment = {
  /**
   * Internal assignment row ID.
   */
  id: number,
  /**
   * Bound recording's public ID.
   */
  recordingId: string,
  /**
   * Bound track appearance's public ID, when present.
   */
  appearanceId?: string,
  /**
   * `identity_decision.id` that created this assignment.
   */
  decisionId: number,
  /**
   * When this assignment took effect.
   */
  effectiveFromMs: number,
  /**
   * When a later assignment superseded this row, if superseded.
   */
  supersededAtMs?: number,
  /**
   * Whether this row is the active assignment.
   */
  current: boolean,
};

/**
 * Hashed audio stream properties from `audio_asset`.
 */
export type InspectedAudioAsset = {
  /**
   * Public UUID of the audio asset.
   */
  audioAssetId: string,
  /**
   * Hash scheme version.
   */
  hashScheme: number,
  /**
   * Lowercase BLAKE3 hex digest of the decoded/packet audio stream.
   */
  audioHash: string,
  /**
   * Lowercase FLAC STREAMINFO MD5 hex digest, when present.
   */
  flacMd5?: string,
  /**
   * Codec name (`flac`, `mp3`, `aac`, ...).
   */
  codec: string,
  /**
   * Sample rate in Hz.
   */
  sampleRateHz: number,
  /**
   * Channel layout description (`stereo`, `mono`, ...).
   */
  channelLayout: string,
  /**
   * Bits per sample, when lossless/known.
   */
  bitDepth?: number,
  /**
   * Bitrate in kbps, when known.
   */
  bitrateKbps?: number,
  /**
   * Whether the audio stream is lossless.
   */
  lossless: boolean,
  /**
   * Measured duration in milliseconds.
   */
  durationMs: number,
};

/**
 * One outbound delivery row from `history_delivery`.
 */
export type InspectedDelivery = {
  /**
   * Internal delivery row ID.
   */
  id: number,
  /**
   * Primary observation row ID.
   */
  observationId: number,
  /**
   * Destination endpoint display name.
   */
  endpointName: string,
  /**
   * Delivery state (`pending`, `sending`, `accepted`, `ignored`, `refused`, `unknown`, `withdrawn`).
   */
  state: string,
  /**
   * Unix timestamp in seconds sent to the service.
   */
  sentTimestampS: number,
  /**
   * Sent artist string.
   */
  artist: string,
  /**
   * Sent title string.
   */
  title: string,
  /**
   * Sent album string, if any.
   */
  album?: string,
  /**
   * Service-corrected artist string, when accepted.
   */
  acceptedArtist?: string,
  /**
   * Service-corrected title string, when accepted.
   */
  acceptedTitle?: string,
  /**
   * Service ignore reason code, when ignored.
   */
  ignoredCode?: number,
  /**
   * Service detail or refusal/withdrawal reason.
   */
  detail?: string,
  /**
   * Number of send attempts made.
   */
  attempts: number,
  /**
   * Next retry timestamp in milliseconds, when pending.
   */
  nextAttemptAtMs?: number,
  /**
   * Last update timestamp in milliseconds.
   */
  updatedAtMs: number,
};

/**
 * One extracted identifier claim from `identifier_claim`.
 */
export type InspectedIdentifierClaim = {
  /**
   * Claim scope (`recording`, `release`, `artist`, ...).
   */
  scope: string,
  /**
   * Identifier namespace (`mb_recording`, `isrc`, ...).
   */
  namespace: string,
  /**
   * Claimed identifier value.
   */
  value: string,
  /**
   * Metadata source kind (`file_tags`, `musicbrainz`, ...).
   */
  source: string,
};

/**
 * One immutable audit row from `identity_decision`.
 */
export type InspectedIdentityDecision = {
  /**
   * Internal decision row ID.
   */
  id: number,
  /**
   * Decision action (`bind`, `unbind`, `merge`, `unmerge`).
   */
  action: string,
  /**
   * Resolution method (`same_audio`, `identifier`, `tags_duration`, `new`, `user`, ...).
   */
  method: string,
  /**
   * Resolver version that made this decision.
   */
  resolverVersion: number,
  /**
   * Distance score in `0..=1`, when applicable.
   */
  score?: number,
  /**
   * Gap to runner-up candidate, when applicable.
   */
  runnerUpGap?: number,
  /**
   * Whether the decision was flagged for review.
   */
  needsReview: boolean,
  /**
   * Who made the decision (`resolver`, `person`, `agent`, `server`).
   */
  actorKind: string,
  /**
   * Public ID of the session it was made through, when made through one.
   */
  actorSessionId?: string,
  /**
   * Optional human/resolver rationale.
   */
  rationale?: string,
  /**
   * Unix timestamp in milliseconds when decided.
   */
  decidedAtMs: number,
  /**
   * Parsed structured evidence payload.
   */
  evidence: JsonValue,
};

/**
 * One exclusion preventing a source item from binding to a recording.
 */
export type InspectedIdentityExclusion = {
  /**
   * Internal exclusion row ID.
   */
  id: number,
  /**
   * Excluded recording's public ID.
   */
  recordingId: string,
  /**
   * Who recorded the exclusion (`person`, `agent`, `server`).
   */
  actorKind: string,
  /**
   * Public ID of the session it was recorded through, when recorded
   * through one.
   */
  actorSessionId?: string,
  /**
   * Optional reason text.
   */
  reason?: string,
  /**
   * Unix timestamp in milliseconds when created.
   */
  createdAtMs: number,
};

/**
 * One row from `history_ingest_conflict`.
 */
export type InspectedIngestConflict = {
  /**
   * Internal conflict row ID.
   */
  id: number,
  /**
   * Endpoint display name.
   */
  endpointName: string,
  /**
   * Endpoint kind.
   */
  endpointKind: string,
  /**
   * Conflicting source key (UUID string when 16 bytes, otherwise hex).
   */
  sourceKey: string,
  /**
   * Existing observation row ID that already claimed `(endpoint, source_key)`.
   */
  existingObservationId: number,
  /**
   * Received conflicting payload.
   */
  payload: JsonValue,
  /**
   * Unix timestamp in milliseconds when the conflict arrived.
   */
  receivedAtUtcMs: number,
  /**
   * Library revision that recorded this conflict.
   */
  rev: number,
};

/**
 * One extracted metadata claim from `metadata_claim`.
 */
export type InspectedMetadataClaim = {
  /**
   * Claim scope (`recording`, `release`, `artist`, ...).
   */
  scope: string,
  /**
   * Field name (`title`, `artist`, `album`, ...).
   */
  field: string,
  /**
   * Raw claimed value.
   */
  value: string,
  /**
   * Metadata source kind (`file_tags`, `inferred`, ...).
   */
  source: string,
};

/**
 * One raw `history_observation` attached to a derived `play_event`.
 */
export type InspectedObservation = {
  /**
   * Internal observation row ID.
   */
  id: number,
  /**
   * Reporting endpoint display name.
   */
  endpointName: string,
  /**
   * Reporting endpoint kind (`player`, `service`, `import`, ...).
   */
  endpointKind: string,
  /**
   * Observation kind (`listen`, `import`, `device_log`, `correction`).
   */
  kind: string,
  /**
   * Role in the play event (`primary` or `corroborating`).
   */
  role: string,
  /**
   * Join/dedupe reason (`chain`, `echo`, `repeat`, `start`, `during`, `renamed`, `pin`).
   */
  joinedBy?: string,
  /**
   * Source key (UUID string when 16 bytes, otherwise lowercase hex).
   */
  sourceKey: string,
  /**
   * Reporter wall clock timestamp in milliseconds.
   */
  capturedAtUtcMs: number,
  /**
   * Hub ingest timestamp in milliseconds.
   */
  receivedAtUtcMs: number,
  /**
   * Measured sender-minus-hub clock skew in milliseconds, when stamped.
   */
  clockSkewMs?: number,
  /**
   * Rendered/reported milliseconds played, when available.
   */
  msPlayed?: number,
  /**
   * End reason (`finished`, `next`, `crash`, ...), for listens.
   */
  endReason?: string,
  /**
   * Reported artist spelling, for imports.
   */
  artist?: string,
  /**
   * Reported title spelling, for imports.
   */
  title?: string,
  /**
   * Reported album spelling, for imports.
   */
  album?: string,
  /**
   * Verbatim JSON payload stored on the observation.
   */
  payload: JsonValue,
};

/**
 * One waiting row from `server.db`'s `outbox`.
 */
export type InspectedOutboxItem = {
  /**
   * Internal outbox row ID.
   */
  id: number,
  /**
   * Outbox item kind (for example `history.ingest`).
   */
  kind: string,
  /**
   * Deduplication key (UUID string when 16 bytes, otherwise hex).
   */
  dedupeKey: string,
  /**
   * Number of delivery attempts made so far.
   */
  attempts: number,
  /**
   * Next retry timestamp in milliseconds.
   */
  nextAttemptAtMs: number,
  /**
   * Last delivery error message, if any.
   */
  lastError?: string,
  /**
   * Unix timestamp in milliseconds when queued.
   */
  createdAtMs: number,
};

/**
 * One `observation_correction` targeting an observation of a play.
 */
export type InspectedPlayCorrection = {
  /**
   * Correction's `history_observation.id`.
   */
  observationId: number,
  /**
   * Correction verb (`exclude`, `set_listener`, `split`, `join`, `set_clock_offset`, `set_recording`, `revoke`).
   */
  verb: string,
  /**
   * Optional note attached to the correction.
   */
  note?: string,
  /**
   * Specific target observation ID, when targeted directly.
   */
  targetObservationId?: number,
  /**
   * Target recording public ID for `set_recording`, when set.
   */
  recordingId?: string,
  /**
   * Public ID of the session it was made through, when made through one.
   */
  actorSessionId?: string,
  /**
   * When the correction observation was recorded.
   */
  createdAtMs: number,
};

/**
 * Full provenance chain for one `source_item`.
 */
export type InspectedSourceItem = {
  /**
   * Public UUID of the source item.
   */
  sourceItemId: string,
  /**
   * Source instance name (for example the folder name or Last.fm account).
   */
  sourceName: string,
  /**
   * Source instance kind (`folder`, `lastfm`, ...).
   */
  sourceKind: string,
  /**
   * Item kind (`file`, `scrobble_subject`, ...).
   */
  itemKind: string,
  /**
   * Server holding the root, when backed by a library root.
   */
  serverId?: string,
  /**
   * Display name of the server holding the root.
   */
  serverName?: string,
  /**
   * Logical root name in `library_root`, when backed by a root.
   */
  rootName?: string,
  /**
   * Provider key (root-relative path for files, service key for external sources).
   */
  relPath: string,
  /**
   * Absolute filesystem path on this server. Only included when the session holds
   * `folders:manage` and the root is local to this server.
   */
  absPath?: string,
  /**
   * File size in bytes, for files.
   */
  sizeBytes?: number,
  /**
   * File modification timestamp in milliseconds, for files.
   */
  mtimeMs?: number,
  /**
   * When the file was first noticed missing, if missing.
   */
  missingSinceMs?: number,
  /**
   * When this source item was retired, if retired.
   */
  retiredAtMs?: number,
  /**
   * When this item was first scanned/seen.
   */
  firstSeenAtMs: number,
  /**
   * Current revision's hashed audio stream, if any.
   */
  audioAsset?: InspectedAudioAsset,
  /**
   * Revisions of this source item, newest first.
   */
  revisions: Array<InspectedSourceRevision>,
  /**
   * Identifier claims from the current revision.
   */
  identifierClaims: Array<InspectedIdentifierClaim>,
  /**
   * Metadata claims from the current revision.
   */
  metadataClaims: Array<InspectedMetadataClaim>,
  /**
   * Insert-only assignment history, newest first.
   */
  assignments: Array<InspectedAssignment>,
  /**
   * Identity decisions naming this source item, newest first.
   */
  decisions: Array<InspectedIdentityDecision>,
  /**
   * Identity exclusions on this source item.
   */
  exclusions: Array<InspectedIdentityExclusion>,
};

/**
 * One immutable snapshot in `source_item_revision`.
 */
export type InspectedSourceRevision = {
  /**
   * Monotonic revision number within the source item.
   */
  revisionNo: number,
  /**
   * Unix timestamp in milliseconds when the revision was observed.
   */
  observedAtMs: number,
  /**
   * Lowercase hex digest of `payload_hash`.
   */
  payloadHash: string,
  /**
   * Audio asset linked to this revision, if audio was decoded.
   */
  audioAssetId?: string,
};

/**
 * One item that the dry run does not find unchanged.
 */
export type ItemChange = {
  /**
   * What the run says of it.
   */
  outcome: ItemOutcome,
  /**
   * The file.
   */
  file: FileFacts,
  /**
   * What it is bound to now.
   */
  now?: Binding,
  /**
   * What the run would bind it to.
   */
  after?: Binding,
};

/**
 * What the dry run says of one item.
 */
export type ItemOutcome = "unchanged" | "would_change" | "pinned" | "blocked";

/**
 * One job: a durable resource, readable after clients disconnect and
 * after it ends.
 */
export type Job = {
  /**
   * The job's ID.
   */
  jobId: string,
  /**
   * What kind of work it is, such as `scan`.
   */
  kind: string,
  /**
   * What it works on.
   */
  target?: JobTarget,
  /**
   * Where it is in its life.
   */
  state: JobState,
  /**
   * Items done. For a scan, files read.
   */
  done: number,
  /**
   * Items in all. It is left out while that is not known.
   */
  total?: number,
  /**
   * Bytes read.
   */
  bytes: number,
  /**
   * Items that failed. For a scan, files that could not be read.
   */
  failed: number,
  /**
   * Items passed over. For a scan, files that had not changed.
   */
  skipped: number,
  /**
   * What it is doing now.
   */
  label?: string,
  /**
   * Why it failed.
   */
  error?: string,
  /**
   * When it was created, as Unix milliseconds.
   */
  createdAt: number,
  /**
   * When it first started.
   */
  startedAt?: number,
  /**
   * When it ended.
   */
  finishedAt?: number,
  /**
   * What a scan has found so far, and at its end what came out.
   */
  scan?: ScanSummary,
  /**
   * What a sync of an account's history has read so far, and at its end
   * what came out.
   */
  sync?: SyncSummary,
};

/**
 * The params of `jobs.cancel`.
 */
export type JobCancelParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * The job to stop.
   */
  jobId: string,
};

/**
 * The result of `jobs.cancel`: the receipt, and the job as it then is.
 * Cancel is a request: a running job stops after the step in flight.
 */
export type JobCancelled = {
  /**
   * The job.
   */
  job: Job,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * The result of `jobs.get`.
 */
export type JobDetail = {
  /**
   * What came of each appearance of an encode batch, in request order. Job history pins no file.
   */
  transcodes: Array<TranscodeItem>,
  /**
   * The job.
   */
  job: Job,
  /**
   * The first of its items that failed.
   */
  failedItems: Array<JobItem>,
};

/**
 * The params of `jobs.get`.
 */
export type JobGetParams = {
  /**
   * The job.
   */
  jobId: string,
};

/**
 * One item of a job that failed.
 */
export type JobItem = {
  /**
   * What the item was. For a scan, a path relative to the root.
   */
  item: string,
  /**
   * Why it failed.
   */
  detail: string,
};

/**
 * Receipt and durable job for an encode or prune request.
 */
export type JobStarted = {
  /**
   * The durable job to inspect with jobs.get.
   */
  job: Job,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * Where a job is in its life.
 */
export type JobState = "queued" | "running" | "cancelling" | "succeeded" | "failed" | "cancelled";

/**
 * What a job works on, and so what its events invalidate.
 */
export type JobTarget = { "type": "server",
  /**
   * The server ID.
   */
  id: string, } | { "type": "source",
  /**
   * The source's ID.
   */
  id: string, } | { "type": "account",
  /**
   * The account's ID.
   */
  id: string, } | { "type": "import_run",
  /**
   * The run's ID.
   */
  id: string,
};

/**
 * What an event on the `jobs` topic carries.
 */
export type JobsEvent = {
  /**
   * The job, whole, with its target. The client replaces its copy.
   */
  job: Job,
};

/**
 * The result of `jobs.list`.
 */
export type JobsList = {
  /**
   * The newest jobs, newest first.
   */
  jobs: Array<Job>,
};

/**
 * One join a dry run shows for judging a tier: both records' names and how
 * far apart they were.
 */
export type JoinSample = {
  /**
   * The tier that joined them.
   */
  tier: StreamTier,
  /**
   * Whether the scrobble is a second report.
   */
  second: boolean,
  /**
   * The stream's artist and title.
   */
  streamArtist: string,
  /**
   * See `stream_artist`.
   */
  streamTitle: string,
  /**
   * The scrobble's artist and title.
   */
  scrobbleArtist: string,
  /**
   * See `scrobble_artist`.
   */
  scrobbleTitle: string,
  /**
   * The scrobble's stamp less the stream's worked-out start.
   */
  fromStartMs: number,
  /**
   * How long the stream played.
   */
  msPlayed: number,
};

export type JsonValue = number | string | boolean | Array<JsonValue> | { [key in string]: JsonValue } | null;

/**
 * The params of `corrections.keepApart`: two albums never to be one.
 */
export type KeepApartParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * Two releases, by their IDs: the files on each now are never put on
   * one release, or in one release group, with the other's.
   */
  releases: Array<string>,
};

/**
 * The params of a command that takes nothing but its key.
 */
export type KeyParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
};

/**
 * How the last sync of a history ended.
 */
export type LastImport = {
  /**
   * When it ended.
   */
  ended: number,
  /**
   * `succeeded`, `failed` or `cancelled`.
   */
  state: JobState,
  /**
   * Why it failed.
   */
  failure?: string,
};

/**
 * The result of `lastfm.report`: how much of the imported history matched
 * the library.
 */
export type LastfmReport = {
  /**
   * The account.
   */
  account: string,
  /**
   * Scrobbles imported.
   */
  imported: number,
  /**
   * Plays they make, the echoes of plays scrobbled from here and the
   * scrobbles joined to a Spotify stream, whose plays the stream speaks
   * for, not counted.
   */
  plays: number,
  /**
   * Of those, the ones bound to a recording.
   */
  matchedPlays: number,
  /**
   * Scrobbles that are echoes of plays scrobbled from here.
   */
  echoes: number,
  /**
   * Scrobbles joined to a Spotify stream: reports of the same listen.
   */
  joinedToStreams: number,
  /**
   * Distinct tracks the history names.
   */
  tracks: number,
  /**
   * Of those, the ones bound.
   */
  matchedTracks: number,
  /**
   * Tracks the matcher was not sure of.
   */
  doubtfulTracks: number,
  /**
   * Their plays.
   */
  doubtfulPlays: number,
  /**
   * Tracks nothing in the library comes close to.
   */
  absentTracks: number,
  /**
   * Their plays.
   */
  absentPlays: number,
  /**
   * The doubtful tracks, most played first.
   */
  doubtful: Array<DoubtfulTrack>,
  /**
   * Tracks loved now.
   */
  loved: number,
  /**
   * Of those, the ones bound.
   */
  lovedMatched: number,
  /**
   * The first and the last play imported.
   */
  first?: number,
  /**
   * See `first`.
   */
  last?: number,
};

/**
 * The params of `lastfm.report`.
 */
export type LastfmReportParams = {
  /**
   * How many doubtful tracks to list, at most 1000. The default is 50.
   */
  limit?: number,
};

/**
 * The result of `lastfm.status`.
 */
export type LastfmStatus = {
  /**
   * Whether this server was built with Last.fm.
   */
  available: boolean,
  /**
   * Whether it has an API key and secret, from its environment or its
   * data directory. The values are never sent.
   */
  configured: boolean,
  /**
   * The account it is signed in to.
   */
  account?: string,
  /**
   * Last.fm refused the session: sign in again.
   */
  signInAgain: boolean,
  /**
   * Plays from this time on are scrobbled. Left out while scrobbling is
   * off.
   */
  scrobblingSince?: number,
  /**
   * Since when nothing is scrobbled until an import from Last.fm has
   * run, because the library was restored from a backup and Last.fm may
   * already have plays it holds waiting. The hub imports by itself; the
   * plays waiting go once it has. Left out when nothing waits for that.
   */
  waitingForImportSince?: number,
  /**
   * Scrobbles recorded, by state: `pending`, `sending`, `accepted`,
   * `ignored`, `refused` or `unknown`.
   */
  deliveries: Array<DeliveryCount>,
  /**
   * Plays imported from the account.
   */
  imported: number,
  /**
   * Whether the listener has a zone for any date, without which an
   * imported play has no local date. A sync is refused until they have.
   */
  zonesSet: boolean,
  /**
   * When the history was last imported, and when it next is.
   */
  import: ImportSchedule,
};

/**
 * The params of `lastfm.sync`.
 */
export type LastfmSyncParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * Read the whole history again rather than what is new. What is
   * stored already writes nothing.
   */
  full: boolean,
};

/**
 * The result of `lastfm.sync`.
 */
export type LastfmSyncStarted = {
  /**
   * The job that syncs. A sync that is running already is returned.
   */
  job: Job,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * How a disc's layout was found.
 */
export type LayoutMethod = "log" | "cue" | "renamed_cue" | "accuraterip" | "cddb";

/**
 * What kind of change a library write made, for a client deciding what to
 * read again.
 */
export type LibraryChange = "membership" | "metadata" | "stats" | "ratings";

/**
 * The params of `library.create`.
 */
export type LibraryCreateParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
};

/**
 * The result of `library.create`: the receipt, and the library that now
 * exists.
 */
export type LibraryCreated = {
  /**
   * The new library's ID.
   */
  libraryId: string,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * What an event on the `library` topic carries. Events that were not yet
 * sent are merged: the highest revision, and every kind of change either
 * had.
 */
export type LibraryEvent = {
  /**
   * The library revision after the change. A client that has read
   * something at this revision or a later one may keep it.
   */
  libraryRevision: number,
  /**
   * What kind of change it was, in order and each once.
   */
  changed: Array<LibraryChange>,
};

/**
 * One row from `library_revision`.
 */
export type LibraryRevisionEntry = {
  /**
   * Monotonic library revision number.
   */
  rev: number,
  /**
   * Client command ID, if the write came from an idempotent command.
   */
  commandId?: string,
  /**
   * Contract method or internal writer name (`scan.step`, `ratings.set`, ...).
   */
  method: string,
  /**
   * Handling session's public ID, when initiated by a session.
   */
  clientSessionId?: string,
  /**
   * Handling session's subject kind (`person`, `agent`, `server`).
   */
  clientKind?: string,
  /**
   * Unix timestamp in milliseconds when committed.
   */
  committedAtMs: number,
};

/**
 * The result of `library.revisions`.
 */
export type LibraryRevisionsPage = {
  /**
   * Current `library_meta.rev`.
   */
  currentRev: number,
  /**
   * Total rows in `library_revision`.
   */
  total: number,
  /**
   * Revision log entries, newest first (`rev DESC`).
   */
  revisions: Array<LibraryRevisionEntry>,
};

/**
 * The params of `library.revisions`.
 */
export type LibraryRevisionsParams = {
  /**
   * Offset from the newest revision (defaults to 0).
   */
  offset: number,
  /**
   * Page size (1..=[`MAX_INSPECT_ROWS`], defaults to 50).
   */
  limit?: number,
};

/**
 * The result of `library.settings`: the library's settings, each with
 * what gave it. They are kept with the library, on its hub, and a
 * satellite reads its hub's.
 */
export type LibrarySettings = {
  /**
   * Whether MusicBrainz may be asked about the library's discs: one album
   * or folder at a time, when `corrections.lookup` asks. Nothing is asked
   * by itself. Off by default, until a call turns it on.
   */
  lookups: Setting<boolean>,
};

/**
 * The result of `library.setSettings`: the receipt, and the settings as
 * this change left them, at the receipt's revision. Sent again, it is
 * answered as it was; `library.settings` says what they are now.
 */
export type LibrarySettingsSet = {
  /**
   * The settings as this change left them.
   */
  settings: LibrarySettings,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * The result of `library.stats`: what the library holds, and what the
 * scans made of it.
 */
export type LibraryStats = {
  /**
   * The library revision the counts were read at.
   */
  libraryRevision: number,
  /**
   * Files the library has, which are not retired.
   */
  files: number,
  /**
   * Their size in bytes.
   */
  fileBytes: number,
  /**
   * Of them, files the last scan of their root did not find.
   */
  filesMissing: number,
  /**
   * Of them, files that could not be read as audio.
   */
  filesUnreadable: number,
  /**
   * Why, most common first.
   */
  unreadableReasons: Array<Count>,
  /**
   * Files whose old path a different song took.
   */
  filesRetired: number,
  /**
   * Readable files by codec, most common first.
   */
  codecs: Array<Count>,
  /**
   * Files that carry any MusicBrainz ID in their tags.
   */
  filesWithMusicbrainzId: number,
  /**
   * Readable files with no binding yet.
   */
  unresolved: number,
  /**
   * Artists with something credited to them.
   */
  artists: number,
  /**
   * Release groups with a release in them.
   */
  releaseGroups: number,
  /**
   * Releases with a track on them.
   */
  releases: number,
  /**
   * Recordings with a file bound to them.
   */
  recordings: number,
  /**
   * Track appearances with a file bound to them.
   */
  appearances: number,
  /**
   * Of them, appearances on no release.
   */
  looseTracks: number,
  /**
   * Current bindings by how they were decided.
   */
  decisions: Array<Count>,
  /**
   * Current bindings marked for review.
   */
  needsReview: number,
  /**
   * Release groups whose kind is known.
   */
  groupsWithKind: number,
  /**
   * Those by kind.
   */
  kinds: Array<Count>,
  /**
   * Release groups that have a first year.
   */
  groupsWithFirstYear: number,
  /**
   * Of them, those whose year came from an original-date tag and not
   * from the earliest date among their releases.
   */
  groupsWithFirstYearFromTag: number,
  /**
   * Distinct pictures recorded.
   */
  pictures: number,
  /**
   * Releases that have a cover.
   */
  releasesWithCover: number,
};

/**
 * The library a server holds, as a status reports it.
 */
export type LibraryStatus = {
  /**
   * The library's ID: made when the library was created and never
   * changed.
   */
  libraryId: string,
  /**
   * The library revision: it counts the writes to the library, and a
   * client that holds what it read at this revision may keep it. On a
   * satellite it is 0: the library is its hub's, and a status answers
   * without waiting on the hub.
   */
  revision: number,
};

/**
 * The limits a client must stay within.
 */
export type Limits = {
  /**
   * The largest frame the server reads, in bytes. It closes a socket
   * that sends a larger one.
   */
  maxMessageBytes: number,
  /**
   * How many views a session may hold. Opening one more ends the one
   * used least recently, and a call on it fails with `view_expired`.
   * 0 from a server that has no lists.
   */
  maxViews: number,
  /**
   * The most rows one `list.window` sends.
   */
  maxWindowRows: number,
  /**
   * How long a view lasts unused, in milliseconds, before the server
   * ends it.
   */
  viewIdleMs: number,
};

/**
 * The result of `link.copies`: the masters of a track the hub holds, best
 * first, each fetched from `GET /v1/audio/{appearanceId}/{sourceItemId}/
 * {revision}`.
 */
export type LinkCopies = {
  /**
   * The copies, best first.
   */
  copies: Array<HubCopy>,
};

/**
 * The params of `link.copies`.
 */
export type LinkCopiesParams = {
  /**
   * The track appearance.
   */
  appearance: string,
};

/**
 * What the hub answers a satellite that joined.
 */
export type LinkGranted = {
  /**
   * The link session's token, which the satellite presents from now on.
   */
  token: string,
  /**
   * The library the hub holds.
   */
  libraryId: string,
  /**
   * The hub epoch.
   */
  epoch: number,
};

/**
 * A request on the player's authenticated connection to its hub.
 */
export type LinkHandoffParams = { "step": "take", movement: PlaybackMoveParams, } | { "step": "load", movement: PlaybackMoveParams, attempt: string, snapshot: HandoffSnapshot | null, } | { "step": "release", movement: PlaybackMoveParams,
};

/**
 * The result of `link.invite`.
 */
export type LinkInvite = {
  /**
   * The link to give the satellite: `link.manage` (`join`) takes it. It
   * holds a secret, and works once.
   */
  link: string,
  /**
   * When it stops working, as Unix milliseconds.
   */
  expiresAtMs: number,
};

/**
 * The params of `link.invite`.
 */
export type LinkInviteParams = {
  /**
   * Where the satellite may reach the hub, as `host:port`, in the order
   * to try: an address on a private network or a tailnet, or a name the
   * satellite resolves at each dial. Left empty, the hub offers its
   * multicast DNS name and the addresses it finds it has.
   */
  routes: Array<string>,
  /**
   * The named role to grant the joining satellite. Defaults to `player`
   * when neither `role` nor `permissions` is set.
   */
  role?: TokenRole,
  /**
   * Explicit permissions to grant the joining satellite. Every requested
   * permission must be held by the caller.
   */
  permissions?: Array<Permission>,
};

/**
 * The params of `link.listen`: one listen a satellite's player recorded,
 * as its outbox sends it, with the stamps of this send.
 */
export type LinkListenParams = {
  /**
   * The listen's ID, which is also its source key at the hub: sent
   * again, it is taken in once.
   */
  idempotencyKey: string,
  /**
   * The listen record, as the playing server staged it.
   */
  record: JsonValue,
  /**
   * The satellite's wall clock when it sent this.
   */
  sentAtMs: number,
  /**
   * Its monotonic clock then.
   */
  sentMonoMs: number,
  /**
   * The boot that clock counts from.
   */
  sentBoot: string,
};

/**
 * The result of `link.listen`.
 */
export type LinkListened = {
  /**
   * What became of it.
   */
  taken: ListenTaken,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * The params of `link.manage`.
 */
export type LinkManageParams = { "type": "join",
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * The link `link.invite` gave on the hub.
   */
  link: string, } | { "type": "unlink",
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * On a hub, the satellite to unlink. On a satellite, left out or its
   * hub's ID.
   */
  serverId?: string, } | { "type": "rotate",
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
};

/**
 * The result of `link.manage`: the receipt and this server's link status.
 */
export type LinkManaged = {
  /**
   * This server's link status after the command.
   */
  linkStatus: LinkStatus,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * What a satellite tells its hub every few seconds with `link.ping`.
 */
export type LinkPingParams = {
  /**
   * Whether the satellite's player is playing.
   */
  playing: boolean,
  /**
   * Current playback status, track title and output, from the presence connection alone.
   */
  player?: PlayerSummary,
  /**
   * Coarse output or audio glitch note on this satellite, when present.
   */
  audioProblem?: string,
};

/**
 * The result of `link.ping`.
 */
export type LinkPinged = {
  /**
   * Whether the hub keeps its machine from sleeping for its linked
   * servers now.
   */
  keptAwake: boolean,
};

/**
 * One live report on a player's presence connection. The hub identifies
 * the player from that connection.
 */
export type LinkPlayerEvent = { "topic": "playback" } & PlaybackEvent | { "topic": "progress" } & ProgressEvent | { "topic": "queue" } & QueueEvent | { "topic": "began",
  /**
   * The appearance being heard.
   */
  appearanceId: string,
  /**
   * Length of the track in milliseconds.
   */
  durationMs: number,
};

/**
 * The params of `link.renew`.
 */
export type LinkRenewParams = {
  /**
   * This attempt's ID, made by the satellite. The hub answers one once:
   * its token is not kept, so the same attempt again is refused.
   */
  attempt: string,
  /**
   * The signature, as 128 hex digits, of [`link_renew_proof`] with the
   * key the satellite proved when it joined.
   */
  proof: string,
};

/**
 * The result of `link.renew`.
 */
export type LinkRenewed = {
  /**
   * The new link session's token. The one the satellite holds works
   * until this one is used.
   */
  token: string,
};

/**
 * What a satellite sends to `POST /v1/link` to join: the invite's secret
 * and who it is.
 */
export type LinkRequest = {
  /**
   * The invite's secret, as hex.
   */
  secret: string,
  /**
   * The satellite's server ID.
   */
  serverId: string,
  /**
   * The satellite's name.
   */
  name: string,
  /**
   * The satellite's public key, as 64 hex digits.
   */
  publicKey: string,
  /**
   * The signature, as 128 hex digits, of [`link_request_proof`] for the
   * hub, this server, its contract range, and this secret: proof that
   * the satellite holds its key, which also binds what it asks to it.
   */
  proof: string,
  /**
   * The [contract version](crate::CONTRACT_VERSION) the satellite speaks.
   */
  contractVersion: number,
  /**
   * The minimum [contract version](crate::MIN_CONTRACT_VERSION) the
   * satellite accepts.
   */
  minContractVersion: number,
};

/**
 * Satellite uplink and master-pull telemetry (`inspect.runtime`).
 */
export type LinkRuntime = {
  /**
   * Most recently completed master pull from the hub, if any.
   */
  lastPull?: MasterPullSample,
  /**
   * Slowest master pull from the hub since boot (by duration, breaking ties
   * by bytes), if any.
   */
  worstPull?: MasterPullSample,
  /**
   * Number of times a master was served from the local audio cache without
   * pulling over the network.
   */
  cacheHits: number,
  /**
   * Number of times a master was missing from the local audio cache and had
   * to be pulled from the hub.
   */
  cacheMisses: number,
  /**
   * Number of cached master files currently in `cache/audio/`.
   */
  cachedEntries: number,
  /**
   * Total bytes of cached master files currently in `cache/audio/`.
   */
  cachedBytes: number,
  /**
   * Number of times this satellite reconnected to its hub after an outage.
   */
  reconnects: number,
  /**
   * Round-trip time of the most recent hub presence ping (`link.ping`) in
   * milliseconds, when measured.
   */
  lastRttMs?: number,
};

/**
 * The result of `link.status`.
 */
export type LinkStatus = {
  /**
   * This server's role.
   */
  role: ServerRole,
  /**
   * On a satellite, its hub. Left out on any other server.
   */
  hub?: HubStatus,
  /**
   * On a hub, the satellites linked to it, oldest first.
   */
  satellites: Array<SatelliteStatus>,
  /**
   * When this server keeps its machine from sleeping for its linked
   * servers.
   */
  awake: Awake,
  /**
   * Whether it does now.
   */
  keptAwake: boolean,
};

/**
 * The result of `link.tracks`: what a satellite's player reads of the
 * library.
 */
export type LinkTracks = {
  /**
   * Each appearance asked for, in order: `null` for one the library
   * does not have.
   */
  tracks: Array<TrackSummary | null>,
  /**
   * The release's tracks, when one was asked for and the library has
   * it.
   */
  release?: Array<TrackSummary>,
  /**
   * The library's first listener: whom a new player plays for.
   */
  listener?: string,
};

/**
 * The params of `link.tracks`.
 */
export type LinkTracksParams = {
  /**
   * Track appearances, each answered in its place.
   */
  appearances: Array<string>,
  /**
   * A release, whose tracks are answered after them, in disc and track
   * order.
   */
  release?: string,
};

/**
 * The result of `list.close`.
 */
export type ListClosed = {
  /**
   * Whether a view by that ID was open. Closing one that is not changes
   * nothing.
   */
  closed: boolean,
};

/**
 * What an event on the `list` topic carries: one view this session holds
 * may be out of date.
 */
export type ListEvent = {
  /**
   * The view.
   */
  view: string,
  /**
   * The library revision after the change.
   */
  libraryRevision: number,
  /**
   * `false`: only what rows say changed, and the client reads the
   * windows on screen again in place. `true`: which rows the view should
   * hold, or their order, may have changed, and the client opens a view
   * that replaces it.
   */
  reorder: boolean,
};

/**
 * What a list holds.
 */
export type ListKind = "artists" | "albums" | "songs";

/**
 * The params of `list.locate`: a view, and a row's ID or the start of its
 * name. Exactly one of the two is given.
 */
export type ListLocateParams = {
  /**
   * The view.
   */
  view: string,
  /**
   * The row's ID: an `artistId`, an album's `ref` ID or an
   * `appearanceId`.
   */
  id?: string,
  /**
   * The start of what the view is ordered by, as typed, for
   * type-to-find. It finds the first row whose sort text begins with it,
   * or else the first row after where it would be.
   */
  prefix?: string,
};

/**
 * The result of `list.locate`.
 */
export type ListLocated = {
  /**
   * The row's index, or `null` when the view does not hold it.
   */
  index: number | null,
};

/**
 * The params of `list.open`.
 */
export type ListOpenParams = {
  /**
   * What the list holds.
   */
  kind: ListKind,
  /**
   * Which rows, and in what order.
   */
  query: Query,
  /**
   * The rows to send with the answer, so that a screen can draw at once.
   * Left out, none are sent.
   */
  window?: Window,
  /**
   * The view this one replaces.
   */
  replaces?: Replaces,
};

/**
 * The result of `list.open`.
 */
export type ListOpened = {
  /**
   * The view's ID, for the calls that read it.
   */
  view: string,
  /**
   * How many rows the view has. It never changes: a scrollbar can be
   * exact.
   */
  total: number,
  /**
   * The library revision the view was resolved at.
   */
  libraryRevision: number,
  /**
   * The index of the first row in `rows`.
   */
  offset: number,
  /**
   * The rows of the window asked for, in order. Empty when none was.
   */
  rows: Array<Row>,
  /**
   * Where the anchor row of the view this replaces is in this one. It is
   * left out when nothing was replaced, no anchor was named, or the
   * anchor is not in this view.
   */
  anchorIndex?: number,
};

/**
 * The result of `list.sections`.
 */
export type ListSections = {
  /**
   * The sections, in the view's order. Letters for an order by name or
   * title, years for an order by year, stretches of time for an order
   * by when. Empty for an order that has none.
   */
  sections: Array<Section>,
};

/**
 * What a list of each kind supports, as the descriptor says.
 */
export type ListSupport = {
  /**
   * The kind.
   */
  kind: ListKind,
  /**
   * The orders it can be read in, the first being the one it takes
   * when none is named.
   */
  sorts: Array<SortKey>,
  /**
   * The predicates a filter on it may use.
   */
  predicates: Array<PredicateName>,
};

/**
 * The result of `list.window`.
 */
export type ListWindow = {
  /**
   * The view.
   */
  view: string,
  /**
   * The index of the first row in `rows`.
   */
  offset: number,
  /**
   * The rows, in order. Fewer than asked for at the end of the view.
   */
  rows: Array<Row>,
};

/**
 * The params of `list.window`.
 */
export type ListWindowParams = {
  /**
   * The view.
   */
  view: string,
  /**
   * The index of the first row.
   */
  offset: number,
  /**
   * How many rows, at most the descriptor's `maxWindowRows`.
   */
  limit: number,
};

/**
 * Which network a server listens on.
 */
export type ListenNetwork = "loopback" | "private";

/**
 * Where a server is set to listen.
 */
export type ListenOn = {
  /**
   * The network.
   */
  network: ListenNetwork,
  /**
   * The port it is set to take. 0 asks the system for one. The port it
   * took is in `server.json`, and differs where the system picked it.
   */
  port: number,
};

/**
 * What became of a listen a satellite sent.
 */
export type ListenTaken = "stored" | "duplicate" | "conflict";

/**
 * One structured JSONL log entry returned by `server.logs`.
 */
export type LogEntry = {
  /**
   * Entry timestamp as UTC ISO-8601 (`2026-11-15T22:33:02.123Z`).
   */
  ts: string,
  /**
   * Entry timestamp as Unix milliseconds.
   */
  tsMs: number,
  /**
   * Severity level.
   */
  level: LogLevel,
  /**
   * Server run boot ID, when present on the line.
   */
  bootId?: string,
  /**
   * Rust logging target, when present on the line.
   */
  target?: string,
  /**
   * Human-readable log message.
   */
  message: string,
  /**
   * Additional structured fields carried on the log line.
   */
  fields: { [key in string]: JsonValue },
};

/**
 * The least severe level the server logs.
 */
export type LogLevel = "error" | "warn" | "info" | "debug" | "trace";

/**
 * The result of `corrections.lookup`.
 */
export type LookupDone = {
  /**
   * Each disc, in the order asked.
   */
  discs: Array<DiscLookup>,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * What became of one disc a lookup was about.
 */
export type LookupOutcome = "replied" | "not_found" | "kept" | "failed";

/**
 * The params of `corrections.lookup`. It names one album: a release, or a
 * folder.
 */
export type LookupParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * A release, by its ID: the discs of the folders its files are in.
   */
  album?: string,
  /**
   * A folder, by its path under its root: its discs.
   */
  folder?: string,
  /**
   * The root the folder is in, by its name. Needed only when more than
   * one root has a folder of that path.
   */
  root?: string,
  /**
   * Ask again about a disc that has a reply already.
   */
  again: boolean,
};

/**
 * One completed master audio pull's size and transfer duration.
 */
export type MasterPullSample = {
  /**
   * Bytes transferred from the hub.
   */
  bytes: number,
  /**
   * Transfer duration in milliseconds.
   */
  durationMs: number,
};

/**
 * The params and the result of `playback.setMediaTarget`: the player the
 * machine's media keys control.
 */
export type MediaTarget = {
  /**
   * A player from `players.list`. Left out for the server's own. In a
   * result it is what the call came to: left out by a server that holds
   * no media session, whatever was asked.
   */
  player?: string,
};

/**
 * The result of `media.token`: what a page puts in the query string of a
 * media URL.
 */
export type MediaToken = {
  /**
   * The token. It reads media and nothing else, and works until the
   * session that asked for it ends.
   */
  token: string,
};

/**
 * One applied migration recorded in `schema_migration`.
 */
export type MigrationSummary = {
  /**
   * The migration's monotonic version number.
   */
  version: number,
  /**
   * The migration's filename stem.
   */
  name: string,
  /**
   * Lowercase SHA-256 hex digest of the applied migration SQL.
   */
  checksum: string,
  /**
   * Unix timestamp in milliseconds when the migration was applied.
   */
  appliedAtMs: number,
};

/**
 * LAME quality preset or constant bitrate in kbps.
 */
export type Mp3 = "v0" | "v2" | { "cbr": number };

/**
 * The candidate an item was nearest to.
 */
export type Nearest = {
  /**
   * The file whose claims it was compared with.
   */
  file: FileFacts,
  /**
   * The distance, from 0 to 1.
   */
  distance: number,
  /**
   * What made the distance up, when the resolver can say.
   */
  penalties?: Penalties,
  /**
   * The recording it nearly matched, after redirects, where one exists:
   * for a review, the one the decision names, or else the one that file
   * is bound to now.
   */
  recordingId?: string,
};

/**
 * A track a doubtful scrobble nearly matched.
 */
export type NearlyMatched = {
  /**
   * Its title.
   */
  title?: string,
  /**
   * Its artist credit.
   */
  artist?: string,
};

/**
 * The params of a method that takes none: an empty object, which may also
 * be left out of the frame.
 */
export type NoParams = Record<symbol, never>;

/**
 * The result of `history.onThisDay`: the plays that count on that day of
 * any year, newest first.
 */
export type OnThisDay = {
  /**
   * The day, as `MM-DD`.
   */
  day: string,
  /**
   * The plays.
   */
  plays: Array<Play>,
};

/**
 * The params of `history.onThisDay`.
 */
export type OnThisDayParams = {
  /**
   * The day, as `MM-DD`. The default is today, where the server is.
   */
  day?: string,
};

/**
 * Outbox row counts by delivery readiness.
 */
export type OutboxDepths = {
  /**
   * Non-quarantined outbox rows awaiting delivery (both ready and backed off).
   */
  pending: number,
  /**
   * Non-quarantined outbox rows currently due (`next_attempt_at_ms <= now`).
   */
  ready: number,
  /**
   * Permanently rejected outbox rows quarantined until retried or discarded.
   */
  quarantined: number,
};

/**
 * The output the player renders through.
 */
export type OutputInfo = {
  /**
   * Its name: the device's, or `null` for the output that makes no
   * sound.
   */
  name: string,
  /**
   * How it runs.
   */
  mode: OutputMode,
  /**
   * Its rate.
   */
  sampleRateHz: number,
  /**
   * Its channels.
   */
  channels: number,
  /**
   * What is wrong with it, while something is: it went away, or cannot
   * be opened. The player waits, paused where it was, blaming no track,
   * and Play tries the output again.
   */
  problem?: OutputProblem,
};

/**
 * How an output runs. See "Audio pipeline" in docs/internals/playback.md.
 */
export type OutputMode = "shared" | "direct";

/**
 * What is wrong with the output.
 */
export type OutputProblem = {
  /**
   * When it first failed, as Unix milliseconds.
   */
  since: number,
  /**
   * What it said the last time. Display text only.
   */
  detail: string,
  /**
   * Why, where it is one of these.
   */
  reason?: OutputProblemReason,
  /**
   * What took the device over, as the device names it. Display text
   * only.
   */
  source?: string,
};

/**
 * Why an output cannot be played through.
 */
export type OutputProblemReason = "lost" | "taken_over" | "unreachable";

/**
 * What made a tags-and-duration distance, each from 0 to 1.
 */
export type Penalties = {
  /**
   * The titles differ in a bracketed note.
   */
  title: number,
  /**
   * How far apart the artists are.
   */
  artist: number,
  /**
   * How far apart the lengths are, beyond the free band.
   */
  duration: number,
  /**
   * Whether the albums differ: 1, or 0.5 when one has none.
   */
  album: number,
  /**
   * Whether a shared ISRC or AcoustID halved the distance.
   */
  sharedIdentifier: boolean,
};

/**
 * One capability a session token may hold.
 */
export type Permission = "library:read" | "library:write" | "playback:control" | "status:read" | "folders:manage" | "server:manage" | "services:connect" | "access:manage";

/**
 * A run of words in a sentence, set apart where it is `strong`: the facts
 * a sentence turns on, a month or a count, are.
 */
export type Phrase = {
  /**
   * The words.
   */
  text: string,
  /**
   * Whether they are set apart.
   */
  strong: boolean,
};

/**
 * One picture folder the library takes artists' portraits from.
 */
export type PictureFolder = {
  /**
   * Its name, as a root's.
   */
  name: string,
  /**
   * Where it is on the server that answered. It is left out when that
   * server has no path for it, as for a source's root.
   */
  path?: string,
  /**
   * The portraits the library holds from it now.
   */
  portraits: number,
};

/**
 * The result of `artists.pictureFolders`: the picture folders, and the
 * last import of one.
 */
export type PictureFolders = {
  /**
   * Every picture folder, in the order they were first imported.
   */
  folders: Array<PictureFolder>,
  /**
   * When the last import that wrote something was committed, asked for
   * or started on its own, as Unix milliseconds. Left out before any.
   */
  lastImportAt?: number,
  /**
   * What that import answered, while the library keeps its receipt. One
   * started on its own has none.
   */
  lastImport?: PicturesImported,
};

/**
 * The result of `artists.importPictures`: the receipt, and what the
 * import found among the artists with a record.
 */
export type PicturesImported = {
  /**
   * The artists with a record.
   */
  artists: number,
  /**
   * Those whose portrait was found by their MusicBrainz ID.
   */
  byMbid: number,
  /**
   * Those with no ID whose portrait was found by their name.
   */
  byName: number,
  /**
   * Those the folder has no portrait for.
   */
  without: number,
  /**
   * Portraits the folder chose that could not be read.
   */
  unreadable: number,
  /**
   * Portraits from this folder the library had, and the folder no
   * longer chooses.
   */
  dropped: number,
  /**
   * Artists with no ID whose names the folder makes the same as
   * another's, whose portrait's manifest names neither. They are
   * counted in `without` too.
   */
  ambiguous: number,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * The operating system of the device that made the sound, and only
 * that: a web player or a cast is how it played, never a system.
 */
export type Platform = "ios" | "android" | "mac" | "windows" | "linux" | "other";

/**
 * One play.
 */
export type Play = {
  /**
   * The play. Its ID is computed, and a client that meets one it does
   * not know reads again.
   */
  playId: string,
  /**
   * When it was: when it began for a listen, or worked out from its end
   * for a stream or a player's log. Left out for a play with no date.
   */
  at?: number,
  /**
   * Its local date, as `YYYY-MM-DD`, in `zone`.
   */
  localDate?: string,
  /**
   * Its local hour.
   */
  localHour?: number,
  /**
   * The zone its local date is in.
   */
  zone?: string,
  /**
   * That zone's offset from UTC then, in minutes.
   */
  utcOffsetMinutes?: number,
  /**
   * Which clock its time rests on: `hub_age` or `server_wall` for a
   * listen, `source_utc` for a play another service reported, `device_wall`
   * or `device_offset` for a player's log, or `none` for an undated play.
   */
  clockBasis: string,
  /**
   * What it was of.
   */
  track: PlayedTrack,
  /**
   * Audio rendered, over every listen of it. Left out where played time is
   * not known, such as a scrobble or a player's log.
   */
  msPlayed?: number,
  /**
   * The track's length.
   */
  durationMs?: number,
  /**
   * What became of it.
   */
  outcome: PlayOutcome,
  /**
   * Whether it counts, by the play rule.
   */
  counts: boolean,
  /**
   * Whether it is excluded.
   */
  excluded: boolean,
  /**
   * The listens behind it, the first first.
   */
  listens: Array<PlayedListen>,
};

/**
 * Why tracks were queued, which every listen of them records.
 */
export type PlayContext = {
  /**
   * The kind.
   */
  kind: ContextKind,
  /**
   * What it refers to: the release, the artist, the playlist, the stored
   * definition or the agent's session.
   */
  ref?: string,
};

/**
 * Where a page of `history.recent` ended: its last play's instant and
 * ID. The next page is asked for with it, and begins with the play after
 * that one, even one of the same instant.
 */
export type PlayCursor = {
  /**
   * The play's instant. Left out for a play with no date.
   */
  at?: number,
  /**
   * The play's ID.
   */
  playId: string,
};

/**
 * What became of a play.
 */
export type PlayOutcome = "listened" | "skipped" | "partial" | "unknown";

/**
 * The result of `inspect.play`.
 */
export type PlayProvenance = {
  /**
   * Public ID of the derived `play_event`.
   */
  playId: string,
  /**
   * Listener public ID.
   */
  listenerId: string,
  /**
   * Listener display name.
   */
  listenerName: string,
  /**
   * Bound canonical recording public ID, if bound.
   */
  recordingId?: string,
  /**
   * Bound track appearance public ID, if any.
   */
  appearanceId?: string,
  /**
   * Source item public ID, if any.
   */
  sourceItemId?: string,
  /**
   * Display title of the bound recording, if bound.
   */
  title?: string,
  /**
   * Display artist of the bound recording, if bound.
   */
  artist?: string,
  /**
   * Derived start instant in Unix milliseconds, if dated.
   */
  eventAtUtcMs?: number,
  /**
   * Time anchor (`start`, `end`, `none`).
   */
  timeAnchor: string,
  /**
   * Clock basis (`hub_age`, `server_wall`, `device_wall`, `device_offset`, `source_utc`, `none`).
   */
  clockBasis: string,
  /**
   * Resolved IANA time zone name, if known.
   */
  zoneName?: string,
  /**
   * Zone basis (`captured`, `assumed`, `offset_only`, `none`).
   */
  zoneBasis: string,
  /**
   * Calendar basis (`zone`, `device_wall`, `offset`, `none`).
   */
  calendarBasis: string,
  /**
   * Evidence class (`observed`, `manual`).
   */
  evidenceClass: string,
  /**
   * Played duration in milliseconds, if known.
   */
  msPlayed?: number,
  /**
   * Track duration in milliseconds, if known.
   */
  trackDurationMs?: number,
  /**
   * Derived outcome (`listened`, `skipped`, `partial`, `unknown`).
   */
  outcome: string,
  /**
   * Whether this play counts toward play totals.
   */
  counts: boolean,
  /**
   * How `counts` was decided (`play_rule`, `source_verdict`, `device_position`).
   */
  countBasis: string,
  /**
   * Play-rule version used to derive this row.
   */
  playRuleVersion: number,
  /**
   * Grouper version used to derive this row.
   */
  grouperVersion: number,
  /**
   * Whether an active `exclude` correction hides this play.
   */
  excluded: boolean,
  /**
   * Raw observations that produced or corroborated this play.
   */
  observations: Array<InspectedObservation>,
  /**
   * Outbound scrobble delivery rows for these observations.
   */
  deliveries: Array<InspectedDelivery>,
  /**
   * Corrections targeting any of this play's observations.
   */
  corrections: Array<InspectedPlayCorrection>,
};

/**
 * What `playback.play` plays.
 */
export type PlaySource = { "type": "tracks",
  /**
   * The appearances.
   */
  ids: Array<string>, } | { "type": "release",
  /**
   * The release.
   */
  id: string, } | { "type": "view",
  /**
   * The view.
   */
  view: string,
};

/**
 * What a playback command returns: the receipt, and where the command put
 * the player. The whole state is read with `playback.get` or sent on the
 * `playback` topic.
 */
export type PlaybackChanged = {
  /**
   * The queue's revision after the command.
   */
  queueRevision: number,
  /**
   * The entry the command put the player on. One that cannot be played
   * is moved past at once, so the player may already be on a later
   * entry: `playback.get` and the `playback` topic say where it is.
   */
  entryId?: string,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * The params of `playback.pause`, `playback.resume` and `playback.stop`.
 */
export type PlaybackCommandParams = {
  /**
   * Target from `players.list`. Omit to use this server's own player.
   */
  player?: string,
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
};

/**
 * What an event on the `playback` topic carries: the state, whole.
 */
export type PlaybackEvent = {
  /**
   * The selected player. Omitted for this server's own player.
   */
  player?: string,
  /**
   * The state.
   */
  state: PlaybackState,
};

/**
 * The params of `playback.get`.
 */
export type PlaybackGetParams = {
  /**
   * Target from `players.list`. Omit to use this server's own player.
   */
  player?: string,
};

/**
 * The params of `playback.jump`.
 */
export type PlaybackJumpParams = {
  /**
   * Target from `players.list`. Omit to use this server's own player.
   */
  player?: string,
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * The entry to play now, from its beginning.
   */
  entryId: string,
};

/**
 * A move of one current queue entry between two places from `players.list`.
 */
export type PlaybackMoveParams = {
  /**
   * Retry this move using the same key.
   */
  idempotencyKey: string,
  /**
   * Player currently holding the queue.
   */
  from: string,
  /**
   * Player that should receive the queue.
   */
  to: string,
  /**
   * Stable ID of the current entry.
   */
  entryId: string,
};

/**
 * The params of `playback.play`.
 */
export type PlaybackPlayParams = {
  /**
   * Target from `players.list`. Omit to use this server's own player.
   */
  player?: string,
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * What to play. It replaces the queue.
   */
  source: PlaySource,
  /**
   * The track to start at, from 0. The default is the first, or with
   * shuffle on, any.
   */
  start?: number,
  /**
   * Why it is played. With none, a release is played as an album and
   * tracks by hand.
   */
  context?: PlayContext,
  /**
   * Shuffle on or off from now: on plays the start first and the rest
   * in a new random order. Left out, the player's setting stays.
   */
  shuffle?: boolean,
};

/**
 * The params of `playback.seek`.
 */
export type PlaybackSeekParams = {
  /**
   * Target from `players.list`. Omit to use this server's own player.
   */
  player?: string,
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * The entry to seek in. If the player has left it, nothing changes.
   */
  entryId: string,
  /**
   * Where to.
   */
  positionMs: number,
};

/**
 * The params of `playback.set`: the player's settings, as absolute values.
 * One left out stays as it is.
 */
export type PlaybackSetParams = {
  /**
   * Target from `players.list`. Omit to use this server's own player.
   */
  player?: string,
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * The player's own gain, 0 to 1. It is not the system's volume.
   */
  volume?: number,
  /**
   * Whether it is muted. The volume is kept while it is.
   */
  muted?: boolean,
  /**
   * Shuffle. On writes a new random order with the current entry first;
   * off goes back to queue order at the current entry.
   */
  shuffle?: boolean,
  /**
   * Repeat.
   */
  repeat?: Repeat,
};

/**
 * The params of `playback.skip`.
 */
export type PlaybackSkipParams = {
  /**
   * Target from `players.list`. Omit to use this server's own player.
   */
  player?: string,
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * The entry to skip from. If the player has left it, nothing changes,
   * so a skip sent again cannot skip twice.
   */
  fromEntryId: string,
  /**
   * Which way.
   */
  direction: SkipDirection,
};

/**
 * The player's state, whole: the result of `playback.get` and what a
 * `playback` event carries.
 */
export type PlaybackState = {
  /**
   * Counts the changes to this state. A client keeps the copy with the
   * highest.
   */
  revision: number,
  /**
   * What the player is doing.
   */
  status: PlaybackStatus,
  /**
   * The entry it is on.
   */
  entryId?: string,
  /**
   * That entry's place in the queue, from 0.
   */
  index?: number,
  /**
   * What that entry's track shows.
   */
  track?: TrackSummary,
  /**
   * The copy open for it, while one is.
   */
  copy?: CopyInUse,
  /**
   * Where in the track.
   */
  positionMs: number,
  /**
   * How long the track is, when that is known.
   */
  durationMs?: number,
  /**
   * The player's own gain, 0 to 1.
   */
  volume: number,
  /**
   * Whether it is muted.
   */
  muted: boolean,
  /**
   * Whether the queue plays in its stored shuffled order.
   */
  shuffle: boolean,
  /**
   * Repeat.
   */
  repeat: Repeat,
  /**
   * The output.
   */
  output: OutputInfo,
  /**
   * The queue's revision.
   */
  queueRevision: number,
  /**
   * How many entries the queue has.
   */
  queueLength: number,
};

/**
 * What the player is doing.
 */
export type PlaybackStatus = "stopped" | "playing" | "paused" | "buffering";

/**
 * One listen behind a play.
 */
export type PlayedListen = {
  /**
   * The listen.
   */
  listenId: string,
  /**
   * When it began, by the playing server's clock.
   */
  startedAt: number,
  /**
   * When it ended, by the same clock.
   */
  endedAt: number,
  /**
   * Why it began: `user_pick`, `auto_advance`, `repeat` or `resume`.
   */
  startReason: string,
  /**
   * Why it ended: `finished`, `next`, `previous`, `jump`, `replaced`,
   * `removed`, `stopped`, `error`, `output_lost`, `shutdown` or `crash`.
   */
  endReason: string,
  /**
   * Where in the track it began.
   */
  startPositionMs: number,
  /**
   * Where it ended.
   */
  endPositionMs: number,
  /**
   * Audio actually rendered.
   */
  msPlayed: number,
  /**
   * The listen it continues after a restart.
   */
  continues?: string,
  /**
   * The zone the playing server was in at its start.
   */
  zone?: string,
};

/**
 * What a play was of: its track as the library shows it. For a play whose
 * file is bound to no track yet, the fields are those of the track that
 * was queued, and the IDs are left out.
 */
export type PlayedTrack = {
  /**
   * The appearance the play is bound to. Left out while the file that
   * was heard is bound to no track.
   */
  appearanceId?: string,
  /**
   * The recording the play is bound to.
   */
  recordingId?: string,
  /**
   * The title.
   */
  title?: string,
  /**
   * The artist credit.
   */
  artist?: string,
  /**
   * The album.
   */
  album?: string,
};

/**
 * How the device that made the sound played it.
 */
export type PlayedVia = "app" | "web" | "cast" | "connect" | "airplay" | "upnp" | "other";

/**
 * One place the library can play.
 */
export type PlayerInfo = {
  /**
   * Stable ID for this place. Clients use the ID returned by the list.
   */
  playerId: string,
  /**
   * Name of the place as shown to the listener.
   */
  name: string,
  /**
   * What drives it.
   */
  kind: PlayerKind,
  /**
   * The server driving this output.
   */
  serverId: string,
  /**
   * Whether this is the player on the server the client called.
   */
  isLocal: boolean,
  /**
   * Whether the player can be reached.
   */
  reachable: boolean,
  /**
   * When this reachability was established, in Unix milliseconds.
   */
  sinceMs: number,
  /**
   * Current status, while reachable.
   */
  status?: PlaybackStatus,
  /**
   * Current title, when known.
   */
  title?: string,
  /**
   * Open output, when known.
   */
  output?: OutputInfo,
  /**
   * Whether its volume cannot be set. Left out when it can.
   */
  fixedVolume?: boolean,
  /**
   * What the device plays that Ritornel did not send it, as the device
   * names it. Display text only.
   */
  externalSource?: string,
};

/**
 * What drives a player. It does not depend on which server is asked.
 */
export type PlayerKind = "server" | "external";

/**
 * The fields shown for a reachable player.
 */
export type PlayerSummary = {
  /**
   * What the player is doing.
   */
  status: PlaybackStatus,
  /**
   * The current track while playing, paused or buffering.
   */
  title?: string,
  /**
   * The output once opened.
   */
  output?: OutputInfo,
};

/**
 * The result of `players.list`.
 */
export type PlayersList = {
  /**
   * The places this library can play.
   */
  players: Array<PlayerInfo>,
};

/**
 * The policy one dry run decides by: a named policy, and values to put in
 * place of its own. A value left out is the named policy's.
 */
export type PolicyOverrides = {
  /**
   * The named policy, 1, 2 or 3. Left out, it is the one scans resolve by.
   */
  version?: number,
  /**
   * A tags-and-duration match binds at this distance or less: 0 to 1.
   */
  bindMax?: number,
  /**
   * And only if the runner-up is at least this much further: 0 to 1.
   */
  minGap?: number,
  /**
   * A new recording is marked for review if a candidate scored under
   * this: 0 to 1.
   */
  reviewBelow?: number,
  /**
   * A difference in duration costs nothing up to this, in milliseconds:
   * at most a minute.
   */
  durationGraceMs?: number,
  /**
   * Whether candidate text has its accents taken off before it is
   * compared.
   */
  foldAccents?: boolean,
  /**
   * Whether sibling folders of one album whose track numbers collide,
   * which share no title and no year, and whose names each give a disc,
   * are discs of one release.
   */
  discsFromFolders?: boolean,
  /**
   * Whether a trailing "Disc 2" or "CD 2" in an album title is the
   * disc number.
   */
  discFromAlbumTitle?: boolean,
  /**
   * Whether a match on tags and length alone may bind a file to a
   * recording on another album.
   */
  tagsBindAcrossAlbums?: boolean,
  /**
   * When they may not, the largest difference in length, in
   * milliseconds, at which they still may: at most a minute, and 0 for
   * none.
   */
  acrossAlbumsWithinMs?: number,
  /**
   * Whether two different tracks of one release are never one recording
   * by tags.
   */
  tracksOfOneReleaseDiffer?: boolean,
  /**
   * Which list of version markers: 1 or 2.
   */
  markerList?: number,
};

/**
 * The policy a dry run decided by: a named policy with any values put in
 * its place.
 */
export type PolicyValues = {
  /**
   * The named policy the values are, or are a variant of: the resolver
   * version its decisions record.
   */
  resolverVersion: number,
  /**
   * Whether every value is that policy's own.
   */
  exact: boolean,
  /**
   * The bind distance.
   */
  bindMax: number,
  /**
   * The gap to the runner-up.
   */
  minGap: number,
  /**
   * The review threshold.
   */
  reviewBelow: number,
  /**
   * The free duration band, in milliseconds.
   */
  durationGraceMs: number,
  /**
   * Whether candidate text is accent-folded.
   */
  foldAccents: boolean,
  /**
   * Whether sibling folders can be discs of one release.
   */
  discsFromFolders: boolean,
  /**
   * Whether a disc marker in an album title is the disc number.
   */
  discFromAlbumTitle: boolean,
  /**
   * Whether a match on tags alone may bind across albums.
   */
  tagsBindAcrossAlbums: boolean,
  /**
   * When it may not, the difference in length within which it still
   * may, in milliseconds. 0 is none.
   */
  acrossAlbumsWithinMs: number,
  /**
   * Whether two different tracks of one release are never one
   * recording by tags.
   */
  tracksOfOneReleaseDiffer: boolean,
  /**
   * The list of version markers: 1, or 2 with every spelling of "a
   * cappella" and part numbers.
   */
  markerList: number,
};

/**
 * A condition on a row.
 */
export type Predicate = { "is": "by_artist",
  /**
   * The artist.
   */
  artistId: string, } | { "is": "with_artist",
  /**
   * The artist.
   */
  artistId: string, } | { "is": "no_record" } | { "is": "rated_at_least",
  /**
   * The rating, from 1 to 100.
   */
  rating: number, } | { "is": "added_within",
  /**
   * How many days, at least 1.
   */
  days: number, } | { "is": "played_within",
  /**
   * How many days, at least 1.
   */
  days: number, } | { "is": "of_kind",
  /**
   * The kind.
   */
  kind: RecordType, } | { "is": "artists",
  /**
   * The artists, at most 1000.
   */
  artistIds: Array<string>, } | { "is": "albums",
  /**
   * The records, at most 1000: release groups or releases.
   */
  albums: Array<AlbumRef>, } | { "is": "tracks",
  /**
   * The track appearances, at most 1000.
   */
  appearanceIds: Array<string>, } | { "is": "all",
  /**
   * The conditions.
   */
  of: Array<Predicate>,
};

/**
 * The name of a predicate, as the descriptor lists what a list supports.
 */
export type PredicateName = "by_artist" | "with_artist" | "no_record" | "rated_at_least" | "added_within" | "played_within" | "of_kind" | "artists" | "albums" | "tracks" | "all";

/**
 * What a satellite announces on its own connection.
 */
export type PresenceHello = {
  /**
   * Whether this satellite drives an output.
   */
  hasPlayer: boolean,
  /**
   * Whether it tells Last.fm what is playing itself.
   */
  sendsNowPlaying: boolean,
  /**
   * Initial state when this satellite has a player.
   */
  player?: PlayerSummary,
  /**
   * Coarse output or audio glitch note on this satellite, when present.
   */
  audioProblem?: string,
};

/**
 * The params of `corrections.preview`.
 */
export type PreviewParams = {
  /**
   * The proposals, each once with its candidate, previewed together as
   * one. Choices whose values disagree for one field of one file are
   * refused.
   */
  choices: Array<Choice>,
  /**
   * Or answers, to preview their undo: what it would give back, and
   * which answers resting on them it would undo too. Not with
   * `choices`.
   */
  undo: Array<string>,
};

/**
 * The result of `corrections.preview`: the albums the files are on now,
 * with everything else on them, and the albums they would be on. Nothing
 * is written.
 */
export type PreviewShown = {
  /**
   * The library revision it read.
   */
  libraryRevision: number,
  /**
   * The albums now.
   */
  now: Array<AlbumShape>,
  /**
   * The albums after.
   */
  after: Array<AlbumShape>,
  /**
   * For an undo: every answer it would undo, those asked for and those
   * resting on them, oldest first. Empty for choices.
   */
  undoes: Array<string>,
  /**
   * How many songs would be joined into another: copies of one song,
   * such as two editions' of it, that are two songs now and would be one.
   */
  songsJoined: number,
  /**
   * How many songs would be parted from one they are now: copies that
   * are one song now and would be two.
   */
  songsParted: number,
  /**
   * The values the choices would put on the files.
   */
  values: Array<FileValue>,
};

/**
 * An effective profile as reported by the server.
 */
export type Profile = {
  /**
   * Output codec and encoder options.
   */
  target: Target,
  /**
   * Sample processing for this profile.
   */
  dsp: Dsp,
};

/**
 * What an event on the `progress` topic carries: where the playing entry
 * is, about once a second and at once on a change. The client carries
 * the position on from when the event arrived.
 */
export type ProgressEvent = {
  /**
   * The selected player. Omitted for this server's own player.
   */
  player?: string,
  /**
   * The entry.
   */
  entryId: string,
  /**
   * Where in it.
   */
  positionMs: number,
  /**
   * Whether it is playing.
   */
  playing: boolean,
};

/**
 * One proposal: that a disc of the library is one album, or that discs
 * of one album are one release of it.
 */
export type Proposal = {
  /**
   * Its ID. Worked out again, the same proposal keeps it.
   */
  proposalId: string,
  /**
   * Its kind: `album` or `edition`.
   */
  kind: string,
  /**
   * The proposal its group is named by. Proposals about the same album
   * share it, and are shown and answered together.
   */
  groupId: string,
  /**
   * The root its folder is in, by its name.
   */
  root: string,
  /**
   * The folder, by its path under its root.
   */
  folder: string,
  /**
   * How many files it is about.
   */
  fileCount: number,
  /**
   * Its candidates, the likeliest first.
   */
  candidates: Array<ProposalCandidate>,
  /**
   * A digest of all of it, which a yes names.
   */
  fingerprint: string,
  /**
   * The files, by their paths. Only from `corrections.get`.
   */
  files: Array<string>,
  /**
   * What it rests on. Only from `corrections.get`.
   */
  restsOn: Array<ProposalEvidence>,
};

/**
 * An album a proposal's disc may be on.
 */
export type ProposalCandidate = {
  /**
   * Its MusicBrainz release group ID: the album.
   */
  releaseGroup: string,
  /**
   * For an edition: the release's MusicBrainz ID. Its title and first
   * year are then the release's own.
   */
  release?: string,
  /**
   * For an edition: where the release came out.
   */
  country?: string,
  /**
   * For an edition: how many media the release has.
   */
  media?: number,
  /**
   * Its title.
   */
  title?: string,
  /**
   * Who it is credited to.
   */
  artist: string,
  /**
   * Its kind, such as `album`.
   */
  primaryType?: string,
  /**
   * The year it first came out.
   */
  firstYear?: number,
  /**
   * How many of the replies' releases are of it.
   */
  releases: number,
  /**
   * What a yes would change.
   */
  change: ProposalChange,
  /**
   * The values a yes would put on the files. Only from
   * `corrections.get`; empty in a list.
   */
  values: Array<FileValue>,
};

/**
 * What a yes to a candidate would change, worked out cheaply. A preview
 * says exactly.
 */
export type ProposalChange = "knows" | "gains" | "moves";

/**
 * What a proposal rests on: one disc, by its layout and the reply about it.
 */
export type ProposalEvidence = {
  /**
   * The disc ID.
   */
  discId: string,
  /**
   * How its layout was found.
   */
  methods: Array<LayoutMethod>,
  /**
   * How many releases the current reply about it names.
   */
  releases: number,
  /**
   * When that reply came, as Unix milliseconds.
   */
  repliedAtMs: number,
};

/**
 * The params of `corrections.get`.
 */
export type ProposalGetParams = {
  /**
   * The proposal.
   */
  proposalId: string,
};

/**
 * The result of `corrections.get`.
 */
export type ProposalGot = {
  /**
   * The library revision it read.
   */
  libraryRevision: number,
  /**
   * The proposal, whole.
   */
  proposal: Proposal,
};

/**
 * The result of `corrections.list`: every open proposal, by group, then
 * root and folder.
 */
export type ProposalList = {
  /**
   * The library revision it read.
   */
  libraryRevision: number,
  /**
   * Each proposal, without its files, evidence or values.
   */
  proposals: Array<Proposal>,
};

/**
 * The public descriptor: what a server says about itself to anyone who
 * asks, with no credential, at [`route::DESCRIPTOR`](crate::route). A
 * client reads it to check which server answered before it sends one.
 */
export type PublicDescriptor = {
  /**
   * The server's ID: made on first start and never changed.
   */
  serverId: string,
  /**
   * The server's display name. Text from another machine: display only.
   */
  name: string,
  /**
   * The server's role.
   */
  role: ServerRole,
  /**
   * Monotonic server status revision matching [`ServerInfo::revision`].
   */
  revision: number,
  /**
   * The [contract version](crate::CONTRACT_VERSION) the server speaks.
   */
  contractVersion: number,
  /**
   * The minimum [contract version](crate::MIN_CONTRACT_VERSION) the server
   * accepts.
   */
  minContractVersion: number,
  /**
   * The capability flags: what this server can do beyond the calls
   * every server has. A client gates a feature on its flag, never on a
   * version, and ignores a flag it does not know. See
   * [`capability`](crate::capability).
   */
  capabilities: Array<string>,
  /**
   * The limits a client must stay within.
   */
  limits: Limits,
  /**
   * What each kind of list supports: its orders and the predicates a
   * filter on it may use. Empty from a server that has no lists.
   */
  lists: Array<ListSupport>,
  /**
   * The sizes a cover is served at, in pixels on its longer side: what
   * `{size}` in `GET /v1/art/{artId}/{size}` may be. Empty from a server
   * that serves no covers.
   */
  artSizes: Array<number>,
  /**
   * The server's Ed25519 public key, as 64 hex digits: what a client or
   * a peer pins. Left out by a server that has none to give.
   */
  publicKey?: string,
  /**
   * The signature, as 128 hex digits, of [`descriptor_proof`] for the
   * nonce the caller sent as `?nonce=`: proof that the answer came from
   * the holder of `public_key`. Left out when no nonce was sent.
   */
  proof?: string,
};

/**
 * The quality of a record: the best copy across its tracks, and whether
 * the tracks differ.
 */
export type Quality = {
  /**
   * The best format any of its tracks has: lossless before lossy, then
   * more bits, a higher rate, a higher bit rate.
   */
  best: Format,
  /**
   * Whether its tracks are in more than one format.
   */
  varies: boolean,
};

/**
 * What a list is of, and in what order.
 */
export type Query = {
  /**
   * A substring that the row's title, artist or album must contain,
   * ignoring case and accents. A query of one or two characters matches
   * the start of a word instead, since nearly every row contains a
   * letter or two.
   */
  text?: string,
  /**
   * A condition every row must satisfy.
   */
  filter?: Filter,
  /**
   * The order. At most one key in this version: each key carries its
   * own tiebreak. Left out, a list takes its kind's first order.
   */
  sort?: Array<Sort>,
};

/**
 * The params of `queue.add`.
 */
export type QueueAddParams = {
  /**
   * Target from `players.list`. Omit to use this server's own player.
   */
  player?: string,
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * What to add.
   */
  source: PlaySource,
  /**
   * Where.
   */
  place: QueuePlace,
  /**
   * Why it is queued. With none, a release is queued as an album and
   * tracks by hand.
   */
  context?: PlayContext,
  /**
   * The queue revision the edit was decided on. If the queue has moved
   * past it, the edit is refused with `conflict` and changes nothing.
   */
  expectedRevision?: number,
  /**
   * Whether to play what was added, from the entry that plays first,
   * if the queue was empty when the server made the edit. Left out, or
   * with anything in the queue, the player stays as it is, and with
   * nothing current waits, stopped, on that entry.
   */
  playIfEmpty?: boolean,
};

/**
 * The params of `queue.clear`.
 */
export type QueueClearParams = {
  /**
   * Target from `players.list`. Omit to use this server's own player.
   */
  player?: string,
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * As for `queue.add`.
   */
  expectedRevision?: number,
};

/**
 * Operational queue depths across `server.db` and (on a hub) `library.db`.
 */
export type QueueDepths = {
  /**
   * Rows waiting in `server.db`'s `outbox`.
   */
  outbox: number,
  /**
   * Open listens currently staged in `server.db`'s `listen_staging`.
   */
  listenStagingOpen: number,
  /**
   * Closed listens still staged in `server.db`'s `listen_staging`.
   */
  listenStagingClosed: number,
  /**
   * Pending rows in `library.db`'s `history_delivery`.
   */
  historyDeliveryPending: number,
  /**
   * Refused rows in `library.db`'s `history_delivery`.
   */
  historyDeliveryRefused: number,
  /**
   * Unknown-outcome rows in `library.db`'s `history_delivery`.
   */
  historyDeliveryUnknown: number,
  /**
   * Recorded rows in `library.db`'s `history_ingest_conflict`.
   */
  historyIngestConflicts: number,
};

/**
 * One entry of the queue.
 */
export type QueueEntry = {
  /**
   * The entry.
   */
  entryId: string,
  /**
   * Its track. Its display fields are left out when the library no
   * longer has the appearance.
   */
  track: TrackSummary,
  /**
   * Why it could not be played, once it could not.
   */
  failedReason?: string,
};

/**
 * What an event on the `queue` topic carries: a hint to read the queue
 * again.
 */
export type QueueEvent = {
  /**
   * The selected player. Omitted for this server's own player.
   */
  player?: string,
  /**
   * The queue's revision after the change.
   */
  queueRevision: number,
};

/**
 * The params of `queue.move`.
 */
export type QueueMoveParams = {
  /**
   * Target from `players.list`. Omit to use this server's own player.
   */
  player?: string,
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * The entries, in the order they are to have.
   */
  entryIds: Array<string>,
  /**
   * Where they go: straight after the current entry, straight after
   * another, or last, in both orders.
   */
  place: QueuePlace,
  /**
   * As for `queue.add`.
   */
  expectedRevision?: number,
};

/**
 * Which order `queue.window` reads the queue in.
 */
export type QueueOrder = "queue" | "play" | "up_next";

/**
 * Where `queue.add` puts what it adds.
 */
export type QueuePlace = { "type": "next" } | { "type": "end" } | { "type": "after",
  /**
   * The entry.
   */
  entryId: string,
};

/**
 * The params of `queue.remove`.
 */
export type QueueRemoveParams = {
  /**
   * Target from `players.list`. Omit to use this server's own player.
   */
  player?: string,
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * The entries. One the queue no longer has is passed over. Taking out
   * the current entry moves the player to the next.
   */
  entryIds: Array<string>,
  /**
   * As for `queue.add`.
   */
  expectedRevision?: number,
};

/**
 * The result of `queue.window`. A `queueRevision` other than the one a
 * client read before means it reads again.
 */
export type QueueWindow = {
  /**
   * The queue's revision.
   */
  queueRevision: number,
  /**
   * How many entries there are in the order asked for.
   */
  total: number,
  /**
   * The place of the entry the player is on, in the order asked for.
   */
  currentIndex?: number,
  /**
   * The entries asked for, in queue order.
   */
  entries: Array<QueueEntry>,
};

/**
 * The params of `queue.window`.
 */
export type QueueWindowParams = {
  /**
   * Target from `players.list`. Omit to use this server's own player.
   */
  player?: string,
  /**
   * The first entry, from 0.
   */
  offset: number,
  /**
   * How many entries, at most 500. The default is 100.
   */
  limit?: number,
  /**
   * The order. The default is queue order.
   */
  order?: QueueOrder,
};

/**
 * The result of `ratings.set`.
 */
export type RatingSet = {
  /**
   * The recording, as it is now: one merged since is named by the one
   * it was merged into.
   */
  recordingId: string,
  /**
   * Its stars now.
   */
  rating: number | null,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * The params of `ratings.set`.
 */
export type RatingSetParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * The recording.
   */
  recordingId: string,
  /**
   * Its stars, 0 to 100, ten to the half star; `null` takes them away.
   */
  rating: number | null,
};

/**
 * What a command returns: that its intent was recorded, and what is known
 * of it so far. A command's own result has these fields and whatever else
 * the command returns.
 *
 * The job a command started and the outcome of each item it covered join
 * with the first commands that have them.
 */
export type Receipt = {
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * How far a command has got.
 */
export type ReceiptStatus = "accepted" | "done";

/**
 * The result of `history.recent`.
 */
export type RecentPlays = {
  /**
   * The plays, newest first.
   */
  plays: Array<Play>,
  /**
   * Where the next page begins, when this one was full.
   */
  next?: PlayCursor,
  /**
   * Listens this server has finished and not yet delivered to history.
   */
  undelivered: number,
};

/**
 * One of the records of an artist that was played most.
 */
export type RecordPlayed = {
  /**
   * Its plays, dated or not.
   */
  plays: number,
  /**
   * The year it was played most: the first such, when two tie. Left out
   * when none of its plays has a date.
   */
  peakYear?: number,
  /**
   * What the tile is.
   */
  ref: AlbumRef,
  /**
   * The title of the release it shows. `null` until the library has one.
   */
  title: string | null,
  /**
   * Who it is by.
   */
  artistCredit: Credit | null,
  /**
   * The year it first came out, for a group shown as one tile, or the
   * release's own year.
   */
  year: number | null,
  /**
   * How many tracks the release it shows has.
   */
  trackCount: number,
  /**
   * How long they are together.
   */
  durationMs: number,
  /**
   * How many versions its group has. 1 for a record with one.
   */
  versionCount: number,
  /**
   * Its cover, for `GET /v1/art/{artId}/{size}`. `null` when it has none.
   */
  artId: string | null,
  /**
   * The best copy across its tracks. `null` when none of its tracks has
   * a copy the library has read.
   */
  quality: Quality | null,
};

/**
 * A warning, one thing that has stopped the record advancing, or a note,
 * one thing that happened that no one can act on; and since when.
 */
export type RecordProblem = { kind: RecordProblemKind,
  /**
   * When it began, as Unix milliseconds.
   */
  since: number,
  /**
   * How many listens, scrobbles or imports.
   */
  count: number,
  /**
   * What the newest said went wrong, as the server or the service put
   * it. Display text only.
   */
  detail?: string,
  /**
   * Whether it lasts until `record.dismiss` sets it aside. The others
   * end when what is wrong is put right.
   */
  dismissable: boolean,
};

/**
 * What a warning or a note is about.
 */
export type RecordProblemKind = "listen_unsaved" | "listens_undelivered" | "scrobbles_unknown" | "scrobbles_withdrawn" | "scrobbles_refused" | "sign_in_needed" | "import_failed" | "unreadable";

/**
 * Whether the listening record is advancing: each listen saved and taken
 * into history, each scrobble answered, each import done. Music can go on
 * playing while it does not, so this is said wherever the status is.
 */
export type RecordStatus = {
  /**
   * The warnings: what is wrong now and can be put right, oldest first.
   * Empty when the record advances.
   */
  problems: Array<RecordProblem>,
  /**
   * The notes: what the person should know and can do nothing about,
   * oldest first. They do not stop the record.
   */
  notes: Array<RecordProblem>,
};

/**
 * What kind of record a release group is, as a release-type tag writes it
 * (MusicBrainz's primary type).
 */
export type RecordType = "album" | "ep" | "single" | "broadcast" | "other";

/**
 * Repeat. See "Queue and session" in docs/internals/playback.md.
 */
export type Repeat = "off" | "all" | "one";

/**
 * The view a new one replaces, and the row to keep in place.
 */
export type Replaces = {
  /**
   * The view. It is closed when the new one opens, and calls on it fail
   * with `view_expired` from then on.
   */
  view: string,
  /**
   * The ID of the row the client wants to keep where it is on screen,
   * such as the first one visible: an `artistId`, an album's `ref` ID
   * or an `appearanceId`.
   */
  anchor?: string,
};

/**
 * Which ReplayGain tag a track plays at. See "Audio pipeline" in
 * docs/internals/playback.md.
 */
export type ReplayGain = "off" | "track" | "album";

/**
 * The params of `devices.resolve`. Either `choices` names conflicts or
 * `all` covers every one of the plan, each at the signature it holds.
 */
export type ResolveSyncDeviceParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * The device.
   */
  deviceId: string,
  /**
   * The plan the conflicts are of. One that is no longer the plan is
   * refused as `plan_stale`.
   */
  planRevision: number,
  /**
   * The choices.
   */
  choices?: Array<SyncDeviceResolution>,
  /**
   * One choice for every conflict.
   */
  all?: SyncDeviceChoice,
};

/**
 * One decision marked for review.
 */
export type Review = {
  /**
   * Why it was marked.
   */
  cause: ReviewCause,
  /**
   * The file.
   */
  file: FileFacts,
  /**
   * The candidate it nearly matched.
   */
  nearest?: Nearest,
  /**
   * The gap from that candidate to the runner-up.
   */
  runnerUpGap?: number,
  /**
   * How many candidates were weighed, at most five.
   */
  candidates: number,
  /**
   * What stopped an identifier from binding.
   */
  contradictions: Array<string>,
};

/**
 * Why a decision was marked for review, from what made up the distance
 * to the candidate it nearly matched.
 */
export type ReviewCause = "contradiction" | "other_album" | "same_release" | "close_runner_up" | "artist_spelling" | "title_note" | "length_other_album" | "length_same_album" | "other";

/**
 * The result of `identity.review`: every current binding marked for
 * review, grouped by cause.
 */
export type ReviewList = {
  /**
   * The library revision it read.
   */
  libraryRevision: number,
  /**
   * How many there are by cause, in the order they are listed.
   */
  causes: Array<Count>,
  /**
   * Each one, by cause and then by path.
   */
  reviews: Array<Review>,
};

/**
 * One row of a view.
 */
export type Row = { "type": "artist" } & ArtistRow | { "type": "album" } & AlbumTile | { "type": "song" } & SongRow | { "type": "gone" } & GoneRow;

/**
 * A JSON-RPC error object.
 */
export type RpcError = {
  /**
   * The JSON-RPC number. It says less than `data.code` and nothing
   * should be decided by it.
   */
  code: number,
  /**
   * For logs and for a person reading them. Never for parsing.
   */
  message: string,
  /**
   * What a client acts on.
   */
  data: ErrorData,
};

/**
 * A since-boot diagnostic counter with the Unix millisecond timestamp when it
 * was last incremented.
 */
export type RuntimeCounter = {
  /**
   * Cumulative count since this server process started.
   */
  count: number,
  /**
   * Unix millisecond timestamp when this counter was last seen incrementing.
   * Left out while `count == 0`.
   */
  lastSeenAtMs?: number,
};

/**
 * On-demand runtime, storage, audio pipeline, link, and outbox telemetry
 * (`inspect.runtime`).
 */
export type RuntimeSnapshot = {
  /**
   * Server ID of the server that produced this snapshot.
   */
  serverId: string,
  /**
   * Display name of the server that produced this snapshot.
   */
  name: string,
  /**
   * Role of the server (`unassigned`, `hub`, `satellite`).
   */
  role: ServerRole,
  /**
   * When this server process started, in Unix milliseconds.
   */
  startedAtMs: number,
  /**
   * Monotonic milliseconds elapsed since this server process started.
   */
  uptimeMs: number,
  /**
   * Server build display version.
   */
  version: string,
  /**
   * Contract version spoken by this server.
   */
  contractVersion: number,
  /**
   * Outbox depths for listen delivery on this server.
   */
  outbox: OutboxDepths,
  /**
   * Bounded disk-room and data-directory storage breakdown.
   */
  storage: StorageStatus,
  /**
   * Audio pipeline telemetry. Left out on servers with no audio output.
   */
  audio?: AudioRuntime,
  /**
   * Satellite uplink and master-pull telemetry. Left out on hubs and
   * unassigned servers.
   */
  link?: LinkRuntime,
};

/**
 * A satellite, as its hub knows it.
 */
export type SatelliteStatus = {
  /**
   * The satellite's server ID.
   */
  serverId: string,
  /**
   * Its name when it joined. Text from another machine: display only.
   */
  name: string,
  /**
   * When its link session was issued, as Unix milliseconds: when it
   * joined, or last rotated its token.
   */
  linkedAtMs: number,
  /**
   * The permissions granted to this satellite's link session.
   */
  permissions: Array<Permission>,
  /**
   * The named role matching its permissions, if unchanged from it.
   */
  tokenRole?: TokenRole,
  /**
   * Whether this satellite currently holds an active presence connection to
   * the hub.
   */
  reachable: boolean,
  /**
   * When this satellite was last seen by the hub (handshake, ping, or call),
   * in Unix milliseconds. Left out if not yet seen in this run.
   */
  lastSeenAtMs?: number,
  /**
   * The satellite's build display version from its most recent `server.hello`,
   * when known.
   */
  version?: string,
  /**
   * Coarse output or audio glitch note reported by this satellite's player,
   * when present.
   */
  audioProblem?: string,
};

/**
 * The params of `scan.start`.
 */
export type ScanStartParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * The source to scan.
   */
  sourceId: string,
};

/**
 * The result of `scan.start`: the receipt, whose status is `accepted`,
 * and the job. Starting a scan of a source that is being scanned returns
 * the job that is running.
 */
export type ScanStarted = {
  /**
   * The job.
   */
  job: Job,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * What a scan found and did.
 */
export type ScanSummary = {
  /**
   * Audio files found under the root.
   */
  files: number,
  /**
   * Files left alone: the same size and time as when last read.
   */
  unchanged: number,
  /**
   * Files at paths the library had not seen.
   */
  new: number,
  /**
   * Files read again at a path it knew: retagged, touched, or the same
   * song encoded again.
   */
  changed: number,
  /**
   * Files whose audio turned up at a new path while the old one was
   * gone.
   */
  moved: number,
  /**
   * Files that had been missing and are back.
   */
  returned: number,
  /**
   * Files where a different song took an old path, so the old item was
   * retired.
   */
  retired: number,
  /**
   * Files the library knew and the scan no longer found.
   */
  missing: number,
  /**
   * Files that could not be read as audio.
   */
  unreadable: number,
  /**
   * Bytes of the files read.
   */
  bytesRead: number,
  /**
   * Bindings written when the library was resolved.
   */
  assignments: number,
  /**
   * Recordings created.
   */
  recordings: number,
  /**
   * Releases created.
   */
  releases: number,
};

/**
 * The params of `lastfm.setScrobbling`.
 */
export type ScrobblingParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * On, for plays from now on, or off.
   */
  on: boolean,
};

/**
 * The result of `lastfm.setScrobbling`.
 */
export type ScrobblingSet = {
  /**
   * Plays from this time on are scrobbled. Left out when it is off.
   */
  scrobblingSince?: number,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * The params of `library.search`.
 */
export type SearchParams = {
  /**
   * What was typed. Case and accents are ignored, as `list.open` ignores
   * them, and so is the punctuation between words.
   */
  text: string,
  /**
   * How many of each kind, at most [`MAX_SEARCH_RESULTS`]. Left out, 5.
   */
  limit?: number,
};

/**
 * The result of `library.search`: the best matches of each kind.
 *
 * A row matches when its own name has a word that starts with what was
 * typed: an artist by their name or the name they are filed under, a
 * record or a song by its title. "pine" finds Pinegrove and The Pines and
 * not Happiness. Each kind is ranked the same way: a name that is what was
 * typed, then one that starts with it, then one with a word that does;
 * within each, the most played first, then as the walls file them. A song
 * on several records is listed once.
 */
export type SearchResults = {
  /**
   * Artists who have a record in the library, as the Artists list has
   * them.
   */
  artists: Array<ArtistRow>,
  /**
   * Records, as the Albums list has them.
   */
  albums: Array<AlbumTile>,
  /**
   * Songs, as the Songs list has them, with their record's cover.
   */
  songs: Array<SongFound>,
  /**
   * The kind whose first row is the best match of all: artists before
   * records before songs among equals. Return opens it. `null` when
   * nothing matched.
   */
  top: ListKind | null,
  /**
   * The library revision this was read at.
   */
  libraryRevision: number,
};

/**
 * Where one section of a view begins.
 */
export type Section = {
  /**
   * What the section is: a letter, `#` for names that begin with no
   * letter, a year, a stretch of time such as "This week" or
   * "October", or in a discography the kind of record, such as
   * "Singles".
   */
  label: string,
  /**
   * The index of its first row.
   */
  index: number,
  /**
   * In a discography, the kind of record the section holds. A client
   * chooses its own words and its layout by this, and not by `label`.
   */
  shelf?: Shelf,
};

/**
 * One server's full status: a row of `servers.list`, and what an event on
 * the `servers` topic carries.
 */
export type ServerInfo = {
  /**
   * The server's ID.
   */
  serverId: string,
  /**
   * The server's display name.
   */
  name: string,
  /**
   * The server's role.
   */
  role: ServerRole,
  /**
   * Whether this is the server the client is connected to.
   */
  isThisServer: boolean,
  /**
   * Whether the server can be reached now.
   */
  reachable: boolean,
  /**
   * Counts the changes to this status. A client keeps the copy with the
   * higher revision and drops the other. It counts from when the
   * answering server started, which is enough: a client that connects
   * again reads everything again ("Events and subscriptions" in
   * docs/internals/contract.md).
   */
  revision: number,
};

/**
 * The result of `server.logs`: bounded tail of structured log entries in
 * chronological order (oldest first, ending with the most recent match).
 */
export type ServerLogs = {
  /**
   * Server ID of the server whose logs were read.
   */
  serverId: string,
  /**
   * Display name of the server whose logs were read.
   */
  name: string,
  /**
   * Matching log entries in chronological order (oldest to newest).
   */
  entries: Array<LogEntry>,
  /**
   * Whether entries were omitted because reading hit the entry limit, disk
   * scan byte cap, response byte budget, skipped an oversized entry, or
   * encountered unreadable log files or I/O errors.
   */
  truncated: boolean,
};

/**
 * The params of `server.logs`: bounded tail of structured server logs.
 */
export type ServerLogsParams = {
  /**
   * Target satellite server ID when asking a hub for a linked satellite's
   * logs. Omitting it (or naming this server) reads this server's logs.
   */
  serverId?: string,
  /**
   * Maximum entries to return (1..=[`MAX_LOG_LIMIT`], defaults to
   * [`DEFAULT_LOG_LIMIT`]).
   */
  limit?: number,
  /**
   * Minimum severity level to include (`error`, `warn`, `info`, `debug`,
   * `trace`).
   */
  minLevel?: LogLevel,
  /**
   * Only include entries whose timestamp is at or after this Unix
   * millisecond instant.
   */
  sinceMs?: number,
};

/**
 * A server's own record of its role. The library's hub pointer decides
 * which server is the hub ("Server identity and hub role" in
 * docs/internals/linking.md).
 */
export type ServerRole = "unassigned" | "hub" | "satellite";

/**
 * The result of `server.settings`: the settings of the server called,
 * a satellite's own on a satellite.
 *
 * Only `awake` is changed by a call. The rest are given as the server
 * starts, by a flag, a `RITORNEL_*` variable or `config.toml`, and hold
 * until it starts again.
 */
export type ServerSettings = {
  /**
   * Encoder capabilities, effective profiles and cache usage on this server.
   */
  transcode?: TranscodeStatus,
  /**
   * What the server is called. With no name given as it starts, it is
   * the default: the name it already had, which a new server takes
   * from its computer.
   */
  name: Setting<string>,
  /**
   * When it keeps its machine from sleeping for its linked servers.
   */
  awake: Setting<Awake>,
  /**
   * The most a satellite's cache of masters pulled from its hub holds,
   * in bytes. 2 GiB by default.
   */
  cacheBytes: Setting<number>,
  /**
   * Where it is set to listen. By default on loopback, port 4747, and
   * on a port the system picks when that one is taken.
   */
  listen: Setting<ListenOn>,
  /**
   * The least severe level it logs.
   */
  logLevel: Setting<LogLevel>,
  /**
   * The folder backups are written to, outside the data directory.
   * With none there is no backup.
   */
  backupDir: Setting<string | null>,
};

/**
 * The result of `server.setSettings`: the receipt, and the settings as
 * `server.settings` now reports them.
 */
export type ServerSettingsSet = {
  /**
   * The settings, as `server.settings` now reports them.
   */
  settings: ServerSettings,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * The result of `server.status`. See "Configuration and logging" in
 * docs/internals/server.md.
 */
export type ServerStatus = {
  /**
   * Encoder capabilities, effective profiles and cache usage on this server.
   */
  transcode?: TranscodeStatus,
  /**
   * The server's ID.
   */
  serverId: string,
  /**
   * The server's display name.
   */
  name: string,
  /**
   * The server's role.
   */
  role: ServerRole,
  /**
   * What the server is built from and what its database is at.
   */
  versions: Versions,
  /**
   * The library this server holds, as its hub. It is left out when the
   * server holds none.
   */
  library?: LibraryStatus,
  /**
   * The space left where the server keeps what it owns.
   */
  freeDisk: FreeDisk,
  /**
   * The directory the server writes its logs in, on the server's own
   * disk. Left out when the session lacks `folders:manage`.
   */
  logPath?: string,
  /**
   * Whether the server watches its folders for changes, and what it last
   * did on its own. Left out by a server that does not say.
   */
  watch?: WatchStatus,
  /**
   * Where this server backs up, and what its backups last did. Left out
   * by a server that does not say.
   */
  backup?: BackupStatus,
  /**
   * Whether the listening record is advancing, and what has stopped it
   * if not. Left out by a server that does not say.
   */
  record?: RecordStatus,
  /**
   * On a satellite, its hub and whether it answers. Its `library` is
   * then the hub's. Left out on any other server.
   */
  hub?: HubStatus,
  /**
   * Routes this hub offers for satellite linking and reachability
   * (`host:port`), when running as a hub listening on the private network.
   * Left out when not a hub or listening on loopback only.
   */
  advertisedRoutes?: Array<string>,
  /**
   * Coarse note when the local player's output is failing or has
   * experienced recent audio glitches. Left out when healthy or when this
   * server has no player.
   */
  audioProblem?: string,
};

/**
 * What an event on the `servers` topic carries.
 */
export type ServersEvent = {
  /**
   * The server's status, whole. The client replaces its copy if this
   * one's revision is higher.
   */
  server: ServerInfo,
  /**
   * The capability flags this server currently advertises.
   */
  capabilities: Array<string>,
  /**
   * On a satellite whose hub is reachable, the permissions its hub link holds.
   */
  hubPermissions?: Array<Permission>,
  /**
   * On a satellite whose hub is reachable, the contract version its hub speaks.
   */
  hubContractVersion?: number,
  /**
   * On a satellite whose hub is reachable, the minimum contract version its hub accepts.
   */
  hubMinContractVersion?: number,
  /**
   * On a satellite whose hub is reachable, the capability flags its hub advertises.
   */
  hubCapabilities?: Array<string>,
};

/**
 * The result of `servers.list`.
 */
export type ServersList = {
  /**
   * Every server this one knows, itself included.
   */
  servers: Array<ServerInfo>,
};

/**
 * What gave a setting its value.
 */
export type SetBy = "default" | "file" | "environment" | "flag" | "call";

/**
 * The params of `library.setSettings`: the settings to change, each left
 * out to keep it as it is. At least one is given.
 */
export type SetLibrarySettingsParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * Whether MusicBrainz may be asked about the library's discs, one album
   * or folder at a time, when `corrections.lookup` asks.
   */
  lookups?: boolean,
};

/**
 * The params of `server.setSettings`: the settings to change, each left
 * out to keep it as it is. At least one is given.
 */
export type SetServerSettingsParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * When to keep the machine awake from now on.
   */
  awake?: Awake,
};

/**
 * The params of `devices.set`: what to change, each left out to keep it as
 * it is. At least one is given.
 */
export type SetSyncDeviceParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * The device.
   */
  deviceId: string,
  /**
   * Its name.
   */
  name?: string,
  /**
   * Its picture, or `null` for the default.
   */
  iconKey?: string | null,
  /**
   * Whether it is not wanted.
   */
  ignored?: boolean,
  /**
   * What it holds: the whole list, in order.
   */
  rules?: Array<SyncDeviceRuleSpec>,
  /**
   * Optimistic concurrency guard for `rules`: if given and `rules` is also
   * given, the server refuses with `conflict` (`details.currentRevision`)
   * when the device's `rulesRevision` moved since the client read it.
   */
  expectedRulesRevision?: number,
  /**
   * Its format.
   */
  format?: SyncDeviceFormat,
  /**
   * What a folder is for.
   */
  folderPurpose?: SyncDevicePurpose,
  /**
   * The longest side of an embedded picture, or `null` for none.
   */
  coverPx?: number | null,
  /**
   * Whether an MP3 also ends in an ID3v1 tag.
   */
  id3v1?: boolean,
  /**
   * What is kept free, or `null` for the larger of 1% and 256 MB.
   */
  reserveBytes?: number | null,
  /**
   * The most an always-present folder may hold, or `null` for no cap.
   */
  limitBytes?: number | null,
  /**
   * What happens when what is wanted does not fit.
   */
  whenFull?: SyncDeviceWhenFull,
  /**
   * What happens when it is attached. Removable devices only.
   */
  onConnect?: SyncDeviceOnConnect,
  /**
   * What happens when the library changes. Always-present folders only.
   */
  onLibraryChange?: SyncDeviceOnLibraryChange,
  /**
   * Whether its plays are read.
   */
  readPlays?: boolean,
  /**
   * Whether the plays read are scrobbled.
   */
  scrobblePlays?: boolean,
  /**
   * Which clock its play log is written in. Logging devices only.
   */
  logClock?: SyncDeviceLogClock,
  /**
   * After how many days away it is asked for, or `null` for never.
   */
  remindAfterDays?: number | null,
};

/**
 * The params of `history.setZones`.
 */
export type SetZonesParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * Every period, in place of what there was.
   */
  periods: Array<ZonePeriod>,
  /**
   * The revision of the periods these were decided on, as `history.zones`
   * gave it. If they have changed since, nothing is written and the call
   * is refused as a `conflict`, with `currentRevision` in its details.
   * Left out, the periods are replaced whatever they are.
   */
  expectedRevision?: number,
};

/**
 * A setting's value, and what gave it.
 */
export type Setting<T> = {
  /**
   * The value the server, or the library, runs with.
   */
  value: T,
  /**
   * What gave it.
   */
  setBy: SetBy,
};

/**
 * The kinds of record an artist's discography is filed under, in the
 * order it files them. See [`SortKey::Discography`].
 */
export type Shelf = "albums" | "singles" | "live" | "collections" | "appears_on";

/**
 * The params of `lastfm.signInFinish`.
 */
export type SignInFinishParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * The sign-in `lastfm.signInStart` began.
   */
  signIn: string,
};

/**
 * The result of `lastfm.signInFinish`.
 */
export type SignInFinished = {
  /**
   * The account signed in to, once approved.
   */
  account?: string,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * The result of `lastfm.signInStart`: where to approve the sign-in.
 */
export type SignInStarted = {
  /**
   * The sign-in, for `lastfm.signInFinish`.
   */
  signIn: string,
  /**
   * The address at Last.fm where the listener approves it. It carries
   * the API key and a one-hour token, as Last.fm's desktop flow has it.
   */
  approvalUrl: string,
};

/**
 * The result of `lastfm.signOut`.
 */
export type SignedOut = {
  /**
   * Whether there was a session to forget.
   */
  wasSignedIn: boolean,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * Which way a skip goes.
 */
export type SkipDirection = "next" | "previous";

/**
 * The body of [`route::TICKET`](crate::route::TICKET): a ticket that opens
 * one socket.
 */
export type SocketTicket = {
  /**
   * The ticket: what goes in the query string of the socket's URL. It
   * works once.
   */
  ticket: string,
  /**
   * How long the ticket works for, counted from when the server made
   * it. A client opens the socket at once and asks for a new ticket
   * each time it connects.
   */
  expiresInMs: number,
};

/**
 * A song that search found: its row, and the cover of the record it is
 * on, which a Songs row does not carry.
 */
export type SongFound = {
  /**
   * Its record's cover, for `GET /v1/art/{artId}/{size}`. `null` when it
   * has none, or the song is on no record.
   */
  artId: string | null,
  /**
   * The track appearance.
   */
  appearanceId: string,
  /**
   * The recording it is of.
   */
  recordingId: string,
  /**
   * The release it is on. `null` for a loose file.
   */
  releaseId: string | null,
  /**
   * Its title.
   */
  title: string | null,
  /**
   * Who it is by.
   */
  artistCredit: Credit | null,
  /**
   * The title of its release.
   */
  albumTitle: string | null,
  /**
   * Its disc number.
   */
  disc: number | null,
  /**
   * Its track number.
   */
  track: number | null,
  /**
   * The year of its release.
   */
  year: number | null,
  /**
   * How long it is.
   */
  durationMs: number | null,
  /**
   * How many times its recording has been played, by the current rule.
   */
  playCount: number,
  /**
   * When its recording was last played, or `null` when no dated play
   * exists.
   */
  lastPlayedAt: number | null,
  /**
   * When it came into the library.
   */
  addedAt: number | null,
  /**
   * The copies of it that exist, and where.
   */
  copies: Array<TrackCopy>,
  /**
   * The listener's stars for its recording, 0 to 100, ten to the half
   * star, or `null` when it has none.
   */
  rating: number | null,
  /**
   * Whether its recording is loved, here or at a service.
   */
  loved: boolean,
};

/**
 * One row of the Songs list: a track appearance.
 */
export type SongRow = {
  /**
   * The track appearance.
   */
  appearanceId: string,
  /**
   * The recording it is of.
   */
  recordingId: string,
  /**
   * The release it is on. `null` for a loose file.
   */
  releaseId: string | null,
  /**
   * Its title.
   */
  title: string | null,
  /**
   * Who it is by.
   */
  artistCredit: Credit | null,
  /**
   * The title of its release.
   */
  albumTitle: string | null,
  /**
   * Its disc number.
   */
  disc: number | null,
  /**
   * Its track number.
   */
  track: number | null,
  /**
   * The year of its release.
   */
  year: number | null,
  /**
   * How long it is.
   */
  durationMs: number | null,
  /**
   * How many times its recording has been played, by the current rule.
   */
  playCount: number,
  /**
   * When its recording was last played, or `null` when no dated play
   * exists.
   */
  lastPlayedAt: number | null,
  /**
   * When it came into the library.
   */
  addedAt: number | null,
  /**
   * The copies of it that exist, and where.
   */
  copies: Array<TrackCopy>,
  /**
   * The listener's stars for its recording, 0 to 100, ten to the half
   * star, or `null` when it has none.
   */
  rating: number | null,
  /**
   * Whether its recording is loved, here or at a service.
   */
  loved: boolean,
};

/**
 * One key of a query's order.
 */
export type Sort = {
  /**
   * The order.
   */
  key: SortKey,
};

/**
 * An order a list can be read in. Every order ends in a fixed tiebreak,
 * so that it is total and a view of the same query twice has the same
 * order.
 */
export type SortKey = "name" | "artist" | "title" | "year" | "added" | "album" | "discography" | "plays";

/**
 * One place the library's items come from.
 */
export type Source = {
  /**
   * The source's ID.
   */
  sourceId: string,
  /**
   * Its name, which is the name of its root.
   */
  name: string,
  /**
   * What kind of place it is.
   */
  kind: SourceKind,
  /**
   * Where its root is on the server that answered. It is left out when
   * that server has no path for the root, which is on another server.
   */
  path?: string,
};

/**
 * The result of `sources.add`: the receipt, and the source that now
 * exists.
 */
export type SourceAdded = {
  /**
   * The new source.
   */
  source: Source,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * What kind of place a source is.
 */
export type SourceKind = "folder";

/**
 * The result of `sources.tracks`: the tracks of the files there, in the
 * order they are played: album by album, each in disc and track order. A
 * file the library has not bound to a track yet is left out.
 */
export type SourceTracks = {
  /**
   * The tracks.
   */
  tracks: Array<TrackSummary>,
};

/**
 * The params of `sources.add`.
 */
export type SourcesAddParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * The root's name: 1 to 100 characters, with no `/`.
   */
  name: string,
  /**
   * The folder's absolute path on the server. The server only ever
   * reads it.
   */
  path: string,
};

/**
 * The result of `sources.list`.
 */
export type SourcesList = {
  /**
   * Every folder source, in the order they were added.
   */
  sources: Array<Source>,
};

/**
 * The params of `sources.tracks`.
 */
export type SourcesTracksParams = {
  /**
   * An absolute path on the server: a folder in one of its roots, or a
   * file.
   */
  path: string,
};

/**
 * One row of Spotify's extended streaming history, as Ritornel keeps it.
 *
 * It is the whole of what is taken from a row. The row's IP address, user
 * agent, account name and country, its platform as text, and any field
 * this type does not name are never read into it, and the type refuses a
 * field it does not name, so nothing else can ride along with it.
 */
export type SpotifyStream = {
  /**
   * When the stream ended, in Unix milliseconds, to the second.
   */
  endedAt: number,
  /**
   * How long it played.
   */
  msPlayed: number,
  /**
   * The track, as `spotify:track:` and its ID.
   */
  trackUri: string,
  /**
   * The track's title.
   */
  title: string,
  /**
   * The artist, as Spotify named it.
   */
  artist: string,
  /**
   * The album, as Spotify named it.
   */
  album?: string,
  /**
   * Why it began, as Spotify says it, such as `clickrow`.
   */
  reasonStart?: string,
  /**
   * Why it ended, as Spotify says it, such as `trackdone`.
   */
  reasonEnd?: string,
  /**
   * Whether shuffle was on.
   */
  shuffle?: boolean,
  /**
   * Spotify's own mark that the track was skipped.
   */
  skipped?: boolean,
  /**
   * Whether it played offline.
   */
  offline?: boolean,
  /**
   * When offline mode was used, as the row gives it. Its unit is not
   * documented, so it is kept as given.
   */
  offlineTimestamp?: number,
  /**
   * Whether it was played in a private session.
   */
  incognito?: boolean,
  /**
   * The operating system of the device that played it, when the row
   * says.
   */
  platform?: Platform,
  /**
   * The hardware the sound came out of, when the row says.
   */
  deviceKind?: DeviceKind,
  /**
   * How that device played it, when the row says.
   */
  via?: PlayedVia,
};

/**
 * Bounded disk-room and data-directory storage breakdown on
 * `inspect.runtime`. Only inspects the server's own data directory paths,
 * never music roots.
 */
export type StorageStatus = {
  /**
   * Bytes available to this server on the data directory's filesystem.
   */
  availableBytes?: number,
  /**
   * Total capacity in bytes of the data directory's filesystem.
   */
  totalBytes?: number,
  /**
   * Bytes used by `library.db` (including `-wal` and `-shm`), when present.
   */
  libraryDbBytes?: number,
  /**
   * Bytes used by `server.db` (including `-wal` and `-shm`).
   */
  serverDbBytes: number,
  /**
   * Bytes used under `<data-dir>/cache/`.
   */
  cacheBytes: number,
  /**
   * Bytes used under `<data-dir>/backups/` (local pre-migration fallback
   * backups only; does not inspect an external `backup_dir`).
   */
  localBackupsBytes: number,
  /**
   * Bytes used under `<data-dir>/logs/`.
   */
  logsBytes: number,
  /**
   * Whether any subdirectory walk hit its entry or depth bound or
   * encountered unreadable directories or entries before visiting every
   * file.
   */
  truncated: boolean,
};

/**
 * One layer of the picture of a listener's history: the artists first
 * heard in one year, and how much they were played in each month after.
 */
export type StreamLayer = {
  /**
   * The year its artists were first heard.
   */
  year: number,
  /**
   * Their plays in each month of the history, the first first.
   */
  plays: Array<number>,
  /**
   * In each month, the artists of it played most, at most three, most
   * first, by their place in [`HistoryStream::artists`].
   */
  most: Array<Array<number>>,
};

/**
 * A rule that joins a scrobble to a stream.
 */
export type StreamTier = "start" | "during" | "renamed";

/**
 * The result of `events.subscribe` and `events.unsubscribe`.
 */
export type Subscriptions = {
  /**
   * The player ID from the request, if supplied.
   */
  player?: string,
  /**
   * Topics held for the requested player, or local topics when the request omitted the player.
   */
  topics: Array<Topic>,
  /**
   * Current server and hub snapshot returned when subscribing to the local
   * `servers` topic, closing any gap between `server.hello` and subscription.
   */
  server?: ServersEvent,
};

/**
 * One device, as the list has it.
 */
export type SyncDevice = {
  /**
   * The device.
   */
  deviceId: string,
  /**
   * What sort it is.
   */
  kind: SyncDeviceKind,
  /**
   * The software it is synced through.
   */
  family: SyncDeviceFamily,
  /**
   * Its name.
   */
  name: string,
  /**
   * Its picture.
   */
  icon: SyncDeviceIcon,
  /**
   * Whether it is Ritornel's yet.
   */
  setup: SyncDeviceSetup,
  /**
   * Whether it is here.
   */
  connection: SyncDeviceConnection,
  /**
   * What Ritornel is doing with it.
   */
  activity: SyncDeviceActivity,
  /**
   * Whether it asks for anything.
   */
  attention: SyncDeviceAttention,
  /**
   * What a sync would copy to it, where a plan says.
   */
  toCopyBytes?: number,
  /**
   * What a sync would do, where a plan says.
   */
  counts?: SyncDeviceCounts,
  /**
   * Its last run.
   */
  lastSync?: SyncDeviceLastSync,
  /**
   * When its plays must be read by to be sent.
   */
  connectByMs?: number,
  /**
   * Moves with anything said of the device, a run's progress included.
   */
  deviceRevision: number,
};

/**
 * How an action failed.
 */
export type SyncDeviceActionError = {
  /**
   * Why.
   */
  code: SyncDeviceActionErrorCode,
  /**
   * What the server said. It names no path on a server, unless the
   * session holds `folders:manage`.
   */
  detail: string,
};

/**
 * Why an action failed or was skipped during a run.
 */
export type SyncDeviceActionErrorCode = "undecided" | "blocked" | "skip_retags" | "no_space" | "path_taken" | "changed_on_device" | "master_gone" | "master_unavailable" | "no_encoder" | "cover_unavailable" | "prepare_failed" | "read_failed" | "write_failed" | "digest_mismatch" | "stopped" | "cut_off" | "not_authorised" | "no_track" | "epoch_ended";

/**
 * What an action does.
 */
export type SyncDeviceActionKind = "add" | "replace" | "retag" | "remove" | "conflict" | "blocked";

/**
 * Why an action is there.
 */
export type SyncDeviceActionReason = "rule" | "tags" | "cover" | "audio" | "format" | "not_wanted" | "changed_on_device" | "master_gone" | "path_taken" | "no_master" | "no_format" | "master_unavailable";

/**
 * Where an action is.
 */
export type SyncDeviceActionState = "waiting" | "preparing" | "copying" | "verifying" | "done" | "in_doubt" | "failed" | "skipped";

/**
 * The result of `devices.actions`.
 */
export type SyncDeviceActions = {
  /**
   * How many rows there are.
   */
  total: number,
  /**
   * The index of the first row in `rows`.
   */
  offset: number,
  /**
   * The rows, in order.
   */
  rows: Array<SyncDeviceRow>,
};

/**
 * The params of `devices.actions`. Exactly one of `planRevision` and
 * `runId` is given.
 */
export type SyncDeviceActionsParams = {
  /**
   * The device.
   */
  deviceId: string,
  /**
   * The plan whose actions are read. One that is no longer the plan is
   * refused as `plan_stale`.
   */
  planRevision?: number,
  /**
   * The run whose actions are read. One whose rows a later run has
   * replaced is `not_found` with the reason `actions_expired`.
   */
  runId?: string,
  /**
   * Only actions of this kind.
   */
  kind?: SyncDeviceActionKind,
  /**
   * Only actions in this state.
   */
  state?: SyncDeviceActionState,
  /**
   * Leave out actions whose state is `done`. Combines with `state` by
   * intersection (`state: "done"` with `excludeDone: true` yields no rows).
   * Applied to track actions before grouping, so finished groups drop out
   * and partially finished groups report their remaining tracks, bytes, and
   * state. Because `total` and offsets move as a run progresses, a window
   * read earlier no longer lines up with a later one: re-read the visible
   * window when `actions` changes.
   */
  excludeDone?: boolean,
  /**
   * Only actions for this rule.
   */
  ruleId?: string,
  /**
   * What they are grouped by. Left out, each row is a track.
   */
  groupBy?: SyncDeviceGroupBy,
  /**
   * The group whose rows are read. Left out, the outermost are.
   */
  parentId?: string,
  /**
   * The index of the first row.
   */
  offset: number,
  /**
   * How many rows, at most 500.
   */
  limit: number,
};

/**
 * What Ritornel is doing with a device.
 */
export type SyncDeviceActivity = "idle" | "reading" | "syncing" | "ejecting";

/**
 * How many albums and tracks, and their bytes.
 */
export type SyncDeviceAmount = {
  /**
   * Albums.
   */
  albums: number,
  /**
   * Tracks.
   */
  tracks: number,
  /**
   * Bytes, in the device's format.
   */
  bytes: number,
};

/**
 * What a device asks for.
 */
export type SyncDeviceAttention = {
  /**
   * How much it matters (the worst `level` across `reasons`, or `none`).
   */
  level: SyncDeviceAttentionLevel,
  /**
   * Why.
   */
  reasons: Array<SyncDeviceAttentionReason>,
};

/**
 * Why a device asks for attention, or why a plan is not ready yet.
 */
export type SyncDeviceAttentionCode = "does_not_fit" | "conflict" | "many_changes" | "paths_blocked" | "record_behind" | "storage_changed" | "another_devices" | "ask_to_sync" | "connect" | "root_unbound" | "unsupported_driver" | "replay_gain_unread" | "log_too_long" | "sync_failed" | "sync_failed_in_part" | "sync_cut_off" | "read_failed" | "bad_rule" | "logging_off";

/**
 * Whether a device asks for anything.
 */
export type SyncDeviceAttentionLevel = "none" | "needs_you" | "failed";

/**
 * One reason a device asks for attention (or explains why it is waiting).
 */
export type SyncDeviceAttentionReason = {
  /**
   * Why.
   */
  reason: SyncDeviceAttentionCode,
  /**
   * How much this reason matters on its own (`none` for informational wait
   * states such as `replay_gain_unread`).
   */
  level: SyncDeviceAttentionLevel,
  /**
   * When it began, where that is known.
   */
  sinceMs?: number,
};

/**
 * Whether what is said was measured now.
 */
export type SyncDeviceBasis = "live" | "last_seen";

/**
 * What a plan does for one rule.
 */
export type SyncDeviceByRule = {
  /**
   * The rule.
   */
  ruleId: string,
  /**
   * What of it is copied.
   */
  copy: SyncDeviceAmount,
  /**
   * What of it does not fit.
   */
  cut: SyncDeviceAmount,
};

/**
 * What a device can do.
 */
export type SyncDeviceCapabilities = {
  /**
   * Whether it has plays to read.
   */
  plays: boolean,
  /**
   * Whether the plays read from it can be scrobbled.
   */
  scrobble: boolean,
  /**
   * Whether it accepts embedded ID3v1 tags alongside ID3v2 on MP3 transfers.
   */
  id3v1: boolean,
  /**
   * Whether album art is embedded inside each audio file rather than stored
   * out of band beside the tracks.
   */
  embeddedCover: boolean,
  /**
   * Whether its storage can be taken away.
   */
  removable: boolean,
  /**
   * Whether it can be ejected.
   */
  eject: boolean,
  /**
   * The sizes of picture it offers, by longest side in pixels.
   */
  coverSizes: Array<number>,
};

/**
 * What of a device changed.
 */
export type SyncDeviceChange = "state" | "settings" | "plan" | "actions" | "music" | "plays";

/**
 * What is done about a conflict.
 */
export type SyncDeviceChoice = "keep_library" | "keep_device" | "skip";

/**
 * A device's clock and its host's, read at the same moment.
 *
 * `hostMs` is Unix milliseconds (UTC). `deviceMs` is the raw reading as the
 * device showed it, its face value encoded as though it were Unix
 * milliseconds; the hub interprets it using the device's stored `logClock`
 * (and the listener's or host's time zone when `"local"`). Clients should read
 * `skewMs` rather than subtracting `deviceMs - hostMs`, because under
 * `"local"` the raw difference includes the time zone offset.
 */
export type SyncDeviceClock = {
  /**
   * The device's raw reading, its face value encoded as though UTC
   * milliseconds.
   */
  deviceMs: number,
  /**
   * Its host's clock in Unix milliseconds (UTC).
   */
  hostMs: number,
  /**
   * Signed skew (`interpreted_device_ms - host_ms`): positive when the
   * device's clock is ahead of the host's, negative when behind. Omitted
   * when `logClock` is `"local"` and no time zone is known to interpret it.
   */
  skewMs?: number,
};

/**
 * The params of `devices.eject` and `devices.forget`.
 */
export type SyncDeviceCommandParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * The device.
   */
  deviceId: string,
};

/**
 * A conflict, and the choice made.
 */
export type SyncDeviceConflict = {
  /**
   * The library's, where it has one.
   */
  library?: SyncDeviceConflictSide,
  /**
   * The device's.
   */
  device: SyncDeviceConflictSide,
  /**
   * What the device's file is told by: a choice names it, and destroys
   * that file and no other.
   */
  signature: string,
  /**
   * The choice made.
   */
  choice?: SyncDeviceChoice,
};

/**
 * One side of a conflict.
 */
export type SyncDeviceConflictSide = {
  /**
   * Its size.
   */
  bytes: number,
  /**
   * Its format, where known.
   */
  format?: Format,
  /**
   * When it was last changed, where known.
   */
  atMs?: number,
};

/**
 * Whether a device is here, and how.
 */
export type SyncDeviceConnection = {
  /**
   * Whether it is attached to a server that can be reached.
   */
  attached: boolean,
  /**
   * The server it is on, or was last.
   */
  hostServerId?: string,
  /**
   * Since when it has been attached, or away.
   */
  sinceMs?: number,
  /**
   * When it was ejected, where that is how it went away. Left out while
   * attached, and when it disconnected without being ejected. Persists
   * across hub restarts until the device is attached again; `sinceMs` may
   * be absent or later after a restart.
   */
  ejectedAtMs?: number,
  /**
   * How it is connected, where known.
   */
  mode?: SyncDeviceMode,
  /**
   * How fast its connection is, where known.
   */
  speed?: SyncDeviceSpeed,
  /**
   * What keeps it from being reached.
   */
  problem?: SyncDeviceProblem,
};

/**
 * How many tracks, and their bytes.
 */
export type SyncDeviceCount = {
  /**
   * Tracks.
   */
  tracks: number,
  /**
   * Bytes.
   */
  bytes: number,
};

/**
 * What a plan does.
 */
export type SyncDeviceCounts = {
  /**
   * What it adds.
   */
  add: SyncDeviceCount,
  /**
   * What it replaces.
   */
  replace: SyncDeviceReplaceCounts,
  /**
   * What it retags in place without copying audio.
   */
  retag: SyncDeviceCount,
  /**
   * What it removes.
   */
  remove: SyncDeviceCount,
  /**
   * What waits for a choice.
   */
  conflict: SyncDeviceCount,
  /**
   * What cannot be done.
   */
  blocked: SyncDeviceCount,
};

/**
 * What became of sending a play read from a device.
 */
export type SyncDeviceDelivery = { "state": "pending" } | { "state": "sending" } | { "state": "accepted" } | { "state": "ignored" } | { "state": "refused" } | { "state": "unknown" } | { "state": "withdrawn" } | { "state": "not_sent",
  /**
   * Why.
   */
  why: SyncDeviceNotSent,
};

/**
 * How many plays came to one delivery.
 */
export type SyncDeviceDeliveryCount = {
  /**
   * What became of them.
   */
  delivery: SyncDeviceDelivery,
  /**
   * How many.
   */
  count: number,
};

/**
 * The result of `devices.get`: a device whole.
 */
export type SyncDeviceDetail = {
  /**
   * What is known of it.
   */
  facts: SyncDeviceFacts,
  /**
   * What it can do.
   */
  capabilities: SyncDeviceCapabilities,
  /**
   * What it said of itself.
   */
  probe?: SyncDeviceProbe,
  /**
   * How much room it has.
   */
  room?: SyncDeviceRoom,
  /**
   * Its settings.
   */
  settings: SyncDeviceSettings,
  /**
   * What it holds, in order.
   */
  rules: Array<SyncDeviceRule>,
  /**
   * Moves whenever `rules` changes; pass as `expectedRulesRevision` on
   * `devices.set` when editing the rule list.
   */
  rulesRevision: number,
  /**
   * What starting `devices.sync` allows and requires right now.
   */
  start: SyncDeviceStart,
  /**
   * What the next sync would do.
   */
  plan?: SyncDevicePlan,
  /**
   * The run under way, or the last.
   */
  run?: SyncDeviceRun,
  /**
   * The plays read from it.
   */
  plays?: SyncDevicePlayCounts,
  /**
   * The device.
   */
  deviceId: string,
  /**
   * What sort it is.
   */
  kind: SyncDeviceKind,
  /**
   * The software it is synced through.
   */
  family: SyncDeviceFamily,
  /**
   * Its name.
   */
  name: string,
  /**
   * Its picture.
   */
  icon: SyncDeviceIcon,
  /**
   * Whether it is Ritornel's yet.
   */
  setup: SyncDeviceSetup,
  /**
   * Whether it is here.
   */
  connection: SyncDeviceConnection,
  /**
   * What Ritornel is doing with it.
   */
  activity: SyncDeviceActivity,
  /**
   * Whether it asks for anything.
   */
  attention: SyncDeviceAttention,
  /**
   * What a sync would copy to it, where a plan says.
   */
  toCopyBytes?: number,
  /**
   * What a sync would do, where a plan says.
   */
  counts?: SyncDeviceCounts,
  /**
   * Its last run.
   */
  lastSync?: SyncDeviceLastSync,
  /**
   * When its plays must be read by to be sent.
   */
  connectByMs?: number,
  /**
   * Moves with anything said of the device, a run's progress included.
   */
  deviceRevision: number,
};

/**
 * The result of `devices.eject` and `devices.forget`: the receipt. Once
 * `devices.eject` answers, the device is safe to unplug.
 */
export type SyncDeviceDone = {
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * The encoder a format is made with.
 */
export type SyncDeviceEncoder = {
  /**
   * Its program.
   */
  family: string,
  /**
   * Its build.
   */
  version: string,
};

/**
 * What is known of a device.
 */
export type SyncDeviceFacts = {
  /**
   * Its model.
   */
  model?: string,
  /**
   * Its firmware.
   */
  firmware?: string,
  /**
   * Its filesystem.
   */
  filesystem?: string,
  /**
   * Its size.
   */
  capacityBytes?: number,
  /**
   * How many tracks of Ritornel's are on it.
   */
  tracks: number,
  /**
   * How many albums those are of.
   */
  albums: number,
  /**
   * Where a folder is on its own server: said by that server alone, to a
   * session that holds `folders:manage`.
   */
  path?: string,
  /**
   * The folder Ritornel writes in, under the storage root.
   */
  musicRoot: string,
};

/**
 * The kind of software a device is synced through.
 */
export type SyncDeviceFamily = "folder" | "rockbox" | "zune";

/**
 * The figures of a plan.
 */
export type SyncDeviceFigures = {
  /**
   * What is copied.
   */
  toCopyBytes: number,
  /**
   * What is free after it.
   */
  freeAfterBytes: number,
  /**
   * How long it takes.
   */
  estimatedMs: number,
  /**
   * Whether every size is known.
   */
  exact: boolean,
  /**
   * What share of the bytes is estimated, from 0 to 1.
   */
  estimatedShare: number,
};

/**
 * What is done with a lossless master. Lossy masters are always sent as they
 * are and never encoded again.
 */
export type SyncDeviceFormat = { "kind": "lossless",
  /**
   * What is done with a lossless master above 16 bits or 44.1 kHz.
   */
  hiRes: SyncDeviceHiRes, } | { "kind": "encode",
  /**
   * The encoder's settings.
   */
  target: SyncDeviceLossyTarget,
};

/**
 * One format on offer, and what the device's rules come to in it.
 */
export type SyncDeviceFormatOffer = {
  /**
   * The format.
   */
  format: SyncDeviceFormat,
  /**
   * The encoder it needs, where it needs one.
   */
  encoder?: SyncDeviceEncoder,
  /**
   * What the rules come to in it.
   */
  estimatedBytes: number,
  /**
   * Whether they fit.
   */
  fits: boolean,
  /**
   * How far they are from fitting, when they do not.
   */
  overBytes?: number,
  /**
   * How long a sync in it takes.
   */
  estimatedMs: number,
};

/**
 * The result of `devices.formats`.
 */
export type SyncDeviceFormats = {
  /**
   * Each format the hub can make and the device plays.
   */
  formats: Array<SyncDeviceFormatOffer>,
};

/**
 * What the rows of `devices.actions` and `devices.music` are grouped by.
 */
export type SyncDeviceGroupBy = "album" | "artist" | "track" | "rule";

/**
 * One group of `devices.actions`.
 */
export type SyncDeviceGroupRow = {
  /**
   * The group: the same for as long as its plan or run is.
   */
  groupId: string,
  /**
   * The group it is in.
   */
  parentId?: string,
  /**
   * What its actions do, where they all do the same.
   */
  kind?: SyncDeviceActionKind,
  /**
   * Why, where they are all there for the same reason.
   */
  reason?: SyncDeviceActionReason,
  /**
   * The title.
   */
  title: string | null,
  /**
   * The artist.
   */
  artist: string | null,
  /**
   * The cover for album groups, or the artist's portrait (falling back to a
   * track's cover) for artist groups.
   */
  artId?: string,
  /**
   * How many tracks are in it.
   */
  tracks: number,
  /**
   * How many the album has, for a group that is one.
   */
  albumTracks?: number,
  /**
   * Its bytes.
   */
  bytes: number,
  /**
   * How many of its bytes are written.
   */
  bytesDone: number,
  /**
   * Where it is.
   */
  state: SyncDeviceActionState,
};

/**
 * What is done with a lossless master above 16 bits or 44.1 kHz.
 */
export type SyncDeviceHiRes = "as_is" | "cd";

/**
 * How a file is made.
 */
export type SyncDeviceHow = "as_is" | "encode" | "resample";

/**
 * A device's picture. A key is a short lowercase word path, such as
 * `player.ipod_video.black`. A client draws the default for one it does
 * not know.
 */
export type SyncDeviceIcon = {
  /**
   * The one chosen, or `null` for the default.
   */
  key: string | null,
  /**
   * The family's for this model.
   */
  default: string,
};

/**
 * What sort of thing the library is synced to.
 */
export type SyncDeviceKind = "player" | "folder";

/**
 * The last run of a device.
 */
export type SyncDeviceLastSync = {
  /**
   * When it ended, in Unix milliseconds.
   */
  atMs: number,
  /**
   * How.
   */
  outcome: SyncDeviceOutcome,
  /**
   * How many actions are done.
   */
  actionsDone: number,
  /**
   * How many actions there are (`actionsDone + actionsFailed` may be less
   * when actions were skipped or left in doubt).
   */
  actionsTotal: number,
  /**
   * How many actions failed.
   */
  actionsFailed: number,
  /**
   * How many bytes were written.
   */
  bytesDone: number,
  /**
   * How many bytes there were to write.
   */
  bytesTotal: number,
};

/**
 * Which clock a device writes its play log in.
 */
export type SyncDeviceLogClock = "local" | "utc";

/**
 * Whether a device logs what it plays.
 */
export type SyncDeviceLogging = "on" | "off" | "unknown";

/**
 * Lossy output codec and its encoder options for a synced device.
 */
export type SyncDeviceLossyTarget = { "codec": "mp3",
  /**
   * Quality preset or constant bitrate.
   */
  mode: Mp3, } | { "codec": "opus",
  /**
   * Target bitrate in kbps.
   */
  bitrateKbps: number,
  /**
   * Encoder effort from 0 to 10.
   */
  complexity: number,
  /**
   * Bitrate control mode.
   */
  vbr: Vbr,
};

/**
 * How a device is connected, where that changes what it is good for.
 */
export type SyncDeviceMode = "rockbox_usb" | "disk_mode" | "mtpz";

/**
 * The result of `devices.music`.
 */
export type SyncDeviceMusic = {
  /**
   * The device's revision when this page was read. A mismatch with another
   * page or `devices.get` means state moved; re-read on the next `music`
   * event rather than retrying in a loop until equal.
   */
  deviceRevision: number,
  /**
   * How many rows there are.
   */
  total: number,
  /**
   * The index of the first row in `rows`.
   */
  offset: number,
  /**
   * The rows, in order.
   */
  rows: Array<SyncDeviceMusicRow>,
};

/**
 * One group of `devices.music`.
 */
export type SyncDeviceMusicGroupRow = {
  /**
   * The group: the same for as long as what it names is.
   */
  groupId: string,
  /**
   * The group it is in.
   */
  parentId?: string,
  /**
   * The title.
   */
  title: string | null,
  /**
   * The artist.
   */
  artist: string | null,
  /**
   * The cover for album groups, or the artist's portrait (falling back to a
   * track's cover) for artist groups.
   */
  artId?: string,
  /**
   * How many tracks on the device are in it.
   */
  tracks: number,
  /**
   * How many the album has, for a group that is one.
   */
  albumTracks?: number,
  /**
   * Its bytes on the device.
   */
  bytes: number,
  /**
   * What is still to be done to this group, pending adds for tracks of the
   * same group included, where anything is pending.
   */
  pending?: SyncDevicePendingChange,
};

/**
 * The params of `devices.music`.
 */
export type SyncDeviceMusicParams = {
  /**
   * The device.
   */
  deviceId: string,
  /**
   * What the rows are grouped by. Left out, each row is a track. With
   * `rule`, each track is placed in the first current rule that claims
   * it, or in a group of its own when no current rule does.
   */
  groupBy?: SyncDeviceGroupBy,
  /**
   * The group whose track rows are read. Left out, the outermost rows are.
   * Expanding a group always returns its tracks.
   */
  parentId?: string,
  /**
   * The index of the first row.
   */
  offset: number,
  /**
   * How many rows, at most 500.
   */
  limit: number,
};

/**
 * One row of `devices.music`.
 */
export type SyncDeviceMusicRow = { "row": "group" } & SyncDeviceMusicGroupRow | { "row": "track" } & SyncDeviceMusicTrackRow;

/**
 * One track of `devices.music`: a track Ritornel wrote that is on the device.
 *
 * There is at most one row per canonical appearance (`appearanceId`). If two
 * files are of one appearance, their bytes are summed and the newest
 * `writtenAtMs` is reported.
 */
export type SyncDeviceMusicTrackRow = {
  /**
   * The canonical appearance (unique across rows of a device).
   */
  appearanceId: string,
  /**
   * The group it is in.
   */
  parentId?: string,
  /**
   * The title.
   */
  title: string | null,
  /**
   * The artist.
   */
  artist: string | null,
  /**
   * The album.
   */
  album?: string,
  /**
   * The cover.
   */
  artId?: string,
  /**
   * The disc number.
   */
  discNumber?: number,
  /**
   * The track number.
   */
  trackNumber?: number,
  /**
   * Its bytes on the device.
   */
  bytes: number,
  /**
   * When it was last written to the device.
   */
  writtenAtMs: number,
  /**
   * What is still to be done to this track, where anything is pending.
   */
  pending?: SyncDevicePendingChange,
};

/**
 * Why a play read from a device is not sent.
 */
export type SyncDeviceNotSent = "too_old" | "undated" | "clock_wrong" | "scrobbling_off" | "unmatched";

/**
 * What happens when a removable device is attached.
 */
export type SyncDeviceOnConnect = "nothing" | "ask" | "sync";

/**
 * What happens to an always-present folder when the library changes.
 */
export type SyncDeviceOnLibraryChange = "nothing" | "sync";

/**
 * How a run ended.
 */
export type SyncDeviceOutcome = "complete" | "cut_off" | "failed_in_part" | "failed" | "stopped" | "not_started";

/**
 * The params of `devices.unmanaged` and `devices.plays`.
 */
export type SyncDevicePageParams = {
  /**
   * The device.
   */
  deviceId: string,
  /**
   * The index of the first row.
   */
  offset: number,
  /**
   * How many rows, at most 500.
   */
  limit: number,
};

/**
 * The params of a call about one device.
 */
export type SyncDeviceParams = {
  /**
   * The device.
   */
  deviceId: string,
};

/**
 * What is still to be done to a row of `devices.music` by the run under way,
 * or by the current plan when no run is under way (never an ended run).
 *
 * Counts actions of kind `add`, `replace`, `retag` or `remove`; during a run
 * under way, counts only those still in `waiting`, `preparing`, `copying` or
 * `verifying`. Conflicts, blocked actions, cut tracks, and run actions that
 * are `done`, `failed`, `in_doubt` or `skipped` are excluded. On a group row,
 * pending `add` actions for tracks belonging to the same group that are not
 * yet on the device are included, so `tracks` may count tracks not yet in the
 * group's `tracks` total.
 */
export type SyncDevicePendingChange = {
  /**
   * What it does, where every pending action in the row does the same.
   */
  kind?: SyncDeviceActionKind,
  /**
   * Why, where every pending action in the row is for the same reason.
   */
  reason?: SyncDeviceActionReason,
  /**
   * How many tracks have a pending action.
   */
  tracks: number,
};

/**
 * What the next sync would do.
 */
export type SyncDevicePlan = {
  /**
   * Moves only when what the plan is worked out from does: the library,
   * the settings, the inventory.
   */
  planRevision: number,
  /**
   * Whether it is from an inventory taken now.
   */
  basis: SyncDeviceBasis,
  /**
   * Its figures.
   */
  figures: SyncDeviceFigures,
  /**
   * Its figures with replaces for tags or a picture alone left out.
   */
  figuresSkippingRetags: SyncDeviceFigures,
  /**
   * What all rules want together before any space cut and after `exclude`
   * rules, each album and track counted once.
   */
  wanted: SyncDeviceAmount,
  /**
   * Whether all of it fits.
   */
  fits: boolean,
  /**
   * What does not.
   */
  cut: SyncDeviceAmount,
  /**
   * What it does.
   */
  counts: SyncDeviceCounts,
  /**
   * How many tracks have yet to be encoded.
   */
  encodesNeeded: number,
  /**
   * How many that are to be sent are encoded already.
   */
  encodesCached: number,
  /**
   * What it does for each rule.
   */
  byRule: Array<SyncDeviceByRule>,
};

/**
 * A play read from a device.
 */
export type SyncDevicePlay = {
  /**
   * The track, where it matched one.
   */
  appearanceId?: string,
  /**
   * The track's title.
   */
  title?: string,
  /**
   * The track's artist.
   */
  artist?: string,
  /**
   * The path the device logged, where it matched no track.
   */
  path?: string,
  /**
   * The cover.
   */
  artId?: string,
  /**
   * When it began, worked out from its end, where that can be trusted.
   */
  atMs?: number,
  /**
   * Earliest instant the play could have happened, where it is undated.
   */
  notBeforeMs?: number,
  /**
   * Latest instant the play could have happened, where it is undated.
   */
  notAfterMs?: number,
  /**
   * What became of sending it.
   */
  delivery: SyncDeviceDelivery,
};

/**
 * The plays read from a device, counted.
 */
export type SyncDevicePlayCounts = {
  /**
   * When they were last read.
   */
  lastReadMs?: number,
  /**
   * How many there are.
   */
  count: number,
  /**
   * How many came to each delivery.
   */
  deliveries: Array<SyncDeviceDeliveryCount>,
};

/**
 * The result of `devices.plays`.
 */
export type SyncDevicePlays = {
  /**
   * How many plays there are.
   */
  total: number,
  /**
   * The index of the first in `plays`.
   */
  offset: number,
  /**
   * The plays, newest first.
   */
  plays: Array<SyncDevicePlay>,
};

/**
 * What a device said of itself.
 */
export type SyncDeviceProbe = {
  /**
   * When it was read.
   */
  readAtMs: number,
  /**
   * Whether it logs what it plays.
   */
  logging: SyncDeviceLogging,
  /**
   * Its clock, where it shows one.
   */
  clock?: SyncDeviceClock,
  /**
   * Anything else to know.
   */
  notes: Array<SyncDeviceProbeNote>,
};

/**
 * An informational note a device or its hub reported during a probe.
 */
export type SyncDeviceProbeNote = "database_manual" | "sidecars_present";

/**
 * What keeps a device that is there from being reached.
 */
export type SyncDeviceProblem = {
  /**
   * Why.
   */
  reason: SyncDeviceProblemReason,
};

/**
 * Why a device that is there cannot be reached.
 */
export type SyncDeviceProblemReason = "root_unbound" | "unsupported_driver";

/**
 * What a folder is for, which sets what it starts with.
 */
export type SyncDevicePurpose = "car_stereo" | "phone" | "other_player" | "plain_copy";

/**
 * What a plan replaces, by why.
 */
export type SyncDeviceReplaceCounts = {
  /**
   * The tags changed.
   */
  tags: SyncDeviceCount,
  /**
   * The picture changed.
   */
  cover: SyncDeviceCount,
  /**
   * The audio changed.
   */
  audio: SyncDeviceCount,
  /**
   * The format changed.
   */
  format: SyncDeviceCount,
};

/**
 * A choice on one conflict.
 */
export type SyncDeviceResolution = {
  /**
   * The conflict.
   */
  actionId: string,
  /**
   * The device's file as it was shown.
   */
  signature: string,
  /**
   * The choice.
   */
  choice: SyncDeviceChoice,
};

/**
 * What a rule does.
 */
export type SyncDeviceRole = "in_order" | "always" | "exclude";

/**
 * How much room a device has.
 */
export type SyncDeviceRoom = {
  /**
   * Its size.
   */
  capacityBytes: number,
  /**
   * The most an always-present folder may hold, where it is set.
   */
  limitBytes?: number,
  /**
   * What is kept free.
   */
  reserveBytes: number,
  /**
   * What its bytes are now.
   */
  now: SyncDeviceSpace,
  /**
   * What they are after the plan.
   */
  after?: SyncDeviceSpace,
  /**
   * How far the plan is from fitting, when it does not.
   */
  overBytes?: number,
  /**
   * Whether it was measured now.
   */
  basis: SyncDeviceBasis,
};

/**
 * One row of `devices.actions`.
 */
export type SyncDeviceRow = { "row": "group" } & SyncDeviceGroupRow | { "row": "track" } & SyncDeviceTrackRow;

/**
 * One rule, with what it comes to.
 */
export type SyncDeviceRule = {
  /**
   * What of it does not fit.
   */
  cut: SyncDeviceAmount,
  /**
   * The rule. A new one's is made by the client.
   */
  ruleId: string,
  /**
   * What it does.
   */
  role: SyncDeviceRole,
  /**
   * What its query is over: albums or songs.
   */
  list: ListKind,
  /**
   * What it names, in order: a query as `list.open` takes one.
   */
  query: Query,
  /**
   * What it is cut by.
   */
  unit: SyncDeviceUnit,
  /**
   * How many rows of the query it takes, from the first.
   */
  limit?: number,
  /**
   * Albums.
   */
  albums: number,
  /**
   * Tracks.
   */
  tracks: number,
  /**
   * Bytes, in the device's format.
   */
  bytes: number,
};

/**
 * One rule of what a device holds, as it is set.
 */
export type SyncDeviceRuleSpec = {
  /**
   * The rule. A new one's is made by the client.
   */
  ruleId: string,
  /**
   * What it does.
   */
  role: SyncDeviceRole,
  /**
   * What its query is over: albums or songs.
   */
  list: ListKind,
  /**
   * What it names, in order: a query as `list.open` takes one.
   */
  query: Query,
  /**
   * What it is cut by.
   */
  unit: SyncDeviceUnit,
  /**
   * How many rows of the query it takes, from the first.
   */
  limit?: number,
};

/**
 * A run of a device.
 */
export type SyncDeviceRun = {
  /**
   * The run.
   */
  runId: string,
  /**
   * Its job, which `jobs.cancel` stops.
   */
  jobId: string,
  /**
   * Whether it goes on.
   */
  state: SyncDeviceRunState,
  /**
   * Its steps, in order.
   */
  steps: Array<SyncDeviceStep>,
  /**
   * How it ended.
   */
  outcome?: SyncDeviceOutcome,
  /**
   * Why it failed, was cut off, or did not start, where known.
   */
  error?: SyncDeviceRunError,
  /**
   * How many actions are done.
   */
  actionsDone: number,
  /**
   * How many actions there are (`actionsDone + actionsFailed` may be less
   * while actions remain or when actions were skipped or left in doubt).
   */
  actionsTotal: number,
  /**
   * How many actions failed.
   */
  actionsFailed: number,
  /**
   * How many bytes are written.
   */
  bytesDone: number,
  /**
   * How many there are to write.
   */
  bytesTotal: number,
  /**
   * How fast it goes, once that is known.
   */
  rateBytesPerSec?: number,
  /**
   * How long is left, once that is known.
   */
  etaMs?: number,
  /**
   * The rows being worked on.
   */
  working: Array<SyncDeviceTrackRow>,
};

/**
 * Why a run failed, was cut off, or did not start, with optional detail.
 */
export type SyncDeviceRunError = {
  /**
   * Machine-readable reason.
   */
  code: SyncDeviceRunErrorCode,
  /**
   * Extra context, shown only to sessions holding `folders:manage`.
   */
  detail?: string,
};

/**
 * Why a run failed, was cut off, or did not start.
 */
export type SyncDeviceRunErrorCode = "cut_off" | "plan_stale" | "log_too_long" | "begin_again" | "does_not_fit" | "bad_rule" | "replay_gain_unread" | "never_read" | "forgotten" | "read_failed" | "device" | "not_authorised" | "write_failed" | "engine";

/**
 * Whether a run goes on.
 */
export type SyncDeviceRunState = "running" | "stopping" | "ended";

/**
 * A device's settings.
 */
export type SyncDeviceSettings = {
  /**
   * Its format.
   */
  format: SyncDeviceFormat,
  /**
   * What a folder is for.
   */
  folderPurpose?: SyncDevicePurpose,
  /**
   * The longest side of an embedded picture, or `null` for none.
   */
  coverPx: number | null,
  /**
   * Whether an MP3 also ends in an ID3v1 tag.
   */
  id3v1: boolean,
  /**
   * What is kept free, or `null` for the larger of 1% and 256 MB.
   */
  reserveBytes: number | null,
  /**
   * The most an always-present folder may hold, or `null` for no cap.
   */
  limitBytes: number | null,
  /**
   * What happens when what is wanted does not fit.
   */
  whenFull: SyncDeviceWhenFull,
  /**
   * What happens when a removable device is attached.
   */
  onConnect?: SyncDeviceOnConnect,
  /**
   * What happens to an always-present folder when the library changes.
   */
  onLibraryChange?: SyncDeviceOnLibraryChange,
  /**
   * Whether its plays are read.
   */
  readPlays: boolean,
  /**
   * Whether the plays read are scrobbled.
   */
  scrobblePlays: boolean,
  /**
   * Which clock its play log is written in. Omitted for devices that keep no
   * play log.
   */
  logClock?: SyncDeviceLogClock,
  /**
   * After how many days away it is asked for, or `null` for never.
   */
  remindAfterDays: number | null,
};

/**
 * Whether a device is Ritornel's yet.
 */
export type SyncDeviceSetup = "new" | "ignored" | "ready";

/**
 * What a device's bytes are, at one moment.
 */
export type SyncDeviceSpace = {
  /**
   * In files Ritornel wrote.
   */
  managedBytes: number,
  /**
   * In anything else.
   */
  unmanagedBytes: number,
  /**
   * Free.
   */
  freeBytes: number,
};

/**
 * How fast a device's connection is.
 */
export type SyncDeviceSpeed = "full" | "high" | "super";

/**
 * What starting `devices.sync` allows and requires right now.
 */
export type SyncDeviceStart = {
  /**
   * Whether `devices.sync` may be called for the current plan now.
   */
  canSync: boolean,
  /**
   * Whether `devices.sync` requires `beginAgain: true` (a new device, or
   * one whose marker is missing, foreign, or ahead of the library).
   */
  requiresBeginAgain: boolean,
  /**
   * Whether `devices.sync` requires `acceptCut: true` because what is
   * wanted does not fit and `whenFull` is `ask`.
   */
  requiresAcceptCut: boolean,
};

/**
 * The result of `devices.sync`: the receipt, the run and its job.
 */
export type SyncDeviceStarted = {
  /**
   * The run.
   */
  runId: string,
  /**
   * Its job.
   */
  job: Job,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * A step of a run, and where it is.
 */
export type SyncDeviceStep = {
  /**
   * The step.
   */
  step: SyncDeviceStepName,
  /**
   * Where it is.
   */
  state: SyncDeviceStepState,
};

/**
 * One step of a run.
 */
export type SyncDeviceStepName = "read" | "plan" | "begin_again" | "copy" | "finish";

/**
 * Where a step of a run is.
 */
export type SyncDeviceStepState = "to_come" | "running" | "done";

/**
 * The params of `devices.sync`.
 */
export type SyncDeviceSyncParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * The device.
   */
  deviceId: string,
  /**
   * The plan that was shown. A run that comes to another ends as
   * `plan_stale`.
   */
  planRevision: number,
  /**
   * Begins a fresh epoch of the device's storage, treating every file
   * already on the device as unmanaged (existing files at matching paths
   * will block until moved or removed). Required for a device that is new,
   * for one whose marker is gone or names another root, and for one whose
   * record the library is behind (`record_behind`), which keeps its
   * settings and rules. Refused as `invalid` for any other.
   */
  beginAgain?: boolean,
  /**
   * That a plan that does not fit is cut. Required for one, where the
   * device asks.
   */
  acceptCut?: boolean,
  /**
   * Whether replaces for tags or a picture alone wait for another day.
   */
  skipRetags?: boolean,
};

/**
 * One track of `devices.actions`.
 */
export type SyncDeviceTrackRow = {
  /**
   * The action: the same for as long as its plan or run is.
   */
  actionId: string,
  /**
   * The group it is in.
   */
  parentId?: string,
  /**
   * What it does.
   */
  kind: SyncDeviceActionKind,
  /**
   * Why.
   */
  reason: SyncDeviceActionReason,
  /**
   * The rule that wants it.
   */
  ruleId?: string,
  /**
   * The title.
   */
  title: string | null,
  /**
   * The artist.
   */
  artist: string | null,
  /**
   * The cover.
   */
  artId?: string,
  /**
   * The master's format.
   */
  from?: Format,
  /**
   * The format sent.
   */
  to?: Format,
  /**
   * How its file is made.
   */
  how?: SyncDeviceHow,
  /**
   * Its bytes.
   */
  bytes: number,
  /**
   * Where it is.
   */
  state: SyncDeviceActionState,
  /**
   * How many of its bytes are written.
   */
  bytesDone: number,
  /**
   * How it failed.
   */
  error?: SyncDeviceActionError,
  /**
   * What conflicts.
   */
  conflict?: SyncDeviceConflict,
};

/**
 * What a rule is cut by when not all of it fits.
 */
export type SyncDeviceUnit = "albums" | "tracks";

/**
 * The result of `devices.unmanaged`.
 */
export type SyncDeviceUnmanaged = {
  /**
   * How many files there are.
   */
  total: number,
  /**
   * The index of the first in `files`.
   */
  offset: number,
  /**
   * The files, by path.
   */
  files: Array<SyncDeviceUnmanagedFile>,
};

/**
 * A file on a device that Ritornel did not write.
 */
export type SyncDeviceUnmanagedFile = {
  /**
   * Its path under the storage root.
   */
  path: string,
  /**
   * Its size.
   */
  bytes: number,
  /**
   * When it was last changed, as the device says.
   */
  modifiedMs?: number,
};

/**
 * The result of a command that changes a device: the receipt, and the
 * device as it then is.
 */
export type SyncDeviceUpdated = {
  /**
   * The device.
   */
  device: SyncDevice,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * What happens when what is wanted does not fit.
 */
export type SyncDeviceWhenFull = "ask" | "fill";

/**
 * What an event on the `devices` topic carries: at most four a second for
 * one device.
 */
export type SyncDevicesEvent = {
  /**
   * The device.
   */
  deviceId: string,
  /**
   * Its revision after the change.
   */
  deviceRevision: number,
  /**
   * What changed, each once.
   */
  changed: Array<SyncDeviceChange>,
  /**
   * The run under way, whole.
   */
  run?: SyncDeviceRun,
};

/**
 * The result of `devices.list`.
 */
export type SyncDevicesList = {
  /**
   * Every device that is not forgotten.
   */
  devices: Array<SyncDevice>,
};

/**
 * What a sync of an account's history read and stored.
 */
export type SyncSummary = {
  /**
   * Scrobbles read.
   */
  read: number,
  /**
   * Of those, the ones that were new.
   */
  new: number,
  /**
   * Scrobbles stored before that Last.fm no longer lists. They stay.
   */
  gone: number,
  /**
   * How many scrobbles Last.fm counts in the account's whole history.
   */
  sourceTotal?: number,
  /**
   * How many this library holds, once the sync has ended.
   */
  stored?: number,
  /**
   * Tracks loved now.
   */
  loved?: number,
  /**
   * Tracks whose binding changed when every track was judged again at
   * the end: newly bound, moved to another recording, or released.
   */
  matchedAfter: number,
};

/**
 * The durability and architectural role of a database table or view.
 */
export type TableLayer = "evidence" | "decision" | "bookkeeping" | "rebuildable";

/**
 * Whether a schema object is a regular table or a view.
 */
export type TableObjectKind = "table" | "view";

/**
 * The result of `inspect.table`: one page of redacted rows.
 */
export type TablePage = {
  /**
   * Database queried.
   */
  db: InspectDb,
  /**
   * Table or view queried.
   */
  table: string,
  /**
   * Architectural durability layer.
   */
  layer: TableLayer,
  /**
   * Column definitions in row-cell order.
   */
  columns: Array<ColumnSchema>,
  /**
   * Total matching rows in the table.
   */
  total: number,
  /**
   * Offset of the first returned row.
   */
  offset: number,
  /**
   * Effective page limit.
   */
  limit: number,
  /**
   * Whether the page stopped before reaching `limit` to stay within the
   * response byte budget; callers advance `offset` by `rows.len()`.
   */
  truncated: boolean,
  /**
   * Rows as positional JSON cell arrays matching `columns`.
   */
  rows: Array<Array<JsonValue>>,
};

/**
 * Schema and row summary for one table or view.
 */
export type TableSchema = {
  /**
   * The table or view's name.
   */
  name: string,
  /**
   * Whether this object is a table or a view.
   */
  kind: TableObjectKind,
  /**
   * Architectural durability layer.
   */
  layer: TableLayer,
  /**
   * Whether `inspect.table` permits reading rows from this table.
   */
  browsable: boolean,
  /**
   * Current row count, when cheaply readable.
   */
  rowCount?: number,
  /**
   * Columns in declaration order.
   */
  columns: Array<ColumnSchema>,
  /**
   * Secondary and unique indexes on this table.
   */
  indexes: Array<IndexSchema>,
  /**
   * Trigger names attached to this table.
   */
  triggers: Array<string>,
};

/**
 * Output codec and its encoder options.
 */
export type Target = { "codec": "mp3",
  /**
   * Quality preset or constant bitrate.
   */
  mode: Mp3, } | { "codec": "opus",
  /**
   * Target bitrate in kbps.
   */
  bitrateKbps: number,
  /**
   * Encoder effort from 0 to 10.
   */
  complexity: number,
  /**
   * Bitrate control mode.
   */
  vbr: Vbr, } | { "codec": "flac",
};

/**
 * What a tier joins.
 */
export type TierJoins = {
  /**
   * The tier.
   */
  tier: StreamTier,
  /**
   * Scrobbles it joins as a stream's own.
   */
  joined: number,
  /**
   * Scrobbles it joins as a second report of a stream that has one.
   */
  second: number,
};

/**
 * A named permission bundle used as a starting point when issuing a token.
 *
 * Separate from [`crate::ServerRole`] (whether a server is a hub or satellite).
 */
export type TokenRole = "owner" | "personal" | "player" | "guest" | "monitor";

/**
 * What a client can subscribe to.
 */
export type Topic = "servers" | "players" | "jobs" | "library" | "list" | "playback" | "progress" | "queue" | "devices";

/**
 * The params of `events.subscribe` and `events.unsubscribe`.
 */
export type TopicsParams = {
  /**
   * The selected player. Omitted for this server's own player.
   */
  player?: string,
  /**
   * The topics to add or to remove. Naming one twice, adding one the
   * session has, or removing one it has not, changes nothing.
   */
  topics: Array<Topic>,
};

/**
 * One copy of a track: which server has it, and its format.
 */
export type TrackCopy = {
  /**
   * The server that has it. `servers.list` says whether it can be
   * reached.
   */
  server: string,
  /**
   * Which copy it is.
   */
  role: CopyRole,
  /**
   * The codec, such as `flac` or `mp3`.
   */
  codec: string,
  /**
   * Whether it is lossless.
   */
  lossless: boolean,
  /**
   * Bits a sample, for a format that has them.
   */
  bitDepth: number | null,
  /**
   * Samples a second.
   */
  sampleRateHz: number,
  /**
   * The bit rate, for a lossy format.
   */
  bitrateKbps: number | null,
};

/**
 * The result of `tracks.get`: one track, its plays and its loves.
 */
export type TrackDetail = {
  /**
   * The track.
   */
  trackId: string,
  /**
   * Its recording.
   */
  recordingId: string,
  /**
   * The title.
   */
  title?: string,
  /**
   * The artist credit.
   */
  artist?: string,
  /**
   * The album.
   */
  album?: string,
  /**
   * Plays of its recording that count, from every source.
   */
  plays: number,
  /**
   * The last of them.
   */
  lastPlayed?: number,
  /**
   * The loves in force.
   */
  loves: Array<TrackLove>,
};

/**
 * The params of `tracks.get`.
 */
export type TrackGetParams = {
  /**
   * The track.
   */
  trackId: string,
};

/**
 * The result of `history.track`: what Lean back says about the song that
 * is playing and its record, one fact at a time ("History tab and Lean
 * back" in docs/internals/desktop.md).
 *
 * It counts as a page does: the plays that count and are not excluded, of
 * songs the library has bound them to. The song's are the plays of its
 * recording, wherever it was heard; the record's are those heard from one
 * of its versions. A song with no such plays has no facts, and a client
 * shows its title and artist alone.
 */
export type TrackHistory = {
  /**
   * The facts, in the order they are shown.
   */
  facts: Array<Fact>,
  /**
   * The library revision this was read at.
   */
  libraryRevision: number,
};

/**
 * The params of `history.track`.
 */
export type TrackHistoryParams = {
  /**
   * The track: the appearance that is playing, which names its song and
   * its record.
   */
  appearanceId: string,
};

/**
 * A love that reaches a track.
 */
export type TrackLove = {
  /**
   * Who said it: a service and account, as `lastfm:name`, or `you`.
   */
  by: string,
  /**
   * When.
   */
  at: number,
};

/**
 * What a track shows: one appearance's displayed fields.
 */
export type TrackSummary = {
  /**
   * The track appearance.
   */
  appearanceId: string,
  /**
   * Its recording.
   */
  recordingId?: string,
  /**
   * Its release. Left out for a loose file.
   */
  releaseId?: string,
  /**
   * The title.
   */
  title?: string,
  /**
   * The artist credit, as one string.
   */
  artist?: string,
  /**
   * The album's title.
   */
  album?: string,
  /**
   * The disc number.
   */
  discNumber?: number,
  /**
   * The track number.
   */
  trackNumber?: number,
  /**
   * The length.
   */
  durationMs?: number,
  /**
   * The cover of its release.
   */
  artId?: string,
  /**
   * The listener's stars for its recording, 0 to 100, ten to the half
   * star. Left out when it has none.
   */
  rating?: number,
  /**
   * Whether its recording is loved, here or at a service.
   */
  loved: boolean,
};

/**
 * Why no copy of an appearance can be sent.
 */
export type TranscodeBlocked = "no_source" | "no_format" | "no_encoder";

/**
 * What came of one appearance of a batch.
 */
export type TranscodeItem = {
  /**
   * Appearance requested by the caller.
   */
  appearanceId: string, } & ({ "outcome": "encoded",
  /**
   * BLAKE3 cache key, encoded as 64 hexadecimal digits.
   */
  key: string,
  /**
   * Exact length of the published file.
   */
  sizeBytes: number,
  /**
   * BLAKE3 digest of the entire file.
   */
  fileHash: string,
  /**
   * BLAKE3 of the first and last MiB, counting overlapping bytes once.
   */
  sampledHash: string, } | { "outcome": "passed_through" } | { "outcome": "blocked",
  /**
   * Why.
   */
  reason: TranscodeBlocked, } | { "outcome": "failed",
  /**
   * What the server said.
   */
  reason: string, });

/**
 * Encode a batch into the hub's cache.
 */
export type TranscodeParams = {
  /**
   * Client-generated command ID, reused on retry.
   */
  idempotencyKey: string,
  /**
   * One to 128 track appearance IDs, in result order.
   */
  appearances: Array<string>,
  /**
   * Name of the configured profile.
   */
  profile: string,
};

/**
 * Evict all currently unpinned entries on the hub.
 */
export type TranscodePruneParams = {
  /**
   * Client-generated command ID, reused on retry.
   */
  idempotencyKey: string,
};

/**
 * Effective encoder settings and the local cache index at the time of the call.
 */
export type TranscodeStatus = {
  /**
   * Available external encoders. A master sent as it is needs no program.
   */
  encoders: Array<EncoderCapability>,
  /**
   * Built-ins overlaid by the winning profile table. The source identifies the overlay.
   */
  profiles: Setting<{ [key in string]: Profile }>,
  /**
   * Maximum number of simultaneous encode or tagging tasks.
   */
  workers: Setting<number>,
  /**
   * Maximum cache size in bytes, subject to active pins.
   */
  budgetBytes: Setting<number>,
  /**
   * Bytes occupied by indexed encodes.
   */
  usedBytes: number,
  /**
   * Number of indexed encodes.
   */
  derivatives: number,
};

/**
 * The params of `corrections.undo`.
 */
export type UndoParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * The answers to undo, all in one write or none.
   */
  answers: Array<string>,
};

/**
 * Opus rate control mode.
 */
export type Vbr = "variable" | "constrained" | "hard_cbr";

/**
 * The versions a status reports.
 */
export type Versions = {
  /**
   * The server program.
   */
  server: string,
  /**
   * The [contract version](crate::CONTRACT_VERSION) it speaks.
   */
  contract: number,
  /**
   * The SQLite it is built with.
   */
  sqlite: string,
  /**
   * The newest migration `server.db` has had applied.
   */
  serverSchema: number,
  /**
   * The newest migration `library.db` has had applied. It is left out
   * when the server holds no library.
   */
  librarySchema?: number,
};

/**
 * The params of a call that names only a view: `list.sections` and
 * `list.close`.
 */
export type ViewParams = {
  /**
   * The view.
   */
  view: string,
};

/**
 * How changes to a watched folder are noticed.
 */
export type WatchState = "watching" | "polling" | "offline";

/**
 * How a hub notices changes to its folders: it watches them, rescans a
 * music root or imports a picture folder once changes settle, and rescans
 * on a timer as well. See "Watching" in docs/internals/identity.md.
 */
export type WatchStatus = {
  /**
   * Whether this server is noticing changes on its own now.
   */
  on: boolean,
  /**
   * Whether watching is turned on for this machine, by
   * `library.setWatching`. It is on until turned off. Watching also
   * needs this server to be the hub, and a run that watches.
   */
  enabled: boolean,
  /**
   * Why it is not, when it is not.
   */
  off?: string,
  /**
   * Each folder it watches, or would.
   */
  folders: Array<WatchedFolder>,
};

/**
 * A folder a hub watches.
 */
export type WatchedFolder = {
  /**
   * The root's name.
   */
  name: string,
  /**
   * What the folder holds.
   */
  kind: WatchedKind,
  /**
   * How changes to it are noticed.
   */
  state: WatchState,
  /**
   * Why it is rescanned on a timer alone, when it is.
   */
  detail?: string,
  /**
   * When the oldest change not yet taken in was seen, as Unix
   * milliseconds.
   */
  pendingSince?: number,
  /**
   * The last rescan or import the server started on its own.
   */
  lastAuto?: AutoRun,
};

/**
 * What a watched folder holds.
 */
export type WatchedKind = "music" | "pictures";

/**
 * The params of `library.setWatching`.
 */
export type WatchingParams = {
  /**
   * The command's ID, made by the client.
   */
  idempotencyKey: string,
  /**
   * Watch the folders for changes, or stop.
   */
  on: boolean,
};

/**
 * The result of `library.setWatching`: the receipt, and watching as the
 * status now says it.
 */
export type WatchingSet = {
  /**
   * Watching, as `server.status` now says it.
   */
  watch: WatchStatus,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};

/**
 * A stretch of a view's rows: from `offset`, at most `limit` of them.
 */
export type Window = {
  /**
   * The index of the first row.
   */
  offset: number,
  /**
   * How many rows, at most the descriptor's `maxWindowRows`.
   */
  limit: number,
};

/**
 * How many plays fell in one year, by their local dates.
 */
export type YearPlays = {
  /**
   * The year.
   */
  year: number,
  /**
   * The plays.
   */
  plays: number,
};

/**
 * The years a listener's history runs over: from the year of their first
 * dated play to this one. Every picture of years is drawn across it, so
 * that a year stands in the same place on every page.
 */
export type YearSpan = {
  /**
   * The first year.
   */
  from: number,
  /**
   * This year.
   */
  to: number,
};

/**
 * One stretch of time the listener spent in one zone.
 */
export type ZonePeriod = {
  /**
   * The zone, by its IANA name, such as `Europe/London`.
   */
  zone: string,
  /**
   * The first day, as `YYYY-MM-DD` in that zone. Left out for every day
   * before.
   */
  from?: string,
  /**
   * The day after the last, as `YYYY-MM-DD` in that zone. Left out for
   * every day after.
   */
  until?: string,
};

/**
 * The result of `history.zones`. Where periods overlap, the one that
 * began last holds.
 */
export type ZonePeriods = {
  /**
   * The periods.
   */
  periods: Array<ZonePeriod>,
  /**
   * Raised by every `history.setZones` that writes, one that clears them
   * too, and 0 until the first: what that call's `expectedRevision` names.
   */
  revision: number,
};

/**
 * The result of `history.setZones`.
 */
export type ZonesSet = {
  /**
   * Plays whose date or zone changed.
   */
  changed: number,
  /**
   * The command's ID: the idempotency key it was sent with.
   */
  commandId: string,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  revision?: number,
};
