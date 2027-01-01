# Transcoding

The hub produces audio derivatives for linked clients, and tagged copies for the devices the library is synced to. `ritornel-transcode` owns the encoders, tagging and disk cache, the engine supplies copy selection via `ritornel_engine::transcode_master`, and the server queues jobs and serves completed encodes. The [playback guide](playback.md#audio-pipeline) describes the shared PCM decoder, and the [server guide](server.md#transcode-cache) covers worker scheduling, pin lifetimes and crash recovery.

## Profiles and capabilities

A named profile selects MP3, Opus or FLAC. The built-in profiles are `mp3-v0`, `mp3-v2`, `opus-160`, `opus-192`, `passthrough-flac` and `flac-cd`, which brings a master above 16 bits or 44.1 kHz down to both. At startup the server reads version banners through a pipe when it probes `lame`, `opusenc` and `flac` on its search path, which on macOS also includes the standard Homebrew prefixes (see "macOS" in [`docs/internals/platforms.md`](platforms.md#macos)). `server.status` and `server.settings` expose the available programs and their versions and formats under `transcode.encoders`. A master sent as it is needs no external encoder.

Each server reports its local cache budget. The budget limits occupied bytes and reserves no disk space. The server reads these settings at startup. A flag takes precedence over the environment, then `config.toml`, then the default.

| Config key | Server flag | Environment variable | Default |
|---|---|---|---|
| `transcode_workers` | `--transcode-workers` | `RITORNEL_TRANSCODE_WORKERS` | Available cores minus one, minimum one |
| `transcode_cache_budget` | `--transcode-cache-budget` | `RITORNEL_TRANSCODE_CACHE_BUDGET` | 10 GiB |
| `transcode_profiles` | `--transcode-profiles` | `RITORNEL_TRANSCODE_PROFILES` | Built-in profiles |

For example, this hub allows two workers and adds a profile named `travel`.

```toml
transcode_workers = 2
transcode_cache_budget = "4 GiB"

[transcode_profiles.travel.target]
codec = "opus"
bitrate_kbps = 128
complexity = 8
vbr = "constrained"

[transcode_profiles.travel.dsp]
replay_gain = "album"
max_rate_hz = 48000
```

An explicit worker count can range from 1 to 1024. The profile flag and environment variable accept a JSON object with the same structure as the `transcode_profiles` table. The winning table adds to the built-ins and can override a built-in by name. Names accept 1–64 ASCII letters, digits, hyphens or underscores. The server validates each effective profile before listening.

MP3 accepts `mode = "v0"`, `mode = "v2"` or a CBR setting such as `mode = { cbr = 192 }` in kbps. Opus accepts 6–256 kbps, complexity 0–10, and `variable`, `constrained` or `hard_cbr` VBR mode. DSP defaults to unchanged gain and no ceilings. `max_rate_hz` caps the sample rate of any target. `max_bits` (16 or 24) caps the bit depth of FLAC alone. A FLAC encode holds at most 24 bits, so a master of 32 bits or in floating point that is not FLAC already is blocked by a profile with no ceiling rather than cut short, and encoded by one with `max_bits`. A FLAC profile bakes in no gain: a player applies what it reads in the tags.

## Encoding and inspection

`ritornelctl transcode encoders` lists the detected programs. `ritornelctl transcode stats` reports the effective profiles, worker count, used bytes, budget and entry count. With `--json`, settings include the source of each value.

```text
ritornelctl transcode run --profile mp3-v2 <track-id>
ritornelctl transcode run --profile opus-160 <track-id> <track-id>
ritornelctl transcode prune
```

A full session on the hub submits one to 128 track IDs to `transcode.run` (`encode`), which warms the encode cache. The durable job records the resolved profile and chooses a local, present copy of each track without opening it. `jobs.get` then says what came of each, in request order:

| Outcome | Meaning |
|---|---|
| `encoded` | An encode is in the cache, with its key, exact byte length, full BLAKE3 digest and sampled digest over the first and last MiB. |
| `passed_through` | The master is sent as it is, so there is nothing to encode: a FLAC within the profile's ceilings, or a lossy copy in a format the tag writer knows (MP3, or Opus in Ogg). |
| `blocked` | No copy can be sent: `no_source` (none is on this server), `no_format` (every copy is lossy, in another format, or deeper than a FLAC encode holds) or `no_encoder` (the program is not installed). |
| `failed` | Encoding it failed, with the reason. Sessions without `folders:manage` are told only that it did, since a reason can name a path. |

Encoder stderr stays beside the staged audio in the cache attempt directory.

One track that is blocked or fails does not fail the batch: the job succeeds and counts it. The CLI waits for the terminal job, prints each outcome and returns a failing exit status if any track was blocked or failed. Interrupting the CLI leaves the durable job on the hub. A client can cancel it with `jobs.cancel`. `transcode.run` (`prune`) removes unpinned encodes. The server leaves the masters in place.

## Prepared transfers

A device is sent a tagged copy, which `TranscodePool::prepare` makes for one transfer. A `PreparedTransfer` has the exact length, the BLAKE3 digest and the sampled digest of its bytes (converted to `ritornel_device::Expected` by the server), and as many readers as are asked for. Nothing outside the cache is given a path.

- **Its file** is a scratch file under `cache/tmp/`, owned by the transfer and held by each reader. It goes with the last of them, and a start clears what a stopped run left.
- **Made again:** a copy whose file has gone is made again when a reader is asked for, once however many ask, and read only if its digest is the one promised. Otherwise the reader is refused as `TransferError::Changed`.
- **How many:** four stand at once, a copy a reader still holds among them, and one that was lost while a reader had it open. Another waits until one has gone.
- **Its encode** is held in the cache until that transfer ends, and no longer.

## Tags and artwork

`Packaging` writes tags onto a separate copy of the audio and never touches the master or the encode. MP3 takes ID3v2.3, with an ID3v1 trailer where asked, and never APEv2. FLAC and Opus take Vorbis comments. All carry the title, artist, album, album artist, year, disc and track numbers, the ReplayGain track and album gain and peak, and `RITORNEL_ID`. For out-of-band MTP players (`minimal_id3`), MP3 transfers strip text frames, ReplayGain, `APIC`, and ID3v1, writing only `TXXX:RITORNEL_ID` while `encode_cover_jpeg` produces the baseline JPEG cover bytes passed separately to the device session. A cover is embedded as a baseline JPEG, never progressive, no longer on its longest side than the size asked for (`COVER_SIZES` offers 300 and 500 pixels), or left out. It is read from a JPEG, PNG, GIF, WebP or BMP of up to 8,192 pixels a side and a 64 MiB decoded buffer (decoders with a separate working buffer can briefly hold roughly twice that), and one that cannot be decoded is logged and left out, so its track is sent without a cover.

- **The same bytes every time.** ID3v2 text frames are written in a deterministic order (sorted by frame ID and description before ID3v2.3 maps `TDRC` to `TYER`, since ReplayGain and Ritornel's ID are several `TXXX` frames), followed by `APIC` last with a Latin-1 empty description so hardware players read every text field before the cover payload and locate the JPEG cleanly.
- **`RITORNEL_ID`** names the library, the source item and the appearance, under a version of its own. It is a hint for recovering a file that has nothing else with it. No plan, check or readback uses it.
- **`projection_key`** is what a file on a device is told by: the master's audio hash, the format by value, the tags, the picture's hash and size, and `TAGGING_VERSION`. It leaves out the encoder's build and `RITORNEL_ID`, so neither a newer encoder nor a regrouped record is a reason to send a file again. It is four digests side by side, so two keys say what changed (`ProjectionKey::changed_since`).

## ReplayGain

The scan keeps each file's ReplayGain in `source_item_facts`, using `ritornel_audio::gain` to read the stored tags before the engine inserts the row. For Opus, a missing ReplayGain value falls back to the corresponding R128 gain in Vorbis comments (signed Q7.8 dB plus 5 dB). OpusHead output gain is applied by the decoder. For ReplayGain, a block of tags before the audio wins over one after it, and a gain and its peak come from one block. Every key and every tag can then be worked out from `library.db` with no master opened.

A missing `source_item_facts` row or `gain_read = 0` means the revision’s ReplayGain is unread. With `gain_read = 1`, `NULL` in all four gain and peak columns means the file was read and had no applicable gain tags. The write that makes a revision a file's current one reads its gain. The resolver restores the gain of a file whose facts are missing, from another extractor or unread when it reads the library: at the first look after a start, or in a scan that changes no file. A scan that does change files reads only those again when the library is already in memory. A sync plan that writes gain into its files waits while the file chosen for a song it wants is unread, whether or not that song is on the device already (`Error::ReplayGainUnread`).

ReplayGain is applied once. A profile that bakes gain into the audio writes no gain tags, which `prepare` sees to, and one that does not writes the tags and leaves the audio. A profile that bakes gain is refused for a master whose gain has not been read.

## Downloads

Encoding and pruning require a full session on the hub. Once the caller supplies a published key, a linked client can download it with its link-session bearer token. A completed job retains the key but releases its pin, so eviction or pruning can cause a subsequent download to return 404. `GET /v1/cache/derivative/{key}` streams the bare encode. The hub pins the entry for the lifetime of the response. It serves the file directly with its exact `Content-Length`. A client can use `HEAD` to inspect headers or request one byte range to resume a transfer. The strong `ETag` is the full file digest. A matching `If-Range` resumes the selected bytes and a stale validator returns the entire current file. See the [contract](contract.md#transport-routes-and-authentication) for response codes.

## Decisions

- **Encodes are kept and tagged copies are not.** An encode is slow to make and a tagged copy is quick, so the budget is spent on encodes alone. A retag or a new cover costs a copy and no encode.
- **Lossy audio is never encoded again.** A copy that cannot be sent as it is blocks its track, with the reason, rather than lose more.
- **Dither is seeded from the master's audio hash.** A master brought down to 16 bits is the same file every time it is made, so a copy made again has the digest that was promised.
- **The tag writer knows a codec by its container.** FLAC or Opus in another container is decoded where it is lossless and blocked where it is not, rather than handed to a writer that would not find the stream.
- **ReplayGain is read from the stored payload, not the file.** A revision already holds every tag verbatim, so what was read of it is fixed with it, and reading a library's worth of gain touches no disk but the database's.
- **Serve published files by digest.** The hub decodes the key into 32 bytes and looks it up in its index. Only a completed entry has a downloadable size and hashes. An evicted file yields a cache miss, which lets clients distinguish a missing encode from an incomplete transfer.
