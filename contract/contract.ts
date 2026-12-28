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
export const CONTRACT_VERSION = 28;

/** The oldest contract version this build accepts from a peer. */
export const MIN_CONTRACT_VERSION = 25;

/** The HTTP routes. Each is a `GET` but `ticket` and `link`, which are `POST`s. */
export const ROUTES = {
  ws: "/v1/ws",
  ticket: "/v1/ticket",
  descriptor: "/v1/descriptor",
  health: "/v1/health",
  images: "/v1/images",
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
  link: "link",
  playback: "playback",
  players: "players",
  devices: "devices",
  curationLookup: "curation.lookup",
  lastfm: "lastfm",
  discs: "discs",
} as const;

/** A known capability flag from {@link CAPABILITIES}. */
export type Capability = (typeof CAPABILITIES)[keyof typeof CAPABILITIES];

/** Version floor and hub-forwarding metadata for each capability flag. */
export const CAPABILITY_INFO = {
  "link": { since: 25, forwarded: false },
  "playback": { since: 25, forwarded: false },
  "players": { since: 25, forwarded: false },
  "devices": { since: 25, forwarded: true },
  "curation.lookup": { since: 25, forwarded: true },
  "lastfm": { since: 25, forwarded: true },
  "discs": { since: 28, forwarded: true },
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
export const IMAGE_SIZES = [64, 96, 128, 192, 256, 384, 512, 768, 1024, 2048] as const;

/** The version of the filter language a filter is written in. */
export const FILTER_VERSION = 1;

/** Every permission a token may hold, in canonical order. */
export const PERMISSIONS = ["library:read", "library:write", "playback:control", "status:read", "folders:manage", "server:manage", "services:connect", "access:manage"] as const;

/** Default permission sets for each named token role. */
export const TOKEN_ROLES = {
  "owner": ["library:read", "library:write", "playback:control", "status:read", "folders:manage", "server:manage", "services:connect", "access:manage"],
  "personal": ["library:read", "library:write", "playback:control", "status:read"],
  "satellite": ["library:read", "status:read"],
  "guest": ["library:read", "playback:control"],
  "monitor": ["status:read"],
} as const;

/**
 * Every method, in the order of the method table: what kind of call it is,
 * which permissions it needs, whether it is restricted to link sessions,
 * where a satellite answers it, and the contract version it was added in.
 */
export const METHODS = {
  "server.hello": { kind: "session", needs: [], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 25 },
  "server.status": { kind: "query", needs: ["status:read"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 25 },
  "servers.list": { kind: "query", needs: [], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 25 },
  "players.list": { kind: "query", needs: [], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 25 },
  "events.subscribe": { kind: "session", needs: [], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 25 },
  "events.unsubscribe": { kind: "session", needs: [], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 25 },
  "library.create": { kind: "command", needs: ["server:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "refused", since: 25 },
  "sources.list": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "sources.add": { kind: "command", needs: ["folders:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "refused", since: 25 },
  "library.scan": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "transcode.run": { kind: "command", needs: ["server:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "refused", since: 25 },
  "jobs.list": { kind: "query", needs: ["status:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "jobs.get": { kind: "query", needs: ["status:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "jobs.cancel": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "library.stats": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "ops.identityReview": { kind: "query", needs: ["folders:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "refused", since: 25 },
  "artists.list": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "albums.list": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "tracks.list": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "artists.locate": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "albums.locate": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "tracks.locate": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "library.search": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "albums.get": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "albums.credits": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 21 },
  "artists.get": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "media.token": { kind: "session", needs: ["library:read"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 25 },
  "playback.get": { kind: "query", needs: ["playback:control"], linkOnly: false, linkAccess: "bidirectional", playerRouted: true, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 25 },
  "playback.move": { kind: "command", needs: ["playback:control"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "players", onSatellite: "forward", since: 25 },
  "playback.setMediaTarget": { kind: "session", needs: ["playback:control"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 25 },
  "playback.play": { kind: "command", needs: ["playback:control"], linkOnly: false, linkAccess: "bidirectional", playerRouted: true, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 25 },
  "playback.pause": { kind: "command", needs: ["playback:control"], linkOnly: false, linkAccess: "bidirectional", playerRouted: true, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 25 },
  "playback.resume": { kind: "command", needs: ["playback:control"], linkOnly: false, linkAccess: "bidirectional", playerRouted: true, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 25 },
  "playback.stop": { kind: "command", needs: ["playback:control"], linkOnly: false, linkAccess: "bidirectional", playerRouted: true, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 25 },
  "playback.seek": { kind: "command", needs: ["playback:control"], linkOnly: false, linkAccess: "bidirectional", playerRouted: true, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 25 },
  "playback.skip": { kind: "command", needs: ["playback:control"], linkOnly: false, linkAccess: "bidirectional", playerRouted: true, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 25 },
  "playback.jump": { kind: "command", needs: ["playback:control"], linkOnly: false, linkAccess: "bidirectional", playerRouted: true, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 25 },
  "playback.set": { kind: "command", needs: ["playback:control"], linkOnly: false, linkAccess: "bidirectional", playerRouted: true, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 25 },
  "queue.window": { kind: "query", needs: ["playback:control"], linkOnly: false, linkAccess: "bidirectional", playerRouted: true, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 25 },
  "queue.edit": { kind: "command", needs: ["playback:control"], linkOnly: false, linkAccess: "bidirectional", playerRouted: true, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 25 },
  "player.loadTracks": { kind: "command", needs: ["playback:control"], linkOnly: true, linkAccess: "hub_to_satellite", playerRouted: false, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 25 },
  "sources.items": { kind: "query", needs: ["folders:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "refused", since: 25 },
  "history.recent": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "history.onThisDay": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "history.artist": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "history.album": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "history.artists": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "history.albums": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "history.recording": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "history.stream": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "history.span": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 20 },
  "history.songs": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 20 },
  "history.plays": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 20 },
  "history.sessions": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 20 },
  "history.session": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 20 },
  "history.neighbors": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 20 },
  "history.search": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 20 },
  "history.rebuild": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "history.timeZones": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "history.setTimeZones": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "tracks.get": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "library.setRating": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "lastfm.status": { kind: "query", needs: ["status:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "lastfm.signInStart": { kind: "session", needs: ["services:connect"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: "lastfm", onSatellite: "refused", since: 25 },
  "lastfm.signInFinish": { kind: "command", needs: ["services:connect"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: "lastfm", onSatellite: "refused", since: 25 },
  "lastfm.signOut": { kind: "command", needs: ["services:connect"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: "lastfm", onSatellite: "refused", since: 25 },
  "lastfm.sync": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "lastfm", onSatellite: "forward", since: 25 },
  "lastfm.setScrobbling": { kind: "command", needs: ["services:connect"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: "lastfm", onSatellite: "refused", since: 25 },
  "lastfm.report": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "lastfm", onSatellite: "forward", since: 25 },
  "imports.stage": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "imports.run": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "imports.get": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "imports.list": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "images.import": { kind: "command", needs: ["folders:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "refused", since: 25 },
  "images.folders": { kind: "query", needs: ["folders:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "refused", since: 25 },
  "sources.setWatching": { kind: "command", needs: ["folders:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "refused", since: 25 },
  "library.editMetadata": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "server.backup": { kind: "command", needs: ["server:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 25 },
  "history.export": { kind: "command", needs: ["folders:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "refused", since: 25 },
  "health.dismiss": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "link.invite": { kind: "session", needs: ["access:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: true, requiresCapability: null, onSatellite: "local", since: 25 },
  "link.manage": { kind: "command", needs: ["access:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 25 },
  "link.status": { kind: "query", needs: ["status:read"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 25 },
  "link.tracks": { kind: "query", needs: ["library:read"], linkOnly: true, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 25 },
  "link.copies": { kind: "query", needs: ["library:read"], linkOnly: true, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 25 },
  "link.observation": { kind: "command", needs: ["library:read", "status:read"], linkOnly: true, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 25 },
  "link.event": { kind: "session", needs: ["library:read", "status:read"], linkOnly: true, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 25 },
  "link.handoff": { kind: "session", needs: ["playback:control"], linkOnly: true, linkAccess: "hub_to_satellite", playerRouted: false, requiresHub: false, requiresCapability: "playback", onSatellite: "local", since: 25 },
  "link.ping": { kind: "session", needs: ["status:read"], linkOnly: true, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 25 },
  "link.renew": { kind: "session", needs: [], linkOnly: true, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 25 },
  "link.confirm": { kind: "session", needs: [], linkOnly: true, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 25 },
  "server.settings": { kind: "query", needs: ["server:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 25 },
  "server.setSettings": { kind: "command", needs: ["server:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 25 },
  "curation.discs": { kind: "query", needs: ["folders:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "refused", since: 25 },
  "curation.lookup": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "curation.lookup", onSatellite: "forward", since: 25 },
  "curation.list": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "curation.get": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "curation.preview": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "curation.apply": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "curation.answers": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "curation.answer": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "identification.list": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 21 },
  "identification.choose": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 21 },
  "identification.refuse": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 21 },
  "identification.undo": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 21 },
  "identification.compare": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 24 },
  "identification.search": { kind: "query", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 24 },
  "identification.editions": { kind: "query", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 24 },
  "artwork.offers": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 23 },
  "artwork.look": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 23 },
  "artwork.choose": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 23 },
  "artwork.undo": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 23 },
  "providers.list": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "providers.set": { kind: "command", needs: ["services:connect"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "library.coverage": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "library.coverageSubjects": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "focus": { kind: "session", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "ops.db": { kind: "query", needs: ["status:read", "server:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 25 },
  "ops.table": { kind: "query", needs: ["server:manage", "library:read"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 25 },
  "ops.entity": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "ops.play": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "ops.conflicts": { kind: "query", needs: ["status:read", "library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "ops.revisions": { kind: "query", needs: ["status:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "forward", since: 25 },
  "ops.runtime": { kind: "query", needs: ["status:read", "server:manage"], linkOnly: false, linkAccess: "hub_to_satellite", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 25 },
  "ops.logs": { kind: "query", needs: ["status:read", "server:manage", "folders:manage"], linkOnly: false, linkAccess: "hub_to_satellite", playerRouted: false, requiresHub: false, requiresCapability: null, onSatellite: "local", since: 25 },
  "devices.list": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "devices", onSatellite: "forward", since: 25 },
  "devices.get": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "devices", onSatellite: "forward", since: 25 },
  "devices.formats": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "devices", onSatellite: "forward", since: 25 },
  "devices.actions": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "devices", onSatellite: "forward", since: 25 },
  "devices.music": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "devices", onSatellite: "forward", since: 25 },
  "devices.unmanaged": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "devices", onSatellite: "forward", since: 25 },
  "devices.plays": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "devices", onSatellite: "forward", since: 25 },
  "devices.set": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "devices", onSatellite: "forward", since: 25 },
  "devices.addFolder": { kind: "command", needs: ["library:write", "folders:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: "devices", onSatellite: "refused", since: 25 },
  "devices.resolve": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "devices", onSatellite: "forward", since: 25 },
  "devices.sync": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "devices", onSatellite: "forward", since: 25 },
  "devices.eject": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "devices", onSatellite: "forward", since: 25 },
  "devices.forget": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "devices", onSatellite: "forward", since: 25 },
  "discs.list": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "discs", onSatellite: "forward", since: 28 },
  "discs.get": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "discs", onSatellite: "forward", since: 28 },
  "discs.cover": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "discs", onSatellite: "forward", since: 28 },
  "discs.log": { kind: "query", needs: ["library:read"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "discs", onSatellite: "forward", since: 28 },
  "discs.lookup": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "discs", onSatellite: "forward", since: 28 },
  "discs.rip": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "discs", onSatellite: "forward", since: 28 },
  "discs.keep": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "discs", onSatellite: "forward", since: 28 },
  "discs.discard": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "discs", onSatellite: "forward", since: 28 },
  "discs.eject": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "discs", onSatellite: "forward", since: 28 },
  "discs.calibrate": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "discs", onSatellite: "forward", since: 28 },
  "discs.setProfile": { kind: "command", needs: ["server:manage"], linkOnly: false, linkAccess: "none", playerRouted: false, requiresHub: false, requiresCapability: "discs", onSatellite: "refused", since: 28 },
  "discs.verify": { kind: "command", needs: ["library:write"], linkOnly: false, linkAccess: "satellite_to_hub", playerRouted: false, requiresHub: false, requiresCapability: "discs", onSatellite: "forward", since: 28 },
} as const;

/** Every topic a client can subscribe to. */
export const TOPICS = ["servers", "players", "jobs", "library", "playback", "progress", "queue", "devices", "providers", "discs"] as const;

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
  "library.scan": { params: ScanStartParams; result: ScanStarted };
  "transcode.run": { params: TranscodeRunParams; result: JobStarted };
  "jobs.list": { params: NoParams; result: JobsList };
  "jobs.get": { params: JobGetParams; result: JobDetail };
  "jobs.cancel": { params: JobCancelParams; result: JobCanceled };
  "library.stats": { params: NoParams; result: LibraryStats };
  "ops.identityReview": { params: NoParams; result: ReviewList };
  "artists.list": { params: ListParams; result: Page<ArtistRow> };
  "albums.list": { params: ListParams; result: Page<AlbumTile> };
  "tracks.list": { params: ListParams; result: Page<TrackRow> };
  "artists.locate": { params: ArtistsLocateParams; result: Located };
  "albums.locate": { params: AlbumsLocateParams; result: Located };
  "tracks.locate": { params: TracksLocateParams; result: Located };
  "library.search": { params: SearchParams; result: SearchResults };
  "albums.get": { params: AlbumGetParams; result: AlbumPage };
  "albums.credits": { params: AlbumGetParams; result: AlbumCredits };
  "artists.get": { params: ArtistGetParams; result: ArtistPage };
  "media.token": { params: NoParams; result: MediaToken };
  "playback.get": { params: PlaybackGetParams; result: PlaybackState };
  "playback.move": { params: PlaybackMoveParams; result: Receipt };
  "playback.setMediaTarget": { params: SetMediaTargetParams; result: MediaTarget };
  "playback.play": { params: PlaybackPlayParams; result: PlaybackChanged };
  "playback.pause": { params: PlaybackCommandParams; result: PlaybackChanged };
  "playback.resume": { params: PlaybackCommandParams; result: PlaybackChanged };
  "playback.stop": { params: PlaybackCommandParams; result: PlaybackChanged };
  "playback.seek": { params: PlaybackSeekParams; result: PlaybackChanged };
  "playback.skip": { params: PlaybackSkipParams; result: PlaybackChanged };
  "playback.jump": { params: PlaybackJumpParams; result: PlaybackChanged };
  "playback.set": { params: PlaybackSetParams; result: PlaybackChanged };
  "queue.window": { params: QueueWindowParams; result: QueueWindow };
  "queue.edit": { params: QueueEditParams; result: PlaybackChanged };
  "player.loadTracks": { params: PlayerLoadTracksParams; result: PlaybackChanged };
  "sources.items": { params: SourcesItemsParams; result: SourceItems };
  "history.recent": { params: HistoryRecentParams; result: RecentPlays };
  "history.onThisDay": { params: OnThisDayParams; result: OnThisDay };
  "history.artist": { params: HistoryArtistParams; result: HistoryOf };
  "history.album": { params: HistoryAlbumParams; result: HistoryOf };
  "history.artists": { params: HeardListParams; result: HeardArtists };
  "history.albums": { params: HeardListParams; result: HeardAlbums };
  "history.recording": { params: RecordingHistoryParams; result: RecordingHistory };
  "history.stream": { params: NoParams; result: HistoryStream };
  "history.span": { params: HistorySpanParams; result: HistorySpan };
  "history.songs": { params: HeardListParams; result: HeardSongs };
  "history.plays": { params: HistoryPlaysParams; result: HistoryPlays };
  "history.sessions": { params: HistorySessionsParams; result: HistorySessions };
  "history.session": { params: HistorySessionParams; result: HistorySessionPage };
  "history.neighbors": { params: HistoryNeighborsParams; result: NeighborSongs };
  "history.search": { params: HistorySearchParams; result: HistorySearchResults };
  "history.rebuild": { params: HistoryRebuildParams; result: HistoryRebuilt };
  "history.timeZones": { params: NoParams; result: TimeZonePeriods };
  "history.setTimeZones": { params: SetTimeZonesParams; result: TimeZonesSet };
  "tracks.get": { params: TrackGetParams; result: TrackDetail };
  "library.setRating": { params: RatingSetParams; result: RatingSet };
  "lastfm.status": { params: NoParams; result: LastfmStatus };
  "lastfm.signInStart": { params: NoParams; result: SignInStarted };
  "lastfm.signInFinish": { params: SignInFinishParams; result: SignInFinished };
  "lastfm.signOut": { params: KeyParams; result: SignedOut };
  "lastfm.sync": { params: LastfmSyncParams; result: LastfmSyncStarted };
  "lastfm.setScrobbling": { params: ScrobblingParams; result: ScrobblingSet };
  "lastfm.report": { params: LastfmReportParams; result: LastfmReport };
  "imports.stage": { params: ImportsStageParams; result: ImportsStaged };
  "imports.run": { params: ImportsRunParams; result: ImportsJobStarted };
  "imports.get": { params: ImportsGetParams; result: ImportRun };
  "imports.list": { params: NoParams; result: ImportRuns };
  "images.import": { params: ImportImagesParams; result: ImagesImported };
  "images.folders": { params: NoParams; result: ImageFolders };
  "sources.setWatching": { params: WatchingParams; result: WatchingSet };
  "library.editMetadata": { params: EditMetadataParams; result: Receipt };
  "server.backup": { params: BackupParams; result: BackedUp };
  "history.export": { params: HistoryExportParams; result: HistoryExported };
  "health.dismiss": { params: DismissParams; result: Dismissed };
  "link.invite": { params: LinkInviteParams; result: LinkInvite };
  "link.manage": { params: LinkManageParams; result: LinkManaged };
  "link.status": { params: NoParams; result: LinkStatus };
  "link.tracks": { params: LinkTracksParams; result: LinkTracks };
  "link.copies": { params: LinkCopiesParams; result: LinkCopies };
  "link.observation": { params: LinkObservationParams; result: LinkObserved };
  "link.event": { params: LinkPlayerEvent; result: Acknowledged };
  "link.handoff": { params: LinkHandoffParams; result: HandoffResult };
  "link.ping": { params: LinkPingParams; result: LinkPinged };
  "link.renew": { params: LinkRenewParams; result: LinkRenewed };
  "link.confirm": { params: NoParams; result: Acknowledged };
  "server.settings": { params: NoParams; result: ServerSettings };
  "server.setSettings": { params: SetServerSettingsParams; result: ServerSettingsSet };
  "curation.discs": { params: DiscsParams; result: DiscList };
  "curation.lookup": { params: LookupParams; result: LookupDone };
  "curation.list": { params: NoParams; result: CurationList };
  "curation.get": { params: ProposalGetParams; result: ProposalGot };
  "curation.preview": { params: PreviewParams; result: PreviewShown };
  "curation.apply": { params: CurationApplyParams; result: Answered };
  "curation.answers": { params: AnswersParams; result: AnswerList };
  "curation.answer": { params: AnswerParams; result: AnswerGot };
  "identification.list": { params: IdentificationListParams; result: IdentificationList };
  "identification.choose": { params: IdentificationChooseParams; result: MatchChosen };
  "identification.refuse": { params: IdentificationRefuseParams; result: MatchRefused };
  "identification.undo": { params: IdentificationUndoParams; result: MatchUndone };
  "identification.compare": { params: IdentificationCompareParams; result: MatchComparisons };
  "identification.search": { params: IdentificationSearchParams; result: AlbumCandidates };
  "identification.editions": { params: IdentificationEditionsParams; result: MatchComparisons };
  "artwork.offers": { params: ArtworkOffersParams; result: ArtworkOffers };
  "artwork.look": { params: ArtworkLookParams; result: ArtworkLookResult };
  "artwork.choose": { params: ArtworkChooseParams; result: ArtworkChosen };
  "artwork.undo": { params: ArtworkUndoParams; result: Receipt };
  "providers.list": { params: NoParams; result: ProviderList };
  "providers.set": { params: SetProvidersParams; result: ProvidersSet };
  "library.coverage": { params: CoverageParams; result: Coverage };
  "library.coverageSubjects": { params: CoverageSubjectsParams; result: CoverageSubjects };
  "focus": { params: FocusParams; result: Acknowledged };
  "ops.db": { params: NoParams; result: DbInspection };
  "ops.table": { params: OpsTableParams; result: TablePage };
  "ops.entity": { params: OpsEntityParams; result: EntityProvenance };
  "ops.play": { params: OpsPlayParams; result: PlayProvenance };
  "ops.conflicts": { params: OpsConflictsParams; result: ConflictsReport };
  "ops.revisions": { params: OpsRevisionsParams; result: LibraryRevisionsPage };
  "ops.runtime": { params: OpsRuntimeParams; result: RuntimeSnapshot };
  "ops.logs": { params: OpsLogsParams; result: OpsLogs };
  "devices.list": { params: NoParams; result: DeviceList };
  "devices.get": { params: DeviceParams; result: DeviceDetail };
  "devices.formats": { params: DeviceParams; result: DeviceFormats };
  "devices.actions": { params: SyncActionsParams; result: SyncActions };
  "devices.music": { params: DeviceMusicParams; result: DeviceMusic };
  "devices.unmanaged": { params: DevicePageParams; result: DeviceUnmanaged };
  "devices.plays": { params: DevicePageParams; result: DevicePlays };
  "devices.set": { params: SetDeviceParams; result: DeviceUpdated };
  "devices.addFolder": { params: AddDeviceFolderParams; result: DeviceUpdated };
  "devices.resolve": { params: ResolveDeviceParams; result: DeviceUpdated };
  "devices.sync": { params: DeviceSyncParams; result: DeviceStarted };
  "devices.eject": { params: DeviceCommandParams; result: Receipt };
  "devices.forget": { params: DeviceCommandParams; result: Receipt };
  "discs.list": { params: DiscListParams; result: DiscDrives };
  "discs.get": { params: DiscGetParams; result: DiscDriveDetail };
  "discs.cover": { params: DiscCoverParams; result: DiscCover };
  "discs.log": { params: DiscLogParams; result: DiscLogPage };
  "discs.lookup": { params: DiscLookupParams; result: DiscJobStarted };
  "discs.rip": { params: DiscRipParams; result: DiscJobStarted };
  "discs.keep": { params: DiscKeepParams; result: DiscJobStarted };
  "discs.discard": { params: DiscDiscardParams; result: Receipt };
  "discs.eject": { params: DiscEjectParams; result: Receipt };
  "discs.calibrate": { params: DiscCalibrateParams; result: DiscJobStarted };
  "discs.setProfile": { params: DiscSetProfileParams; result: DiscProfileSet };
  "discs.verify": { params: DiscVerifyParams; result: DiscJobStarted };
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
  "playback": Extract<Event, { topic: "playback" }>;
  "progress": Extract<Event, { topic: "progress" }>;
  "queue": Extract<Event, { topic: "queue" }>;
  "devices": Extract<Event, { topic: "devices" }>;
  "providers": Extract<Event, { topic: "providers" }>;
  "discs": Extract<Event, { topic: "discs" }>;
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
 * An event: a notification, which gets no response. A newer server may send
 * one on a topic this client does not know, which it ignores: `knownEvent`
 * tells them apart, and narrows a known one to `Event`.
 */
export type EventFrame = { jsonrpc: "2.0"; method: typeof EVENT_METHOD; params: Event | UnknownEvent };

/** An event on a topic this client does not know. */
type UnknownEvent = Record<"topic", string & {}> & Record<string, unknown>;

/** A frame a server sends a client. */
export type ServerFrame = ResponseFrame | EventFrame;

/**
 * The result of a call that answers with nothing but that it was done: an
 * empty object, to which a later contract may add fields.
 */
export type Acknowledged = Record<symbol, never>;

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
 * What holds the session a change was made through.
 */
export type ActorKind = "person" | "agent" | "server";

/**
 * The params of `devices.addFolder`. The folder is on the server called.
 */
export type AddDeviceFolderParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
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
  purpose?: DevicePurpose,
};

/**
 * An album at an online service, by those of its editions that a search found.
 */
export type AlbumCandidate = {
  /**
   * Its ID there, which `identification.editions` takes.
   */
  album: ExternalId,
  /**
   * Its title.
   */
  title: string,
  /**
   * Who it is by.
   */
  artist: string,
  /**
   * The earliest year that any of them came out, where the service knows.
   */
  year?: number,
  /**
   * What kinds of album it is, in the service's words, such as `Album` and
   * `Live`. Empty when the service does not say.
   */
  kinds: Array<string>,
  /**
   * The numbers of tracks that they have, each once and the least first.
   */
  trackCounts: Array<number>,
  /**
   * How many editions were found. The album may have more.
   */
  editions: number,
};

/**
 * The result of `identification.search`.
 */
export type AlbumCandidates = {
  /**
   * The albums that were found, the likeliest first.
   */
  albums: Array<AlbumCandidate>,
};

/**
 * The result of `albums.credits`.
 */
export type AlbumCredits = {
  /**
   * The release that this is of: for a group, the one it is set to show.
   */
  releaseId: `release_${string}`,
  /**
   * Which album it is, as the row that a page of `identification.list` gives for it. It
   * has credits while a match is in force, which is the outcomes `attached`
   * and `chosen`.
   */
  identification: Identification,
  /**
   * The services, in the order they are asked. None without a match.
   */
  providers: Array<CreditProvider>,
  /**
   * The album's tracks, in the order of `albums.get`. None without sections.
   */
  trackIds: Array<`track_${string}`>,
  /**
   * The headings, in order and without empty ones.
   */
  sections: Array<CreditSection>,
  /**
   * How many more entries there are under these headings and the ones after
   * them, where the answer would have become too large.
   */
  moreEntries: number,
  /**
   * The credits that the portraits in the sections require, each once, in the order
   * that the sections have them. A client prints them in one line. Omitted when none
   * of their sources asks for one. Since contract 23.
   */
  portraitSources?: Array<ArtworkSource>,
  /**
   * The library revision this was read at.
   */
  libraryRevision: number,
};

/**
 * One disc of a joined multi-disc release.
 */
export type AlbumDisc = {
  /**
   * Its number, as its tracks have it.
   */
  disc: number,
  /**
   * What it is called, where it has a title of its own.
   */
  title?: string,
};

/**
 * The params of `albums.get`.
 */
export type AlbumGetParams = {
  /**
   * The album: a release group, which gives the release the group is
   * set to show, or one release.
   */
  ref: AlbumRef,
};

/**
 * What `albums.locate` searches for.
 */
export type AlbumLocateTarget = { "type": "album",
  /**
   * The album reference.
   */
  ref: AlbumRef, } | { "type": "prefix",
  /**
   * Typed prefix text.
   */
  text: string,
};

/**
 * The result of `albums.get`: one release, with what an album's page
 * shows of it.
 */
export type AlbumPage = {
  /**
   * The release shown: for a group, the one the group is set to show.
   */
  releaseId: `release_${string}`,
  /**
   * The release group it is a version of.
   */
  releaseGroupId: `releasegroup_${string}`,
  /**
   * What kind of record it is, where that is known.
   */
  recordType?: RecordType,
  /**
   * The shelf its artist's discography files it on.
   */
  shelf: Shelf,
  /**
   * Its tracks, in disc and track order.
   */
  tracks: Array<TrackRow>,
  /**
   * The discs of a release that the hub put together of discs filed apart, in order.
   * Its files are as they were, and `curation.apply` splits it. Left out for any
   * other release. Since contract 27.
   */
  discs?: Array<AlbumDisc>,
  /**
   * The other versions of the record: every other release of its group,
   * oldest first.
   */
  versions: Array<AlbumVersion>,
  /**
   * The colour of its cover. Omitted when it has none, or it is close to
   * grey.
   */
  dominantColor?: DominantColor,
  /**
   * Where its cover comes from, when an online service has it. Omitted for
   * one of its own files, and when it has none. Since contract 23.
   */
  coverSource?: CoverSource,
  /**
   * The library revision this was read at.
   */
  libraryRevision: number,
  /**
   * The projected catalog revision this was read at.
   */
  catalogRevision: number,
  /**
   * What the tile is.
   */
  ref: AlbumRef,
  /**
   * The release it shows, which its title, cover and tracks are of. In a list
   * with a `match` filter that is one in the state asked for, and may be
   * another than the album's own page shows. Since contract 24: an older server
   * leaves it out.
   */
  shownReleaseId?: `release_${string}`,
  /**
   * The title of the release it shows. Omitted until the library has one.
   */
  title?: string,
  /**
   * Who it is by.
   */
  artistCredit?: Credit,
  /**
   * Counted plays when the list asks for a play count or a listening period.
   * A period counts only plays dated in that year or month.
   */
  playCount?: number,
  /**
   * The year it first came out, for a group shown as one tile, or the
   * release's own year.
   */
  year?: number,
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
   * Its cover, for `GET /v1/images/{imageId}/{size}`. Omitted when it has none.
   */
  imageId?: `image_${string}`,
  /**
   * The best copy across its tracks. Omitted when none of its tracks has
   * a copy the library has read.
   */
  quality?: Quality,
};

/**
 * What an Albums tile points at.
 */
export type AlbumRef = { "type": "release_group",
  /**
   * The release group.
   */
  id: `releasegroup_${string}`, } | { "type": "release",
  /**
   * The release.
   */
  id: `release_${string}`,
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
   * How many tracks are on it, on all its releases.
   */
  tracks: number,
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
   * The release it shows, which its title, cover and tracks are of. In a list
   * with a `match` filter that is one in the state asked for, and may be
   * another than the album's own page shows. Since contract 24: an older server
   * leaves it out.
   */
  shownReleaseId?: `release_${string}`,
  /**
   * The title of the release it shows. Omitted until the library has one.
   */
  title?: string,
  /**
   * Who it is by.
   */
  artistCredit?: Credit,
  /**
   * Counted plays when the list asks for a play count or a listening period.
   * A period counts only plays dated in that year or month.
   */
  playCount?: number,
  /**
   * The year it first came out, for a group shown as one tile, or the
   * release's own year.
   */
  year?: number,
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
   * Its cover, for `GET /v1/images/{imageId}/{size}`. Omitted when it has none.
   */
  imageId?: `image_${string}`,
  /**
   * The best copy across its tracks. Omitted when none of its tracks has
   * a copy the library has read.
   */
  quality?: Quality,
};

/**
 * One version of a record: a release of its group.
 */
export type AlbumVersion = {
  /**
   * The release, for `albums.get`.
   */
  releaseId: `release_${string}`,
  /**
   * Its title.
   */
  title?: string,
  /**
   * The year it came out.
   */
  year?: number,
  /**
   * How many tracks it has.
   */
  trackCount: number,
  /**
   * The best copy across its tracks. Omitted when none has a copy the
   * library has read.
   */
  quality?: Quality,
  /**
   * Whether it is the one the group is set to show.
   */
  shown: boolean,
};

/**
 * The params of `albums.locate`.
 */
export type AlbumsLocateParams = {
  /**
   * A substring matching the list query.
   */
  text?: string,
  /**
   * Filter matching the list query.
   */
  filter?: Filter,
  /**
   * Sort order matching the list query.
   */
  sort?: SortKey,
  /**
   * Optional reference clock timestamp (Unix milliseconds) for relative-time
   * predicates so a `.locate` after paginated reads uses the same instant.
   */
  asOfAtMs?: number,
  /**
   * What to locate.
   */
  target: AlbumLocateTarget,
};

/**
 * One answer in the ledger.
 */
export type Answer = {
  /**
   * Its ID.
   */
  decisionId: `decision_${string}`,
  /**
   * What it said.
   */
  verb: AnswerVerb,
  /**
   * For a yes or a no to a proposal: the proposal it answered.
   */
  proposalId?: `proposal_${string}`,
  /**
   * For a yes, or a no to a candidate: the album, by its MusicBrainz
   * release group ID.
   */
  mbReleaseGroupId?: string,
  /**
   * What a yes or a no to a proposal was about: `album` or `edition`.
   */
  kind?: string,
  /**
   * For a yes or a no to an edition: the release, by its MusicBrainz ID.
   */
  mbReleaseId?: string,
  /**
   * For a yes or a no to a candidate: the album's title, as it was
   * shown. For a merge, a split or a keep-apart: what it was about.
   */
  title?: string,
  /**
   * For an undo: the answer it undid.
   */
  undoesDecisionId?: `decision_${string}`,
  /**
   * For an answer that was undone: the undo.
   */
  undoneByDecisionId?: `decision_${string}`,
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
  restsOnDecisionIds: Array<`decision_${string}`>,
};

/**
 * The result of `curation.answer`: one answer, and what it rested on.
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
 * The result of `curation.answers`: one page of the ledger, newest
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
   * The `beforeDecisionId` that reads the next page, while there is one.
   */
  nextDecisionId?: `decision_${string}`,
};

/**
 * The params of `curation.answer`.
 */
export type AnswerParams = {
  /**
   * The answer.
   */
  decisionId: `decision_${string}`,
};

/**
 * What an answer said.
 */
export type AnswerVerb = "confirm" | "decline" | "stop_asking" | "keep_apart" | "merge" | "undo" | (string & {});

/**
 * One answer a command wrote.
 */
export type AnswerWritten = {
  /**
   * The answer's ID.
   */
  decisionId: `decision_${string}`,
  /**
   * The proposal a yes or a no to one answered.
   */
  proposalId?: `proposal_${string}`,
  /**
   * The answer an undo undid.
   */
  undoesDecisionId?: `decision_${string}`,
};

/**
 * The result of `curation.apply`, whatever it does.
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
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * An album a yes was given among, as it was shown: all of it for the one
 * said yes to, its ID and title for the others.
 */
export type AnsweredCandidate = {
  /**
   * Its MusicBrainz release group ID.
   */
  mbReleaseGroupId: string,
  /**
   * For an edition: the release, by its MusicBrainz ID.
   */
  mbReleaseId?: string,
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
 * The params of `curation.answers`: one page of the ledger.
 */
export type AnswersParams = {
  /**
   * The answers older than this one; from the newest when left out.
   */
  beforeDecisionId?: `decision_${string}`,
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
  importRunId: `importrun_${string}`,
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
  appliedAtMs: number,
  /**
   * When it was last undone.
   */
  undoneAtMs?: number,
  /**
   * What read its archive.
   */
  reader: string,
};

/**
 * A name that files give an artist, besides the one they are shown by.
 */
export type ArtistAlias = {
  /**
   * The artist of that name, to keep apart from this one with `curation.apply`.
   */
  artistId: `artist_${string}`,
  /**
   * The name.
   */
  name: string,
};

/**
 * The params of `artists.get`.
 */
export type ArtistGetParams = {
  /**
   * The artist.
   */
  artistId: `artist_${string}`,
};

/**
 * What `artists.locate` searches for.
 */
export type ArtistLocateTarget = { "type": "artist",
  /**
   * The artist ID.
   */
  artistId: `artist_${string}`, } | { "type": "prefix",
  /**
   * Typed prefix text.
   */
  text: string,
};

/**
 * The result of `artists.get`: one artist, as the Artists list has them,
 * the colour of their picture, and the wide picture across their page.
 */
export type ArtistPage = {
  /**
   * The colour of that picture. Omitted when it has none, or it is close
   * to grey.
   */
  dominantColor?: DominantColor,
  /**
   * The picture to show across the top of their page, three times as wide as it
   * is high. Omitted when there is none, and the page is then drawn from their
   * `imageId`. Since contract 23, as are the next two.
   */
  headerImageId?: `image_${string}`,
  /**
   * Where their portrait comes from, when an online service has it. Omitted for
   * one of a picture folder, and when they have none.
   */
  portraitSource?: ArtworkSource,
  /**
   * Where their header comes from. Omitted when they have none.
   */
  headerSource?: ArtworkSource,
  /**
   * The other names that files give them, each once. Left out when there are none.
   * Since contract 27.
   */
  alsoTaggedAs?: Array<ArtistAlias>,
  /**
   * The library revision this was read at.
   */
  libraryRevision: number,
  /**
   * The projected catalog revision this was read at.
   */
  catalogRevision: number,
  /**
   * The artist.
   */
  artistId: `artist_${string}`,
  /**
   * Their name, as displayed. Omitted until the library has one.
   */
  name?: string,
  /**
   * The name they are filed under, where it differs from how it is
   * written, such as "Beatles, The".
   */
  sortName?: string,
  /**
   * How many records name them in their credit, counted as the Albums
   * list shows them.
   */
  albumCount: number,
  /**
   * Plays matched to this artist’s credits when filtering or ordering by plays.
   * A listening period restricts the count to plays dated in that period.
   */
  playCount?: number,
  /**
   * How many songs on those records there are, and loose songs of
   * theirs.
   */
  trackCount: number,
  /**
   * Their picture: their portrait where the library has one, else the
   * cover of their earliest record that has one. Omitted when neither.
   */
  imageId?: `image_${string}`,
  /**
   * Whether `imageId` is their portrait, not a cover.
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
  artistId: `artist_${string}`,
  /**
   * Their name, as displayed. Omitted until the library has one.
   */
  name?: string,
  /**
   * The name they are filed under, where it differs from how it is
   * written, such as "Beatles, The".
   */
  sortName?: string,
  /**
   * How many records name them in their credit, counted as the Albums
   * list shows them.
   */
  albumCount: number,
  /**
   * Plays matched to this artist’s credits when filtering or ordering by plays.
   * A listening period restricts the count to plays dated in that period.
   */
  playCount?: number,
  /**
   * How many songs on those records there are, and loose songs of
   * theirs.
   */
  trackCount: number,
  /**
   * Their picture: their portrait where the library has one, else the
   * cover of their earliest record that has one. Omitted when neither.
   */
  imageId?: `image_${string}`,
  /**
   * Whether `imageId` is their portrait, not a cover.
   */
  portrait: boolean,
};

/**
 * One artist as a preview shows them.
 */
export type ArtistShape = {
  /**
   * Their name.
   */
  name: string,
  /**
   * How many albums they are credited on.
   */
  albums: number,
  /**
   * How many tracks they are credited on.
   */
  tracks: number,
};

/**
 * The params of `artists.locate`.
 */
export type ArtistsLocateParams = {
  /**
   * A substring matching the list query.
   */
  text?: string,
  /**
   * Filter matching the list query.
   */
  filter?: Filter,
  /**
   * Sort order matching the list query.
   */
  sort?: SortKey,
  /**
   * Optional reference clock timestamp (Unix milliseconds) for relative-time
   * predicates so a `.locate` after paginated reads uses the same instant.
   */
  asOfAtMs?: number,
  /**
   * What to locate.
   */
  target: ArtistLocateTarget,
};

/**
 * What `artwork.choose` has an album or an artist show.
 */
export type ArtworkChoice = { "type": "tile",
  /**
   * Its `tileId`.
   */
  tileId: string, } | { "type": "none", } | { "type": "automatic",
};

/**
 * The params of `artwork.choose`.
 */
export type ArtworkChooseParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * What it is for, as `artwork.offers` gave it.
   */
  target: ArtworkTarget,
  /**
   * The `seen` of its offers, as the listener was shown them. When that is
   * another by now, nothing is chosen, and the answer is `plan_stale`.
   */
  seen: string,
  /**
   * What it is to show.
   */
  choice: ArtworkChoice,
};

/**
 * The result of `artwork.choose`.
 */
export type ArtworkChosen = {
  /**
   * What `artwork.undo` takes it back by.
   */
  decisionId: `decision_${string}`,
  /**
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * Which picture an album or an artist shows, and why.
 *
 * The set is open: a client shows a word a newer server adds as it came.
 */
export type ArtworkInForce = "own" | "automatic" | "picked" | "none" | (string & {});

/**
 * One thing that a service can be asked by for these pictures.
 */
export type ArtworkKeyProgress = {
  /**
   * The service, by the `key` of its [`Provider`](crate::Provider).
   */
  source: string,
  /**
   * Its name, to show.
   */
  name: string,
  /**
   * What it is asked by, as a word such as `release` or `names`.
   */
  askedBy: string,
  /**
   * How far it is.
   */
  state: Open<ArtworkKeyState>,
};

/**
 * How far a service is with one thing that it can be asked by.
 *
 * The set is open: a client shows a word a newer server adds as it came.
 */
export type ArtworkKeyState = "not_asked" | "asking" | "there" | "not_there" | "not_now" | "off" | "no_token" | "token_refused" | (string & {});

/**
 * The params of `artwork.look`.
 */
export type ArtworkLookParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * What to look for, as `artwork.offers` gave it.
   */
  target: ArtworkTarget,
};

/**
 * The result of `artwork.look`.
 */
export type ArtworkLookResult = {
  /**
   * Whether anybody is asked now. `artwork.offers` says how far each is, and a
   * `library` event with `artwork_offers` when to read it again.
   */
  looking: boolean,
  /**
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * The result of `artwork.offers`: the pictures that its subject can show.
 */
export type ArtworkOffers = {
  /**
   * What this is about, which `artwork.look` and `artwork.choose` take. It is kept
   * whole when it is one that this side cannot read, which neither call can be made
   * for.
   */
  target: OpenValue<ArtworkTarget>,
  /**
   * Stands for all that a choice would rest on. `artwork.choose` takes it.
   */
  seen: string,
  /**
   * The pictures in order, its own first.
   */
  tiles: Array<ArtworkTile>,
  /**
   * Who can be asked, and by what.
   */
  keys: Array<ArtworkKeyProgress>,
  /**
   * What shows, and why.
   */
  inForce: Open<ArtworkInForce>,
  /**
   * The listener's choice, while one is in force.
   */
  decisionId?: `decision_${string}`,
  /**
   * Why the picture that the listener picked does not show, while the server does
   * not have it. Nothing shows in its place.
   */
  pickState?: Open<ArtworkKeyState>,
  /**
   * The library revision that this was read at.
   */
  libraryRevision: number,
};

/**
 * The params of `artwork.offers`.
 */
export type ArtworkOffersParams = {
  /**
   * What to give the pictures of.
   */
  subject: ArtworkSubject,
};

/**
 * Where a picture comes from that an online service has.
 */
export type ArtworkSource = {
  /**
   * The service, by the `key` of its [`Provider`](crate::Provider).
   */
  source: string,
  /**
   * The line to show with it, where the service asks for one.
   */
  credit?: string,
  /**
   * The page that this line links to.
   */
  creditUrl?: string,
};

/**
 * What `artwork.offers` is asked about: a kind of picture, and whose.
 */
export type ArtworkSubject = { "type": "album_cover",
  /**
   * The release, or the group whose release it is.
   */
  album: AlbumRef, } | { "type": "artist_portrait",
  /**
   * The artist.
   */
  artistId: `artist_${string}`, } | { "type": "artist_header",
  /**
   * The artist.
   */
  artistId: `artist_${string}`,
};

/**
 * The one thing that a choice is made for: a kind of picture, and whose.
 */
export type ArtworkTarget = { "type": "album_cover",
  /**
   * The release of the library.
   */
  releaseId: `release_${string}`, } | { "type": "artist_portrait",
  /**
   * The artist.
   */
  artistId: `artist_${string}`, } | { "type": "artist_header",
  /**
   * The artist.
   */
  artistId: `artist_${string}`,
};

/**
 * One picture that an album or an artist can show. The same picture from two services is one.
 */
export type ArtworkTile = {
  /**
   * What `artwork.choose` names it by. It has no other meaning.
   */
  tileId: string,
  /**
   * What it is.
   */
  kind: Open<ArtworkTileKind>,
  /**
   * The services that have it, the one that stands for it first. None for its
   * own.
   */
  sources: Array<ArtworkTileSource>,
  /**
   * The picture. It is left out until it was downloaded.
   */
  imageId?: `image_${string}`,
  /**
   * How many pixels wide the picture is, once it was downloaded.
   */
  width?: number,
  /**
   * And how high.
   */
  height?: number,
  /**
   * Whether it is what shows without a choice. A small cover of the files never is, though
   * it shows until a better one is found: picking it is a choice.
   */
  isAutomatic: boolean,
  /**
   * Whether the listener picked it.
   */
  isChosen: boolean,
};

/**
 * What a tile is.
 *
 * The set is open: a client shows a word a newer server adds as it came.
 */
export type ArtworkTileKind = "own" | "found" | (string & {});

/**
 * A service that has the picture of a tile.
 */
export type ArtworkTileSource = {
  /**
   * What it goes by: the `key` of its [`Provider`](crate::Provider).
   */
  key: string,
  /**
   * Its name, to show.
   */
  name: string,
  /**
   * Whether it may be the cover of another edition: it was found by the album or
   * by its names, and not by the very release.
   */
  editionUnsure: boolean,
  /**
   * The line to show with it, where the service asks for one.
   */
  credit?: string,
  /**
   * The page that this line links to.
   */
  creditUrl?: string,
};

/**
 * The params of `artwork.undo`.
 */
export type ArtworkUndoParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * What to take back, as `artwork.choose` gave it. When another choice was made
   * for any of the same files, or for the same picture of the artist, since, nothing
   * is undone, and the answer is `plan_stale`.
   */
  decisionId: `decision_${string}`,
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
  startedAtMs: number,
  /**
   * When it ended, once it has.
   */
  finishedAtMs?: number,
  /**
   * Where it is. An import that found nothing to change succeeded.
   */
  state: JobState,
  /**
   * The rescan's job. An import is no job, and has none.
   */
  jobId?: `job_${string}`,
};

/**
 * What starts a rescan or an import on its own.
 */
export type AutoTrigger = "change" | "lost" | "returned" | "start" | "timer" | (string & {});

/**
 * When a hub keeps its machine from sleeping for its linked servers: a
 * preference of the server's own, set with `server.setSettings` and kept
 * with it. The display may sleep in every mode.
 */
export type Awake = { "type": "while_active",
  /**
   * How long after a linked server's last call.
   */
  minutes: number, } | { "type": "always" } | { "type": "never" };

/**
 * The result of `server.backup`: the receipt, and the backup.
 */
export type BackedUp = {
  /**
   * The backup that was written.
   */
  backup: BackupMade,
  /**
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * A backup that could not be written.
 */
export type BackupFailure = {
  /**
   * When it failed, as Unix milliseconds.
   */
  failedAtMs: number,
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
  madeAtMs: number,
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
  commandId: `command_${string}`,
};

/**
 * Why a backup was taken.
 */
export type BackupReason = "on_demand" | "before_migration" | (string & {});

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
 * One album a reply names.
 */
export type CatalogAlbum = {
  /**
   * Its MusicBrainz release group ID.
   */
  mbReleaseGroupId: string,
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
  proposalId: `proposal_${string}`,
  /**
   * The candidate, by its MusicBrainz release group ID. Left out, the
   * likeliest.
   */
  mbReleaseGroupId?: string,
  /**
   * For an edition: the candidate release, by its MusicBrainz ID. Left
   * out, the likeliest of the album's.
   */
  mbReleaseId?: string,
};

/**
 * How `identification.choose` takes the album it names.
 */
export type ChooseMode = "accept" | "look_up";

/**
 * What sort of program a client is. It is for logs and for display, and
 * never decides access: the session does.
 *
 * The set is open, and in `server.hello`'s params too: a hello is read
 * before either side knows the other's contract, so a server greets a
 * newer client of a kind it does not know and takes it for no kind it
 * knows. The kind is written only to the hello's log line, escaped,
 * and never to a session or a library record.
 */
export type ClientKind = "desktop" | "browser" | "phone" | "cli" | "agent" | "server" | (string & {});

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
 * A file beside its track, or either alone.
 */
export type ComparedRow = {
  /**
   * The file. Left out for a track that no file holds.
   */
  local?: ComparedTrack,
  /**
   * The candidate's track. Left out for a file that it has no place for.
   */
  candidate?: ComparedTrack,
  /**
   * Whether the two titles are not taken for the same. Never so of a file or
   * a track alone.
   */
  titleDiffers: boolean,
  /**
   * How much longer the file is than the track, in milliseconds, and below 0
   * when it is shorter. Left out when either length is not known.
   */
  lengthDeltaMs?: number,
  /**
   * Whether that is more than a release that fits may differ by. Never so
   * when either length is not known.
   */
  lengthDiffers: boolean,
};

/**
 * One side of a [`ComparedRow`].
 */
export type ComparedTrack = {
  /**
   * Its disc, from 1. It is 1 where nothing says which.
   */
  disc: number,
  /**
   * Its number on that disc, or 0 for one hidden before the first track.
   */
  number: number,
  /**
   * Its title, empty where there is none.
   */
  title: string,
  /**
   * How long it is, where that is known.
   */
  lengthMs?: number,
};

/**
 * The files of a release beside the track list of one candidate.
 */
export type Comparison = {
  /**
   * The candidate. `identification.choose` takes its `edition`.
   */
  candidate: MatchedRelease,
  /**
   * How many editions have this track list, this one among them.
   */
  pressings: number,
  /**
   * Why it does not fit the files: a word, as `reason` of
   * `identification.list` has. Left out when it fits.
   */
  misfit?: string,
  /**
   * The files and the tracks, in playing order. Empty when the hub has no
   * track list of the candidate.
   */
  rows: Array<ComparedRow>,
};

/**
 * The params of a `curation.apply` that confirms.
 */
export type ConfirmParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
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
  proposalId: `proposal_${string}`,
  /**
   * The candidate, by its MusicBrainz release group ID: for an
   * edition, the album's.
   */
  mbReleaseGroupId: string,
  /**
   * For an edition: the candidate release, by its MusicBrainz ID.
   */
  mbReleaseId?: string,
  /**
   * The proposal's fingerprint as it was shown. A proposal that has
   * changed since is refused, and nothing is written.
   */
  fingerprint: string,
};

/**
 * The result of `ops.conflicts`.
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
 * The copy the player has open for the current entry.
 */
export type CopyInUse = {
  /**
   * The server the copy is on.
   */
  serverId: `server_${string}`,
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
 * Where a cover comes from that is not of the album's own files.
 */
export type CoverSource = {
  /**
   * The service that has it, by the `key` of its
   * [`Provider`](crate::Provider).
   */
  source: string,
  /**
   * Whether it may be the cover of another edition: it was found by the album
   * or by its names, and not by the very release.
   */
  editionUnsure: boolean,
  /**
   * The line to show with it, where the service asks for one.
   */
  credit?: string,
  /**
   * The page that this line links to.
   */
  creditUrl?: string,
};

/**
 * The result of `library.coverage`. It carries no revision, as much of it is not
 * stored: a client reads it again on the `providers` event.
 */
export type Coverage = {
  /**
   * Whether the totals may still grow, as a scan is running or yet to run.
   */
  provisional: boolean,
  /**
   * Each measure, always in the same order.
   */
  measures: Array<CoverageOf>,
};

/**
 * How many subjects are in one state.
 */
export type CoverageCount = {
  /**
   * The state.
   */
  state: Open<CoverageState>,
  /**
   * How many.
   */
  count: number,
};

/**
 * What came of the last request about a subject that failed.
 */
export type CoverageFailure = {
  /**
   * The key of the provider that was asked.
   */
  provider: string,
  /**
   * Why it failed. Left out for a caller without `folders:manage`, as it may
   * name an address of the listener's own.
   */
  reason?: string,
  /**
   * When it failed, as Unix milliseconds.
   */
  failedAtMs: number,
  /**
   * When it may be asked for again, as Unix milliseconds.
   */
  retryAtMs: number,
};

/**
 * What is looked for.
 *
 * The set is open where a server writes it: a client passes over a measure
 * that a newer server adds. A server refuses one it does not know in params.
 */
export type CoverageMeasure = "identification" | "credits" | "covers" | "portraits" | "headers";

/**
 * How far the library is by one measure.
 */
export type CoverageOf = {
  /**
   * The measure.
   */
  measure: Open<CoverageMeasure>,
  /**
   * What it counts.
   */
  unit: Open<CoverageUnit>,
  /**
   * All releases or artists of the scope, whether anything is looked for of
   * them or not.
   */
  total: number,
  /**
   * Those that have it: all in the states `local`, `chosen` and `fetched`.
   */
  covered: number,
  /**
   * Those that a provider is still to be asked about, among them what failed
   * or waits. One that is covered may be among them, as where a better picture
   * is looked for.
   */
  outstanding: number,
  /**
   * All of them by state. The counts add up to `total`, and a state that none
   * is in is left out.
   */
  states: Array<CoverageCount>,
  /**
   * When the first of those that failed or wait may be asked for again, as Unix
   * milliseconds. It says nothing of whether there is an answer then. Left out
   * while none does.
   */
  earliestRetryAtMs?: number,
  /**
   * How far each provider is, where a measure asks each of them about every
   * subject, as credits do. Empty for the others, which ask one after another
   * until one has it.
   */
  providers: Array<ProviderCoverage>,
};

/**
 * The params of `library.coverage`.
 */
export type CoverageParams = {
  /**
   * What to count: an album, a release, or an artist with the releases that
   * they are credited on. The whole library when left out.
   */
  scope?: LibrarySubject,
};

/**
 * How far something is with one subject. A subject is in one state of a
 * measure.
 *
 * The set is open where a server writes it: a client shows a word a newer
 * server adds as it came. A server refuses one it does not know in params.
 */
export type CoverageState = "local" | "chosen" | "fetched" | "review" | "waiting" | "failed" | "paused" | "blocked" | "no_credential" | "credential_refused" | "off" | "unreadable" | "absent";

/**
 * One release or artist behind a count.
 */
export type CoverageSubject = {
  /**
   * It: a release or an artist.
   */
  subject: LibrarySubject,
  /**
   * The title of a release, or the name of an artist.
   */
  title: string,
  /**
   * Who the release is by. Left out for an artist.
   */
  artist?: string,
  /**
   * The state that it is in.
   */
  state: Open<CoverageState>,
  /**
   * The last failure that is stored about it for this measure, if there is any.
   */
  failure?: CoverageFailure,
};

/**
 * The result of `library.coverageSubjects`: one page, what came into the library
 * last first.
 */
export type CoverageSubjects = {
  /**
   * The subjects.
   */
  subjects: Array<CoverageSubject>,
  /**
   * What to give as `cursor` for the next page. Left out on the last.
   */
  nextCursor?: string,
};

/**
 * The params of `library.coverageSubjects`.
 */
export type CoverageSubjectsParams = {
  /**
   * The same as of `library.coverage`.
   */
  scope?: LibrarySubject,
  /**
   * The measure.
   */
  measure: CoverageMeasure,
  /**
   * The state that they are in.
   */
  state: CoverageState,
  /**
   * By which provider the state goes, for a measure that counts each. The state
   * of the measure when left out.
   */
  provider?: string,
  /**
   * The `nextCursor` of the page before. The first page when left out.
   */
  cursor?: string,
  /**
   * How many to give, from 1 to 500. 50 when left out.
   */
  limit?: number,
};

/**
 * What a measure counts.
 *
 * The set is open: a client shows a word a newer server adds as it came.
 */
export type CoverageUnit = "release" | "artist" | (string & {});

/**
 * How the credential of a provider stands. The credential itself is never
 * sent.
 *
 * The set is open: a client shows a word a newer server adds as it came.
 */
export type CredentialState = "none" | "set" | "unusable" | "refused" | (string & {});

/**
 * An artist credit as it is written, and the artists it names.
 */
export type Credit = {
  /**
   * The whole credit as one string, such as "Simon & Garfunkel".
   */
  text: string,
  /**
   * The artists it names, in order. It is not a parse of `text`: it may
   * be empty, may hold fewer artists than `text` names, and may repeat one.
   */
  artistIds: Array<`artist_${string}`>,
};

/**
 * Somebody under a heading.
 */
export type CreditEntry = {
  /**
   * Their name. More than 200 characters are cut, and end in an ellipsis.
   */
  name: string,
  /**
   * The tracks that they are credited on: every one for the whole album, and
   * none when it is not known which. There may be more than their roles
   * have.
   */
  tracks: Array<TrackSpan>,
  /**
   * What they did, fifty at most.
   */
  roles: Array<CreditRole>,
  /**
   * How many more there are.
   */
  moreRoles: number,
  /**
   * Their portrait, a square. Omitted when none is known yet, or they get none.
   * Since contract 23.
   */
  imageId?: `image_${string}`,
};

/**
 * What the people of a [`CreditSection`] are under, in the order that a
 * page has them.
 */
export type CreditHeading = "performers" | "writing" | "production_and_sound" | "assistants" | "artwork" | "business" | (string & {});

/**
 * A page at a service that credits are from.
 */
export type CreditPage = {
  /**
   * Its address, for people.
   */
  url: string,
};

/**
 * A service that is asked who made the album.
 */
export type CreditProvider = {
  /**
   * What it goes by: `musicbrainz` or `discogs`. It never changes.
   */
  key: string,
  /**
   * Its name, as in "Data provided by Discogs".
   */
  name: string,
  /**
   * What came of it.
   */
  state: Open<CreditState>,
  /**
   * The pages that the credits in this answer are from. None for a service that
   * was read and has no part in what is shown.
   */
  pages: Array<CreditPage>,
};

/**
 * One thing that somebody did.
 */
export type CreditRole = {
  /**
   * The words for it. More than 200 characters are cut, and end in an
   * ellipsis.
   */
  text: string,
  /**
   * On which tracks. None when it is not known which.
   */
  tracks: Array<TrackSpan>,
  /**
   * Whether nobody says what they did. `text` is only the server's word for
   * anybody under the heading then, such as "Performer".
   */
  implied: boolean,
};

/**
 * A heading with whoever is under it.
 */
export type CreditSection = {
  /**
   * The heading.
   */
  heading: Open<CreditHeading>,
  /**
   * Whether it is of less interest than the ones before it, and may be
   * folded away.
   */
  secondary: boolean,
  /**
   * Whoever is under it, in order. Never empty.
   */
  entries: Array<CreditEntry>,
};

/**
 * What came of asking a service who made an album.
 *
 * The set is open: a client shows a word a newer server adds as it came.
 */
export type CreditState = "fetched" | "waiting" | "failed" | "blocked" | "lookups_off" | "no_token" | "token_refused" | "absent" | "unreadable" | (string & {});

/**
 * The params of `curation.apply`: the answer it records.
 */
export type CurationApplyParams = { "type": "confirm" } & ConfirmParams | { "type": "decline" } & DeclineParams | { "type": "keep_apart" } & KeepApartParams | { "type": "merge" } & MergeParams | { "type": "split" } & SplitParams | { "type": "undo" } & UndoParams;

/**
 * The result of `curation.list`: where curation stands, and every open
 * proposal, by group, then root and folder.
 */
export type CurationList = {
  /**
   * Each proposal, without its files, evidence or values.
   */
  proposals: Array<Proposal>,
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
 * The result of `ops.db`: schema, sizes, migrations, and queue depths.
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
  db: OpsDb,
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
  pageSizeBytes: number,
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
 * What made a curation decision.
 */
export type DecisionOrigin = "actor" | "resolver" | "rule";

/**
 * The params of a `curation.apply` that declines: no to a proposal, as it was shown.
 */
export type DeclineParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * The proposal.
   */
  proposalId: `proposal_${string}`,
  /**
   * Its fingerprint as it was shown. A proposal that has changed since
   * is refused, and nothing is written.
   */
  fingerprint: string,
  /**
   * The candidate not to offer these files again, by its MusicBrainz
   * release group ID; with `stop_asking`, none.
   */
  mbReleaseGroupId?: string,
  /**
   * For an edition: the release not to offer them again.
   */
  mbReleaseId?: string,
  /**
   * Ask no more about these files, by any proposal of this one's kind
   * (and, for an album, its editions), in place of naming a candidate.
   */
  stopAsking?: boolean,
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
  permissions: Array<Open<Permission>>,
  /**
   * The named role this session's permissions match, when unchanged from it.
   */
  tokenRole?: Open<TokenRole>,
  /**
   * On a satellite, the permissions its hub link holds when known.
   */
  hubPermissions?: Array<Open<Permission>>,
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
  serverId: `server_${string}`,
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
   * `{size}` in `GET /v1/images/{imageId}/{size}` may be. Empty from a server
   * that serves no covers.
   */
  imageSizes: Array<number>,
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
 * One device, as the list has it.
 */
export type Device = {
  /**
   * The device.
   */
  deviceId: `device_${string}`,
  /**
   * What sort it is.
   */
  kind: DeviceKind,
  /**
   * The software it is synced through.
   */
  family: DeviceFamily,
  /**
   * Its name.
   */
  name: string,
  /**
   * Its picture.
   */
  icon: DeviceIcon,
  /**
   * Whether it is Ritornel's yet.
   */
  setup: DeviceSetup,
  /**
   * Whether it is here.
   */
  connection: DeviceConnection,
  /**
   * What Ritornel is doing with it.
   */
  activity: DeviceActivity,
  /**
   * Whether it asks for anything.
   */
  attention: DeviceAttention,
  /**
   * What a sync would copy to it, where a plan says.
   */
  toCopyBytes?: number,
  /**
   * What a sync would do, where a plan says.
   */
  counts?: DeviceCounts,
  /**
   * Its last run.
   */
  lastSync?: DeviceLastSync,
  /**
   * When its plays must be read by to be sent.
   */
  connectByAtMs?: number,
  /**
   * Moves with anything said of the device, a run's progress included.
   */
  deviceRevision: number,
};

/**
 * What Ritornel is doing with a device.
 */
export type DeviceActivity = "idle" | "reading" | "syncing" | "ejecting";

/**
 * How many albums and tracks, and their bytes.
 */
export type DeviceAmount = {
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
export type DeviceAttention = {
  /**
   * How much it matters (the worst `level` across `reasons`, or `none`).
   */
  level: DeviceAttentionLevel,
  /**
   * Why.
   */
  reasons: Array<DeviceAttentionReason>,
};

/**
 * Why a device asks for attention, or why a plan is not ready yet.
 */
export type DeviceAttentionCode = "does_not_fit" | "conflict" | "many_changes" | "paths_blocked" | "record_behind" | "storage_changed" | "another_devices" | "ask_to_sync" | "connect" | "root_unbound" | "unsupported_driver" | "replay_gain_unread" | "log_too_long" | "sync_failed" | "sync_failed_in_part" | "sync_cut_off" | "read_failed" | "bad_rule" | "logging_off" | (string & {});

/**
 * Whether a device asks for anything.
 */
export type DeviceAttentionLevel = "none" | "needs_you" | "failed";

/**
 * One reason a device asks for attention (or explains why it is waiting).
 */
export type DeviceAttentionReason = {
  /**
   * Why.
   */
  reason: DeviceAttentionCode,
  /**
   * How much this reason matters on its own (`none` for informational wait
   * states such as `replay_gain_unread`).
   */
  level: DeviceAttentionLevel,
  /**
   * When it began, where that is known.
   */
  sinceAtMs?: number,
};

/**
 * Whether what is said was measured now.
 */
export type DeviceBasis = "live" | "last_seen";

/**
 * What a plan does for one rule.
 */
export type DeviceByRule = {
  /**
   * The rule.
   */
  syncRuleId: `syncrule_${string}`,
  /**
   * What of it is copied.
   */
  copy: DeviceAmount,
  /**
   * What of it does not fit.
   */
  cut: DeviceAmount,
};

/**
 * What a device can do.
 */
export type DeviceCapabilities = {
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
export type DeviceChange = "state" | "settings" | "plan" | "actions" | "music" | "plays" | (string & {});

/**
 * What is done about a conflict.
 */
export type DeviceChoice = "keep_library" | "keep_device" | "skip";

/**
 * A device's clock and its host's, read at the same moment.
 *
 * `hostAtMs` is Unix milliseconds (UTC). `deviceAtMs` is the raw reading as
 * the device showed it, its face value encoded as though it were Unix
 * milliseconds; the hub interprets it using the device's stored `logClock`
 * (and the listener's or host's time zone when `"local"`). Clients should read
 * `skewMs` rather than subtracting `deviceAtMs - hostAtMs`, because under
 * `"local"` the raw difference includes the time zone offset.
 */
export type DeviceClock = {
  /**
   * The device's raw reading, its face value encoded as though UTC
   * milliseconds.
   */
  deviceAtMs: number,
  /**
   * Its host's clock in Unix milliseconds (UTC).
   */
  hostAtMs: number,
  /**
   * Signed skew (the interpreted `deviceAtMs` - `hostAtMs`): positive when the
   * device's clock is ahead of the host's, negative when behind. Omitted
   * when `logClock` is `"local"` and no time zone is known to interpret it.
   */
  skewMs?: number,
};

/**
 * The params of `devices.eject` and `devices.forget`.
 */
export type DeviceCommandParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * The device.
   */
  deviceId: `device_${string}`,
};

/**
 * A conflict, and the choice made.
 */
export type DeviceConflict = {
  /**
   * The library's, where it has one.
   */
  library?: DeviceConflictSide,
  /**
   * The device's.
   */
  device: DeviceConflictSide,
  /**
   * What the device's file is told by: a choice names it, and destroys
   * that file and no other.
   */
  signature: string,
  /**
   * The choice made.
   */
  choice?: DeviceChoice,
};

/**
 * One side of a conflict.
 */
export type DeviceConflictSide = {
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
export type DeviceConnection = {
  /**
   * Whether it is attached to a server that can be reached.
   */
  attached: boolean,
  /**
   * The server it is on, or was last.
   */
  hostServerId?: `server_${string}`,
  /**
   * Since when it has been attached, or away.
   */
  sinceAtMs?: number,
  /**
   * When it was ejected, where that is how it went away. Left out while
   * attached, and when it disconnected without being ejected. Persists
   * across hub restarts until the device is attached again; `sinceAtMs` may
   * be absent or later after a restart.
   */
  ejectedAtMs?: number,
  /**
   * How it is connected, where known.
   */
  mode?: DeviceMode,
  /**
   * How fast its connection is, where known.
   */
  speed?: DeviceSpeed,
  /**
   * What keeps it from being reached.
   */
  problem?: DeviceProblem,
};

/**
 * How many tracks, and their bytes.
 */
export type DeviceCount = {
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
export type DeviceCounts = {
  /**
   * What it adds.
   */
  add: DeviceCount,
  /**
   * What it replaces.
   */
  replace: DeviceReplaceCounts,
  /**
   * What it retags in place without copying audio.
   */
  retag: DeviceCount,
  /**
   * What it removes.
   */
  remove: DeviceCount,
  /**
   * What waits for a choice.
   */
  conflict: DeviceCount,
  /**
   * What cannot be done.
   */
  blocked: DeviceCount,
};

/**
 * What became of sending a play read from a device.
 */
export type DeviceDelivery = { "type": "pending" } | { "type": "sending" } | { "type": "accepted" } | { "type": "ignored" } | { "type": "refused" } | { "type": "unknown" } | { "type": "withdrawn" } | { "type": "not_sent",
  /**
   * Why.
   */
  why: DeviceNotSent,
};

/**
 * How many plays came to one delivery.
 */
export type DeviceDeliveryCount = {
  /**
   * What became of them.
   */
  delivery: DeviceDelivery,
  /**
   * How many.
   */
  count: number,
};

/**
 * The result of `devices.get`: a device whole.
 */
export type DeviceDetail = {
  /**
   * What is known of it.
   */
  facts: DeviceFacts,
  /**
   * What it can do.
   */
  capabilities: DeviceCapabilities,
  /**
   * What it said of itself.
   */
  probe?: DeviceProbe,
  /**
   * How much room it has.
   */
  room?: DeviceRoom,
  /**
   * Its settings.
   */
  settings: DeviceSettings,
  /**
   * What it holds, in order, each rule this side cannot read kept whole
   * in its place.
   */
  rules: Array<OpenValue<SyncRule>>,
  /**
   * Moves whenever `rules` changes; pass as `expectedRulesRevision` on
   * `devices.set` when editing the rule list.
   */
  rulesRevision: number,
  /**
   * What starting `devices.sync` allows and requires right now.
   */
  start: DeviceStart,
  /**
   * What the next sync would do.
   */
  plan?: SyncPlan,
  /**
   * The run under way, or the last.
   */
  run?: SyncRun,
  /**
   * The plays read from it.
   */
  plays?: DevicePlayCounts,
  /**
   * The device.
   */
  deviceId: `device_${string}`,
  /**
   * What sort it is.
   */
  kind: DeviceKind,
  /**
   * The software it is synced through.
   */
  family: DeviceFamily,
  /**
   * Its name.
   */
  name: string,
  /**
   * Its picture.
   */
  icon: DeviceIcon,
  /**
   * Whether it is Ritornel's yet.
   */
  setup: DeviceSetup,
  /**
   * Whether it is here.
   */
  connection: DeviceConnection,
  /**
   * What Ritornel is doing with it.
   */
  activity: DeviceActivity,
  /**
   * Whether it asks for anything.
   */
  attention: DeviceAttention,
  /**
   * What a sync would copy to it, where a plan says.
   */
  toCopyBytes?: number,
  /**
   * What a sync would do, where a plan says.
   */
  counts?: DeviceCounts,
  /**
   * Its last run.
   */
  lastSync?: DeviceLastSync,
  /**
   * When its plays must be read by to be sent.
   */
  connectByAtMs?: number,
  /**
   * Moves with anything said of the device, a run's progress included.
   */
  deviceRevision: number,
};

/**
 * The encoder a format is made with.
 */
export type DeviceEncoder = {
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
export type DeviceFacts = {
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
export type DeviceFamily = "folder" | "rockbox" | "zune" | (string & {});

/**
 * The figures of a plan.
 */
export type DeviceFigures = {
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
export type DeviceFormat = { "type": "lossless",
  /**
   * What is done with a lossless master above 16 bits or 44.1 kHz.
   */
  hiRes: DeviceHiRes, } | { "type": "encode",
  /**
   * The encoder's settings.
   */
  target: DeviceLossyTarget,
};

/**
 * One format on offer, and what the device's rules come to in it.
 */
export type DeviceFormatOffer = {
  /**
   * The format, kept whole when it is one a newer server names that this
   * side cannot read.
   */
  format: OpenValue<DeviceFormat>,
  /**
   * The encoder it needs, where it needs one.
   */
  encoder?: DeviceEncoder,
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
export type DeviceFormats = {
  /**
   * Each format the hub can make and the device plays.
   */
  formats: Array<DeviceFormatOffer>,
};

/**
 * What the rows of `devices.actions` and `devices.music` are grouped by.
 */
export type DeviceGroupBy = "album" | "artist" | "track" | "rule";

/**
 * One group of `devices.actions`.
 */
export type DeviceGroupRow = {
  /**
   * The group: the same for as long as its plan or run is.
   */
  groupKey: string,
  /**
   * The group it is in.
   */
  parentKey?: string,
  /**
   * What its actions do, where they all do the same.
   */
  kind?: SyncActionKind,
  /**
   * Why, where they are all there for the same reason.
   */
  reason?: SyncActionReason,
  /**
   * The title.
   */
  title?: string,
  /**
   * The artist.
   */
  artist?: string,
  /**
   * The cover for album groups, or the artist's portrait (falling back to a
   * track's cover) for artist groups.
   */
  imageId?: `image_${string}`,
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
  state: SyncActionState,
};

/**
 * What is done with a lossless master above 16 bits or 44.1 kHz.
 */
export type DeviceHiRes = "as_is" | "cd";

/**
 * How a file is made.
 */
export type DeviceHow = "as_is" | "encode" | "resample";

/**
 * A device's picture. A key is a short lowercase word path, such as
 * `player.ipod_video.black`. A client draws the default for one it does
 * not know.
 */
export type DeviceIcon = {
  /**
   * The one chosen. Omitted for the default.
   */
  key?: string,
  /**
   * The family's for this model.
   */
  default: string,
};

/**
 * What sort of thing the library is synced to.
 */
export type DeviceKind = "portable" | "folder";

/**
 * The last run of a device.
 */
export type DeviceLastSync = {
  /**
   * When it ended, in Unix milliseconds.
   */
  atMs: number,
  /**
   * How.
   */
  outcome: DeviceOutcome,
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
 * The result of `devices.list`.
 */
export type DeviceList = {
  /**
   * Every device that is not forgotten.
   */
  devices: Array<Device>,
};

/**
 * Which clock a device writes its play log in.
 */
export type DeviceLogClock = "local" | "utc";

/**
 * Whether a device logs what it plays.
 */
export type DeviceLogging = "on" | "off" | "unknown";

/**
 * Lossy output codec and its encoder options for a synced device.
 */
export type DeviceLossyTarget = { "type": "mp3",
  /**
   * Quality preset or constant bitrate.
   */
  mode: Mp3, } | { "type": "opus",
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
export type DeviceMode = "rockbox_usb" | "disk_mode" | "mtpz" | (string & {});

/**
 * The result of `devices.music`.
 */
export type DeviceMusic = {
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
  rows: Array<DeviceMusicRow>,
};

/**
 * One group of `devices.music`.
 */
export type DeviceMusicGroupRow = {
  /**
   * The group: the same for as long as what it names is.
   */
  groupKey: string,
  /**
   * The group it is in.
   */
  parentKey?: string,
  /**
   * The title.
   */
  title?: string,
  /**
   * The artist.
   */
  artist?: string,
  /**
   * The cover for album groups, or the artist's portrait (falling back to a
   * track's cover) for artist groups.
   */
  imageId?: `image_${string}`,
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
  pending?: DevicePendingChange,
};

/**
 * The params of `devices.music`.
 */
export type DeviceMusicParams = {
  /**
   * The device.
   */
  deviceId: `device_${string}`,
  /**
   * What the rows are grouped by. Left out, each row is a track. With
   * `rule`, each track is placed in the first current rule that claims
   * it, or in a group of its own when no current rule does.
   */
  groupBy?: DeviceGroupBy,
  /**
   * The group whose track rows are read. Left out, the outermost rows are.
   * Expanding a group always returns its tracks.
   */
  parentKey?: string,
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
export type DeviceMusicRow = { "type": "group" } & DeviceMusicGroupRow | { "type": "track" } & DeviceMusicTrackRow;

/**
 * One track of `devices.music`: a track Ritornel wrote that is on the device.
 *
 * There is at most one row per canonical appearance (`trackId`). If two
 * files are of one appearance, their bytes are summed and the newest
 * `writtenAtMs` is reported.
 */
export type DeviceMusicTrackRow = {
  /**
   * The canonical appearance (unique across rows of a device).
   */
  trackId: `track_${string}`,
  /**
   * The group it is in.
   */
  parentKey?: string,
  /**
   * The title.
   */
  title?: string,
  /**
   * The artist.
   */
  artist?: string,
  /**
   * The album.
   */
  album?: string,
  /**
   * The cover.
   */
  imageId?: `image_${string}`,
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
  pending?: DevicePendingChange,
};

/**
 * Why a play read from a device is not sent.
 */
export type DeviceNotSent = "too_old" | "undated" | "clock_wrong" | "scrobbling_off" | "unmatched" | (string & {});

/**
 * What happens when a removable device is attached.
 */
export type DeviceOnConnect = "nothing" | "ask" | "sync";

/**
 * What happens to an always-present folder when the library changes.
 */
export type DeviceOnLibraryChange = "nothing" | "sync";

/**
 * How a run ended.
 */
export type DeviceOutcome = "complete" | "cut_off" | "failed_in_part" | "failed" | "stopped" | "not_started";

/**
 * The params of `devices.unmanaged` and `devices.plays`.
 */
export type DevicePageParams = {
  /**
   * The device.
   */
  deviceId: `device_${string}`,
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
export type DeviceParams = {
  /**
   * The device.
   */
  deviceId: `device_${string}`,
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
export type DevicePendingChange = {
  /**
   * What it does, where every pending action in the row does the same.
   */
  kind?: SyncActionKind,
  /**
   * Why, where every pending action in the row is for the same reason.
   */
  reason?: SyncActionReason,
  /**
   * How many tracks have a pending action.
   */
  tracks: number,
};

/**
 * A play read from a device.
 */
export type DevicePlay = {
  /**
   * The track, where it matched one.
   */
  trackId?: `track_${string}`,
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
  imageId?: `image_${string}`,
  /**
   * When it began, worked out from its end, where that can be trusted.
   */
  atMs?: number,
  /**
   * Earliest instant the play could have happened, where it is undated.
   */
  notBeforeAtMs?: number,
  /**
   * Latest instant the play could have happened, where it is undated.
   */
  notAfterAtMs?: number,
  /**
   * What became of sending it.
   */
  delivery: DeviceDelivery,
};

/**
 * The plays read from a device, counted.
 */
export type DevicePlayCounts = {
  /**
   * When they were last read.
   */
  lastReadAtMs?: number,
  /**
   * How many there are.
   */
  count: number,
  /**
   * How many came to each delivery.
   */
  deliveries: Array<DeviceDeliveryCount>,
};

/**
 * The result of `devices.plays`.
 */
export type DevicePlays = {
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
  plays: Array<DevicePlay>,
};

/**
 * What a device said of itself.
 */
export type DeviceProbe = {
  /**
   * When it was read.
   */
  readAtMs: number,
  /**
   * Whether it logs what it plays.
   */
  logging: DeviceLogging,
  /**
   * Its clock, where it shows one.
   */
  clock?: DeviceClock,
  /**
   * Anything else to know.
   */
  notes: Array<DeviceProbeNote>,
};

/**
 * An informational note a device or its hub reported during a probe.
 */
export type DeviceProbeNote = "database_manual" | "sidecars_present" | (string & {});

/**
 * What keeps a device that is there from being reached.
 */
export type DeviceProblem = {
  /**
   * Why.
   */
  reason: DeviceProblemReason,
};

/**
 * Why a device that is there cannot be reached.
 */
export type DeviceProblemReason = "root_unbound" | "unsupported_driver" | (string & {});

/**
 * What a folder is for, which sets what it starts with.
 */
export type DevicePurpose = "car_stereo" | "phone" | "other_player" | "plain_copy";

/**
 * What a plan replaces, by why.
 */
export type DeviceReplaceCounts = {
  /**
   * The tags changed.
   */
  tags: DeviceCount,
  /**
   * The picture changed.
   */
  cover: DeviceCount,
  /**
   * The audio changed.
   */
  audio: DeviceCount,
  /**
   * The format changed.
   */
  format: DeviceCount,
};

/**
 * A choice on one conflict.
 */
export type DeviceResolution = {
  /**
   * The conflict.
   */
  syncActionId: `syncaction_${string}`,
  /**
   * The device's file as it was shown.
   */
  signature: string,
  /**
   * The choice.
   */
  choice: DeviceChoice,
};

/**
 * What a rule does.
 */
export type DeviceRole = "in_order" | "always" | "exclude";

/**
 * How much room a device has.
 */
export type DeviceRoom = {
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
  now: DeviceSpace,
  /**
   * What they are after the plan.
   */
  after?: DeviceSpace,
  /**
   * How far the plan is from fitting, when it does not.
   */
  overBytes?: number,
  /**
   * Whether it was measured now.
   */
  basis: DeviceBasis,
};

/**
 * One row of `devices.actions`.
 */
export type DeviceRow = { "type": "group" } & DeviceGroupRow | { "type": "track" } & DeviceTrackRow;

/**
 * A device's settings.
 */
export type DeviceSettings = {
  /**
   * Its format, kept whole when it is one a newer server names that this
   * side cannot read.
   */
  format: OpenValue<DeviceFormat>,
  /**
   * What a folder is for.
   */
  folderPurpose?: DevicePurpose,
  /**
   * The longest side of the cover sent with each track, in its file or
   * beside it as the device takes covers. Omitted when no cover is sent.
   */
  coverPx?: number,
  /**
   * Whether an MP3 also ends in an ID3v1 tag.
   */
  id3v1: boolean,
  /**
   * What is kept free. Omitted when the larger of 1% and 256 MB is kept
   * free.
   */
  reserveBytes?: number,
  /**
   * The most an always-present folder may hold. Omitted when it has no
   * cap.
   */
  limitBytes?: number,
  /**
   * What happens when what is wanted does not fit.
   */
  whenFull: DeviceWhenFull,
  /**
   * What happens when a removable device is attached.
   */
  onConnect?: DeviceOnConnect,
  /**
   * What happens to an always-present folder when the library changes.
   */
  onLibraryChange?: DeviceOnLibraryChange,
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
  logClock?: DeviceLogClock,
  /**
   * After how many days away it is asked for. Omitted when it is never
   * asked for.
   */
  remindAfterDays?: number,
};

/**
 * Whether a device is Ritornel's yet.
 */
export type DeviceSetup = "new" | "ignored" | "ready";

/**
 * What a device's bytes are, at one moment.
 */
export type DeviceSpace = {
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
export type DeviceSpeed = "full" | "high" | "super" | (string & {});

/**
 * What starting `devices.sync` allows and requires right now.
 */
export type DeviceStart = {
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
export type DeviceStarted = {
  /**
   * The run.
   */
  syncRunId: `syncrun_${string}`,
  /**
   * Its job.
   */
  job: Job,
  /**
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * The params of `devices.sync`.
 */
export type DeviceSyncParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * The device.
   */
  deviceId: `device_${string}`,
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
export type DeviceTrackRow = {
  /**
   * The action: the same for as long as its plan or run is.
   */
  syncActionId: `syncaction_${string}`,
  /**
   * The group it is in.
   */
  parentKey?: string,
  /**
   * What it does.
   */
  kind: SyncActionKind,
  /**
   * Why.
   */
  reason: SyncActionReason,
  /**
   * The rule that wants it.
   */
  syncRuleId?: `syncrule_${string}`,
  /**
   * The title.
   */
  title?: string,
  /**
   * The artist.
   */
  artist?: string,
  /**
   * The cover.
   */
  imageId?: `image_${string}`,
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
  how?: DeviceHow,
  /**
   * Its bytes.
   */
  bytes: number,
  /**
   * Where it is.
   */
  state: SyncActionState,
  /**
   * How many of its bytes are written.
   */
  bytesDone: number,
  /**
   * How it failed.
   */
  error?: SyncActionError,
  /**
   * What conflicts.
   */
  conflict?: DeviceConflict,
};

/**
 * What a rule is cut by when not all of it fits.
 */
export type DeviceUnit = "albums" | "tracks";

/**
 * The result of `devices.unmanaged`.
 */
export type DeviceUnmanaged = {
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
  files: Array<DeviceUnmanagedFile>,
};

/**
 * A file on a device that Ritornel did not write.
 */
export type DeviceUnmanagedFile = {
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
  modifiedAtMs?: number,
};

/**
 * The result of a command that changes a device: the receipt, and the
 * device as it then is.
 */
export type DeviceUpdated = {
  /**
   * The device.
   */
  device: Device,
  /**
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * What happens when what is wanted does not fit.
 */
export type DeviceWhenFull = "ask" | "fill";

/**
 * What an event on the `devices` topic carries: at most four a second for
 * one device.
 */
export type DevicesEvent = {
  /**
   * The device.
   */
  deviceId: `device_${string}`,
  /**
   * Its revision after the change.
   */
  deviceRevision: number,
  /**
   * What changed, each once.
   */
  changed: Array<DeviceChange>,
  /**
   * The run under way, whole.
   */
  run?: SyncRun,
};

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
 * Use of drive-reported C2 errors.
 */
export type DiscC2Mode = "auto" | "force_on" | "force_off";

/**
 * A property of the drive to measure.
 */
export type DiscCalibrateCheck = "cache" | "accurate_stream" | "c2" | "offset";

/**
 * Measure the selected drive properties with the disc shown.
 */
export type DiscCalibrateParams = { commandId: `command_${string}`, drive: string, mediaRev: number, checks: Array<DiscCalibrateCheck>,
};

/**
 * The front cover as a small JPEG.
 */
export type DiscCover = { discId: string, mediaRev?: number, edition?: string,
  /**
   * JPEG bytes in hexadecimal.
   */
  hex: string,
};

/**
 * Request a cover using either `drive` with `mediaRev` or `ripId`, never both.
 */
export type DiscCoverParams = { drive?: string, mediaRev?: number, ripId?: string, edition?: string,
};

/**
 * The disc, its possible editions and the evidence for each track.
 */
export type DiscDetail = {
  /**
   * Omitted when the requested rip has no disc in a drive.
   */
  mediaRev?: number, discId: string, accurateRipId: string, cddbId: string, ctdbTocid?: string, barcode?: string, inLibrary: boolean, releaseId?: `release_${string}`, knownRips: number, accurateripStatus: DiscLookupState, ctdbStatus: DiscLookupState, metadataStatus: DiscLookupState, hasCover: boolean, editions: Array<DiscEdition>, editionsTotal: number, nextEditionsCursor?: string, selectedEdition?: string, manualMetadata?: DiscManualMetadata, submitUrl?: string,
  /**
   * Hidden track one audio, when present.
   */
  htoa?: DiscTrackDetail, tracks: Array<DiscTrackDetail>,
  /**
   * Omitted unless the caller holds `folders:manage`.
   */
  destinationDir?: string, logAvailable: boolean, logBlake3?: string, lastVerifyOk?: boolean,
};

/**
 * Discard a held workspace. Published files are never removed.
 */
export type DiscDiscardParams = { commandId: `command_${string}`, ripId: string,
};

/**
 * One drive or saved workspace, with its resolved settings.
 */
export type DiscDriveDetail = {
  /**
   * Omitted when the requested rip has no attached drive.
   */
  summary?: DiscDriveSummary, profile?: DiscDriveProfile, effectiveOptions: DiscEffectiveOptions, disc?: DiscDetail, workspace?: RecoverableRipSummary,
};

/**
 * Drive measurements and the overrides that take precedence over them.
 */
export type DiscDriveProfile = { driveKey: string, vendor: string, product: string, revision: string,
  /**
   * Read offset in stereo samples.
   */
  measuredOffset?: number, offsetSource?: string, offsetConfidence?: number, keyDiscsVerified: number, cacheSectors?: number, accurateStream?: boolean, c2Supported?: boolean, c2EmpiricallyVerified?: boolean, overreadLeadIn?: boolean, overreadLeadOut?: boolean, maxSpeed?: number, overrideReadOffset?: number, overrideC2Mode?: DiscC2Mode, overrideDefeatCache?: boolean, overrideOverreadLeadIn?: boolean, overrideOverreadLeadOut?: boolean, overrideSpeedLimit?: number, overrideGapMode?: DiscGapMode, overrideRipMode?: DiscRipMode, updatedAtMs?: number,
};

/**
 * Current state of a drive or a recoverable rip.
 */
export type DiscDriveState = "empty" | "identifying" | "ready" | "ripping" | "adding" | "saved_unimported" | "added" | "held" | "interrupted" | "calibrating" | "failed" | (string & {});

/**
 * One drive as last seen by the hub.
 */
export type DiscDriveSummary = { drive: string, driveKey: string, name: string, vendor: string, product: string,
  /**
   * Firmware revision.
   */
  revision: string, state: DiscDriveState, away: boolean, loaded: boolean, calibrated: boolean, problem?: string,
  /**
   * Changes when the medium changes, even if another copy has the same disc ID.
   */
  mediaRev: number,
  /**
   * MusicBrainz DiscID.
   */
  discId?: string, title?: string, artist?: string, edition?: string, inLibrary: boolean, releaseId?: `release_${string}`, ripId?: string,
  /**
   * Follow with jobs.get or cancel with jobs.cancel.
   */
  activeJobId?: `job_${string}`, phase?: DiscPhase, progressPercent?: number,
  /**
   * Current multiple of CD playback speed, in hundredths.
   */
  speedX100?: number, remainingDurationMs?: number, uncertainTracks: number, hasCover: boolean,
};

/**
 * The hub's drive snapshot and one page of recoverable rips.
 */
export type DiscDrives = { bootId: `boot_${string}`,
  /**
   * Compare with a discs event from the same boot.
   */
  revision: number,
  /**
   * Whether discovery is still in progress.
   */
  looking: boolean, drives: Array<DiscDriveSummary>, recoverableRips: Array<RecoverableRipSummary>, nextCursor?: string,
};

/**
 * One candidate for the disc, in track order.
 */
export type DiscEdition = {
  /**
   * Opaque selection token to pass back as edition.
   */
  editionId: string, source: Open<DiscMetadataSource>, title: string, artist: string, date?: string, country?: string, label?: string, catalogNumber?: string, barcode?: string, mediaFormat?: string, discNumber: number, discTotal: number, discSubtitle?: string, packaging?: string, note?: string, hasCover: boolean, approximate: boolean, titles: Array<string>,
  /**
   * Empty for a single-artist release. Otherwise one artist per title, in order.
   */
  trackArtists: Array<string>,
};

/**
 * The options in force for this drive or frozen for this rip.
 */
export type DiscEffectiveOptions = {
  /**
   * Read offset in stereo samples.
   */
  readOffset: number, offsetSource: string, ripMode: DiscRipMode, outputFormat: DiscOutputFormat, flacCompression: DiscFlacCompression, gapMode: DiscGapMode, c2Mode: DiscC2Mode, defeatCache: boolean, overreadLeadIn: boolean, overreadLeadOut: boolean, speedLimit?: number, computeReplaygain: boolean, deemphasize: boolean, writeCue: boolean, writeLog: boolean, strictEdges: boolean, ejectAfterRip: boolean,
};

/**
 * Eject only if the drive still holds the medium shown.
 */
export type DiscEjectParams = { commandId: `command_${string}`, drive: string, mediaRev: number,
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
 * Compression effort for lossless FLAC encoding.
 */
export type DiscFlacCompression = "fast" | "standard" | "best";

/**
 * Where the pre-emphasis flag was found.
 */
export type DiscFlagSource = "none" | "toc" | "subcode" | "both";

/**
 * Where pregaps go in the output.
 */
export type DiscGapMode = "append" | "prepend" | "leave_out" | "single_file";

/**
 * Give exactly one of drive and ripId.
 */
export type DiscGetParams = { drive?: string, ripId?: string, editionsLimit?: number, editionsCursor?: string,
};

/**
 * A job to follow with jobs.get or stop with jobs.cancel.
 */
export type DiscJobStarted = { jobId: `job_${string}`,
  /**
   * Present for rip and keep, and when verifying a particular rip.
   */
  ripId?: string,
  /**
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * The state the caller saw when deciding to keep a rip.
 */
export type DiscKeepExpectedState = "held" | "saved_unimported";

/**
 * Publish a held rip or retry the import of one already saved.
 * When `expectedState` is `held`, supply at most one of `edition` and
 * `manualMetadata`. For `saved_unimported`, the hub rejects either field.
 */
export type DiscKeepParams = { commandId: `command_${string}`, ripId: string,
  /**
   * Refuse if the workspace is no longer in this state.
   */
  expectedState: DiscKeepExpectedState, edition?: string, manualMetadata?: DiscManualMetadata,
};

/**
 * The result of `curation.discs`.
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
 * Page through recoverable rips. Every page includes all current drives.
 */
export type DiscListParams = { limit?: number, cursor?: string,
};

/**
 * Whether the checksum on the complete log matches its contents.
 */
export type DiscLogIntegrity = "valid" | "invalid" | "missing_checksum" | (string & {});

/**
 * A UTF-8 page and the integrity of the complete log.
 */
export type DiscLogPage = { offsetBytes: number, text: string, totalBytes: number,
  /**
   * Omitted on the last page.
   */
  nextOffsetBytes?: number,
  /**
   * Canonical digest of the whole log.
   */
  blake3: string, integrity: DiscLogIntegrity,
};

/**
 * Read a page starting on a UTF-8 character boundary.
 */
export type DiscLogParams = { ripId: string,
  /**
   * Start at zero when omitted.
   */
  offsetBytes?: number,
  /**
   * At most MAX_DISC_LOG_PAGE_BYTES.
   */
  limitBytes?: number,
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
  albums: Array<CatalogAlbum>,
};

/**
 * Which lookup to perform.
 */
export type DiscLookupAction = "identify" | "refresh" | "fuzzy" | "resolve_release";

/**
 * Look up the disc shown, or resolve a provider release.
 */
export type DiscLookupParams = { commandId: `command_${string}`, drive: string, mediaRev: number, action: DiscLookupAction,
  /**
   * MusicBrainz or Discogs for resolve_release.
   */
  source?: DiscLookupSource,
  /**
   * Release identifier in that source.
   */
  release?: string,
};

/**
 * A service that can resolve a release by ID.
 */
export type DiscLookupSource = "musicbrainz" | "discogs";

/**
 * Outcome of asking one service about the disc.
 */
export type DiscLookupState = "not_checked" | "matched" | "not_found" | "offline" | "failed" | (string & {});

/**
 * Album and track details supplied by the listener.
 */
export type DiscManualMetadata = { title: string, artist: string, date?: string, discNumber?: number, discTotal?: number, discSubtitle?: string, genre?: string, label?: string, catalogNumber?: string, barcode?: string, tracks: Array<DiscManualTrack>,
};

/**
 * Details supplied for a numbered track.
 */
export type DiscManualTrack = { number: number, title: string, artist?: string, composer?: string, isrc?: string,
};

/**
 * Where an edition came from. New providers can supply editions.
 */
export type DiscMetadataSource = "musicbrainz" | "discogs" | "cd_text" | "manual" | (string & {});

/**
 * Audio file format.
 */
export type DiscOutputFormat = "flac" | "wav";

/**
 * Work in progress on a drive or rip.
 */
export type DiscPhase = "reading" | "reading_again" | "settling" | "repairing" | "encoding" | "scanning" | "calibrating" | "verifying" | (string & {});

/**
 * The saved drive profile, omitted after a reset.
 */
export type DiscProfileSet = { profile?: DiscDriveProfile,
  /**
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * How the drive reads audio.
 */
export type DiscRipMode = "secure" | "test_and_copy" | "burst";

/**
 * Start a rip, or give a held rip ID to retry its uncertain tracks.
 */
export type DiscRipParams = { commandId: `command_${string}`, drive: string, mediaRev: number,
  /**
   * MusicBrainz DiscID of the disc shown.
   */
  discId: string,
  /**
   * A retry uses the original plan.
   */
  ripId?: string,
  /**
   * Select an offered edition. Mutually exclusive with `manualMetadata`.
   */
  edition?: string, manualMetadata?: DiscManualMetadata,
  /**
   * Physical track numbers for a partial rip. Omit for all audio tracks.
   */
  tracks?: Array<number>,
  /**
   * Suppress network lookups for this rip.
   */
  offline?: boolean, ripMode?: DiscRipMode, outputFormat?: DiscOutputFormat, flacCompression?: DiscFlacCompression, gapMode?: DiscGapMode, computeReplaygain?: boolean, deemphasize?: boolean, writeCue?: boolean, writeLog?: boolean, strictEdges?: boolean, ejectAfterRip?: boolean,
};

/**
 * Set overrides for a physical drive. Null clears an override, omission keeps it.
 */
export type DiscSetProfileParams = { commandId: `command_${string}`, driveKey: string,
  /**
   * Remove the entire profile, including measurements. A reset cannot
   * be combined with any override patch, even one that clears a value.
   */
  reset?: boolean, readOffset?: number | null, c2Mode?: DiscC2Mode | null, defeatCache?: boolean | null, overreadLeadIn?: boolean | null, overreadLeadOut?: boolean | null, speedLimit?: number | null, gapMode?: DiscGapMode | null, ripMode?: DiscRipMode | null,
};

/**
 * An interval measured from the start of a track.
 */
export type DiscTimeRange = { positionMs: number, durationMs: number,
};

/**
 * One track, with read progress and verification evidence.
 */
export type DiscTrackDetail = { number: number, isData: boolean, durationMs: number, readDurationMs: number, pregapDurationMs: number, state: DiscTrackState, preEmphasis: boolean, preEmphasisSource: DiscFlagSource, copyPermitted: boolean, fourChannel: boolean, hdcd: boolean, isrc?: string, accurateRipV1?: number, accurateRipV2?: number, accurateRipTotal: number, accurateRipShift?: number, ctdb: number, ctdbTotal: number, testCopyVerified?: boolean, testCopyInconclusive: boolean, rereadSectors: number, votedSectors: number, repairedSamples: number, missingEdgeSamples: number, damagedDurationMs: number,
  /**
   * At most MAX_SUSPICIOUS_RANGES_PER_TRACK intervals.
   */
  suspiciousRanges: Array<DiscTimeRange>,
  /**
   * Count before truncation.
   */
  suspiciousRangesTotal: number,
};

/**
 * How far extraction and verification of one track have got.
 */
export type DiscTrackState = "waiting" | "reading" | "read" | "verified" | "consistent" | "repaired" | "uncertain" | "skipped" | "data" | (string & {});

/**
 * Verify exactly one saved rip or library release without changing its files.
 */
export type DiscVerifyParams = { commandId: `command_${string}`, ripId?: string, releaseId?: `release_${string}`,
  /**
   * Suppress network lookups. Defaults to false.
   */
  offline?: boolean,
};

/**
 * A hint to refresh disc snapshots older than this revision on this boot.
 */
export type DiscsEvent = { bootId: `boot_${string}`, revision: number,
};

/**
 * The params of `curation.discs`.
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
 * The params of `health.dismiss`.
 */
export type DismissParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
};

/**
 * The result of `health.dismiss`: the receipt, and the record as the
 * status now says it.
 */
export type Dismissed = { record: HealthReport,
  /**
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * The colour a picture is mostly made of: the hue it has most of,
 * counting each pixel by how coloured it is, and how strong the colour
 * is there. It is a hue and not a colour to paint with: a client sets its
 * lightness for its own palette, so that it reads on a dark window and a
 * light one alike. It is omitted where it would be given for a picture
 * that is close to grey all over, or one that could not be read.
 */
export type DominantColor = {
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
 * Sample processing applied before encoding.
 */
export type Dsp = {
  /**
   * Gain tag applied to the samples.
   */
  replayGain: ReplayGain,
  /**
   * Sample-rate ceiling in Hz. Omitted to use the encoder default.
   */
  maxRateHz?: number,
  /**
   * Bit-depth ceiling for FLAC. Omitted to keep the master's.
   */
  maxBits?: number,
};

/**
 * The params of `library.editMetadata`. A field it does not name is
 * refused, and `value` is never left out, so a misspelt or forgotten
 * `value` never withdraws an edit.
 */
export type EditMetadataParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * What is edited.
   */
  target: MetadataTarget,
  /**
   * Which of its fields: `name` of an artist, `title` of a recording or
   * track, `album` or `date` of a release, `original_date` or
   * `primary_type` of a release group.
   */
  field: MetadataField,
  /**
   * The library's value, which wins over every file's tag; `null`
   * withdraws it and the tags are shown again. It is never left out: a
   * call that forgot it must not withdraw an edit.
   */
  value: string | null,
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
 * The result of `ops.entity`.
 */
export type EntityProvenance = {
  /**
   * The requested entity.
   */
  entity: InspectedEntity,
  /**
   * The canonical entity when the requested entity was merged/redirected.
   */
  canonical?: InspectedEntity,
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
};

/**
 * What went wrong. A client decides what to do by this and never by the
 * message.
 *
 * The set is open: a newer server may send a code an older client does not
 * know, which that client reads as a failure it cannot act on rather than
 * failing to read the whole response.
 */
export type ErrorCode = "invalid" | "not_found" | "conflict" | "plan_stale" | "unavailable" | "forbidden" | "unsupported" | "idempotency_mismatch" | "internal" | (string & {});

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
   * What the client needs to act on the error, by code, with its reason
   * as `reason` when it has one. It is an empty object when there is
   * nothing to add.
   */
  details: { reason?: ErrorReason, [key: string]: JsonValue | undefined },
};

/**
 * Why a call was refused, finer than its code: what
 * `details.reason` holds when an error has one.
 *
 * The set is open, as the codes are: a reason a newer server adds
 * is read as one this side does not know, which a client treats as
 * an error with no reason it can act on.
 */
export type ErrorReason = "not_built" | "hello_required" | "too_many_calls" | "hub_only" | "no_library" | "no_player" | "player_busy" | "player_unreachable" | "server_unreachable" | "unknown_server" | "hub_unreachable" | "query_session_closed" | "fixed_volume" | "not_a_hub" | "not_linked" | "loopback_only" | "another_key" | "another_hub" | "another_library" | "refused" | "link_changed" | "rotation_unconfirmed" | "attempt_used" | "bad_send_stamps" | "malformed_record" | "export_folder_inside" | "export_folder_missing" | "export_failed" | "applied" | "dry_run" | "no_credentials" | "not_signed_in" | "no_machine_id" | "no_time_zones" | "scan_running" | "lookups_off" | "set_elsewhere" | "already_chosen" | "no_discs" | "no_devices" | "busy" | "not_attached" | "rules_stale" | "actions_expired" | "folder_taken" | "signature" | "ignored" | "not_read" | "never_read" | "forgotten" | "unknown_family" | "syncing" | "replay_gain_unread" | "log_too_long" | "not_removable" | "not_ejectable" | "disk_unknown" | "attached_again" | "eject_failed" | "no_backup_place" | "backup_place_missing" | "backup_place_inside" | "backup_place_foreign" | "backup_place_unclear" | "backup_running" | "library_settling" | "backup_failed" | (string & {});

/**
 * The params of an event notification: the topic, and what it carries.
 *
 * The set is open, as the topics are where a server writes them.
 */
export type Event = { "topic": "servers" } & ServersEvent | { "topic": "players" } | { "topic": "jobs" } & JobsEvent | { "topic": "library" } & LibraryEvent | { "topic": "playback" } & PlaybackEvent | { "topic": "progress" } & ProgressEvent | { "topic": "queue" } & QueueEvent | { "topic": "devices" } & DevicesEvent | { "topic": "providers" } | { "topic": "discs" } & DiscsEvent;

/**
 * What a thing is called at an online service.
 */
export type ExternalId = {
  /**
   * The service and the kind of thing, such as `musicbrainz:release`. A
   * client shows one it does not know as it came.
   */
  scheme: string,
  /**
   * The ID there.
   */
  value: string,
};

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
export type FactKind = "recording_plays" | "first_heard" | "its_year" | "time_of_day" | "on_this_day" | "played_most" | "not_since" | (string & {});

/**
 * A file as the owner judges it: where it is and what its tags say.
 */
export type FileFacts = {
  /**
   * The source item's ID.
   */
  sourceItemId: `sourceitem_${string}`,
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
  sourceItemId: `sourceitem_${string}`,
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
   * `album_artists`, `album_artist_sort`, `mb_album_artist`,
   * `disc_number`, `track_number`, `mb_release_group`, `mb_release`,
   * `primary_type` or `original_date`.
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
   * `curation.preview`.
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
 * The params of `focus`.
 */
export type FocusParams = {
  /**
   * What the session has on screen now, in place of what it had. Nothing when
   * left out.
   */
  subject?: LibrarySubject,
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
  bitDepth?: number,
  /**
   * Samples a second.
   */
  sampleRateHz: number,
  /**
   * The bit rate, for a lossy format.
   */
  bitrateKbps?: number,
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
 * An entry in queue order. Shuffle positions preserve the separate play order.
 */
export type HandoffEntry = {
  /**
   * Stable ID of the current entry.
   */
  entryId: `queueentry_${string}`,
  /**
   * Track to play.
   */
  trackId: `track_${string}`,
  /**
   * How this track was queued.
   */
  context: PlayContext,
  /**
   * Position in the shuffled play order, when enabled.
   */
  shufflePosition?: number,
};

/**
 * The durable outcome of a step, or a load whose receipt is still absent.
 */
export type HandoffResult = { "type": "taken", snapshot: HandoffSnapshot, } | { "type": "loaded" } | { "type": "not_loaded" } | { "type": "released" };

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
  entryId: `queueentry_${string}`,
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
  observationId?: `observation_${string}`,
  /**
   * Library listener for the continued listen.
   */
  listenerId?: `listener_${string}`,
  /**
   * Source revision used to guard a delayed release.
   */
  queueRevision: number,
};

/**
 * The hardware the sound came out of.
 */
export type HardwareKind = "computer" | "phone" | "tablet" | "watch" | "speaker" | "tv" | "car" | "console" | "group" | "other";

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
 * A warning, one thing that has stopped the record advancing, or a note,
 * one thing that happened that no one can act on; and since when.
 */
export type HealthProblem = { kind: HealthProblemKind,
  /**
   * When it began, as Unix milliseconds.
   */
  beganAtMs: number,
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
   * Whether it lasts until `health.dismiss` sets it aside. The others
   * end when what is wrong is put right.
   */
  dismissable: boolean,
  /**
   * Whether something failed, said as a failure; otherwise it asks for
   * attention. A client reads this, not `kind`, to tell the two apart.
   * Never set on a note.
   */
  failed: boolean,
};

/**
 * What a warning or a note is about.
 */
export type HealthProblemKind = "capture_unsaved" | "captures_undelivered" | "scrobbles_unknown" | "scrobbles_withdrawn" | "scrobbles_refused" | "sign_in_needed" | "import_failed" | "unreadable" | (string & {});

/**
 * Whether the listening record is advancing: each listen saved and taken
 * into history, each scrobble answered, each import done. Music can go on
 * playing while it does not, so this is said wherever the status is.
 */
export type HealthReport = {
  /**
   * The warnings: what is wrong now and can be put right, oldest first.
   * Empty when the record advances.
   */
  problems: Array<HealthProblem>,
  /**
   * The notes: what the person should know and can do nothing about,
   * oldest first. They do not stop the record.
   */
  notes: Array<HealthProblem>,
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
   * Its artist's key, which `history.album` takes.
   * The key is opaque and not to be stored long-term: store `releaseGroupId` when there is one.
   */
  artistKey: string,
  /**
   * Its own key, under its artist, which `history.album` takes.
   * The key is opaque and not to be stored long-term: store `releaseGroupId` when there is one.
   */
  key: string,
  /**
   * Its artist's name and its own.
   */
  artistName: string, name: string,
  /**
   * The library's release group, when it is one.
   */
  releaseGroupId?: `releasegroup_${string}`,
  /**
   * The album, as a subject that History reads take. Left out by servers
   * before contract 20.
   */
  subject?: HistorySubject,
  /**
   * The album's credited artist, as a subject that History reads take. There
   * only when that artist has a counted play on this album, so a compilation
   * has none ("Subjects" in docs/internals/contract.md). Left out by servers
   * before contract 20.
   */
  artistSubject?: HistorySubject,
  /**
   * The album's cover ("Pictures and colours" in
   * docs/internals/contract.md). Left out when the hub has none, and by
   * servers before contract 20.
   */
  imageId?: `image_${string}`,
  /**
   * The colour stored for `imageId`. Left out when none is stored or the
   * picture is close to grey, and by servers before contract 20.
   */
  dominantColor?: DominantColor,
  /**
   * The plays in scope.
   */
  plays: number,
  /**
   * The local date of the first dated play in scope, as `YYYY-MM-DD`. Left
   * out when no play in scope is dated.
   */
  firstPlayedDate?: string,
  /**
   * The local date of the last dated play in scope, as `YYYY-MM-DD`. Left
   * out when no play in scope is dated.
   */
  lastPlayedDate?: string,
  /**
   * On how many distinct local dates it was played in scope, by its dated
   * plays. Left out by servers before contract 20.
   */
  days?: number,
  /**
   * All its counted plays, dated or not, whatever the scope. Left out by
   * servers before contract 20.
   */
  lifetimePlays?: number,
  /**
   * The local date of the first of all its dated plays, as `YYYY-MM-DD`,
   * whatever the scope. Left out when it has no dated play, and by servers
   * before contract 20.
   */
  lifetimeFirstPlayedDate?: string,
  /**
   * The local date of the last of all its dated plays, as `YYYY-MM-DD`,
   * whatever the scope. Left out when it has no dated play, and by servers
   * before contract 20.
   */
  lifetimeLastPlayedDate?: string,
  /**
   * The local date of the last of all its dated plays before
   * `scope.fromDate`, as `YYYY-MM-DD`. Left out when the request gives no
   * `scope.fromDate` or no dated play is earlier, and by servers before
   * contract 20.
   */
  lastPlayedBeforeScope?: string,
  /**
   * Its plays in scope by period, oldest period first, with no entry for a
   * period that has none: the counts `history.span` gives for it under the
   * same scope. There only when the request gave `seriesBy`.
   */
  series?: Array<PeriodPlays>,
};

/**
 * The result of `history.albums`: every album heard, as asked.
 */
export type HeardAlbums = {
  /**
   * This page of them. It can hold fewer than `limit` while there are more
   * ("Answer size" in docs/internals/contract.md).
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
   * The key is opaque and not to be stored long-term: store `artistId` when there is one.
   */
  key: string,
  /**
   * Their name: the library's, or as their plays spell it most.
   */
  name: string,
  /**
   * The library's artist, when they are one.
   */
  artistId?: `artist_${string}`,
  /**
   * The artist, as a subject that History reads take. Left out by servers
   * before contract 20.
   */
  subject?: HistorySubject,
  /**
   * The artist's portrait, or a record cover standing in for one ("Pictures
   * and colours" in docs/internals/contract.md). Left out when the hub has
   * neither, and by servers before contract 20.
   */
  imageId?: `image_${string}`,
  /**
   * Whether `imageId` is a portrait and not a cover standing in for one.
   * There whenever `imageId` is.
   */
  portrait?: boolean,
  /**
   * The colour stored for `imageId`. Left out when none is stored or the
   * picture is close to grey, and by servers before contract 20.
   */
  dominantColor?: DominantColor,
  /**
   * The plays in scope.
   */
  plays: number,
  /**
   * The local date of the first dated play in scope, as `YYYY-MM-DD`. Left
   * out when no play in scope is dated.
   */
  firstPlayedDate?: string,
  /**
   * The local date of the last dated play in scope, as `YYYY-MM-DD`. Left
   * out when no play in scope is dated.
   */
  lastPlayedDate?: string,
  /**
   * On how many distinct local dates it was played in scope, by its dated
   * plays. Left out by servers before contract 20.
   */
  days?: number,
  /**
   * All its counted plays, dated or not, whatever the scope. Left out by
   * servers before contract 20.
   */
  lifetimePlays?: number,
  /**
   * The local date of the first of all its dated plays, as `YYYY-MM-DD`,
   * whatever the scope. Left out when it has no dated play, and by servers
   * before contract 20.
   */
  lifetimeFirstPlayedDate?: string,
  /**
   * The local date of the last of all its dated plays, as `YYYY-MM-DD`,
   * whatever the scope. Left out when it has no dated play, and by servers
   * before contract 20.
   */
  lifetimeLastPlayedDate?: string,
  /**
   * The local date of the last of all its dated plays before
   * `scope.fromDate`, as `YYYY-MM-DD`. Left out when the request gives no
   * `scope.fromDate` or no dated play is earlier, and by servers before
   * contract 20.
   */
  lastPlayedBeforeScope?: string,
  /**
   * Its plays in scope by period, oldest period first, with no entry for a
   * period that has none: the counts `history.span` gives for it under the
   * same scope. There only when the request gave `seriesBy`.
   */
  series?: Array<PeriodPlays>,
};

/**
 * The result of `history.artists`: every artist heard, as asked.
 */
export type HeardArtists = {
  /**
   * This page of them. It can hold fewer than `limit` while there are more
   * ("Answer size" in docs/internals/contract.md).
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
 * Keeps, of the artists, albums or songs in scope, those whose whole history
 * has one shape.
 *
 * A filter measures all of an entity's own counted plays. The scope's dates
 * say what "in the scope" and "before the scope" mean, and `scope.subject` and
 * `scope.timeOfWeek` are ignored, though they do narrow the dates a row shows.
 * A client therefore cannot work a filter out again from a row ("Ranked lists"
 * in docs/internals/contract.md).
 *
 * A filter decides from the plays whose dates are known, and leaves an entity
 * out wherever another play could change the answer: when the entity has a
 * play stamped after now, and when a play of unknown date could have fallen
 * where it matters ("Ranked lists" in docs/internals/history.md says between
 * which dates such a play may have fallen). A year is a calendar year, and one
 * counted from 29 February ends on 28 February.
 */
export type HeardFilter = "new" | "came_back" | "only_then" | "gone_quiet";

/**
 * The params of `history.artists`, `history.albums`, and `history.songs`.
 */
export type HeardListParams = {
  /**
   * The order. Played most first when left out.
   */
  order?: HeardOrder,
  /**
   * How many rows. [`DEFAULT_HEARD`] (100) when left out. `history.artists`
   * and `history.albums` read more than [`MAX_HEARD`] (1,000) as 1,000, and
   * answer `0` with an empty page and its `total`. `history.songs` refuses
   * `0` and more than [`MAX_SONGS`] (500) as `invalid`. With `seriesBy`,
   * each of the three refuses more than [`MAX_SERIES_LIMIT`] (100).
   */
  limit?: number,
  /**
   * How many to pass over first, and `0` when left out. For the next page,
   * add the number of rows received, which can be fewer than `limit`.
   */
  offset?: number,
  /**
   * The scope. Omit for all music over all time.
   */
  scope?: HistoryScope,
  /**
   * Keep only the entities whose whole history has one shape
   * ([`HeardFilter`]). Omit for no filter.
   */
  filter?: HeardFilter,
  /**
   * Give each row its plays by period, as `series`. Omit for no series. It
   * needs a `limit` of at most [`MAX_SERIES_LIMIT`] (100). `day` also needs
   * `scope.fromDate` and `scope.toDate` covering at most [`MAX_SERIES_DAYS`]
   * (366) days, both ends counted, and `day_hour` needs both covering at
   * most [`MAX_SPAN_DAY_HOUR_DAYS`] (64). A request outside these is refused
   * as `invalid`.
   */
  seriesBy?: SpanGranularity,
};

/**
 * How `history.artists`, `history.albums`, and `history.songs` order what they
 * list. Rows of equal rank come in the order "Tie order" in
 * docs/internals/contract.md gives.
 */
export type HeardOrder = "plays" | "first" | "last" | "days";

/**
 * One song heard. A bound play is of its recording, and an unbound play is of
 * the song that its artist key and title key name together. An unbound play
 * with an empty artist or title key is of no song and is left out ("Subjects"
 * in docs/internals/contract.md).
 */
export type HeardSong = {
  /**
   * The song, as a subject that History reads take.
   */
  subject: HistorySubject,
  /**
   * The song's first-credited artist, as a subject that History reads take,
   * when one is known.
   */
  artistSubject?: HistorySubject,
  /**
   * Its title: the library's, or the spelling played most.
   */
  title: string,
  /**
   * Display artist name.
   */
  artistName: string,
  /**
   * The cover of one of the song's albums ("Pictures and colours" in
   * docs/internals/contract.md). Left out when the hub has none.
   */
  imageId?: `image_${string}`,
  /**
   * The colour stored for `imageId`. Left out when none is stored or the
   * picture is close to grey.
   */
  dominantColor?: DominantColor,
  /**
   * The albums the song was heard from in scope, most plays first and then
   * in the order "Tie order" in docs/internals/contract.md gives. At most
   * [`MAX_SONG_ALBUMS`] (10).
   */
  albums: Array<SongAlbum>,
  /**
   * How many albums the song was heard from in scope. There only when that
   * is more than [`MAX_SONG_ALBUMS`] (10), so that `albums` leaves some out.
   */
  albumCount?: number,
  /**
   * The plays in scope.
   */
  plays: number,
  /**
   * The local date of the first dated play in scope, as `YYYY-MM-DD`. Left
   * out when no play in scope is dated.
   */
  firstPlayedDate?: string,
  /**
   * The local date of the last dated play in scope, as `YYYY-MM-DD`. Left
   * out when no play in scope is dated.
   */
  lastPlayedDate?: string,
  /**
   * On how many distinct local dates it was played in scope, by its dated
   * plays. Left out by servers before contract 20.
   */
  days?: number,
  /**
   * All its counted plays, dated or not, whatever the scope. Left out by
   * servers before contract 20.
   */
  lifetimePlays?: number,
  /**
   * The local date of the first of all its dated plays, as `YYYY-MM-DD`,
   * whatever the scope. Left out when it has no dated play, and by servers
   * before contract 20.
   */
  lifetimeFirstPlayedDate?: string,
  /**
   * The local date of the last of all its dated plays, as `YYYY-MM-DD`,
   * whatever the scope. Left out when it has no dated play, and by servers
   * before contract 20.
   */
  lifetimeLastPlayedDate?: string,
  /**
   * The local date of the last of all its dated plays before
   * `scope.fromDate`, as `YYYY-MM-DD`. Left out when the request gives no
   * `scope.fromDate` or no dated play is earlier, and by servers before
   * contract 20.
   */
  lastPlayedBeforeScope?: string,
  /**
   * Its plays in scope by period, oldest period first, with no entry for a
   * period that has none: the counts `history.span` gives for it under the
   * same scope. There only when the request gave `seriesBy`.
   */
  series?: Array<PeriodPlays>,
};

/**
 * The result of `history.songs`.
 */
export type HeardSongs = {
  /**
   * This page of them. It can hold fewer than `limit` while there are more
   * ("Answer size" in docs/internals/contract.md).
   */
  songs: Array<HeardSong>,
  /**
   * How many distinct songs matched in all.
   */
  total: number,
  /**
   * The library revision this was read at.
   */
  libraryRevision: number,
};

/**
 * The params of `server.hello`: who is calling.
 *
 * The one call whose params take fields they do not know: a hello is read
 * before either side knows the other's contract version, so a peer whose
 * range this build shares is greeted whatever a later contract added, and
 * one whose range it does not share hears `unsupported`, never `invalid`.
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
   * The key is opaque and not to be stored long-term: store `ref` when there is one.
   */
  artistKey?: string,
  /**
   * An album heard: its own key, under its artist.
   * The key is opaque and not to be stored long-term: store `ref` when there is one.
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
  artistId?: `artist_${string}`,
  /**
   * An artist heard, by their name's key.
   * The key is opaque and not to be stored long-term: store `artistId` when there is one.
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
  commandId: `command_${string}`,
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
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * The params of `history.neighbors`: which songs were played next after one
 * song, or just before it.
 *
 * For each counted, dated play of the scope's song in scope, the neighbour is
 * the nearest counted play after it (`next`) or before it (`previous`) in the
 * same listening session. A play that does not count is passed over, though it
 * still decides where the session ends. Each pairing of a play with its
 * neighbour is one transition. A song is never its own neighbour: where the
 * nearest counted play is of the same song, which a recording merged into this
 * one is, that play has no neighbour and the read looks no further.
 */
export type HistoryNeighborsParams = {
  /**
   * The scope. Its `subject` is required and must be a song, and anything
   * else is refused as `invalid`.
   */
  scope: HistoryScope,
  /**
   * Whether to list the songs played next or the songs played before.
   */
  direction: NeighborDirection,
  /**
   * The order. Most transitions (`transitions`) first when left out.
   */
  order?: NeighborOrder,
  /**
   * How many songs: 1 to [`MAX_SONGS`] (500), and [`DEFAULT_HEARD`] (100)
   * when left out. `0` or more than 500 is refused as `invalid`.
   */
  limit?: number,
  /**
   * How many to pass over first, and `0` when left out. For the next page,
   * add the number of rows received, which can be fewer than `limit`.
   */
  offset?: number,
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
  firstPlayedDate?: string,
  /**
   * The local date of the last play, as `YYYY-MM-DD`. Left out when the
   * last play has no local date, though an earlier one has.
   */
  lastPlayedDate?: string,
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
 * One play in `history.plays`: a [`Play`] with its session identity and
 * first-ever marks.
 */
export type HistoryPlay = {
  /**
   * Whether this play begins a listening session: it began 30 minutes or
   * more after the play before it ended. Midnight begins none. Always exact.
   */
  sessionStart: boolean,
  /**
   * The play that began this play's session, which is this play when
   * `sessionStart` is `true`. It is the same on every page and in every
   * read. Left out when that play is more than [`MAX_SESSION_WALK`] plays
   * earlier.
   */
  sessionStartPlayId?: `play_${string}`,
  /**
   * Whether this is the listener's earliest counted, dated play of its song,
   * over all time and whatever the request's scope. `false` for a play that
   * does not count or is not dated, for an unbound play with no
   * `songSubject`, and when an earlier play of the song with no known date
   * may exist.
   */
  firstSongPlay: boolean,
  /**
   * Whether this is the listener's earliest counted, dated play on which its
   * first-credited artist is credited first, over all time and whatever the
   * request's scope. An earlier play that credits the artist in another
   * place neither takes the mark nor withholds it. `false` for a play that
   * does not count or is not dated, and when an earlier play of the artist
   * with no known date may exist.
   */
  firstArtistPlay: boolean,
  /**
   * The play. Its ID is computed, and a client that meets one it does
   * not know reads again.
   */
  playId: `play_${string}`,
  /**
   * When it was: when it began for a listen, or worked out from its end
   * for a stream or a player's log. Left out for a play with no date.
   */
  playedAtMs?: number,
  /**
   * Its local date, as `YYYY-MM-DD`, in `zoneName`.
   */
  localDate?: string,
  /**
   * Its local hour.
   */
  localHour?: number,
  /**
   * The zone its local date is in.
   */
  zoneName?: string,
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
  playedMs?: number,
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
   * The captures behind it, the first first.
   */
  captures: Array<PlayedCapture>,
};

/**
 * The result of `history.plays`.
 */
export type HistoryPlays = {
  /**
   * The plays, oldest first. It can hold fewer than `limit` while there are
   * more ("Answer size" in docs/internals/contract.md).
   */
  plays: Array<HistoryPlay>,
  /**
   * The cursor to give as `before` for older plays. Left out when there are
   * none in scope.
   */
  older?: PlayCursor,
  /**
   * The cursor to give as `after` for newer plays. Left out when there are
   * none in scope.
   */
  newer?: PlayCursor,
  /**
   * The library revision this was read at.
   */
  libraryRevision: number,
};

/**
 * The params of `history.plays`.
 */
export type HistoryPlaysParams = {
  /**
   * Give the page centred on this play. Not with `scope.fromDate`,
   * `scope.toDate`, `before` or `after`. `scope.subject` and
   * `scope.timeOfWeek` narrow the plays around it, and a play that does not
   * exist or that they leave out is `not_found`.
   */
  aroundPlayId?: `play_${string}`,
  /**
   * The scope. Omit for every play.
   */
  scope?: HistoryScope,
  /**
   * Give the plays just older than this cursor, which is another page's
   * `older`. Not with `after` or `aroundPlayId`.
   */
  before?: PlayCursor,
  /**
   * Give the plays just newer than this cursor, which is another page's
   * `newer`. Not with `before` or `aroundPlayId`.
   */
  after?: PlayCursor,
  /**
   * How many plays: 1 to [`MAX_PLAYS`] (500), and 50 when left out. `0` or
   * more than 500 is refused as `invalid`.
   */
  limit?: number,
};

/**
 * The params of `history.rebuild`.
 */
export type HistoryRebuildParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * Say what would change, and change nothing.
   */
  dryRun?: boolean,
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
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * The params of `history.recent`.
 */
export type HistoryRecentParams = {
  /**
   * How many plays. The default is 20. `0` is read as 1, and more than
   * [`MAX_PLAYS`] (500) as 500.
   */
  limit?: number,
  /**
   * Only plays after this one, newest first: the `next` of the page
   * before.
   */
  before?: PlayCursor,
};

/**
 * The part of the history a read is narrowed to: a range of dates, a time of
 * week and one subject. Each is optional, and a scope with none of them is all
 * music over all time. "Scope" in docs/internals/contract.md says which read
 * takes which part.
 */
export type HistoryScope = {
  /**
   * The first local date to keep, as `YYYY-MM-DD`, itself included. Omit for
   * no lower bound. A date that does not exist, or one after `toDate`, is
   * refused as `invalid`.
   */
  fromDate?: string,
  /**
   * The last local date to keep, as `YYYY-MM-DD`, itself included. Omit for
   * no upper bound.
   */
  toDate?: string,
  /**
   * Keep only plays on these local weekdays and hours. Omit for every
   * weekday and hour.
   */
  timeOfWeek?: TimeOfWeek,
  /**
   * Keep only the plays of one artist, album or song. Omit for all music.
   */
  subject?: HistorySubject,
};

/**
 * The params of `history.search`: finds the artists, albums and songs heard in
 * a scope by a text.
 *
 * The text and every name are compared as History's normalised keys, which
 * ignore case, accents and most punctuation ("Search" in
 * docs/internals/history.md). A text matches an artist when each of its words
 * begins a word of the artist's name or key. It matches an album or a song
 * when each of its words begins a word of the title or of the artist's name. A
 * name in a script written without spaces is one word, so it matches only from
 * its start. An artist merged into another is found by the name of the artist
 * it was merged into, and an album or a song is found by that name and by the
 * artist's name as it was credited.
 */
export type HistorySearchParams = {
  /**
   * The text. One with no word left after normalising, such as an empty one,
   * finds nothing: the lists are empty and the totals zero.
   */
  query: string,
  /**
   * The dates and `timeOfWeek` to search in: only music with a counted play
   * there is found, and `plays` counts there. Omit for all time. A `subject`
   * is refused as `invalid`.
   */
  scope?: HistoryScope,
  /**
   * How many of each kind: 1 to [`MAX_HISTORY_SEARCH`] (20), and
   * [`DEFAULT_HISTORY_SEARCH`] (5) when left out. `0` or more than 20 is
   * refused as `invalid`.
   */
  limit?: number,
};

/**
 * The result of `history.search`: the artists, albums and songs that match the
 * text and have a counted play in scope.
 *
 * Each list comes in one order. First are those whose whole name is the text,
 * which for an album or a song is its whole title, and then the rest. Within
 * each, the most plays in scope come first, and then the order "Tie order" in
 * docs/internals/contract.md gives. Music that has no subject is not found
 * ("Subjects" in docs/internals/contract.md). A list can stop short of `limit`
 * so that the answer fits one message ("Answer size" in
 * docs/internals/contract.md), and `totals` says how many matched.
 */
export type HistorySearchResults = {
  /**
   * The artists found.
   */
  artists: Array<HeardArtist>,
  /**
   * The albums found.
   */
  albums: Array<HeardAlbum>,
  /**
   * The songs found.
   */
  songs: Array<HeardSong>,
  /**
   * How many of each kind matched, however many the lists hold.
   */
  totals: HistorySearchTotals,
  /**
   * The library revision this was read at.
   */
  libraryRevision: number,
};

/**
 * How many of each kind `history.search` found, however many it lists.
 */
export type HistorySearchTotals = {
  /**
   * The artists found.
   */
  artists: number,
  /**
   * The albums found.
   */
  albums: number,
  /**
   * The songs found.
   */
  songs: number,
};

/**
 * One listening session in `history.sessions`: a header and some of the
 * session's plays.
 *
 * "Sessions" in docs/internals/contract.md says which plays those are and how
 * a client draws them. A field that needs an end of the session more than
 * [`MAX_SESSION_WALK`] plays away is left out and never guessed ("Long
 * sessions" in docs/internals/contract.md).
 */
export type HistorySession = {
  /**
   * The play that began this session. Left out when the session's start was
   * not reached, as `omittedBefore` then is.
   */
  sessionStartPlayId?: `play_${string}`,
  /**
   * How many plays the whole session has, counted or not and returned or
   * not. Left out when either end of the session was not reached.
   */
  playCount?: number,
  /**
   * How many plays of `scope.subject` the whole session has, whatever the
   * scope's dates and `timeOfWeek`. Left out when the request gave no
   * subject, and when either end of the session was not reached.
   */
  matchedCount?: number,
  /**
   * When the session's first play began. Left out for a session of one play
   * with no instant, and when the session's start was not reached.
   */
  startedAtMs?: number,
  /**
   * The local date of the session's first play, as `YYYY-MM-DD`: the day a
   * client files the session under, whether or not that play is among those
   * returned. Left out when the session's start was not reached or that play
   * has no local date.
   */
  startedDate?: string,
  /**
   * The UTC offset, in minutes, of the session's first play in its own zone,
   * as [`Play::utc_offset_minutes`] gives it, for showing `startedAtMs` as
   * it was there. Left out when the session's start was not reached or that
   * play has no zone.
   */
  startedUtcOffsetMinutes?: number,
  /**
   * When the session's last play ended, as the session rule reckons it:
   * `playedAtMs` and `playedMs`, or else `playedAtMs` and `durationMs`, or
   * else `playedAtMs` alone. Left out for a session of one play with no
   * instant, and when the session's end was not reached.
   */
  endedAtMs?: number,
  /**
   * How many plays of the session come before the first one returned. There
   * whenever it is known, and `0` says none. Left out when the session's
   * start was not reached.
   */
  omittedBefore?: number,
  /**
   * How many plays of the session come after the last one returned. There
   * whenever it is known, and `0` says none. Left out when the session's end
   * was not reached.
   */
  omittedAfter?: number,
  /**
   * The plays returned, oldest first.
   */
  plays: Array<HistorySessionPlay>,
};

/**
 * The result of `history.session`: one page of a session's plays, with what is
 * known of the whole session.
 *
 * A field that needs an end of the session more than [`MAX_SESSION_WALK`]
 * plays away is left out and never guessed ("Long sessions" in
 * docs/internals/contract.md). A page can hold fewer plays than `limit` while
 * there are more ("Answer size" in docs/internals/contract.md).
 */
export type HistorySessionPage = {
  /**
   * The play that began this session. Left out when it is more than
   * [`MAX_SESSION_WALK`] plays away.
   */
  sessionStartPlayId?: `play_${string}`,
  /**
   * How many plays the whole session has. There only on the page that opens
   * a session (`playId`), and only when both of the session's ends were
   * reached.
   */
  playCount?: number,
  /**
   * How many plays of `subject` the whole session has. There only on the
   * page that opens a session (`playId`), when a `subject` was given and
   * both of the session's ends were reached.
   */
  matchedCount?: number,
  /**
   * When the session's first play began. Left out for a session of one play
   * with no instant, and when the session's start was not reached.
   */
  startedAtMs?: number,
  /**
   * The local date of the session's first play, as `YYYY-MM-DD`. Left out
   * when the session's start was not reached or that play has no local date.
   */
  startedDate?: string,
  /**
   * The UTC offset, in minutes, of the session's first play in its own zone.
   * Left out when the session's start was not reached or that play has no
   * zone.
   */
  startedUtcOffsetMinutes?: number,
  /**
   * When the session's last play ended. Left out for a session of one play
   * with no instant, on a `beforePlayId` page, on an `afterPlayId` page that
   * stopped at `untilPlayId`, and when the session's end was not reached.
   */
  endedAtMs?: number,
  /**
   * How many plays are still to read before the first one on this page: to
   * the session's start, or to `untilPlayId` on a `beforePlayId` page that
   * gave one. There whenever it is known, and `0` says none. Left out when
   * that point is more than [`MAX_SESSION_WALK`] plays away.
   */
  omittedBefore?: number,
  /**
   * How many plays are still to read after the last one on this page: to the
   * session's end, or to `untilPlayId` on an `afterPlayId` page that gave
   * one. There whenever it is known, and `0` says none. Left out when that
   * point is more than [`MAX_SESSION_WALK`] plays away, and on a
   * `beforePlayId` page with no `untilPlayId`, which does not walk forward.
   */
  omittedAfter?: number,
  /**
   * The plays on this page, oldest first.
   */
  plays: Array<HistorySessionPlay>,
  /**
   * The play to give as `beforePlayId`, with the same `untilPlayId` if one
   * was given, for the plays before these. Left out when none are left to
   * read on that side.
   */
  olderPlayId?: `play_${string}`,
  /**
   * The play to give as `afterPlayId`, with the same `untilPlayId` if one
   * was given, for the plays after these. Left out when none are left to
   * read on that side.
   */
  newerPlayId?: `play_${string}`,
  /**
   * The library revision this was read at.
   */
  libraryRevision: number,
};

/**
 * The params of `history.session`.
 *
 * A request names its place in exactly one of three ways. `playId` opens the
 * session that holds that play. `beforePlayId` or `afterPlayId` gives the
 * plays just before or just after a play, which may be any play of the
 * session, so a client can fill a gap from a play it already shows. Giving
 * `playId` with either of the others, giving both of the others, or giving
 * none is refused as `invalid`. "Opening one session" in
 * docs/internals/contract.md says what each page holds.
 */
export type HistorySessionParams = {
  /**
   * Any play of the session to open, such as `session.sessionStartPlayId ??
   * session.plays[0].playId`. Not with `beforePlayId`, `afterPlayId` or
   * `untilPlayId`.
   */
  playId?: `play_${string}`,
  /**
   * A subject whose plays are marked `matched`, as in `history.sessions`. It
   * narrows nothing. Omit for no `matched` and no `matchedCount`.
   */
  subject?: HistorySubject,
  /**
   * Give up to `limit` plays just before this play in its session, and not
   * the play itself. It may be any play of the session, or another page's
   * `olderPlayId`. Not with `playId` or `afterPlayId`.
   */
  beforePlayId?: `play_${string}`,
  /**
   * Give up to `limit` plays just after this play in its session, and not
   * the play itself. It may be any play of the session, or another page's
   * `newerPlayId`. Not with `playId` or `beforePlayId`.
   */
  afterPlayId?: `play_${string}`,
  /**
   * Stop before reaching this play, which is on the far side of a gap being
   * filled. It needs `beforePlayId` or `afterPlayId`, and must lie strictly
   * beyond it: after `afterPlayId`, or before `beforePlayId`. Neither play
   * may be one with no instant. The page still ends at the session's end
   * when this play is in another session. Omit to read to the session's end.
   */
  untilPlayId?: `play_${string}`,
  /**
   * How many plays: 1 to [`MAX_PLAYS`] (500), which is also the default. `0`
   * or more than 500 is refused as `invalid`.
   */
  limit?: number,
};

/**
 * One play inside a listening session returned by `history.sessions` or
 * `history.session`.
 */
export type HistorySessionPlay = {
  /**
   * Where this play is in its session, counting from zero. It is for
   * information: a client draws a collapsed session from the counts of plays
   * left out ("Gaps" in docs/internals/contract.md). Left out when the
   * session's start is more than [`MAX_SESSION_WALK`] plays earlier.
   */
  position?: number,
  /**
   * In `history.sessions`, how many plays of the session were left out
   * between the play returned before this one and this one. Left out when
   * none were, and always on a session's first play, whose count is
   * `HistorySession.omittedBefore`.
   */
  omittedBefore?: number,
  /**
   * Whether this play is of the subject the request gave. Left out when it
   * gave none.
   */
  matched?: boolean,
  /**
   * Whether this play begins a listening session: it began 30 minutes or
   * more after the play before it ended. Midnight begins none. Always exact.
   */
  sessionStart: boolean,
  /**
   * The play that began this play's session, which is this play when
   * `sessionStart` is `true`. It is the same on every page and in every
   * read. Left out when that play is more than [`MAX_SESSION_WALK`] plays
   * earlier.
   */
  sessionStartPlayId?: `play_${string}`,
  /**
   * Whether this is the listener's earliest counted, dated play of its song,
   * over all time and whatever the request's scope. `false` for a play that
   * does not count or is not dated, for an unbound play with no
   * `songSubject`, and when an earlier play of the song with no known date
   * may exist.
   */
  firstSongPlay: boolean,
  /**
   * Whether this is the listener's earliest counted, dated play on which its
   * first-credited artist is credited first, over all time and whatever the
   * request's scope. An earlier play that credits the artist in another
   * place neither takes the mark nor withholds it. `false` for a play that
   * does not count or is not dated, and when an earlier play of the artist
   * with no known date may exist.
   */
  firstArtistPlay: boolean,
  /**
   * The play. Its ID is computed, and a client that meets one it does
   * not know reads again.
   */
  playId: `play_${string}`,
  /**
   * When it was: when it began for a listen, or worked out from its end
   * for a stream or a player's log. Left out for a play with no date.
   */
  playedAtMs?: number,
  /**
   * Its local date, as `YYYY-MM-DD`, in `zoneName`.
   */
  localDate?: string,
  /**
   * Its local hour.
   */
  localHour?: number,
  /**
   * The zone its local date is in.
   */
  zoneName?: string,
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
  playedMs?: number,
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
   * The captures behind it, the first first.
   */
  captures: Array<PlayedCapture>,
};

/**
 * The result of `history.sessions`.
 */
export type HistorySessions = {
  /**
   * The sessions, oldest first. It can hold fewer than `limit` while there
   * are more ("Answer size" in docs/internals/contract.md).
   */
  sessions: Array<HistorySession>,
  /**
   * The cursor to give as `before`, with the same `subject` and `timeOfWeek`
   * and no dates, for older sessions. Left out when there are none on any
   * date.
   */
  older?: PlayCursor,
  /**
   * The cursor to give as `after`, with the same `subject` and `timeOfWeek`
   * and no dates, for newer sessions. Left out when there are none on any
   * date.
   */
  newer?: PlayCursor,
  /**
   * The library revision this was read at.
   */
  libraryRevision: number,
};

/**
 * The params of `history.sessions`.
 */
export type HistorySessionsParams = {
  /**
   * The scope. Omit for all music over all dates. With `subject`, the answer
   * is the sessions that hold a play of it; without, every session.
   * `fromDate` and `toDate` choose where the first page lands, so they
   * cannot be given with `before`, `after` or `aroundPlayId`.
   */
  scope?: HistoryScope,
  /**
   * Give the page centred on the session that holds this play. Not with
   * `scope.fromDate`, `scope.toDate`, `before` or `after`. The scope chooses
   * sessions and not plays, so the play itself may be one that
   * `scope.subject` or `scope.timeOfWeek` leaves out. One that does not exist,
   * or whose session holds no play in scope, is `not_found`.
   */
  aroundPlayId?: `play_${string}`,
  /**
   * Give the sessions just older than this cursor, which is another page's
   * `older`. Not with `after`, `aroundPlayId`, `scope.fromDate` or
   * `scope.toDate`.
   */
  before?: PlayCursor,
  /**
   * Give the sessions just newer than this cursor, which is another page's
   * `newer`. Not with `before`, `aroundPlayId`, `scope.fromDate` or
   * `scope.toDate`.
   */
  after?: PlayCursor,
  /**
   * How many sessions: 1 to [`MAX_SESSIONS`] (50), and [`DEFAULT_SESSIONS`]
   * (20) when left out. `0` or more than 50 is refused as `invalid`. An
   * answer also stops, between sessions, at [`MAX_PLAYS`] (500) plays, and
   * always holds at least one session.
   */
  limit?: number,
};

/**
 * The result of `history.span`.
 *
 * `buckets` holds only the periods that have plays. To draw every month of the
 * whole history, a client lays out each calendar month from the first bucket's
 * (`buckets[0].period`) through the later of the server's current month (the
 * first seven characters of `todayDate`) and the last bucket's, and draws a
 * month with no bucket as zero plays. With no buckets there is no dated
 * history to draw.
 */
export type HistorySpan = {
  /**
   * What `scope.subject` is. There whenever a subject was given and
   * resolves, even with no plays in scope. Left out with no subject, and for
   * a key subject that names nothing heard.
   */
  about?: SubjectSummary,
  /**
   * The server's local date now, as `YYYY-MM-DD`, so that a client can lay
   * out a calendar up to today without another call.
   */
  todayDate: string,
  /**
   * The counted plays in scope. With no date bound and no `timeOfWeek`, they
   * include the `undated` ones.
   */
  plays: number,
  /**
   * Distinct local listening dates (`YYYY-MM-DD`) in the span.
   */
  days: number,
  /**
   * Earliest local date (`YYYY-MM-DD`) among dated plays in the span.
   * Omitted when there are no dated plays in the span.
   */
  firstPlayedDate?: string,
  /**
   * Latest local date (`YYYY-MM-DD`) among dated plays in the span.
   * Omitted when there are no dated plays in the span.
   */
  lastPlayedDate?: string,
  /**
   * The nearest local date before `scope.fromDate`, as `YYYY-MM-DD`, that
   * has a counted, dated play under the same `scope.subject` and
   * `scope.timeOfWeek`, so a client that steps to it finds plays. It is
   * worked out only when the request gives both `scope.fromDate` and
   * `scope.toDate`, and is then left out only when there is no such date.
   */
  previousDate?: string,
  /**
   * The nearest local date after `scope.toDate`, as `YYYY-MM-DD`, that has a
   * counted, dated play under the same `scope.subject` and
   * `scope.timeOfWeek`. It is worked out only when the request gives both
   * `scope.fromDate` and `scope.toDate`, and is then left out only when
   * there is no such date.
   */
  nextDate?: string,
  /**
   * The counted plays in scope that are not dated: those with no instant,
   * with no zone, or stamped after now. Zero when the scope has a date bound
   * or a `timeOfWeek`.
   */
  undated: number,
  /**
   * The buckets that have plays, in ascending order of `period`.
   */
  buckets: Array<SpanBucket>,
  /**
   * The series that every bucket's `layers` point into, when `layers` was
   * asked for: albums or songs with the most plays first, or cohorts with
   * the oldest year first. Empty otherwise.
   */
  series: Array<SpanSeries>,
  /**
   * The library revision this was read at.
   */
  libraryRevision: number,
};

/**
 * The params of `history.span`.
 */
export type HistorySpanParams = {
  /**
   * The scope. Omit for all music over all time.
   */
  scope?: HistoryScope,
  /**
   * How to bucket the plays. `day` and `day_hour` need both of the scope's
   * dates, within the bound each names ([`SpanGranularity`]).
   */
  by: SpanGranularity,
  /**
   * Give each bucket its most played artists, albums or songs. Omit for
   * none. With `by` of `day`, `month` or `day_hour` it needs
   * `scope.fromDate` and `scope.toDate` covering at most
   * [`MAX_SPAN_TOP_BUCKETS`] (64) buckets: 64 days, 64 months, or 2 days of
   * hours. The bound is on the dates asked for, whatever plays there are,
   * and a request outside it is refused as `invalid`. `year` and `hour` need
   * no dates.
   */
  top?: SpanTopParams,
  /**
   * Split each bucket into layers ([`SpanLayers`]). Omit for totals alone:
   * `series` and every bucket's `layers` are then empty.
   */
  layers?: SpanLayers,
};

/**
 * The result of `history.stream`: the listener's whole history by month, in
 * layers by the year each artist was first heard, with the artists that lead
 * each layer.
 *
 * Legacy. Clients before contract 20 draw it, and it keeps its shape for them.
 * "Compatibility" in docs/internals/contract.md says what `history.span` gives
 * in its place, and what only this read has.
 *
 * Each month holds the counted plays whose local date is in it and whose
 * instant is at or before now. The months run through the later of the
 * server's current month and the latest month with such a play, which is the
 * later one when a listener east of UTC has plays in a month the server's
 * clock has not reached. Each play is in one layer, that of its first-credited
 * artist.
 */
export type HistoryStream = {
  /**
   * The first month, as `YYYY-MM`. Left out while there is no history.
   */
  fromMonth?: string,
  /**
   * Number of months shown, starting at `fromMonth`.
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
   * Always zero: no day's plays are left out. It stays for clients that
   * require the field.
   */
  daysLeftOut: number,
  /**
   * The library revision this was read at.
   */
  libraryRevision: number,
};

/**
 * One artist, album or song in History, with files in the library or not.
 *
 * A subject has one of two forms and never both. A library subject carries the
 * library's ID: `artistId`, `ref` or `recordingId`. A key subject carries the
 * keys of a name that was heard, and names music linked to nothing in the
 * library: `key` for an artist, `artistKey` and `key` for an album,
 * `artistKey` and `titleKey` for a song. The server writes the library form
 * whenever the music is in the library.
 *
 * Keys are opaque. A client passes a subject back as it came, never reads or
 * builds a key, and keeps a library ID where there is one and not a key.
 *
 * In params, a subject with an ID and keys together, with neither, with an
 * empty key, or with a field or a `type` it does not have is refused as
 * `invalid`. "Subjects" in docs/internals/contract.md says what every read
 * does with a subject, and which plays have none.
 */
export type HistorySubject = { "type": "artist",
  /**
   * The library's artist. Omitted for unbound artists.
   */
  artistId?: `artist_${string}`,
  /**
   * An artist heard, by their name's key. Omitted for library artists.
   */
  key?: string, } | { "type": "album",
  /**
   * The library's album. Omitted for unbound albums.
   */
  ref?: AlbumRef,
  /**
   * An album heard: its artist's key. Omitted for library albums.
   */
  artistKey?: string,
  /**
   * An album heard: its own key, under its artist. Omitted for library
   * albums.
   */
  key?: string, } | { "type": "song",
  /**
   * The library's recording. Omitted for unbound songs.
   */
  recordingId?: `recording_${string}`,
  /**
   * An unbound song heard: its artist's key. Omitted for library songs.
   */
  artistKey?: string,
  /**
   * An unbound song heard: its normalized title key. Omitted for library
   * songs.
   */
  titleKey?: string,
};

/**
 * One master a hub holds of a track.
 */
export type HubCopy = {
  /**
   * The master's source item: what a listen names.
   */
  sourceItemId: `sourceitem_${string}`,
  /**
   * The revision of it the scan last read.
   */
  revision: number,
  /**
   * The audio asset it plays as.
   */
  audioAssetId: `audioasset_${string}`,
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
  serverId: `server_${string}`,
  /**
   * The hub's name. Text from another machine: display only.
   */
  name: string,
  /**
   * The library the hub holds.
   */
  libraryId: `library_${string}`,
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
  sinceAtMs?: number,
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
 * What was decided about one release.
 */
export type Identification = {
  /**
   * The release of the library.
   */
  releaseId: `release_${string}`,
  /**
   * Stands for all that this row shows and that a decision about the release
   * would rest on. `identification.choose` and `identification.refuse` take
   * it, and refuse one that is of the past. A client reads nothing into it.
   */
  seen: string,
  /**
   * What the library shows it as. Left out once the library has it no more.
   */
  release?: LibraryRelease,
  /**
   * What came of it.
   */
  outcome: Open<IdentificationOutcome>,
  /**
   * How it stands with its match. Since contract 24: an older server leaves
   * it out.
   */
  state?: Open<MatchState>,
  /**
   * How the album was looked up, or what was tried last: a word, such as
   * `file_identifier`, `disc_id`, `toc` or `search`. Left out when there was
   * nothing to look it up by.
   */
  step?: string,
  /**
   * Why no album was found, or why this one is only suggested, where there
   * is more to say: a word, such as `no_candidate`, `incomplete_answer`, or
   * `refused` when a listener refused the album that was found.
   */
  reason?: string,
  /**
   * The album that it is. An `attached`, `suggested` or `chosen` release
   * has one, and no other does. Its `edition` stands for the album: which
   * pressing the files are of is not known.
   */
  matched?: MatchedRelease,
  /**
   * For a `tie`: what fits, one of each album when a disc named them, and
   * ten at most.
   */
  tied: Array<MatchedRelease>,
  /**
   * Since contract 26, on a miss with a candidate. Track lists for this and ties are served
   * separately by `identification.compare`.
   */
  near?: RejectedRelease,
  /**
   * When it was decided, as Unix milliseconds: 0 when nothing was.
   */
  decidedAtMs: number,
  /**
   * For a `chosen` release: the listener's choice, which
   * `identification.undo` takes.
   */
  choiceDecisionId?: `decision_${string}`,
  /**
   * Choices for other files than the release has now, or that were refused
   * since, the oldest first. Each counts again once one release has just the
   * files it was made for and no such refusal stands.
   */
  dormantChoices: Array<MatchDecision>,
  /**
   * How many older ones there are besides those listed: the last ten of each
   * row, and more of one that was asked for by its `releaseId`.
   */
  moreDormantChoices: number,
  /**
   * What a listener said that its files are not, the oldest first. The hub
   * finds neither the release nor its album for any of them again.
   */
  refusals: Array<MatchDecision>,
  /**
   * How many older ones there are, as for `moreDormantChoices`.
   */
  moreRefusals: number,
};

/**
 * The params of `identification.choose`: the release is this album.
 */
export type IdentificationChooseParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * The release of the library.
   */
  releaseId: `release_${string}`,
  /**
   * The `seen` of its row, as the listener was shown it. When that is
   * another by now, nothing is chosen, and the answer is `plan_stale`.
   */
  seen: string,
  /**
   * What it is: for one that is listed, the `edition` there, or the `album`
   * of one that has no edition.
   */
  named: NamedId,
  /**
   * Whether that is the one listed, or one to look up.
   */
  mode: ChooseMode,
};

/**
 * The params of `identification.compare`.
 */
export type IdentificationCompareParams = {
  /**
   * The release of the library.
   */
  releaseId: `release_${string}`,
};

/**
 * The params of `identification.editions`.
 */
export type IdentificationEditionsParams = {
  /**
   * The release of the library.
   */
  releaseId: `release_${string}`,
  /**
   * The album at MusicBrainz, as `identification.search` gives it: a
   * `musicbrainz:release-group`.
   */
  album: NamedId,
  /**
   * The `nextOffset` of the page before: 0 for the first when left out.
   */
  offset?: number,
};

/**
 * The result of `identification.list`: one page of what was found and
 * decided.
 */
export type IdentificationList = {
  /**
   * The library revision it read.
   */
  libraryRevision: number,
  /**
   * Whether the hub asks an online service which albums it has, as
   * `providers.list` says of each.
   */
  automaticLookups: boolean,
  /**
   * Each decision, that of the release that came last first.
   */
  identifications: Array<Identification>,
  /**
   * The `beforeReleaseId` that reads the next page, while there is one.
   */
  nextReleaseId?: `release_${string}`,
};

/**
 * The params of `identification.list`.
 */
export type IdentificationListParams = {
  /**
   * Only this release. It is given also when nothing was found or decided
   * about it, as `pending`.
   */
  releaseId?: `release_${string}`,
  /**
   * Only releases of this outcome. With `pending` those are given too that
   * nothing was found or decided about, which are left out without it.
   */
  outcome?: IdentificationOutcome,
  /**
   * The releases that came into the library before this one; from the
   * newest when left out.
   */
  beforeReleaseId?: `release_${string}`,
  /**
   * How many at most, from 1 to 500: 50 when left out. A page with much to
   * say has fewer.
   */
  limit?: number,
};

/**
 * What came of identifying a release.
 *
 * The set is open where a server writes it: a client shows a word a newer
 * server adds as it came. A server refuses one it does not know in params.
 */
export type IdentificationOutcome = "attached" | "suggested" | "tie" | "nothing" | "chosen" | "pending";

/**
 * The params of `identification.refuse`: the release is not this album.
 */
export type IdentificationRefuseParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * The release of the library.
   */
  releaseId: `release_${string}`,
  /**
   * The `seen` of its row, as the listener was shown it. When that is
   * another by now, nothing is refused, and the answer is `plan_stale`.
   */
  seen: string,
  /**
   * What it is not, which the row shows as `matched` or among `tied`: its
   * `edition`, or the `album` of one that has none.
   */
  named: NamedId,
};

/**
 * The params of `identification.search`.
 */
export type IdentificationSearchParams = {
  /**
   * The release of the library.
   */
  releaseId: `release_${string}`,
  /**
   * The artist to search for: the one that the release's files name when
   * left out. An empty one searches by the title alone.
   */
  artist?: string,
  /**
   * The album's title, in the same way.
   */
  title?: string,
};

/**
 * The params of `identification.undo`.
 */
export type IdentificationUndoParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * The choice or refusal to undo.
   */
  decisionId: `decision_${string}`,
};

/**
 * One picture folder the library takes artists' portraits from.
 */
export type ImageFolder = {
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
 * The result of `images.folders`: the picture folders, and the
 * last import of one.
 */
export type ImageFolders = {
  /**
   * Every picture folder, in the order they were first imported.
   */
  folders: Array<ImageFolder>,
  /**
   * When the last import that wrote something was committed, asked for
   * or started on its own, as Unix milliseconds. Left out before any.
   */
  lastImportAtMs?: number,
  /**
   * What that import answered, while the library keeps its receipt. One
   * started on its own has none.
   */
  lastImport?: ImagesImported,
};

/**
 * The result of `images.import`: the receipt, and what the
 * import found among the artists with a record.
 */
export type ImagesImported = {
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
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * What `imports.run` does to a staged run.
 */
export type ImportAction = "dry_run" | "apply" | "undo";

/**
 * The params of `images.import`.
 */
export type ImportImagesParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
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
export type ImportProblem = "no_time_zone" | (string & {});

/**
 * What a dry run found: what the run holds, and what applying it would
 * do, by year. Nothing was written to find it.
 */
export type ImportReport = {
  /**
   * When it was worked out.
   */
  madeAtMs: number,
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
  importRunId: `importrun_${string}`,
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
  expiresAtMs: number,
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
  nextAtMs?: number,
  /**
   * From this time on, a client opening starts one. Left out as
   * `nextAtMs` is.
   */
  onOpenAfterAtMs?: number,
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
   * Streams that start where no time zone the listener was in covers,
   * so that their local date is unknown.
   */
  noTimeZone: number,
};

/**
 * The params of `imports.get`.
 */
export type ImportsGetParams = {
  /**
   * The run.
   */
  importRunId: `importrun_${string}`,
};

/**
 * The result of `imports.run`.
 */
export type ImportsJobStarted = {
  /**
   * The job that does it. A dry run's report, and an apply's, is the
   * run's, from `imports.get`, once the job has succeeded.
   */
  job: Job,
  /**
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * The params of `imports.run`.
 */
export type ImportsRunParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * The run.
   */
  importRunId: `importrun_${string}`,
  /**
   * What the job does to it.
   */
  action: ImportAction,
};

/**
 * The params of `imports.stage`: one piece of a run of streams read from
 * an archive, which the hub keeps until the run is dry run.
 */
export type ImportsStageParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * The run, made by the client for its first piece and named by every
   * piece after.
   */
  importRunId: `importrun_${string}`,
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
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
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
 * Hashed audio stream properties from `audio_asset`.
 */
export type InspectedAudioAsset = {
  /**
   * Public UUID of the audio asset.
   */
  audioAssetId: `audioasset_${string}`,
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
  rowId: number,
  /**
   * Primary observation row ID.
   */
  observationRowId: number,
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
  sentAtS: number,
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
 * An entity named in the result of `ops.entity`: [`OpsEntityParams`] as a
 * result, to which a later contract may add fields.
 */
export type InspectedEntity = { "type": "recording",
  /**
   * The recording.
   */
  recordingId: `recording_${string}`, } | { "type": "track",
  /**
   * The track.
   */
  trackId: `track_${string}`, } | { "type": "release",
  /**
   * The release.
   */
  releaseId: `release_${string}`, } | { "type": "source_item",
  /**
   * The source item.
   */
  sourceItemId: `sourceitem_${string}`, } | { "type": "audio_asset",
  /**
   * The audio asset.
   */
  audioAssetId: `audioasset_${string}`,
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
 * One exclusion preventing a source item from binding to a recording.
 */
export type InspectedIdentityExclusion = {
  /**
   * Internal exclusion row ID.
   */
  rowId: number,
  /**
   * Excluded recording's public ID.
   */
  recordingId: `recording_${string}`,
  /**
   * What made the exclusion.
   */
  decisionOrigin: DecisionOrigin,
  /**
   * Who recorded it, for one an actor made.
   */
  actorKind?: ActorKind,
  /**
   * Public ID of the session it was recorded through, when recorded
   * through one.
   */
  actorSessionId?: `session_${string}`,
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
  rowId: number,
  /**
   * Endpoint display name.
   */
  endpointName: string,
  /**
   * Endpoint kind.
   */
  endpointKind: string,
  /**
   * Conflicting external key (UUID string when 16 bytes, otherwise hex).
   */
  externalKey: string,
  /**
   * Existing observation row ID that already claimed `(endpoint, external_key)`.
   */
  existingObservationRowId: number,
  /**
   * Received conflicting payload.
   */
  payload: JsonValue,
  /**
   * Unix timestamp in milliseconds when the conflict arrived.
   */
  receivedAtMs: number,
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
  rowId: number,
  /**
   * Reporting endpoint display name.
   */
  endpointName: string,
  /**
   * Reporting endpoint kind (`player`, `service`, `import`, ...).
   */
  endpointKind: string,
  /**
   * Observation kind, as `history_observation.kind` holds it (`capture`,
   * `scrobble_import`, `stream_import`, `device_log`, `device_counter`,
   * `adjustment`).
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
   * The key its reporter gave it (UUID string when 16 bytes, otherwise
   * lowercase hex).
   */
  externalKey: string,
  /**
   * Reporter wall clock timestamp in milliseconds.
   */
  capturedAtMs: number,
  /**
   * Hub ingest timestamp in milliseconds.
   */
  receivedAtMs: number,
  /**
   * Measured sender-minus-hub clock skew in milliseconds, when stamped.
   */
  clockSkewMs?: number,
  /**
   * Rendered/reported milliseconds played, when available.
   */
  playedMs?: number,
  /**
   * End reason (`finished`, `next`, `crash`, ...), for captures.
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
  rowId: number,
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
 * One adjustment targeting an observation of a play.
 */
export type InspectedPlayAdjustment = {
  /**
   * The adjustment's `history_observation.id`.
   */
  observationRowId: number,
  /**
   * Adjustment verb (`exclude`, `set_listener`, `split`, `join`,
   * `set_clock_offset`, `set_recording`, `revoke`).
   */
  verb: string,
  /**
   * Optional note attached to the adjustment.
   */
  note?: string,
  /**
   * Specific target observation ID, when targeted directly.
   */
  targetObservationRowId?: number,
  /**
   * Target recording public ID for `set_recording`, when set.
   */
  recordingId?: `recording_${string}`,
  /**
   * Public ID of the session it was made through, when made through one.
   */
  actorSessionId?: `session_${string}`,
  /**
   * When the adjustment was recorded.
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
  sourceItemId: `sourceitem_${string}`,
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
  serverId?: `server_${string}`,
  /**
   * Display name of the server holding the root.
   */
  serverName?: string,
  /**
   * Logical root name, when backed by a root.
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
  modifiedAtMs?: number,
  /**
   * When the file was first noticed missing, if missing.
   */
  missingSinceAtMs?: number,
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
  revisionNumber: number,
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
  audioAssetId?: `audioasset_${string}`,
};

/**
 * One job: a durable resource, readable after clients disconnect and
 * after it ends.
 */
export type Job = {
  /**
   * The job's ID.
   */
  jobId: `job_${string}`,
  /**
   * What kind of work it is, such as `scan`.
   */
  kind: string,
  /**
   * What it works on, kept whole when it is something a newer server
   * names that this side cannot read.
   */
  target?: OpenValue<JobTarget>,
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
  createdAtMs: number,
  /**
   * When it first started.
   */
  startedAtMs?: number,
  /**
   * When it ended.
   */
  finishedAtMs?: number,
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
  commandId: `command_${string}`,
  /**
   * The job to stop.
   */
  jobId: `job_${string}`,
};

/**
 * The result of `jobs.cancel`: the receipt, and the job as it then is.
 * Cancel is a request: a running job stops after the step in flight.
 */
export type JobCanceled = {
  /**
   * The job.
   */
  job: Job,
  /**
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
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
  jobId: `job_${string}`,
};

/**
 * One item of a job that failed.
 */
export type JobItem = {
  /**
   * What the item was. For a scan, a path relative to the root, and for
   * an identification of albums, the ID of a release.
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
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * Where a job is in its life.
 */
export type JobState = "queued" | "running" | "canceling" | "succeeded" | "failed" | "canceled";

/**
 * What a job works on, and so what its events invalidate.
 */
export type JobTarget = { "type": "server",
  /**
   * The server ID.
   */
  serverId: `server_${string}`, } | { "type": "source",
  /**
   * The source's ID.
   */
  sourceId: `source_${string}`, } | { "type": "service_account",
  /**
   * The account's ID.
   */
  serviceAccountId: `serviceaccount_${string}`, } | { "type": "import_run",
  /**
   * The run's ID.
   */
  importRunId: `importrun_${string}`,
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
   * The newest 100 jobs, and the last scan of each folder where that is
   * older, of the 100 folders scanned last. All newest first.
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
  playedMs: number,
};

export type JsonValue = number | string | boolean | Array<JsonValue> | { [key in string]: JsonValue } | null;

/**
 * The params of a `curation.apply` that keeps apart: two albums, or two artists,
 * never to be one. It names two of either.
 */
export type KeepApartParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * Two releases, by their IDs: the files on each now are never put on
   * one release, or in one release group, with the other's. Empty for artists.
   */
  releaseIds: Array<`release_${string}`>,
  /**
   * Or two artists, by their IDs, since contract 27. One may be a name that the other is
   * [also tagged as](crate::ArtistPage::also_tagged_as), which then has a page of
   * its own again. This goes before a merge of the two.
   */
  artistIds?: Array<`artist_${string}`>,
};

/**
 * The params of a command that takes nothing but its key.
 */
export type KeyParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
};

/**
 * How the last sync of a history ended.
 */
export type LastImport = {
  /**
   * When it ended.
   */
  endedAtMs: number,
  /**
   * `succeeded`, `failed` or `canceled`.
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
  firstPlayAtMs?: number,
  /**
   * See `firstPlayAtMs`.
   */
  lastPlayAtMs?: number,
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
  scrobblingSinceAtMs?: number,
  /**
   * Since when nothing is scrobbled until an import from Last.fm has
   * run, because the library was restored from a backup and Last.fm may
   * already have plays it holds waiting. The hub imports by itself; the
   * plays waiting go once it has. Left out when nothing waits for that.
   */
  waitingForImportSinceAtMs?: number,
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
   * Whether the listener has a time zone for any date, without which an
   * imported play has no local date. A sync is refused until they have.
   */
  timeZonesSet: boolean,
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
  commandId: `command_${string}`,
  /**
   * Read the whole history again rather than what is new. What is
   * stored already writes nothing.
   */
  full?: boolean,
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
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * How a disc's layout was found.
 */
export type LayoutMethod = "log" | "cue" | "renamed_cue" | "accuraterip" | "cddb" | (string & {});

/**
 * What kind of change a library write made, for a client deciding what to
 * read again.
 */
export type LibraryChange = "membership" | "metadata" | "stats" | "ratings" | "identification" | "credits" | "artwork" | "artwork_offers" | (string & {});

/**
 * The params of `library.create`.
 */
export type LibraryCreateParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
};

/**
 * The result of `library.create`: the receipt, and the library that now
 * exists.
 */
export type LibraryCreated = {
  /**
   * The new library's ID.
   */
  libraryId: `library_${string}`,
  /**
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * What an event on the `library` topic carries. Events that were not yet
 * sent are merged: the highest revisions, and every kind of change either
 * had.
 */
export type LibraryEvent = {
  /**
   * The library revision after the change. A client that has read
   * something at this revision or a later one may keep it.
   */
  libraryRevision: number,
  /**
   * The projected catalog revision after the change. A client reading
   * stateless catalog list pages stamped with `catalogRevision` may keep
   * pages read at this revision or later.
   */
  catalogRevision: number,
  /**
   * What kind of change it was, in order and each once.
   */
  changed: Array<LibraryChange>,
};

/**
 * A release of the library, as it is shown. A name of more than 200
 * characters is cut, and ends in an ellipsis.
 */
export type LibraryRelease = {
  /**
   * Its title. Omitted while the library has none.
   */
  title?: string,
  /**
   * Who it is by.
   */
  artist?: string,
  /**
   * The year it came out.
   */
  year?: number,
  /**
   * Its cover, for `GET /v1/images/{imageId}/{size}`.
   */
  imageId?: `image_${string}`,
  /**
   * How many tracks its files are of, those that are missing included. A
   * decision about the release is about all of these files.
   */
  trackCount: number,
  /**
   * How many of those tracks have no file that is there. While there is one,
   * the hub does not look the album up by itself.
   */
  missingTrackCount: number,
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
  commandId?: `command_${string}`,
  /**
   * Contract method or internal writer name (`scan.step`, `library.setRating`, ...).
   */
  method: string,
  /**
   * Public ID of the session the write was made through, when made
   * through one.
   */
  actorSessionId?: `session_${string}`,
  /**
   * What holds that session.
   */
  actorKind?: ActorKind,
  /**
   * Unix timestamp in milliseconds when committed.
   */
  committedAtMs: number,
};

/**
 * The result of `ops.revisions`.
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
   * Tracks with a file bound to them.
   */
  tracks: number,
  /**
   * Of them, tracks on no release.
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
   * Distinct images recorded.
   */
  images: number,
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
  libraryId: `library_${string}`,
  /**
   * The library revision: it counts the writes to the library, and a
   * client that holds what it read at this revision may keep it. On a
   * satellite it is 0: the library is its hub's, and a status answers
   * without waiting on the hub.
   */
  revision: number,
};

/**
 * An album or an artist of the library.
 */
export type LibrarySubject = { "type": "album",
  /**
   * The album.
   */
  id: `releasegroup_${string}`, } | { "type": "artist",
  /**
   * The artist.
   */
  id: `artist_${string}`, } | { "type": "release",
  /**
   * The release.
   */
  id: `release_${string}`,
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
   * The most items one `{artists,albums,tracks}.list` page sends.
   */
  maxPageRows: number,
};

/**
 * The result of `link.copies`: the masters of a track the hub holds, best
 * first, each fetched from `GET /v1/audio/{trackId}/{sourceItemId}/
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
   * The track.
   */
  trackId: `track_${string}`,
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
  libraryId: `library_${string}`,
  /**
   * The hub epoch.
   */
  epoch: number,
};

/**
 * A request on the player's authenticated connection to its hub.
 */
export type LinkHandoffParams = { "type": "take", movement: PlaybackMoveParams, } | { "type": "load", movement: PlaybackMoveParams, handoffId: `handoff_${string}`, snapshot?: HandoffSnapshot | null, } | { "type": "release", movement: PlaybackMoveParams,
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
  routes?: Array<string>,
  /**
   * The named role to grant the joining satellite. Defaults to `satellite`
   * when neither `role` nor `permissions` is set. A role the hub does
   * not know is refused.
   */
  role?: TokenRole,
  /**
   * Explicit permissions to grant the joining satellite. Every requested
   * permission must be held by the caller, and be one the hub knows.
   */
  permissions?: Array<Permission>,
};

/**
 * The params of `link.manage`.
 */
export type LinkManageParams = { "type": "join",
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * The link `link.invite` gave on the hub.
   */
  link: string, } | { "type": "unlink",
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * On a hub, the satellite to unlink. On a satellite, left out or its
   * hub's ID.
   */
  serverId?: `server_${string}`, } | { "type": "rotate",
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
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
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * The params of `link.observation`: one listen a satellite's player recorded,
 * as its outbox sends it, with the stamps of this send.
 */
export type LinkObservationParams = {
  /**
   * The listen's ID, which is also its source key at the hub: sent
   * again, it is taken in once.
   */
  commandId: `command_${string}`,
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
  sentBootId: `boot_${string}`,
};

/**
 * The result of `link.observation`.
 */
export type LinkObserved = {
  /**
   * What became of it.
   */
  taken: ObservationTaken,
  /**
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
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
  trackId: `track_${string}`,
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
   * This attempt's command ID, made by the satellite: the command the
   * hub answers once. Its token is not kept, so the same attempt again is
   * refused.
   */
  commandId: `command_${string}`,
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
 * and who it is. A field it does not know is refused, after a hub has told
 * a satellite outside its contract range so.
 */
export type LinkRequest = {
  /**
   * The invite's secret, as hex.
   */
  secret: string,
  /**
   * The satellite's server ID.
   */
  serverId: `server_${string}`,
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
 * Satellite uplink and master-pull telemetry (`ops.runtime`).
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
  listenerId?: `listener_${string}`,
};

/**
 * The params of `link.tracks`.
 */
export type LinkTracksParams = {
  /**
   * Tracks, each answered in its place.
   */
  trackIds?: Array<`track_${string}`>,
  /**
   * A release, whose tracks are answered after them, in disc and track
   * order.
   */
  releaseId?: `release_${string}`,
};

/**
 * What a list holds.
 */
export type ListKind = "artists" | "albums" | "tracks";

/**
 * The params of `artists.list`, `albums.list`, and `tracks.list`.
 */
export type ListParams = {
  /**
   * A substring that the row's title, artist or album must contain.
   */
  text?: string,
  /**
   * A condition every row must satisfy.
   */
  filter?: Filter,
  /**
   * The order. Left out, the collection takes its default order.
   */
  sort?: SortKey,
  /**
   * The index of the first item to return.
   */
  offset?: number,
  /**
   * Maximum number of items to return, at most `limits.maxPageRows`.
   */
  limit?: number,
  /**
   * Whether to include section jump indices in the response.
   */
  includeSections?: boolean,
  /**
   * Optional reference clock timestamp (Unix milliseconds) for relative-time
   * predicates so multi-page reads evaluate one instant across pages.
   */
  asOfAtMs?: number,
};

/**
 * What a list of each kind supports, as the descriptor says.
 */
export type ListSupport = {
  /**
   * The kind.
   */
  kind: Open<ListKind>,
  /**
   * The orders it can be read in, the first being the one it takes
   * when none is named.
   */
  sorts: Array<Open<SortKey>>,
  /**
   * The predicates a filter on it may use.
   */
  predicates: Array<PredicateName>,
};

/**
 * Which network a server listens on.
 */
export type ListenNetwork = "loopback" | "private" | (string & {});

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
 * What `player.loadTracks` asks a satellite player to do with hub-resolved
 * tracks.
 */
export type LoadTracksAction = { "type": "play",
  /**
   * Zero-based index into `trackIds` to start from.
   */
  start?: number,
  /**
   * Shuffle on or off from now. Left out, the player's setting stays.
   */
  shuffle?: boolean, } | { "type": "add",
  /**
   * Where in the queue to place them.
   */
  place: QueuePlace,
  /**
   * The queue revision the edit was decided on.
   */
  expectedRevision?: number,
  /**
   * Whether to play if the queue was empty when added.
   */
  playIfEmpty?: boolean,
};

/**
 * The result of `artists.locate`, `albums.locate`, and `tracks.locate`.
 */
export type Located = {
  /**
   * The row's index. Omitted when it is not in the list.
   */
  index?: number,
  /**
   * Total matching items in the evaluated list.
   */
  total: number,
  /**
   * Projected catalog revision read in the same snapshot.
   */
  catalogRevision: number,
  /**
   * Durable library revision read in the same snapshot.
   */
  libraryRevision: number,
};

/**
 * One structured JSONL log entry returned by `ops.logs`.
 */
export type LogEntry = {
  /**
   * When the line was logged, in Unix milliseconds.
   */
  loggedAtMs: number,
  /**
   * Severity level.
   */
  level: LogLevel,
  /**
   * The boot ID of the server run that wrote the line, when present and
   * readable as one.
   */
  bootId?: `boot_${string}`,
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
 * The result of `curation.lookup`.
 */
export type LookupDone = {
  /**
   * Each disc, in the order asked.
   */
  discs: Array<DiscLookup>,
  /**
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * What became of one disc a lookup was about.
 */
export type LookupOutcome = "replied" | "not_found" | "kept" | "failed";

/**
 * The params of `curation.lookup`. It names one album: a release, or a
 * folder.
 */
export type LookupParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * A release, by its ID: the discs of the folders its files are in.
   */
  releaseId?: `release_${string}`,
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
  again?: boolean,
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
 * The result of `identification.choose`.
 */
export type MatchChosen = {
  /**
   * The choice.
   */
  decisionId: `decision_${string}`,
  /**
   * The release that was chosen. The service may have joined the one that
   * was asked for to another, which this is then.
   */
  release: MatchedRelease,
  /**
   * Why one that was looked up does not fit the files, if it does not: a
   * word, as `reason` of `identification.list` has. It is chosen all the
   * same.
   */
  misfit?: string,
  /**
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * The result of `identification.compare` and of `identification.editions`: the
 * files of one release beside the track list of each candidate, the best
 * first. What says how the release stands is given by `identification.compare`
 * alone, and `nextOffset` by `identification.editions`.
 */
export type MatchComparisons = {
  /**
   * The library revision that the files were read at.
   */
  libraryRevision: number,
  /**
   * The candidates.
   */
  comparisons: Array<Comparison>,
  /**
   * How many more there are that are not listed. Of an album's editions, those
   * on the pages before are not counted.
   */
  more: number,
  /**
   * The `offset` that reads the next of an album's editions, while there are
   * any.
   */
  nextOffset?: number,
  /**
   * How the hub looked the release up, as `step` of `identification.list`
   * has it.
   */
  step?: string,
  /**
   * Why no album was found, or why this one is only suggested, as `reason`
   * of `identification.list` has it. A suggestion may differ in no row and
   * have one, such as `incomplete_answer`.
   */
  reason?: string,
  /**
   * Who the album is by as the files have it, to show beside the `artist` of
   * a candidate. Left out when they do not say.
   */
  localArtist?: string,
  /**
   * Since contract 26, the difference shown for the closest rejected edition, if kept.
   */
  nearDelta?: string,
  /**
   * Whether a rip log or CUE sheet shows that files of the release are the
   * tracks of a CD, to show beside the `formats` of a candidate.
   */
  localHasDiscLayout?: boolean,
};

/**
 * A decision of the listener's about an album at an online service.
 */
export type MatchDecision = {
  /**
   * The decision, which `identification.undo` takes.
   */
  decisionId: `decision_${string}`,
  /**
   * The album that it is about.
   */
  release: MatchedRelease,
};

/**
 * The result of `identification.refuse`.
 */
export type MatchRefused = {
  /**
   * The refusal.
   */
  decisionId: `decision_${string}`,
  /**
   * The release that was refused.
   */
  release: MatchedRelease,
  /**
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * How a release of the library stands with its match, for a client to
 * group and filter by. The hub decides it from the outcome and from
 * whether it has anything left to look up, and each release is in one.
 *
 * The set is open where a server writes it: a client shows a word a newer
 * server adds as it came. A server refuses one it does not know in params.
 */
export type MatchState = "matched" | "review" | "looking" | "unmatched";

/**
 * The result of `identification.undo`.
 */
export type MatchUndone = {
  /**
   * The undo.
   */
  decisionId: `decision_${string}`,
  /**
   * The choice or refusal that it undid.
   */
  undoesDecisionId: `decision_${string}`,
  /**
   * The title of the release that was about.
   */
  title: string,
  /**
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * An album at an online service, as the service told of it: one release of it,
 * or the album alone. A name of more than 200 characters is cut, and ends in
 * an ellipsis.
 */
export type MatchedRelease = {
  /**
   * The release's ID there. Left out when the service knows the album by no
   * release, and then it has an `album`.
   */
  edition?: ExternalId,
  /**
   * The album's ID there. Left out when the service did not tell it, as for
   * a release ID in the files' tags, and then it has an `edition`.
   */
  album?: ExternalId,
  /**
   * Its title.
   */
  title: string,
  /**
   * Who it is by.
   */
  artist: string,
  /**
   * The year it came out, where the service knows.
   */
  year?: number,
  /**
   * The country or region it came out in, as the service has it, such as
   * `JP`, where it knows.
   */
  country?: string,
  /**
   * What it is on, in the service's words, such as `CD`, each named once
   * and ten at most. Empty when the service does not say.
   */
  formats: Array<string>,
  /**
   * How many tracks it has.
   */
  trackCount: number,
  /**
   * The address of the service's page about it, if it has one.
   */
  link?: string,
};

/**
 * The result of `playback.setMediaTarget`: the player the machine's media
 * keys control.
 */
export type MediaTarget = {
  /**
   * What the call came to: left out for the server's own, and by a
   * server that holds no media session, whatever was asked.
   */
  playerId?: `player_${string}`,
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
 * The params of a `curation.apply` that merges: two artists, or two releases, that
 * are one. It names two of either, and the first is joined to the second.
 */
export type MergeParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * The two artists. Two that the files give different MusicBrainz IDs, or
   * that are kept apart, are refused as `invalid`.
   */
  artistIds?: Array<`artist_${string}`>,
  /**
   * Or the two releases, whose files are then on one. Two that are kept apart
   * are refused as `invalid`.
   */
  releaseIds?: Array<`release_${string}`>,
};

/**
 * A field `library.editMetadata` edits.
 */
export type MetadataField = "name" | "title" | "album" | "date" | "original_date" | "primary_type";

/**
 * What `library.editMetadata` edits.
 */
export type MetadataTarget = { "type": "artist",
  /**
   * The artist.
   */
  artistId: `artist_${string}`, } | { "type": "recording",
  /**
   * The recording.
   */
  recordingId: `recording_${string}`, } | { "type": "track",
  /**
   * The track.
   */
  trackId: `track_${string}`, } | { "type": "release",
  /**
   * The release.
   */
  releaseId: `release_${string}`, } | { "type": "release_group",
  /**
   * The release group.
   */
  releaseGroupId: `releasegroup_${string}`,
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
 * LAME quality preset or constant bitrate.
 */
export type Mp3 = { "type": "v0" } | { "type": "v2" } | { "type": "cbr",
  /**
   * The bitrate in kbps.
   */
  bitrateKbps: number,
};

/**
 * An album at a service as a call names it. It is an [`ExternalId`] that is
 * sent, so it takes no field that the server does not know.
 */
export type NamedId = {
  /**
   * The service and the kind of thing, such as `musicbrainz:release`.
   */
  scheme: string,
  /**
   * The ID there.
   */
  value: string,
};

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
  recordingId?: `recording_${string}`,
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
 * Which side of the scope's song `history.neighbors` looks on.
 */
export type NeighborDirection = "next" | "previous";

/**
 * How `history.neighbors` orders the songs it lists. Songs of equal rank come
 * in the order "Tie order" in docs/internals/contract.md gives.
 */
export type NeighborOrder = "transitions" | "days" | "first" | "last";

/**
 * One song played next after the scope's song, or just before it.
 */
export type NeighborSong = {
  /**
   * The song, as a subject that History reads take.
   */
  subject: HistorySubject,
  /**
   * The song's artist, as a subject that History reads take, when one is
   * known.
   */
  artistSubject?: HistorySubject,
  /**
   * Song title: canonical library title, or spelling played most.
   */
  title: string,
  /**
   * Display artist name.
   */
  artistName: string,
  /**
   * The cover of the album this song was most often a neighbour from, among
   * those that have a cover, or else its recording's cover in the library
   * ("Pictures and colours" in docs/internals/contract.md). Left out when
   * the hub has none.
   */
  imageId?: `image_${string}`,
  /**
   * The colour stored for `imageId`. Left out when none is stored or the
   * picture is close to grey.
   */
  dominantColor?: DominantColor,
  /**
   * How many times, in scope, this song was the neighbour of a play of the
   * scope's song. A row has no `plays`, so that a count of plays and a count
   * of transitions never share a name.
   */
  transitions: number,
  /**
   * On how many distinct local dates the plays of the scope's song that had
   * this neighbour were.
   */
  days: number,
  /**
   * The earliest local date, as `YYYY-MM-DD`, of a play of the scope's song
   * that had this neighbour. The date is that play's and not the
   * neighbour's, so a session that runs past midnight stays within the
   * scope's dates.
   */
  firstTransitionDate?: string,
  /**
   * The latest local date, as `YYYY-MM-DD`, of a play of the scope's song
   * that had this neighbour.
   */
  lastTransitionDate?: string,
  /**
   * All this song's own counted plays, dated or not, whatever the scope.
   */
  lifetimePlays?: number,
  /**
   * The local date of the first of all this song's own dated plays, as
   * `YYYY-MM-DD`.
   */
  lifetimeFirstPlayedDate?: string,
  /**
   * The local date of the last of all this song's own dated plays, as
   * `YYYY-MM-DD`.
   */
  lifetimeLastPlayedDate?: string,
};

/**
 * The result of `history.neighbors`.
 */
export type NeighborSongs = {
  /**
   * This page of them. It can hold fewer than `limit` while there are more
   * ("Answer size" in docs/internals/contract.md).
   */
  songs: Array<NeighborSong>,
  /**
   * How many songs there are in all.
   */
  total: number,
  /**
   * The library revision this was read at.
   */
  libraryRevision: number,
};

/**
 * The params of a method that takes none: an empty object, which may also
 * be left out of the frame.
 */
export type NoParams = Record<symbol, never>;

/**
 * What became of a listen a satellite sent.
 */
export type ObservationTaken = "stored" | "duplicate" | "conflict";

/**
 * The result of `history.onThisDay`: the plays that count on that day of any
 * year, newest first. All of them, however large that is ("Answer size" in
 * docs/internals/contract.md).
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
 * A word of `T` as a server writes it: one of `T`, or one a newer server
 * adds. Params take only `T`.
 */
export type Open<T> = T | (string & {});

/**
 * A value of `T` where a server writes it whole as one answer's part: one
 * this side reads, or an object a newer server writes that it cannot. `T`
 * stays closed in params and at rest; only the place it sits in an answer is
 * open.
 *
 * Read from a JSON object: as `T` when `T` reads it, and otherwise kept
 * whole as `Unrecognized`, whether its tag is one this side does not know
 * or its body is one it cannot read. Anything but an object is refused.
 * Written back as it came, so a value printed (`ritornelctl --json`) or
 * relayed loses nothing.
 */
export type OpenValue<T> = T | { readonly [member: string]: unknown };

/**
 * The params of `ops.conflicts`.
 */
export type OpsConflictsParams = {
  /**
   * Offset into each list (defaults to 0).
   */
  offset?: number,
  /**
   * Page size (1..=[`MAX_INSPECT_ROWS`], defaults to 50).
   */
  limit?: number,
};

/**
 * Which SQLite database an inspection call addresses.
 */
export type OpsDb = "library" | "server";

/**
 * The params of `ops.entity`: the entity to resolve provenance for.
 */
export type OpsEntityParams = { "type": "recording",
  /**
   * The recording.
   */
  recordingId: `recording_${string}`, } | { "type": "track",
  /**
   * The track.
   */
  trackId: `track_${string}`, } | { "type": "release",
  /**
   * The release.
   */
  releaseId: `release_${string}`, } | { "type": "source_item",
  /**
   * The source item.
   */
  sourceItemId: `sourceitem_${string}`, } | { "type": "audio_asset",
  /**
   * The audio asset.
   */
  audioAssetId: `audioasset_${string}`,
};

/**
 * The result of `ops.logs`: bounded tail of structured log entries in
 * chronological order (oldest first, ending with the most recent match).
 */
export type OpsLogs = {
  /**
   * Server ID of the server whose logs were read.
   */
  serverId: `server_${string}`,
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
 * The params of `ops.logs`: bounded tail of structured server logs.
 */
export type OpsLogsParams = {
  /**
   * Target satellite server ID when asking a hub for a linked satellite's
   * logs. Omitting it (or naming this server) reads this server's logs.
   */
  serverId?: `server_${string}`,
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
  sinceAtMs?: number,
};

/**
 * Row sort order for `ops.table`.
 */
export type OpsOrder = "asc" | "desc";

/**
 * The params of `ops.play`.
 */
export type OpsPlayParams = {
  /**
   * Public ID of the `play_event` to inspect.
   */
  playId: `play_${string}`,
};

/**
 * The params of `ops.revisions`.
 */
export type OpsRevisionsParams = {
  /**
   * Offset from the newest revision (defaults to 0).
   */
  offset?: number,
  /**
   * Page size (1..=[`MAX_INSPECT_ROWS`], defaults to 50).
   */
  limit?: number,
};

/**
 * The params of `ops.runtime`.
 */
export type OpsRuntimeParams = {
  /**
   * Target satellite server ID when asking a hub to inspect a linked
   * satellite. Omitting it (or naming this server) inspects this server.
   */
  serverId?: `server_${string}`,
};

/**
 * The params of `ops.table`: paged read of one allowlisted table.
 */
export type OpsTableParams = {
  /**
   * Which database holds the table.
   */
  db: OpsDb,
  /**
   * Exact allowlisted table or view name.
   */
  table: string,
  /**
   * Row offset (defaults to 0).
   */
  offset?: number,
  /**
   * Page size (1..=[`MAX_INSPECT_ROWS`], defaults to 50).
   */
  limit?: number,
  /**
   * Row order by primary key / rowid.
   */
  order?: OpsOrder,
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
 * A setting that may have no value, or one the caller may not see, and
 * what gave it.
 */
export type OptionalSetting = {
  /**
   * The value the server runs with. Omitted when there is none, or it
   * is hidden from the caller.
   */
  value?: string,
  /**
   * What gave it, said even when the value is hidden.
   */
  setBy: SetBy,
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
  beganAtMs: number,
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
 * One stateless page of list items, stamped with the `catalogRevision` of
 * the snapshot in which the items were read.
 */
export type Page<T> = {
  /**
   * The items in this page, in order.
   */
  items: Array<T>,
  /**
   * Total matching items across the whole list.
   */
  total: number,
  /**
   * The index of the first item in `items`.
   */
  offset: number,
  /**
   * Projected catalog revision read in the same snapshot as `items`.
   */
  catalogRevision: number,
  /**
   * Durable library revision read in the same snapshot as `items`.
   */
  libraryRevision: number,
  /**
   * Section jump indices when `includeSections` was requested.
   */
  sections?: Array<Section>,
};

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
 * One non-empty calendar or hour bucket in a ranked list row's per-row
 * `series`.
 */
export type PeriodPlays = {
  /**
   * Bucket label matching [`SpanBucket::period`]: `YYYY` (`year`),
   * `YYYY-MM` (`month`), `YYYY-MM-DD` (`day`), `YYYY-MM-DDTHH`
   * (`day_hour`), or `00`..`23` (`hour`).
   */
  period: string,
  /**
   * Counted, dated plays of this row in scope falling in this bucket.
   */
  plays: number,
};

/**
 * One capability a session token may hold.
 *
 * The set is open where a server writes it, so a client reads a
 * permission a newer server adds. A word this side does not know grants
 * nothing: no [`PermissionSet`] holds it, a server refuses it in params,
 * and never keeps it.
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
  playId: `play_${string}`,
  /**
   * When it was: when it began for a listen, or worked out from its end
   * for a stream or a player's log. Left out for a play with no date.
   */
  playedAtMs?: number,
  /**
   * Its local date, as `YYYY-MM-DD`, in `zoneName`.
   */
  localDate?: string,
  /**
   * Its local hour.
   */
  localHour?: number,
  /**
   * The zone its local date is in.
   */
  zoneName?: string,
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
  playedMs?: number,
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
   * The captures behind it, the first first.
   */
  captures: Array<PlayedCapture>,
};

/**
 * Why tracks were queued, which every listen of them records.
 */
export type PlayContext = { "type": "manual" } | { "type": "album",
  /**
   * The release.
   */
  releaseId: `release_${string}`, } | { "type": "artist",
  /**
   * The artist.
   */
  artistId: `artist_${string}`, } | { "type": "playlist" } | { "type": "query" } | { "type": "agent" };

/**
 * Where a page of `history.recent` ended: its last play's instant and
 * ID. The next page is asked for with it, and begins with the play after
 * that one, even one of the same instant.
 */
export type PlayCursor = {
  /**
   * The play's instant. Left out for a play with no date.
   */
  playedAtMs?: number,
  /**
   * The play's ID.
   */
  playId: `play_${string}`,
};

/**
 * What became of a play.
 */
export type PlayOutcome = "listened" | "skipped" | "partial" | "unknown" | (string & {});

/**
 * The result of `ops.play`.
 */
export type PlayProvenance = {
  /**
   * Public ID of the derived `play_event`.
   */
  playId: `play_${string}`,
  /**
   * Listener public ID.
   */
  listenerId: `listener_${string}`,
  /**
   * Listener display name.
   */
  listenerName: string,
  /**
   * Bound canonical recording public ID, if bound.
   */
  recordingId?: `recording_${string}`,
  /**
   * Bound track public ID, if any.
   */
  trackId?: `track_${string}`,
  /**
   * Source item public ID, if any.
   */
  sourceItemId?: `sourceitem_${string}`,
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
  eventAtMs?: number,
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
  playedMs?: number,
  /**
   * Track duration in milliseconds, if known.
   */
  trackDurationMs?: number,
  /**
   * Derived outcome.
   */
  outcome: PlayOutcome,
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
   * Whether an active `exclude` adjustment hides this play.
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
   * Adjustments targeting any of this play's observations.
   */
  adjustments: Array<InspectedPlayAdjustment>,
};

/**
 * What `playback.play` plays and `queue.edit` adds.
 */
export type PlaySource = { "type": "tracks",
  /**
   * The tracks.
   */
  trackIds: Array<`track_${string}`>, } | { "type": "release",
  /**
   * The release.
   */
  releaseId: `release_${string}`, } | { "type": "query",
  /**
   * The collection queried (`tracks` for track rows).
   */
  collection: QueryCollection,
  /**
   * The sort order. Defaults to the collection's default when omitted.
   */
  sort?: SortKey,
  /**
   * Filter narrowing the query.
   */
  filter?: Filter,
  /**
   * Text search query within the collection.
   */
  text?: string,
  /**
   * Track in the resolved list to start playback from.
   */
  startTrackId?: `track_${string}`,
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
  entryId?: `queueentry_${string}`,
  /**
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * The params of `playback.pause`, `playback.resume` and `playback.stop`.
 */
export type PlaybackCommandParams = {
  /**
   * Target from `players.list`. Omit to use this server's own player.
   */
  playerId?: `player_${string}`,
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
};

/**
 * What an event on the `playback` topic carries: the state, whole.
 */
export type PlaybackEvent = {
  /**
   * The selected player. Omitted for this server's own player.
   */
  playerId?: `player_${string}`,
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
  playerId?: `player_${string}`,
};

/**
 * The params of `playback.jump`.
 */
export type PlaybackJumpParams = {
  /**
   * Target from `players.list`. Omit to use this server's own player.
   */
  playerId?: `player_${string}`,
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * The entry to play now, from its beginning.
   */
  entryId: `queueentry_${string}`,
};

/**
 * A move of one current queue entry between two places from `players.list`.
 */
export type PlaybackMoveParams = {
  /**
   * Retry this move using the same key.
   */
  commandId: `command_${string}`,
  /**
   * Player currently holding the queue.
   */
  fromPlayerId: `player_${string}`,
  /**
   * Player that should receive the queue.
   */
  toPlayerId: `player_${string}`,
  /**
   * Stable ID of the current entry.
   */
  entryId: `queueentry_${string}`,
};

/**
 * The params of `playback.play`.
 */
export type PlaybackPlayParams = {
  /**
   * Target from `players.list`. Omit to use this server's own player.
   */
  playerId?: `player_${string}`,
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * What to play. It replaces the queue.
   */
  source: PlaySource,
  /**
   * The track to start at, from 0. The default is the first, or with
   * shuffle on, any. Refused as `invalid` together with a query's
   * `startTrackId`, which names the track to start at instead.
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
  playerId?: `player_${string}`,
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * The entry to seek in. If the player has left it, nothing changes.
   */
  entryId: `queueentry_${string}`,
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
  playerId?: `player_${string}`,
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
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
  playerId?: `player_${string}`,
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * The entry to skip from. If the player has left it, nothing changes,
   * so a skip sent again cannot skip twice.
   */
  fromEntryId: `queueentry_${string}`,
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
  entryId?: `queueentry_${string}`,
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
 * One capture behind a play: a listen this or another server recorded.
 */
export type PlayedCapture = {
  /**
   * The capture.
   */
  observationId: `observation_${string}`,
  /**
   * When it began, by the playing server's clock.
   */
  startedAtMs: number,
  /**
   * When it ended, by the same clock.
   */
  endedAtMs: number,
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
  playedMs: number,
  /**
   * The capture it continues after a restart.
   */
  continuesObservationId?: `observation_${string}`,
  /**
   * The zone the playing server was in at its start.
   */
  zoneName?: string,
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
  trackId?: `track_${string}`,
  /**
   * The recording the play is bound to.
   */
  recordingId?: `recording_${string}`,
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
   * The play's song, as a subject that History reads take. Left out for an
   * unbound play with no title, or with an empty artist or title key, which
   * has no subject ("Subjects" in docs/internals/contract.md), and by
   * servers before contract 20.
   */
  songSubject?: HistorySubject,
  /**
   * The play's first-credited artist, as a subject that History reads take.
   * Left out when the play names no artist or an unbound artist's key is
   * empty, and by servers before contract 20.
   */
  artistSubject?: HistorySubject,
  /**
   * The play's album, as a subject that History reads take. Left out when no
   * album is known or an unbound album has an empty artist key or album key,
   * and by servers before contract 20.
   */
  albumSubject?: HistorySubject,
  /**
   * A picture for the play's record ("Pictures and colours" in
   * docs/internals/contract.md). Left out when the hub has none, and by
   * servers before contract 20.
   */
  imageId?: `image_${string}`,
  /**
   * The colour stored for `imageId`. Left out when none is stored or the
   * picture is close to grey, and by servers before contract 20.
   */
  dominantColor?: DominantColor,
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
  playerId: `player_${string}`,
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
  serverId: `server_${string}`,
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
  sinceAtMs: number,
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
export type PlayerKind = "server" | "external" | (string & {});

/**
 * The params of `player.loadTracks`: hub-resolved tracks sent by the hub to
 * a linked satellite player for remote `playback.play` or `queue.edit`.
 */
export type PlayerLoadTracksParams = {
  /**
   * The command's ID, made by the originating controller.
   */
  commandId: `command_${string}`,
  /**
   * The resolved tracks in order.
   */
  trackIds: Array<`track_${string}`>,
  /**
   * Why they are played or queued, resolved by the hub.
   */
  context: PlayContext,
  /**
   * Whether to replace the queue and play or insert into the queue.
   */
  action: LoadTracksAction,
  /**
   * Lowercase hex SHA-256 fingerprint of the controller command rewritten
   * into this call, preserving receipt identity across hub cache eviction.
   */
  commandFingerprint: string,
};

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
 * A condition on a row.
 */
export type Predicate = { "type": "by_artist",
  /**
   * The artist.
   */
  artistId: `artist_${string}`, } | { "type": "with_artist",
  /**
   * The artist.
   */
  artistId: `artist_${string}`, } | { "type": "no_record" } | { "type": "rated_at_least",
  /**
   * The rating, from 1 to 100.
   */
  rating: number, } | { "type": "added_within",
  /**
   * How many days, at least 1.
   */
  days: number, } | { "type": "played_within",
  /**
   * How many days, at least 1.
   */
  days: number, } | { "type": "plays",
  /**
   * Inclusive lower bound. Supply at least one bound.
   */
  atLeast?: number,
  /**
   * Inclusive upper bound.
   */
  atMost?: number, } | { "type": "played_during",
  /**
   * Calendar year, 1 through 9999.
   */
  year: number,
  /**
   * Calendar month, 1 through 12. Omit for the whole year.
   */
  month?: number,
  /**
   * Minimum counted plays in the period, at least one. Defaults to one.
   */
  atLeast?: number, } | { "type": "released",
  /**
   * First year, 1 through 9999.
   */
  fromYear: number,
  /**
   * Last year, 1 through 9999.
   */
  throughYear: number, } | { "type": "of_kind",
  /**
   * The kind.
   */
  kind: RecordType, } | { "type": "artists",
  /**
   * The artists, at most 1000.
   */
  artistIds: Array<`artist_${string}`>, } | { "type": "albums",
  /**
   * The records, at most 1000: release groups or releases.
   */
  albums: Array<AlbumRef>, } | { "type": "tracks",
  /**
   * The tracks, at most 1000.
   */
  trackIds: Array<`track_${string}`>, } | { "type": "match",
  /**
   * How.
   */
  state: MatchState, } | { "type": "all",
  /**
   * The conditions.
   */
  of: Array<Predicate>,
};

/**
 * The name of a predicate, as the descriptor lists what a list supports.
 */
export type PredicateName = "by_artist" | "with_artist" | "no_record" | "rated_at_least" | "added_within" | "played_within" | "plays" | "played_during" | "released" | "of_kind" | "artists" | "albums" | "tracks" | "match" | "all" | (string & {});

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
 * The params of `curation.preview`.
 */
export type PreviewParams = {
  /**
   * The proposals, each once with its candidate, previewed together as
   * one. Choices whose values disagree for one field of one file are
   * refused.
   */
  choices?: Array<Choice>,
  /**
   * Or answers, to preview their undo: what it would give back, and
   * which answers resting on them it would undo too. Not with
   * `choices`.
   */
  undoDecisionIds?: Array<`decision_${string}`>,
  /**
   * Or two artists, to preview a merge of the first into the second.
   */
  mergeArtistIds?: Array<`artist_${string}`>,
  /**
   * Or two releases, in the same way.
   */
  mergeReleaseIds?: Array<`release_${string}`>,
};

/**
 * The result of `curation.preview`: the albums the files are on now,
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
   * For a merge of artists, or an undo that is about artists: those artists now.
   */
  artistsNow?: Array<ArtistShape>,
  /**
   * The same artists after.
   */
  artistsAfter?: Array<ArtistShape>,
  /**
   * For an undo: every answer it would undo, those asked for and those
   * resting on them, oldest first. Empty for choices.
   */
  undoesDecisionIds: Array<`decision_${string}`>,
  /**
   * How many recordings would be joined into another: copies of one
   * recording, such as two editions' of it, that are two recordings now
   * and would be one.
   */
  recordingsJoined: number,
  /**
   * How many recordings would be parted from one they are now: copies
   * that are one recording now and would be two.
   */
  recordingsParted: number,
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
   * Output codec and encoder options, kept whole when they are ones a
   * newer server names that this side cannot read.
   */
  target: OpenValue<Target>,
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
  playerId?: `player_${string}`,
  /**
   * The entry.
   */
  entryId: `queueentry_${string}`,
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
  proposalId: `proposal_${string}`,
  /**
   * Its kind: `album` or `edition`.
   */
  kind: string,
  /**
   * The proposal its group is named by. Proposals about the same album
   * share it, and are shown and answered together.
   */
  groupId: `proposal_${string}`,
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
   * The files, by their paths. Only from `curation.get`.
   */
  files: Array<string>,
  /**
   * What it rests on. Only from `curation.get`.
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
  mbReleaseGroupId: string,
  /**
   * For an edition: the release's MusicBrainz ID. Its title and first
   * year are then the release's own.
   */
  mbReleaseId?: string,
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
   * `curation.get`; empty in a list.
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
 * The params of `curation.get`.
 */
export type ProposalGetParams = {
  /**
   * The proposal.
   */
  proposalId: `proposal_${string}`,
};

/**
 * The result of `curation.get`.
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
 * A service that the hub asks, as it is now.
 */
export type Provider = {
  /**
   * Its stable key, such as `discogs`.
   */
  key: string,
  /**
   * Its name, as in "Data provided by Discogs".
   */
  name: string,
  /**
   * What it is asked for.
   */
  capabilities: Array<Open<ProviderCapability>>,
  /**
   * Its own switch. It is asked only while `enabled` is on as well. For Last.fm
   * it is whether plays are scrobbled, which `lastfm.setScrobbling` sets.
   */
  on: Setting<boolean>,
  /**
   * How its credential stands. Left out for a provider that takes none.
   */
  credential?: ProviderCredential,
  /**
   * The address it is asked at. Its value is hidden from a caller without
   * `folders:manage`, and so from every client of a satellite.
   */
  url: OptionalSetting,
  /**
   * The least time between the starts of two requests to it, in
   * milliseconds.
   */
  paceMs: number,
  /**
   * What else can be set of it.
   */
  options: ProviderOptions,
  /**
   * Whether it is paused by itself, whatever `globalPause` is.
   */
  pause: boolean,
  /**
   * Why it is left alone now, each cause once. The latest end counts.
   */
  waits: Array<ProviderWait>,
  /**
   * The requests to it that are under way, oldest first.
   */
  active: Array<ProviderRequest>,
};

/**
 * What the hub asks a provider for.
 *
 * The set is open: a client shows a word a newer server adds as it came.
 */
export type ProviderCapability = "identification" | "credits" | "covers" | "portraits" | "headers" | "history" | "scrobbling" | (string & {});

/**
 * What to change of one provider, each left out to keep it as it is.
 */
export type ProviderChange = {
  /**
   * Which provider, by its key.
   */
  key: string,
  /**
   * Its switch.
   */
  on?: boolean,
  /**
   * Its credential, or null to forget the one that was set by this call before.
   */
  credential?: string | null,
  /**
   * Whether it is paused.
   */
  pause?: boolean,
  /**
   * Its options.
   */
  options?: ProviderOptionsChange,
};

/**
 * How far one provider is with the subjects of a measure.
 */
export type ProviderCoverage = {
  /**
   * The provider, by its key.
   */
  key: string,
  /**
   * The subjects that it had something for.
   */
  covered: number,
  /**
   * Those that it is still to be asked about.
   */
  outstanding: number,
  /**
   * All subjects by how far it is with each. The counts add up to the `total`
   * of the measure, and a state that none is in is left out.
   */
  states: Array<CoverageCount>,
};

/**
 * The credential of a provider, without the credential.
 */
export type ProviderCredential = {
  /**
   * How it stands.
   */
  state: Open<CredentialState>,
  /**
   * What gave it: `call` for one that `providers.set` keeps, `default` for the
   * one that a build comes with, and `file` for a key file of the listener's.
   */
  setBy: SetBy,
};

/**
 * The result of `providers.list`. It carries no revision, as much of it is not
 * stored: a client reads it again on the `providers` event, and whenever it
 * connects.
 */
export type ProviderList = {
  /**
   * Whether the hub asks any provider for what the library lacks. Last.fm does
   * not go by it.
   */
  enabled: Setting<boolean>,
  /**
   * Whether all of them are paused, those that are connected later among them.
   * Last.fm does not go by it.
   */
  globalPause: boolean,
  /**
   * The providers that this build has, always in the same order.
   */
  providers: Array<Provider>,
};

/**
 * What can be set of one provider and of no other. Each is left out by a
 * provider that has no such option.
 */
export type ProviderOptions = {
  /**
   * Whether iTunes is asked by an album's artist and title, and not by its
   * barcode alone.
   */
  searchByNames?: Setting<boolean>,
};

/**
 * What to change of a provider's options, each left out to keep it as it is.
 */
export type ProviderOptionsChange = {
  /**
   * Whether iTunes is asked by an album's artist and title.
   */
  searchByNames?: boolean,
};

/**
 * A request to a provider that is under way.
 */
export type ProviderRequest = {
  /**
   * Who it is for.
   */
  priority: Open<RequestPriority>,
  /**
   * When it was sent, as Unix milliseconds.
   */
  startedAtMs: number,
};

/**
 * Until when a provider is left alone.
 */
export type ProviderWait = {
  /**
   * Why.
   */
  cause: Open<ProviderWaitCause>,
  /**
   * When it is over, as Unix milliseconds.
   */
  endsAtMs: number,
};

/**
 * Why a provider is left alone for a while.
 *
 * The set is open: a client shows a word a newer server adds as it came.
 */
export type ProviderWaitCause = "global" | "search" | "hub" | (string & {});

/**
 * The result of `providers.set`: the receipt, and the providers as
 * `providers.list` now gives them.
 */
export type ProvidersSet = {
  /**
   * The providers, as they are now.
   */
  list: ProviderList,
  /**
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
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
  serverId: `server_${string}`,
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
   * `{size}` in `GET /v1/images/{imageId}/{size}` may be. Empty from a server
   * that serves no covers.
   */
  imageSizes: Array<number>,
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
export type Query<K = SortKey> = {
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
  sort?: Array<Sort<K>>,
};

/**
 * Which catalog collection a playback query reads tracks from.
 */
export type QueryCollection = "tracks";

/**
 * The params of a `queue.edit` that adds.
 */
export type QueueAddParams = {
  /**
   * Target from `players.list`. Omit to use this server's own player.
   */
  playerId?: `player_${string}`,
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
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
 * The params of a `queue.edit` that clears.
 */
export type QueueClearParams = {
  /**
   * Target from `players.list`. Omit to use this server's own player.
   */
  playerId?: `player_${string}`,
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * As for an add.
   */
  expectedRevision?: number,
};

/**
 * Operational queue depths across `server.db` and (on a hub) `library.db`.
 */
export type QueueDepths = {
  /**
   * Every ended capture in `server.db`'s `observation_outbox` not yet
   * delivered to history, quarantined ones included: this equals
   * `ops.runtime`'s `outbox.pending + outbox.quarantined` (`ready` is a
   * subset of `pending`).
   */
  observationOutboxPending: number,
  /**
   * Captures still being recorded in `server.db`'s `observation_outbox`,
   * at most one for each player.
   */
  observationOutboxOpen: number,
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
 * The params of `queue.edit`: the change to make.
 */
export type QueueEditParams = { "type": "add" } & QueueAddParams | { "type": "remove" } & QueueRemoveParams | { "type": "move" } & QueueMoveParams | { "type": "clear" } & QueueClearParams;

/**
 * One entry of the queue.
 */
export type QueueEntry = {
  /**
   * The entry.
   */
  entryId: `queueentry_${string}`,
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
  playerId?: `player_${string}`,
  /**
   * The queue's revision after the change.
   */
  queueRevision: number,
};

/**
 * The params of a `queue.edit` that moves.
 */
export type QueueMoveParams = {
  /**
   * Target from `players.list`. Omit to use this server's own player.
   */
  playerId?: `player_${string}`,
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * The entries, in the order they are to have.
   */
  entryIds: Array<`queueentry_${string}`>,
  /**
   * Where they go: straight after the current entry, straight after
   * another, or last, in both orders.
   */
  place: QueuePlace,
  /**
   * As for an add.
   */
  expectedRevision?: number,
};

/**
 * Which order `queue.window` reads the queue in.
 */
export type QueueOrder = "queue" | "play" | "up_next";

/**
 * Where a `queue.edit` that adds puts what it adds.
 */
export type QueuePlace = { "type": "next" } | { "type": "end" } | { "type": "after",
  /**
   * The entry.
   */
  entryId: `queueentry_${string}`,
};

/**
 * The params of a `queue.edit` that removes.
 */
export type QueueRemoveParams = {
  /**
   * Target from `players.list`. Omit to use this server's own player.
   */
  playerId?: `player_${string}`,
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * The entries. One the queue no longer has is passed over. Taking out
   * the current entry moves the player to the next.
   */
  entryIds: Array<`queueentry_${string}`>,
  /**
   * As for an add.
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
  playerId?: `player_${string}`,
  /**
   * The first entry, from 0.
   */
  offset?: number,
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
 * The result of `library.setRating`.
 */
export type RatingSet = {
  /**
   * The recording, as it is now: one merged since is named by the one
   * it was merged into.
   */
  recordingId: `recording_${string}`,
  /**
   * Its stars now.
   */
  rating?: number,
  /**
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * The params of `library.setRating`.
 */
export type RatingSetParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * The recording.
   */
  recordingId: `recording_${string}`,
  /**
   * Its stars, 0 to 100, ten to the half star; `null` takes them away.
   * It is never left out: a call that forgot it must not clear them.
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
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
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
   * Where the next page begins. There when this page was full, and when it
   * stopped short because the rest would not fit ("Answer size" in
   * docs/internals/contract.md).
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
   * The release it shows, which its title, cover and tracks are of. In a list
   * with a `match` filter that is one in the state asked for, and may be
   * another than the album's own page shows. Since contract 24: an older server
   * leaves it out.
   */
  shownReleaseId?: `release_${string}`,
  /**
   * The title of the release it shows. Omitted until the library has one.
   */
  title?: string,
  /**
   * Who it is by.
   */
  artistCredit?: Credit,
  /**
   * Counted plays when the list asks for a play count or a listening period.
   * A period counts only plays dated in that year or month.
   */
  playCount?: number,
  /**
   * The year it first came out, for a group shown as one tile, or the
   * release's own year.
   */
  year?: number,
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
   * Its cover, for `GET /v1/images/{imageId}/{size}`. Omitted when it has none.
   */
  imageId?: `image_${string}`,
  /**
   * The best copy across its tracks. Omitted when none of its tracks has
   * a copy the library has read.
   */
  quality?: Quality,
};

/**
 * What kind of record a release group is, as a release-type tag writes it
 * (MusicBrainz's primary type).
 */
export type RecordType = "album" | "ep" | "single" | "broadcast" | "other";

/**
 * The result of `history.recording`: what Lean back says about the song that
 * is playing and its record, one fact at a time ("History tab and Lean
 * back" in docs/internals/desktop.md).
 *
 * It counts as a page does: the plays that count and are not excluded, of
 * songs the library has bound them to. The song's are the plays of its
 * recording, wherever it was heard; the record's are those heard from one
 * of its versions. A song with no such plays has no facts, and a client
 * shows its title and artist alone.
 */
export type RecordingHistory = {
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
 * The params of `history.recording`.
 */
export type RecordingHistoryParams = {
  /**
   * The track: the appearance that is playing, which names its song and
   * its record.
   */
  trackId: `track_${string}`,
};

/**
 * A rip that can be resumed or imported without starting over.
 */
export type RecoverableRipSummary = { ripId: string, driveKey: string, discId: string, state: DiscDriveState, title?: string, artist?: string, updatedAtMs: number, uncertainTracks: number,
  /**
   * Omitted unless the caller holds `folders:manage`.
   */
  destinationDir?: string, releaseId?: `release_${string}`, problem?: string,
};

/**
 * The closest rejected edition. It can be compared, but cannot be accepted
 * as a listed match.
 */
export type RejectedRelease = {
  /**
   * The edition or album the hub compared.
   */
  candidate: MatchedRelease,
  /**
   * A short difference, such as “Track 2 · +51 s”. Positive means a longer file.
   */
  delta: string,
};

/**
 * Repeat. See "Queue and session" in docs/internals/playback.md.
 */
export type Repeat = "off" | "all" | "one";

/**
 * Which ReplayGain tag a track plays at. See "Audio pipeline" in
 * docs/internals/playback.md.
 */
export type ReplayGain = "off" | "track" | "album";

/**
 * Who a request is for, which decides what is sent first.
 *
 * The set is open: a client shows a word a newer server adds as it came.
 */
export type RequestPriority = "asked" | "in_view" | "background" | (string & {});

/**
 * The params of `devices.resolve`. Either `choices` names conflicts or
 * `all` covers every one of the plan, each at the signature it holds.
 */
export type ResolveDeviceParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * The device.
   */
  deviceId: `device_${string}`,
  /**
   * The plan the conflicts are of. One that is no longer the plan is
   * refused as `plan_stale`.
   */
  planRevision: number,
  /**
   * The choices.
   */
  choices?: Array<DeviceResolution>,
  /**
   * One choice for every conflict.
   */
  all?: DeviceChoice,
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
 * The result of `ops.identityReview`: every current binding marked for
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
 * The hub's defaults for new rips, with the source of each value.
 */
export type RippingSettings = {
  /**
   * Folder for new rips. Its path may be hidden from the caller.
   */
  outputDir: OptionalSetting, ripMode: Setting<DiscRipMode>, outputFormat: Setting<DiscOutputFormat>, flacCompression: Setting<DiscFlacCompression>, gapMode: Setting<DiscGapMode>, computeReplaygain: Setting<boolean>, deemphasize: Setting<boolean>, writeCue: Setting<boolean>, writeLog: Setting<boolean>, strictEdges: Setting<boolean>, autoLookup: Setting<boolean>, ejectAfterRip: Setting<boolean>, namingTemplate: Setting<string>,
};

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
 * (`ops.runtime`).
 */
export type RuntimeSnapshot = {
  /**
   * Server ID of the server that produced this snapshot.
   */
  serverId: `server_${string}`,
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
  serverId: `server_${string}`,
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
  permissions: Array<Open<Permission>>,
  /**
   * The named role matching its permissions, if unchanged from it.
   */
  tokenRole?: Open<TokenRole>,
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
 * The params of `library.scan`.
 */
export type ScanStartParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * The source to scan.
   */
  sourceId: `source_${string}`,
};

/**
 * The result of `library.scan`: the receipt, whose status is `accepted`,
 * and the job. Starting a scan of a source that is being scanned returns
 * the job that is running.
 */
export type ScanStarted = {
  /**
   * The job.
   */
  job: Job,
  /**
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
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
  commandId: `command_${string}`,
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
  scrobblingSinceAtMs?: number,
  /**
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * The params of `library.search`.
 */
export type SearchParams = {
  /**
   * What was typed. Case and accents are ignored, as catalog list queries
   * ignore them, and so is the punctuation between words.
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
   * Tracks, as the Tracks list has them, with their record's cover.
   */
  tracks: Array<TrackFound>,
  /**
   * The kind whose first row is the best match of all: artists before
   * records before tracks among equals. Return opens it. Omitted when
   * nothing matched.
   */
  top?: Open<ListKind>,
  /**
   * The library revision this was read at.
   */
  libraryRevision: number,
  /**
   * The projected catalog revision this was read at.
   */
  catalogRevision: number,
};

/**
 * Where one section of a list begins.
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
  serverId: `server_${string}`,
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
 * A server's own record of its role. The library's hub pointer decides
 * which server is the hub ("Server identity and hub role" in
 * docs/internals/linking.md).
 */
export type ServerRole = "unassigned" | "hub" | "satellite";

/**
 * The result of `server.settings`: the settings of the server called,
 * a satellite's own on a satellite.
 *
 * A call can change `awake` and `ripping`. The rest are given as the server
 * starts, by a flag, a `RITORNEL_*` variable or `config.toml`, and hold
 * until it starts again.
 */
export type ServerSettings = {
  /**
   * Ripping defaults, when the server supports them.
   */
  ripping?: RippingSettings,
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
  cacheBudgetBytes: Setting<number>,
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
   * With none there is no backup. Its value is hidden from a caller
   * without `folders:manage`.
   */
  backupDir: OptionalSetting,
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
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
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
  serverId: `server_${string}`,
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
  record?: HealthReport,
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
  hubPermissions?: Array<Open<Permission>>,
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
 *
 * The set is open: a client shows a word a newer server adds as it
 * came, and decides nothing by it.
 */
export type SetBy = "default" | "file" | "environment" | "flag" | "call" | (string & {});

/**
 * The params of `devices.set`: what to change, each left out to keep it as
 * it is. At least one is given.
 */
export type SetDeviceParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * The device.
   */
  deviceId: `device_${string}`,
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
  rules?: Array<SyncRuleSpec<ListKind, SortKey>>,
  /**
   * Optimistic concurrency guard for `rules`: if given and `rules` is also
   * given, the server refuses with `conflict` (`details.currentRevision`)
   * when the device's `rulesRevision` moved since the client read it.
   */
  expectedRulesRevision?: number,
  /**
   * Its format.
   */
  format?: DeviceFormat,
  /**
   * What a folder is for.
   */
  folderPurpose?: DevicePurpose,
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
  whenFull?: DeviceWhenFull,
  /**
   * What happens when it is attached. Removable devices only.
   */
  onConnect?: DeviceOnConnect,
  /**
   * What happens when the library changes. Always-present folders only.
   */
  onLibraryChange?: DeviceOnLibraryChange,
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
  logClock?: DeviceLogClock,
  /**
   * After how many days away it is asked for, or `null` for never.
   */
  remindAfterDays?: number | null,
};

/**
 * The params of `playback.setMediaTarget`: the player the machine's media
 * keys are to control.
 */
export type SetMediaTargetParams = {
  /**
   * A player from `players.list`. Left out for the server's own.
   */
  playerId?: `player_${string}`,
};

/**
 * The params of `providers.set`: what to change, each left out to keep it as it
 * is. At least one thing is given.
 */
export type SetProvidersParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * Whether the hub asks any provider.
   */
  enabled?: boolean,
  /**
   * Whether all of them are paused.
   */
  globalPause?: boolean,
  /**
   * The providers to change, each once.
   */
  providers?: Array<ProviderChange>,
};

/**
 * Changes to ripping defaults. Omit a field to keep its value.
 */
export type SetRippingSettingsParams = {
  /**
   * Send null to return to the default output folder.
   */
  outputDir?: string | null, ripMode?: DiscRipMode, outputFormat?: DiscOutputFormat, flacCompression?: DiscFlacCompression, gapMode?: DiscGapMode, computeReplaygain?: boolean, deemphasize?: boolean, writeCue?: boolean, writeLog?: boolean, strictEdges?: boolean, autoLookup?: boolean, ejectAfterRip?: boolean, namingTemplate?: string,
};

/**
 * The params of `server.setSettings`: the settings to change, each left
 * out to keep it as it is. At least one is given.
 */
export type SetServerSettingsParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * When to keep the machine awake from now on.
   */
  awake?: Awake,
  /**
   * Changes to the hub's ripping defaults.
   */
  ripping?: SetRippingSettingsParams,
};

/**
 * The params of `history.setTimeZones`.
 */
export type SetTimeZonesParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * Every period, in place of what there was.
   */
  periods: Array<TimeZonePeriod>,
  /**
   * The revision of the periods these were decided on, as `history.timeZones`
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
   * The value the server runs with.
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
export type Shelf = "albums" | "singles" | "live" | "collections" | "appears_on" | (string & {});

/**
 * The params of `lastfm.signInFinish`.
 */
export type SignInFinishParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * The sign-in `lastfm.signInStart` began.
   */
  serviceAuthId: `serviceauth_${string}`,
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
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * The result of `lastfm.signInStart`: where to approve the sign-in.
 */
export type SignInStarted = {
  /**
   * The sign-in, for `lastfm.signInFinish`.
   */
  serviceAuthId: `serviceauth_${string}`,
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
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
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
 * One album a song was heard from, in a [`HeardSong`].
 */
export type SongAlbum = {
  /**
   * The album, as a subject that History reads take.
   */
  subject: HistorySubject,
  /**
   * The album's credited artist, as a subject that History reads take. There
   * only when that artist has a counted play on this album, so a compilation
   * has none ("Subjects" in docs/internals/contract.md).
   */
  artistSubject?: HistorySubject,
  /**
   * The name of the album's credited artist. There even where
   * `artistSubject` is not, and left out only when no name is known.
   */
  artistName?: string,
  /**
   * The album's display title.
   */
  name: string,
  /**
   * The album's cover ("Pictures and colours" in
   * docs/internals/contract.md). Left out when the hub has none.
   */
  imageId?: `image_${string}`,
  /**
   * The colour stored for `imageId`. Left out when none is stored or the
   * picture is close to grey.
   */
  dominantColor?: DominantColor,
  /**
   * Counted plays of this song from this album in scope.
   */
  plays: number,
};

/**
 * One key of a query's order.
 */
export type Sort<K = SortKey> = {
  /**
   * The order.
   */
  key: K,
};

/**
 * An order a list can be read in. Every order ends in a fixed tiebreak,
 * so that it is total and a read of the same query twice has the same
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
  sourceId: `source_${string}`,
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
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * The result of `sources.items`: the tracks of the files there, in the
 * order they are played: album by album, each in disc and track order. A
 * file the library has not bound to a track yet is left out.
 */
export type SourceItems = {
  /**
   * The tracks.
   */
  tracks: Array<TrackSummary>,
};

/**
 * What kind of place a source is.
 *
 * The set is open: a client shows a source of a kind a newer server
 * adds by the word it came as.
 */
export type SourceKind = "folder" | (string & {});

/**
 * The params of `sources.add`.
 */
export type SourcesAddParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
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
 * The params of `sources.items`.
 */
export type SourcesItemsParams = {
  /**
   * An absolute path on the server: a folder in one of its roots, or a
   * file.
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
 * One non-empty year, month, day, day-hour, or local hour-of-day bucket in
 * [`HistorySpan`].
 */
export type SpanBucket = {
  /**
   * Bucket label: `YYYY` when grouped by `year`, `YYYY-MM` by `month`,
   * `YYYY-MM-DD` by `day`, `YYYY-MM-DDTHH` by `day_hour`, or `00`..`23`
   * (local hour of day) by `hour`.
   */
  period: string,
  /**
   * Total counted plays in this bucket.
   */
  plays: number,
  /**
   * Distinct local listening dates (`YYYY-MM-DD`) in this bucket, which is 1
   * for a bucket by `day` or `day_hour`.
   */
  days: number,
  /**
   * The instant, in Unix milliseconds, of the earliest counted, dated play
   * in this bucket and in scope. Every bucket the server gives has one.
   */
  firstPlayedAtMs?: number,
  /**
   * The UTC offset, in minutes, of that earliest play in the zone it was
   * recorded in, as [`Play::utc_offset_minutes`] gives it, so that a client
   * shows the time as it was where the play was heard. Ingest and derivation
   * store a play's local date and its offset together, so every bucket has
   * one, but for a dated play stored some other way with no offset.
   */
  firstUtcOffsetMinutes?: number,
  /**
   * The instant, in Unix milliseconds, of the latest counted, dated play in
   * this bucket and in scope. Every bucket the server gives has one.
   */
  lastPlayedAtMs?: number,
  /**
   * The UTC offset, in minutes, of that latest play, as
   * `firstUtcOffsetMinutes` is of the earliest.
   */
  lastUtcOffsetMinutes?: number,
  /**
   * This bucket's plays by series, each entry pointing into
   * [`HistorySpan::series`]. Empty when `layers` was not asked for. Plays
   * that have no layer are in `plays` alone ([`SpanLayers`]).
   */
  layers: Array<SpanLayerPlays>,
  /**
   * This bucket's most played of the kind `top` asked for: up to `top.limit`
   * entries, most plays first and then in the order "Tie order" in
   * docs/internals/contract.md gives. Left out when `top` was not asked for.
   */
  top?: Array<SpanTopItem>,
};

/**
 * How `history.span` buckets plays, and how `seriesBy` buckets a ranked
 * list's. A bucket's label is its `period`.
 */
export type SpanGranularity = "year" | "month" | "day" | "day_hour" | "hour";

/**
 * One series's play count inside a [`SpanBucket`].
 */
export type SpanLayerPlays = {
  /**
   * Zero-based index into [`HistorySpan::series`].
   */
  series: number,
  /**
   * Plays of that series in this bucket.
   */
  plays: number,
};

/**
 * How `history.span` splits each bucket into layers. Each value goes with one
 * kind of `scope.subject`, and any other pairing, such as any value with a
 * song subject, is refused as `invalid`. Series that do not fit one answer are
 * left out, and their plays stay in `plays` with no layer ("Answer size" in
 * docs/internals/contract.md).
 */
export type SpanLayers = "artist_first_played_year" | "albums" | "songs";

/**
 * One sub-series of a [`HistorySpan`]: an album (`layers: "albums"`), a song
 * (`layers: "songs"`), or an artist first-played-year cohort
 * (`layers: "artist_first_played_year"`).
 */
export type SpanSeries = {
  /**
   * The album or song, as a subject that History reads take. Left out for a
   * cohort of `artist_first_played_year`.
   */
  subject?: HistorySubject,
  /**
   * Display name of the record or song, or the four-digit cohort year
   * (`YYYY`) for `layers: "artist_first_played_year"`.
   */
  name: string,
  /**
   * Four-digit cohort year for all-music cohort series
   * (`layers: "artist_first_played_year"`). Omitted for album and song series.
   */
  cohortYear?: number,
  /**
   * The cover of the album or song ("Pictures and colours" in
   * docs/internals/contract.md). Left out when the hub has none, and for a
   * cohort.
   */
  imageId?: `image_${string}`,
  /**
   * The colour stored for `imageId`. Left out when none is stored or the
   * picture is close to grey.
   */
  dominantColor?: DominantColor,
  /**
   * Total dated plays of this series within the span.
   */
  plays: number,
};

/**
 * One top subject inside a [`SpanBucket`].
 */
export type SpanTopItem = {
  /**
   * The artist, album or song, as a subject that History reads take.
   */
  subject: HistorySubject,
  /**
   * Display name of the artist, album, or song.
   */
  name: string,
  /**
   * Display artist name for albums and songs. Omitted for artists.
   */
  artistName?: string,
  /**
   * The artist of an album or a song, as a subject that History reads take.
   * Left out for an artist, where no artist is known, and for an album whose
   * credited artist has no counted play on it ("Subjects" in
   * docs/internals/contract.md).
   */
  artistSubject?: HistorySubject,
  /**
   * A picture: an artist's portrait or a cover standing in for one, an
   * album's cover, or the cover of one of a song's albums ("Pictures and
   * colours" in docs/internals/contract.md). Left out when the hub has none.
   */
  imageId?: `image_${string}`,
  /**
   * For an artist with an `imageId`, whether it is a portrait and not a
   * cover standing in for one. Left out for albums and songs, and when there
   * is no `imageId`.
   */
  portrait?: boolean,
  /**
   * The colour stored for `imageId`. Left out when none is stored or the
   * picture is close to grey.
   */
  dominantColor?: DominantColor,
  /**
   * Counted plays of this subject in this bucket.
   */
  plays: number,
};

/**
 * Which kind of subject fills each bucket's `top` list on `history.span`.
 */
export type SpanTopKind = "artists" | "albums" | "songs";

/**
 * Asks `history.span` for each bucket's most played artists, albums or songs.
 */
export type SpanTopParams = {
  /**
   * Which kind fills each bucket's `top`. It may be the kind `scope.subject`
   * is: `artists` under an artist subject gives that artist and the artists
   * credited with them.
   */
  kind: SpanTopKind,
  /**
   * The most entries each bucket gets: 1 to [`MAX_SPAN_TOP`] (5), and
   * [`DEFAULT_SPAN_TOP`] (3) when left out. `0` or more than 5 is refused as
   * `invalid`. Every bucket gets fewer where names are so long that the
   * answer would not fit a message ("Answer size" in
   * docs/internals/contract.md).
   */
  limit?: number,
};

/**
 * The params of a `curation.apply` that splits a release that the hub put together
 * of discs filed apart: each of its [discs](crate::AlbumPage::discs) is an album
 * again, until this is undone.
 */
export type SplitParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * The release.
   */
  releaseId: `release_${string}`,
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
  endedAtMs: number,
  /**
   * How long it played, in milliseconds.
   */
  playedMs: number,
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
  hardwareKind?: HardwareKind,
  /**
   * How that device played it, when the row says.
   */
  via?: PlayedVia,
};

/**
 * Bounded disk-room and data-directory storage breakdown on
 * `ops.runtime`. Only inspects the server's own data directory paths,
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
  cacheUsedBytes: number,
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
export type StreamTier = "start" | "during" | "renamed" | (string & {});

/**
 * What `scope.subject` is, on `HistorySpan.about`: its name, what it belongs
 * to and its picture.
 */
export type SubjectSummary = {
  /**
   * The subject as resolved, following merges and links to the library, as a
   * subject that History reads take. There for every artist, album and song.
   * It is optional so that a description of something that is not music can
   * leave it out.
   */
  subject?: HistorySubject,
  /**
   * Its name: the library's when it is in the library, and otherwise the
   * spelling played most.
   */
  name: string,
  /**
   * Display artist name for albums and songs. Omitted for artists.
   */
  artistName?: string,
  /**
   * The artist of an album or a song, as a subject that History reads take.
   * Left out for an artist, where no artist is known, and for an album whose
   * credited artist has no counted play on it ("Subjects" in
   * docs/internals/contract.md).
   */
  artistSubject?: HistorySubject,
  /**
   * For a song, the name of its main album: the one it was played from most
   * over all time, or else, for a song in the library, the earliest release
   * that lists it. Left out for artists and albums, and for a song with no
   * known album.
   */
  albumName?: string,
  /**
   * That album, as a subject that History reads take. There whenever
   * `albumName` is.
   */
  albumSubject?: HistorySubject,
  /**
   * A picture: an artist's portrait or a cover standing in for one, an
   * album's cover, or the cover of one of a song's albums ("Pictures and
   * colours" in docs/internals/contract.md). Left out when the hub has none.
   */
  imageId?: `image_${string}`,
  /**
   * For an artist with an `imageId`, whether it is a portrait and not a
   * cover standing in for one. Left out for albums and songs, and when there
   * is no `imageId`.
   */
  portrait?: boolean,
  /**
   * The colour stored for `imageId`. Left out when none is stored or the
   * picture is close to grey.
   */
  dominantColor?: DominantColor,
};

/**
 * The result of `events.subscribe` and `events.unsubscribe`.
 */
export type Subscriptions = {
  /**
   * The player ID from the request, if supplied.
   */
  playerId?: `player_${string}`,
  /**
   * Topics held for the requested player, or local topics when the request omitted the player.
   */
  topics: Array<Open<Topic>>,
  /**
   * Current server and hub snapshot returned when subscribing to the local
   * `servers` topic, closing any gap between `server.hello` and subscription.
   */
  server?: ServersEvent,
};

/**
 * How an action failed.
 */
export type SyncActionError = {
  /**
   * Why.
   */
  code: SyncActionErrorCode,
  /**
   * What the server said. It names no path on a server, unless the
   * session holds `folders:manage`.
   */
  detail: string,
};

/**
 * Why an action failed or was skipped during a run.
 */
export type SyncActionErrorCode = "undecided" | "blocked" | "skip_retags" | "no_space" | "path_taken" | "changed_on_device" | "master_gone" | "master_unavailable" | "no_encoder" | "cover_unavailable" | "prepare_failed" | "read_failed" | "write_failed" | "digest_mismatch" | "stopped" | "cut_off" | "not_authorized" | "no_track" | "epoch_ended" | (string & {});

/**
 * What an action does.
 */
export type SyncActionKind = "add" | "replace" | "retag" | "remove" | "conflict" | "blocked";

/**
 * Why an action is there.
 */
export type SyncActionReason = "rule" | "tags" | "cover" | "audio" | "format" | "not_wanted" | "changed_on_device" | "master_gone" | "path_taken" | "no_master" | "no_format" | "master_unavailable" | (string & {});

/**
 * Where an action is.
 */
export type SyncActionState = "waiting" | "preparing" | "copying" | "verifying" | "done" | "in_doubt" | "failed" | "skipped";

/**
 * The result of `devices.actions`.
 */
export type SyncActions = {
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
  rows: Array<DeviceRow>,
};

/**
 * The params of `devices.actions`. Exactly one of `planRevision` and
 * `runId` is given.
 */
export type SyncActionsParams = {
  /**
   * The device.
   */
  deviceId: `device_${string}`,
  /**
   * The plan whose actions are read. One that is no longer the plan is
   * refused as `plan_stale`.
   */
  planRevision?: number,
  /**
   * The run whose actions are read. One whose rows a later run has
   * replaced is `not_found` with the reason `actions_expired`.
   */
  syncRunId?: `syncrun_${string}`,
  /**
   * Only actions of this kind.
   */
  kind?: SyncActionKind,
  /**
   * Only actions in this state.
   */
  state?: SyncActionState,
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
  syncRuleId?: `syncrule_${string}`,
  /**
   * What they are grouped by. Left out, each row is a track.
   */
  groupBy?: DeviceGroupBy,
  /**
   * The group whose rows are read. Left out, the outermost are.
   */
  parentKey?: string,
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
 * What the next sync would do.
 */
export type SyncPlan = {
  /**
   * Moves only when what the plan is worked out from does: the library,
   * the settings, the inventory.
   */
  planRevision: number,
  /**
   * Whether it is from an inventory taken now.
   */
  basis: DeviceBasis,
  /**
   * Its figures.
   */
  figures: DeviceFigures,
  /**
   * Its figures with replaces for tags or a picture alone left out.
   */
  figuresSkippingRetags: DeviceFigures,
  /**
   * What all rules want together before any space cut and after `exclude`
   * rules, each album and track counted once.
   */
  wanted: DeviceAmount,
  /**
   * Whether all of it fits.
   */
  fits: boolean,
  /**
   * What does not.
   */
  cut: DeviceAmount,
  /**
   * What it does.
   */
  counts: DeviceCounts,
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
  byRule: Array<DeviceByRule>,
};

/**
 * One rule, with what it comes to.
 */
export type SyncRule = {
  /**
   * What of it does not fit.
   */
  cut: DeviceAmount,
  /**
   * The rule. A new one's is made by the client.
   */
  syncRuleId: `syncrule_${string}`,
  /**
   * What it does.
   */
  role: DeviceRole,
  /**
   * What its query is over: albums or tracks.
   */
  list: Open<ListKind>,
  /**
   * What it names, in order: a query as catalog list calls take one.
   */
  query: Query<Open<SortKey>>,
  /**
   * What it is cut by.
   */
  unit: DeviceUnit,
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
export type SyncRuleSpec<L = ListKind, K = SortKey> = {
  /**
   * The rule. A new one's is made by the client.
   */
  syncRuleId: `syncrule_${string}`,
  /**
   * What it does.
   */
  role: DeviceRole,
  /**
   * What its query is over: albums or tracks.
   */
  list: L,
  /**
   * What it names, in order: a query as catalog list calls take one.
   */
  query: Query<K>,
  /**
   * What it is cut by.
   */
  unit: DeviceUnit,
  /**
   * How many rows of the query it takes, from the first.
   */
  limit?: number,
};

/**
 * A run of a device.
 */
export type SyncRun = {
  /**
   * The run.
   */
  syncRunId: `syncrun_${string}`,
  /**
   * Its job, which `jobs.cancel` stops.
   */
  jobId: `job_${string}`,
  /**
   * Whether it goes on.
   */
  state: SyncRunState,
  /**
   * Its steps, in order.
   */
  steps: Array<SyncStep>,
  /**
   * How it ended.
   */
  outcome?: DeviceOutcome,
  /**
   * Why it failed, was cut off, or did not start, where known.
   */
  error?: SyncRunError,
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
  working: Array<DeviceTrackRow>,
};

/**
 * Why a run failed, was cut off, or did not start, with optional detail.
 */
export type SyncRunError = {
  /**
   * Machine-readable reason.
   */
  code: SyncRunErrorCode,
  /**
   * Extra context, shown only to sessions holding `folders:manage`.
   */
  detail?: string,
};

/**
 * Why a run failed, was cut off, or did not start.
 */
export type SyncRunErrorCode = "cut_off" | "plan_stale" | "log_too_long" | "begin_again" | "does_not_fit" | "bad_rule" | "replay_gain_unread" | "never_read" | "forgotten" | "read_failed" | "device" | "not_authorized" | "write_failed" | "engine" | (string & {});

/**
 * Whether a run goes on.
 */
export type SyncRunState = "running" | "stopping" | "ended";

/**
 * A step of a run, and where it is.
 */
export type SyncStep = {
  /**
   * The step.
   */
  step: SyncStepName,
  /**
   * Where it is.
   */
  state: SyncStepState,
};

/**
 * One step of a run.
 */
export type SyncStepName = "read" | "plan" | "begin_again" | "copy" | "finish" | (string & {});

/**
 * Where a step of a run is.
 */
export type SyncStepState = "to_come" | "running" | "done";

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
 * The result of `ops.table`: one page of redacted rows.
 */
export type TablePage = {
  /**
   * Database queried.
   */
  db: OpsDb,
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
   * Whether `ops.table` permits reading rows from this table.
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
export type Target = { "type": "mp3",
  /**
   * Quality preset or constant bitrate.
   */
  mode: Mp3, } | { "type": "opus",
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
  vbr: Vbr, } | { "type": "flac",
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
 * A filter by local weekday and by local hour of the day, each in the play's
 * own zone.
 */
export type TimeOfWeek = {
  /**
   * The local weekdays to keep. Omit for every day. An empty list is refused
   * as `invalid`.
   */
  weekdays?: Array<Weekday>,
  /**
   * The first local hour to keep, `0` to `23`. Give it with `toHour`, or
   * omit both for every hour: one without the other, or an hour over `23`,
   * is refused as `invalid`. When it is greater than `toHour`, the hours
   * kept wrap past midnight.
   */
  fromHour?: number,
  /**
   * The last local hour to keep, `0` to `23`, itself included. Given with
   * `fromHour` or not at all.
   */
  toHour?: number,
};

/**
 * One stretch of time the listener spent in one zone.
 */
export type TimeZonePeriod = {
  /**
   * The zone, by its IANA name, such as `Europe/London`.
   */
  zoneName: string,
  /**
   * The first day, as `YYYY-MM-DD` in that zone. Left out for every day
   * before.
   */
  fromDate?: string,
  /**
   * The day after the last, as `YYYY-MM-DD` in that zone. Left out for
   * every day after.
   */
  untilDate?: string,
};

/**
 * The result of `history.timeZones`. Where periods overlap, the one that
 * began last holds.
 */
export type TimeZonePeriods = {
  /**
   * The periods.
   */
  periods: Array<TimeZonePeriod>,
  /**
   * Raised by every `history.setTimeZones` that writes, one that clears them
   * too, and 0 until the first: what that call's `expectedRevision` names.
   */
  revision: number,
};

/**
 * The result of `history.setTimeZones`.
 */
export type TimeZonesSet = {
  /**
   * Plays whose date or zone changed.
   */
  changed: number,
  /**
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * A named permission bundle used as a starting point when issuing a token.
 *
 * Separate from [`crate::ServerRole`] (whether a server is a hub or satellite).
 *
 * The set is open where a server writes it, so a client reads a role a
 * newer server adds. A role this side does not know grants nothing: a
 * server refuses it in params, and never keeps it.
 */
export type TokenRole = "owner" | "personal" | "satellite" | "guest" | "monitor";

/**
 * What a client can subscribe to.
 *
 * The set is open where a server writes it: a client passes over a topic a
 * newer server adds. A server refuses one it does not know in params.
 */
export type Topic = "servers" | "players" | "jobs" | "library" | "playback" | "progress" | "queue" | "devices" | "providers" | "discs";

/**
 * The params of `events.subscribe` and `events.unsubscribe`.
 */
export type TopicsParams = {
  /**
   * The selected player. Omitted for this server's own player.
   */
  playerId?: `player_${string}`,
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
  serverId: `server_${string}`,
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
  bitDepth?: number,
  /**
   * Samples a second.
   */
  sampleRateHz: number,
  /**
   * The bit rate, for a lossy format.
   */
  bitrateKbps?: number,
};

/**
 * The result of `tracks.get`: one track, its plays and its loves.
 */
export type TrackDetail = {
  /**
   * The track.
   */
  trackId: `track_${string}`,
  /**
   * Its recording.
   */
  recordingId: `recording_${string}`,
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
  lastPlayedAtMs?: number,
  /**
   * The loves in force.
   */
  loves: Array<TrackLove>,
};

/**
 * A track that search found: its row, and the cover of the record it is
 * on, which a Tracks row does not carry.
 */
export type TrackFound = {
  /**
   * Its record's cover, for `GET /v1/images/{imageId}/{size}`. Omitted when it
   * has none, or the track is on no record.
   */
  imageId?: `image_${string}`,
  /**
   * The track.
   */
  trackId: `track_${string}`,
  /**
   * The recording it is of.
   */
  recordingId: `recording_${string}`,
  /**
   * The release it is on. Omitted for a loose file.
   */
  releaseId?: `release_${string}`,
  /**
   * Its title.
   */
  title?: string,
  /**
   * Who it is by.
   */
  artistCredit?: Credit,
  /**
   * The title of its release.
   */
  albumTitle?: string,
  /**
   * Its disc number.
   */
  disc?: number,
  /**
   * Its track number.
   */
  track?: number,
  /**
   * The year of this edition. A grouped album's release filter uses the
   * first release year of the group, which can differ from this value.
   */
  year?: number,
  /**
   * How long it is.
   */
  durationMs?: number,
  /**
   * Counted plays of the recording, within the requested period when one is set.
   */
  playCount: number,
  /**
   * When its recording was last played. Omitted when no dated play
   * exists.
   */
  lastPlayedAtMs?: number,
  /**
   * When it came into the library.
   */
  addedAtMs?: number,
  /**
   * The copies of it that exist, and where.
   */
  copies: Array<TrackCopy>,
  /**
   * The listener's stars for its recording, 0 to 100, ten to the half
   * star. Omitted when it has none.
   */
  rating?: number,
  /**
   * Whether its recording is loved, here or at a service.
   */
  loved: boolean,
};

/**
 * The params of `tracks.get`.
 */
export type TrackGetParams = {
  /**
   * The track.
   */
  trackId: `track_${string}`,
};

/**
 * What `tracks.locate` searches for.
 */
export type TrackLocateTarget = { "type": "track",
  /**
   * The track ID.
   */
  trackId: `track_${string}`, } | { "type": "prefix",
  /**
   * Typed prefix text.
   */
  text: string,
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
  lovedAtMs: number,
};

/**
 * One row of the Tracks list: a track.
 */
export type TrackRow = {
  /**
   * The track.
   */
  trackId: `track_${string}`,
  /**
   * The recording it is of.
   */
  recordingId: `recording_${string}`,
  /**
   * The release it is on. Omitted for a loose file.
   */
  releaseId?: `release_${string}`,
  /**
   * Its title.
   */
  title?: string,
  /**
   * Who it is by.
   */
  artistCredit?: Credit,
  /**
   * The title of its release.
   */
  albumTitle?: string,
  /**
   * Its disc number.
   */
  disc?: number,
  /**
   * Its track number.
   */
  track?: number,
  /**
   * The year of this edition. A grouped album's release filter uses the
   * first release year of the group, which can differ from this value.
   */
  year?: number,
  /**
   * How long it is.
   */
  durationMs?: number,
  /**
   * Counted plays of the recording, within the requested period when one is set.
   */
  playCount: number,
  /**
   * When its recording was last played. Omitted when no dated play
   * exists.
   */
  lastPlayedAtMs?: number,
  /**
   * When it came into the library.
   */
  addedAtMs?: number,
  /**
   * The copies of it that exist, and where.
   */
  copies: Array<TrackCopy>,
  /**
   * The listener's stars for its recording, 0 to 100, ten to the half
   * star. Omitted when it has none.
   */
  rating?: number,
  /**
   * Whether its recording is loved, here or at a service.
   */
  loved: boolean,
};

/**
 * Tracks next to one another, by their places in
 * [`AlbumCredits::track_ids`] from 0. Both ends are included.
 */
export type TrackSpan = {
  /**
   * The first of them.
   */
  first: number,
  /**
   * The last of them.
   */
  last: number,
};

/**
 * What a track shows: one appearance's displayed fields.
 */
export type TrackSummary = {
  /**
   * The track.
   */
  trackId: `track_${string}`,
  /**
   * Its recording.
   */
  recordingId?: `recording_${string}`,
  /**
   * Its release. Left out for a loose file.
   */
  releaseId?: `release_${string}`,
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
  imageId?: `image_${string}`,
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
 * The params of `tracks.locate`.
 */
export type TracksLocateParams = {
  /**
   * A substring matching the list query.
   */
  text?: string,
  /**
   * Filter matching the list query.
   */
  filter?: Filter,
  /**
   * Sort order matching the list query.
   */
  sort?: SortKey,
  /**
   * Optional reference clock timestamp (Unix milliseconds) for relative-time
   * predicates so a `.locate` after paginated reads uses the same instant.
   */
  asOfAtMs?: number,
  /**
   * What to locate.
   */
  target: TrackLocateTarget,
};

/**
 * Why no copy of an appearance can be sent.
 */
export type TranscodeBlocked = "no_source" | "no_format" | "no_encoder" | (string & {});

/**
 * What came of one appearance of a batch.
 */
export type TranscodeItem = {
  /**
   * Appearance requested by the caller.
   */
  trackId: `track_${string}`, } & ({ "type": "encoded",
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
  sampledHash: string, } | { "type": "passed_through" } | { "type": "blocked",
  /**
   * Why.
   */
  reason: TranscodeBlocked, } | { "type": "failed",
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
  commandId: `command_${string}`,
  /**
   * One to 128 track IDs, in result order.
   */
  trackIds: Array<`track_${string}`>,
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
  commandId: `command_${string}`,
};

/**
 * The params of `transcode.run`: what the job does.
 */
export type TranscodeRunParams = { "type": "encode" } & TranscodeParams | { "type": "prune" } & TranscodePruneParams;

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
 * The params of a `curation.apply` that undoes.
 */
export type UndoParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * The answers to undo, all in one write or none.
   */
  decisionIds: Array<`decision_${string}`>,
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
 * How changes to a watched folder are noticed.
 */
export type WatchState = "watching" | "polling" | "offline" | (string & {});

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
   * `sources.setWatching`. It is on until turned off. Watching also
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
  pendingSinceAtMs?: number,
  /**
   * The last rescan or import the server started on its own.
   */
  lastAuto?: AutoRun,
};

/**
 * What a watched folder holds.
 */
export type WatchedKind = "music" | "images" | (string & {});

/**
 * The params of `sources.setWatching`.
 */
export type WatchingParams = {
  /**
   * The command's ID, made by the client.
   */
  commandId: `command_${string}`,
  /**
   * Watch the folders for changes, or stop.
   */
  on: boolean,
};

/**
 * The result of `sources.setWatching`: the receipt, and watching as the
 * status now says it.
 */
export type WatchingSet = {
  /**
   * Watching, as `server.status` now says it.
   */
  watch: WatchStatus,
  /**
   * The command's ID, as it was sent.
   */
  commandId: `command_${string}`,
  /**
   * How far the command has got.
   */
  status: ReceiptStatus,
  /**
   * The library revision the command was committed at. It is left out
   * for a command that changes no library.
   */
  libraryRevision?: number,
  /**
   * The catalog revision the command's change is projected at, for a
   * command that changes what the catalog shows.
   */
  catalogRevision?: number,
  /**
   * Whether the catalog shows the change yet, for a command that changes
   * what it shows: `false` when the decision is kept but its projection
   * is still to come.
   */
  projected?: boolean,
};

/**
 * Day of the week in a play's local calendar, for filtering History reads.
 */
export type Weekday = "sunday" | "monday" | "tuesday" | "wednesday" | "thursday" | "friday" | "saturday";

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
  fromYear: number,
  /**
   * This year.
   */
  toYear: number,
};

/**
 * What this version reads of each tagged union a server writes as an
 * `OpenValue`: each `type` it knows, with what it knows of each required
 * member that is itself a tagged union, or a closed list of words. What
 * `known` checks a value against.
 */
export const OPEN_TAGS = {
  ArtworkTarget: { "album_cover": {}, "artist_portrait": {}, "artist_header": {} },
  DeviceFormat: { "lossless": { hiRes: ["as_is", "cd"] }, "encode": { target: { "mp3": { mode: { "v0": {}, "v2": {}, "cbr": {} } }, "opus": { vbr: ["variable", "constrained", "hard_cbr"] } } } },
  JobTarget: { "server": {}, "source": {}, "service_account": {}, "import_run": {} },
  Target: { "mp3": { mode: { "v0": {}, "v2": {}, "cbr": {} } }, "opus": { vbr: ["variable", "constrained", "hard_cbr"] }, "flac": {} },
} as const satisfies {
  readonly ArtworkTarget: { readonly [K in ArtworkTarget["type"]]: object };
  readonly DeviceFormat: { readonly [K in DeviceFormat["type"]]: object };
  readonly JobTarget: { readonly [K in JobTarget["type"]]: object };
  readonly Target: { readonly [K in Target["type"]]: object };
};

// The helpers a client runs, on the wire above. They are not the wire.

const listsByVersion: Record<number, ListSupport[]> = {"25":[{"kind":"artists","sorts":["name","plays"],"predicates":["plays","played_during","all"]},{"kind":"albums","sorts":["artist","title","year","added","discography","plays"],"predicates":["by_artist","with_artist","rated_at_least","added_within","played_within","plays","played_during","released","of_kind","artists","albums","match","all"]},{"kind":"tracks","sorts":["title","album","plays"],"predicates":["by_artist","no_record","rated_at_least","added_within","played_within","plays","played_during","released","of_kind","artists","albums","tracks","all"]}],"26":[{"kind":"artists","sorts":["name","plays"],"predicates":["plays","played_during","all"]},{"kind":"albums","sorts":["artist","title","year","added","discography","plays"],"predicates":["by_artist","with_artist","rated_at_least","added_within","played_within","plays","played_during","released","of_kind","artists","albums","match","all"]},{"kind":"tracks","sorts":["title","album","plays"],"predicates":["by_artist","no_record","rated_at_least","added_within","played_within","plays","played_during","released","of_kind","artists","albums","tracks","all"]}],"27":[{"kind":"artists","sorts":["name","plays"],"predicates":["plays","played_during","all"]},{"kind":"albums","sorts":["artist","title","year","added","discography","plays"],"predicates":["by_artist","with_artist","rated_at_least","added_within","played_within","plays","played_during","released","of_kind","artists","albums","match","all"]},{"kind":"tracks","sorts":["title","album","plays"],"predicates":["by_artist","no_record","rated_at_least","added_within","played_within","plays","played_during","released","of_kind","artists","albums","tracks","all"]}],"28":[{"kind":"artists","sorts":["name","plays"],"predicates":["plays","played_during","all"]},{"kind":"albums","sorts":["artist","title","year","added","discography","plays"],"predicates":["by_artist","with_artist","rated_at_least","added_within","played_within","plays","played_during","released","of_kind","artists","albums","match","all"]},{"kind":"tracks","sorts":["title","album","plays"],"predicates":["by_artist","no_record","rated_at_least","added_within","played_within","plays","played_during","released","of_kind","artists","albums","tracks","all"]}]};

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
 * remote player via `params.playerId` gate on `canFeature(descriptor, "players")`.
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
  const supports = (version: number, minVersion: number, permissions: readonly string[]) =>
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

/**
 * Whether a server-sent `EventFrame["params"]` is on a topic this client knows,
 * narrowing it to `Event`. Checks the topic at the validated frame boundary
 * rather than validating every payload field at runtime.
 */
export function knownEvent(params: EventFrame["params"]): params is Event {
  return (
    typeof params === "object" &&
    params !== null &&
    typeof params.topic === "string" &&
    (TOPICS as readonly string[]).includes(params.topic)
  );
}

/** What this version reads of a tagged union, as `OPEN_TAGS` writes it. */
type TagTree = { readonly [tag: string]: { readonly [member: string]: TagTree | readonly string[] } };

/**
 * Whether `value`, a tagged union a server writes as an `OpenValue`, is one
 * this client reads, by its entry in `OPEN_TAGS`, narrowing it:
 * `known(settings.format, OPEN_TAGS.DeviceFormat)`. Its `type` is one this
 * version knows, and so is that of each required member that is itself a
 * tagged union, however deep, as is each required member that is a closed
 * list of words. Other members are not checked.
 */
export function known<T extends { readonly type: string }>(
  value: OpenValue<T>,
  tags: { readonly [K in T["type"]]: object },
): value is T {
  return readable(value, tags as TagTree);
}

function readable(value: unknown, tags: TagTree): boolean {
  if (typeof value !== "object" || value === null) return false;
  const tag = (value as { readonly type?: unknown }).type;
  const members = typeof tag === "string" && Object.hasOwn(tags, tag) ? tags[tag] : undefined;
  if (members === undefined) return false;
  return Object.entries(members).every(([member, inner]) => {
    const held = (value as { readonly [member: string]: unknown })[member];
    return Array.isArray(inner)
      ? typeof held === "string" && inner.includes(held)
      : readable(held, inner as TagTree);
  });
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
  if (next.contractVersion <= CONTRACT_VERSION &&
      (next.role !== descriptor.role || next.hubContractVersion !== descriptor.hubContractVersion)) {
    const version = next.role === "satellite"
      ? Math.min(next.contractVersion, next.hubContractVersion ?? MIN_CONTRACT_VERSION)
      : next.contractVersion;
    next.lists = (listsByVersion[version] ?? next.lists).map(list => ({
      kind: list.kind, sorts: [...list.sorts], predicates: [...list.predicates],
    }));
  }
  return next;
}
