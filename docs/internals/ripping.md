# Ripping CDs

The hub reads audio CDs in its own drives, writes FLAC or WAV files and imports the published album into the library. `ritornel-cdrom` handles native drive access. `ritornel-rip` extracts and verifies audio, resolves metadata and writes files. With the `discs` feature, `apps/server` manages jobs and recoverable rips. The [contract](contract.md#cd-drives) describes the calls and limits, the [desktop guide](desktop.md#cd-drives) covers the drive page and the [server guide](server.md#settings) covers defaults.

## Drives

`ritornel-cdrom` exposes safe functions and has no workspace dependencies. Each `Found` describes a drive, its current medium if present, and optional `serial` and `stable_id` fields. The server keys a profile by stable ID when available, otherwise by normalized vendor, product and serial. A drive identifier can be reassigned, so a profile match alone cannot establish which disc is in the drive.

| System | Drive access |
|---|---|
| macOS | `ioreg` lists drives and `diskutil eject` ejects media, with deadlines of 10 and 30 seconds respectively. Raw-device CD ioctls expose the TOC, audio and subchannel data. The kernel interface cannot address negative LBAs and returns no MMC mode page. |
| Linux | Discovery reads `/sys/class/block/sr*`. `SG_IO` sends MMC commands to `/dev/sr*`. A `GOOD` response with `DRIVER_SENSE` can carry benign sense data. |
| Windows | `IOCTL_SCSI_PASS_THROUGH_DIRECT` sends MMC commands. Discovery reuses the last successful inquiry for a busy drive letter so it avoids probing an active drive. It excludes mounted ISO devices. |

On Linux and Windows, `mmc.rs` reads `MODE SENSE (10)` page `0x2A` into `DriveCaps`. It reports C2 pointers, Accurate Stream, audio playback, buffer size and maximum read speed where available. The ability to request lead-in sectors still needs a read probe. `Disc::cd_text` reads TOC format `0x05`. `media_catalog_number` and `track_isrc` read the MCN and track ISRC through MMC subchannel commands or the corresponding macOS ioctls. See [Optical drives](platforms.md#optical-drives) for platform differences.

`ritornel-rip` uses the `Drive` trait for physical and simulated drives. In `real.rs`, reading and ejecting try to claim the same per-drive file lock. Contention returns `Fault::InUse`. A missing lock directory does not prevent a read. Where a drive supplies both C2 error pointers and raw subchannel bytes, `Block::find_order` compares the number of valid Q checksums under each byte order. The reader can request the two streams separately.

### Calibration

`calibrate.rs` measures cache eviction by timing rereads after reads at increasing distances. An inconclusive measurement falls back to 1,800 sectors. The Accurate Stream check compares overlapping non-silent audio at shifted addresses. Silence alone cannot establish alignment. During extraction, two reads with clear C2 pointers but different PCM cause a switch to the stricter agreement threshold used without C2.

Offset calibration uses AccurateRip probes at sector 450 to find candidate shifts within ±2,939 stereo samples, then checks whole tracks. `corroborate_calibration` requires unambiguous agreement across at least two distinct disc IDs. The server records a single-disc measurement separately from a corroborated one. An explicit offset override takes precedence over a measured offset, then the AccurateRip drive table, then zero.

## Reading a disc

`extract::rip` reads into an unnamed PCM spool. When `TMPDIR` is unset, `spool.rs` tries `/var/tmp` first to avoid a memory-backed temporary directory. A CD sector holds 588 stereo samples of four bytes each. The extractor tracks evidence by physical sector and applies the read offset when mapping sectors to the sample intervals of each track. A sector can contribute to two tracks.

### Read modes and edges

| `RipMode` | Evidence |
|---|---|
| `Secure` | Check the first pass against AccurateRip and CTDB, including shifted AccurateRip pressings. Reread uncovered audio after evicting the drive cache. Settle remaining suspects by voting and try parity repair for a full disc. |
| `TestAndCopy` | Read the selected audio twice even when a database matches. Record the first pass Test CRC and raw second pass Copy CRC before recovery. Only complete, independent passes with matching CRCs count as verified. Failed cache eviction or an unreadable second pass leaves the comparison inconclusive. |
| `Burst` | Make one pass and check database matches. Skip secure rereads, voting and repair. Unverified audio remains marked `burst_unverified`. |

Offset correction can require audio before LBA zero or beyond the audio program. `Disc::read_signed` allows negative addresses on Linux and Windows. The extractor requests lead-in sectors individually and walks forward from inside the program through each intervening lead-out sector. Both paths request audio alone. It records successful overreads by direction. Unreachable edge samples remain silent in the spool and count only where they overlap the requested audio. With `strict_edges`, an unreachable edge makes the affected track uncertain.

### Confidence and repair

**Proof covers sample intervals.** At zero shift, AccurateRip excludes the first 2,939 and last 2,940 stereo samples. CTDB excludes ten sectors at either end and the remainder after whole ten-sector rows. `Vouched.strong_samples` contains only intervals covered by AccurateRip v2 or CTDB. An AccurateRip v1 match can support a clean read, but cannot clear unresolved errors, disagreement or suspicion. Changing PCM invalidates overlapping proofs. A read count alone never establishes local agreement.

**Voting is bounded.** In `settle.rs`, `SectorAccumulator` keeps exact counts for every distinct four-byte sample value, separating C2-flagged readings from unflagged ones. The active window holds at most 16 suspect sectors (`MAX_ACTIVE_SUSPECT_SECTORS`). With `MAX_REREADS = 60`, the voting state stays below 10 MiB even if every reading differs. The default reread budget is 40. A winning unflagged value needs at least twice the runner-up's count and normally three votes with C2 or five without. A value supported only by flagged reads remains doubtful. The report distinguishes agreement with a clean whole-sector read from a sector assembled by voting.

**Repair needs independent checks.** For a full secure or Test and Copy rip, CTDB parity requires an entry with confidence of at least two. Reed–Solomon repair cannot alter vouched samples. It protects independently settled clean sectors unless the track disagrees with that same entry while other tracks corroborate it. If the repaired disc CRC differs from the entry, the extractor reverses the changes.

**Hidden audio has its own verdict.** Hidden Track One Audio (HTOA) occupies the pregap before track 1. When it contains audio or unresolved evidence, `Rip.htoa` holds an independent `HiddenTrack` report with CRCs, rereads, repairs, doubtful ranges and missing edges. `Rip::sure` requires every selected track and any HTOA report to be sure. An unproven track that disagrees with an otherwise matching pressing can still prevent automatic publication.

### Subchannel and retry

`subcode.rs` checks each Q frame's checksum and rejects positions more than four sectors from the read address. A pregap or later index needs a second supporting frame within 15 sectors. MCN and ISRC observations need repetition. Majority votes for pre-emphasis (`PRE`), digital copy permission (`DCP`) and four-channel audio (`4CH`) retain their provenance alongside the TOC flags.

`Rip::export_checkpoint` serializes a versioned `Checkpoint` with the TOC, options, extraction evidence, spool length and BLAKE3 digest. `Rip::from_checkpoint` validates the version, layout, selected tracks, evidence ranges and spool before reuse. The server also verifies the files of the committed generation.

After a disconnect the reader releases the drive and waits for a matching disc. A reconnect checks the TOC and compares up to three distributed, clean, non-silent sectors against the spool. When anchors exist, at least one must be readable and every readable anchor must agree. `extract::again` applies the same pressing check outside the regions it will retry. It clears stale evidence for those regions and rereads uncertain tracks and HTOA independently.

## Metadata and lookups

`discs.list` requests local discovery, throttled to once every two seconds. The hub can identify a newly found audio disc in the background only when server lookups and `auto_lookup` are both enabled. `discs.lookup` explicitly requests identification, refresh, fuzzy matching or a release by provider ID. Disabling automatic lookup still allows explicit lookup under the server policy.

`LookupPolicy` gates MusicBrainz, Discogs, AccurateRip, CTDB including parity, cover art and drive-offset downloads. Disabled server lookups or an offline rip or verification request suppress network access for that operation. Local cache reads remain available. `lookup.rs` distinguishes a disabled service, a failed request and a successful lookup with no match.

- **Drive offsets.** The hub caches AccurateRip's `DriveOffsets.bin` in `discs/cache/drive-offsets.bin`. It validates the records and checks byte length, entry count and BLAKE3 against `drive-offsets.json` before reuse. An incomplete or mismatched pair is a cache miss.
- **Disc and release metadata.** `cdtext.rs` parses primary-language CD-Text packs, checks their CRCs and reports unsupported character sets. `ritornel-source` defines `ReleaseDetailsSource`, implemented by `ritornel-musicbrainz` and `ritornel-discogs`. MusicBrainz uses `RIP_RELEASE_INCLUDES` for release details including labels, disc IDs, ISRCs and genres, keeping `DISC_INCLUDES` unchanged for disc lookups. The listener can choose an edition or supply manual metadata. For a new rip with no pinned choice, the worker ranks editions again if extraction reveals a barcode.
- **Edition identity.** `edition_cover` (`apps/server/src/discs/worker.rs`) asks the hub's shared Cover Art Archive client for the selected MusicBrainz release's front cover without a release-group fallback, so turning off or pausing `coverartarchive` also stops rip covers. `album::musicbrainz_submit_url` uses Session 1. For an Enhanced CD it excludes the later data session and computes the lead-out as the first data track's start minus 11,400 sectors, matching the disc ID calculation.

## Writing an album

### Audio analysis and encoding

The audio analyzers run in pure Rust before encoding. `hdcd.rs` detects HDCD control packets in untouched 16-bit PCM and reports peak extension, transient filtering and gain without decoding HDCD. After extraction verification, optional `deemphasis.rs` filtering applies the IEC 60908 50/15 µs response to pre-emphasized audio with independent channel state and triangular (TPDF) dither before rounding to 16 bits. The output CUE omits `PRE` for filtered audio.

`replaygain.rs` analyzes the output PCM using BS.1770-4 weighting and EBU R128 gating. It combines block energies for album loudness, computes ReplayGain 2.0 against −18 LUFS and uses 4× interpolation for true peak. Gain tags leave the samples unchanged.

`write.rs` encodes FLAC with `flac-codec` at the chosen compression level and padding size (8,192 bytes by default), or writes PCM WAV. FLAC comments preserve individual credits in repeated `ARTISTS` and `ALBUMARTISTS` fields alongside display credits. Only MusicBrainz metadata supplies `MUSICBRAINZ_*` tags. `validate_cover` recognizes JPEG and PNG by magic bytes and rejects a conflicting MIME type. A valid cover larger than 16,000,000 bytes stays beside the album and is omitted from the FLAC picture block.

The writer computes CRC-32 and MD5 over the PCM sent to the encoder. It checks FLAC's `STREAMINFO` MD5 directly, then decodes the file independently with Symphonia and compares both digests. WAV uses a separate PCM reader for the same digest comparison.

### Layout and logs

`cue.rs` maps pregaps to files according to `GapMode`. `Append` puts each inter-track gap at the end of the preceding file and writes hidden audio separately. `Prepend` puts the gap at the beginning of its own track. `LeaveOut` omits gap audio and records its duration with `PREGAP`. `SingleFile` uses one image with disc-relative indexes. The external CUE records data-track spans as `REM RITORNEL_DATA_TRACK`. A single-file FLAC also embeds a CD-DA `CUESHEET` block under RFC 9639 §8.7.

`log.rs` writes a format 2 forensic `.log` with drive settings, lookup outcomes, extraction evidence, output digests and a verdict. The six-column TOC lists track number, start, length, numeric start sector, inclusive end sector and type. Each list of `MM:SS:FF` ranges shows at most 32 entries and indicates omissions. `verify_log` normalizes CRLF to LF and checks one final BLAKE3 footer over the canonical body including its final newline. It distinguishes a missing checksum from an invalid one.

### Directory verification

`verify::verify_directory` in `verify.rs` reads an existing album directory without changing it. It checks logs, decodes files, recomputes digests and audio measurements, and reconstructs the timeline from sidecars and exact lengths. With reference entries it recomputes AccurateRip and CTDB checks. The report distinguishes an incomplete layout, unavailable references, a mismatch and a decoding or reconstruction failure.

## The server's part

`apps/server/src/discs/` runs lookup, extraction, publication, calibration and verification on dedicated workers. Clients follow the job ID or request `jobs.cancel`. The drive snapshot, job outcome and persistent `WorkspaceState` answer different questions. The live `DiscDriveState` progresses from `Empty` through optional `Identifying` to `Ready`. During work it can show `Calibrating`, `Ripping` or `Adding`. A successful extraction job can leave a held rip, and a successful file rename can leave an album outside the library.

| Workspace state | Meaning |
|---|---|
| `Reading` | A new extraction or retry is in progress. |
| `Held` | A committed generation is available for retry, explicit publication or discard. |
| `Publishing` | The manifest records the exact destination, stage and expected artifacts before the rename. |
| `SavedUnimported` | The files are published. Library confirmation is outstanding. |
| `Completed` | The scan and catalog projection confirm the audio files and a release ID. |
| `Discarded` | The caller gave up unpublished work. |
| `Interrupted` | Reading ended without a committed generation to restore. |
| `Failed` | The attempt failed. A workspace with a committed generation retains it. |

**Generations.** `discs_store/` keeps [local state](server.md#data-directory) under `<data-dir>/discs/` in `profiles/`, `work/`, `results/`, `quarantine/` and `cache/`. Each `work/<rip-id>/manifest.json` records a `FrozenPlan` and the active generation. A numbered directory under `generations/` holds `spool.pcm`, `evidence.bin`, `report.json` and optional `cover.bin`. A retry works on a copy. Only after the new files verify does the manifest switch generations. An interrupted retry can therefore return to the previous held audio.

**Publication.** Automatic publication requires a complete, sure rip. Test and Copy also requires conclusive matching passes for every track and any HTOA. Otherwise the listener can retry with `discs.rip`, publish with `discs.keep` or abandon unpublished work with `discs.discard`. The writer stages files in `.ritornel-stage-<rip-id>/` with an ownership marker, `.ritornel-stage.json`. The worker journals the target and rechecks cancellation immediately before publication. A cancellation at this point restores `Held`. Otherwise `publish_staged_dir` removes the marker and requests an [exclusive no-replace rename](platforms.md#optical-drives). On a name collision it journals a new numbered destination before trying again.

**Recovery.** At startup a matching destination with the expected lengths and hashes moves `Publishing` to `SavedUnimported`. A definite mismatch restores `Held` when a generation survives. An I/O error defers the decision because the destination volume may be offline. Cleanup checks stage ownership. Damaged or foreign work goes to quarantine.

**Import.** The worker requests a scan, waits for it and catches up the catalog. Every expected audio file must resolve at its exact source-relative path to a track with a release ID. Only then does the worker mark the rip `Completed` and show `Added`. If confirmation fails, `discs.keep` with `expectedState` set to `saved_unimported` retries import without writing the album again.

### Command line and simulation

| `ritornelctl discs` commands | Use |
|---|---|
| `list`, `info`, `log` | List drives and recoverable rips, inspect tracks and editions, or read and check the log. |
| `lookup`, `rip`, `stop`, `keep`, `discard`, `eject` | Resolve metadata, extract or retry audio, request job cancellation, publish or retry import, abandon work, or eject the disc. |
| `calibrate`, `profile`, `settings`, `verify` | Measure a drive, inspect or change overrides and defaults, or verify saved files. |

In a server built with `test-hooks`, `RITORNEL_TEST_DISC` and `RITORNEL_TEST_DISC_TOC` supply an image and TOC for a simulated drive. `RITORNEL_TEST_DISC_DAMAGE` selects simulated damage.

## Decisions

- **Separate extraction evidence from output integrity.** Database checks describe the original disc samples. Decoding the written files checks the actual output, including any requested de-emphasis.
- **Keep the last committed generation until its replacement verifies.** Cancellation or a drive loss during a retry must leave the previous evidence usable.
- **Record publication before import.** A crash between the rename and the scan must allow recovery without creating another album.

## Known limits

- Simulated drives exercise extraction and recovery. They leave physical drive behavior and native Windows and Linux runtime behavior unverified.
- macOS returns `Failed::Unsupported` for negative-LBA lead-in reads. Strict edge handling can leave the affected track uncertain.
- A mixed-mode disc with leading data cannot produce a single-file FLAC image because the embedded CD-DA `CUESHEET` requires consecutive audio tracks starting at 1.
- A partial rip cannot produce a single-file image. Prepending gaps requires the immediately preceding audio track to have been read.
- CTDB serves lookup and parity data over HTTP. The client restricts parity URLs to the service's domain, but the transport does not authenticate the response.
