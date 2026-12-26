# Ripping CDs

A server rips audio CDs in the drives of its own machine into FLAC files and adds them to the library. `ritornel-cdrom` reads the drives, `ritornel-rip` decides what every sector holds and writes the album, and the server's `discs` module (behind its `discs` feature) offers both as the `discs.*` calls. The [desktop guide](desktop.md#devices) covers the drive's page, and the [corrections guide](corrections.md) covers what the library does with the log and CUE sheet of an album.

## Drives

`ritornel-cdrom` holds every line of `unsafe` code that reading a CD takes, behind safe functions, and depends on no other crate of the workspace. It hands over bytes as the drive gave them.

| | macOS | Linux | Windows |
|---|---|---|---|
| Listing | `ioreg` | `/sys/class/block/sr*` | Drive letters of the CD kind |
| Reading | `DKIOCCDREAD` and `DKIOCCDREADTOC` on the disc's raw device | `SG_IO` on `/dev/sr*` | `IOCTL_SCSI_PASS_THROUGH_DIRECT` on `\\.\D:` |
| Speed | `DKIOCCDSETSPEED` | `CDROM_SELECT_SPEED` | `SET CD SPEED` |
| Eject | `diskutil eject` | `CDROMEJECT` | `IOCTL_STORAGE_EJECT_MEDIA` |
| Who may read | The person at the machine | The person at the machine, or the drive's group (`cdrom` or `optical`) | The person signed in at the machine |

The virtual drive that Windows shows a mounted ISO in is left out, since it can hold no audio.

Linux and Windows pass the drive the commands of the MMC standard, which `mmc.rs` builds for both, along with the reading of a drive's complaints.

A sector is read with the drive's C2 error pointers and the raw subchannel beside its audio, where the drive offers them. Drives disagree on which of the two comes first, so `Block::find_order` tells them apart by the subchannel's own checksum.

## Reading a disc

`extract::rip` reads the audio of a disc in these steps. The last three are only for what no database vouches for.

1. **Read once**, at full speed. Each track is checked against AccurateRip and CTDB as soon as its last sector is in. The drive's read offset, from AccurateRip's list of drives, is taken out first.
2. **Look for other pressings.** A pressing holds the same audio some samples earlier or later. A track that matches at another shift is vouched for as well.
3. **Read again** what nothing vouches for, after reading enough elsewhere to turn the drive's cache over. A sector that reads the same twice with no error flagged is settled.
4. **Settle** what the drive flagged, could not read, or read differently. The sector is read up to 40 times, at full speed, then at 8× and 4×, then at full speed again, until 3 readings agree, or 5 on a drive that flags no errors. Where no whole reading is good enough, its samples are voted on one by one.
5. **Repair** from CTDB's parity, a Reed–Solomon code over the disc, if an entry that at least 2 people ripped has it. A repair is kept only if the whole disc then has that entry's checksum, and only if it changes nothing that is already vouched for.

A track is *sure* if none of it is in doubt and it is not the odd one out. A database's sum vouches only for the samples it covers: AccurateRip leaves out 5 sectors at each end of the disc, and CTDB 10 and what is over after a whole number of rows. What a sum leaves out has to be settled like a track that no one else has ripped. A track is the odd one out if rips by at least 2 people are the same as this one in another track and differ in this one. Track 1 answers for the audio hidden before it.

The audio goes to an unnamed file as it is read. It is 0.8 GB at most, and on Linux it is kept in `/var/tmp`, because `/tmp` is often held in memory.

## Writing an album

`write::write` encodes the tracks with `flac-codec`, several at once, and reads each file back with Symphonia, the decoder that plays it. The folder is made as `.ritornel-rip-` and a number in the folder for rips, and moved to its place whole, so a scan never finds half an album. One that a stopped program left behind is deleted after a day. Nothing that is already there is written over: a second rip of an album gets a number after its name.

An album takes its names from the MusicBrainz release that has the disc ID: the one that was chosen, else the one with the barcode that is on the disc, else the likeliest, and its cover from the Cover Art Archive. The folder also holds the rip's log and its CUE sheet, which give the library the disc ID, the gaps between tracks and the ISRCs. Audio hidden before track 1 is kept as track 0.

## The server's part

A drive tells no one when a disc goes in, so a client asks `discs.list` again and again while it shows a drive. The server looks at the drives at most every 2 seconds, and only when it is asked. The state of each drive is held in memory.

| State | Meaning |
|---|---|
| `empty` | No disc, or `problem` says why the drive cannot be used |
| `identifying` | Asking MusicBrainz, AccurateRip and CTDB about the disc |
| `ready` | The disc can be ripped |
| `ripping`, `adding` | Being read, and then encoded |
| `added` | The album is in the library |
| `held` | At least one track is not sure, or the album could not be written |
| `failed` | `problem` says why |

A held rip waits for a choice. `discs.rip` reads its unsure tracks again, such as once the disc has been cleaned, `discs.keep` adds the album as it is, and `discs.stop` drops it. A rip that could not be written is held as well, for `discs.keep` to write again. If reading again fails or is stopped, the rip is held as it was.

A command is done once, however often it is sent, for as long as the server runs. A server that stops ends the rips under way, and gives one that is being written a few seconds to finish.

Rips go in `Ritornel Rips` in the account's `Music` folder, or in the folder that `--rips-dir`, `RITORNEL_RIPS_DIR` or `rips_dir` in `config.toml` names. The first rip makes the folder a source of the library, unless a source already holds it. That takes the `folders:manage` permission, which a session on another computer may lack.

`ritornelctl discs` does the same from a terminal, such as for a hub with no screen: `list`, `rip` (which follows the rip to its end), `stop`, `keep` and `eject`.

`RITORNEL_TEST_DISC` and `RITORNEL_TEST_DISC_TOC` put an image of a disc in a simulated drive, in a server built with `test-hooks`. `RITORNEL_TEST_DISC_DAMAGE` says what is wrong with it.

## Decisions

- **The encoder is linked in.** Ripping needs no program installed on any system. The transcoder's encoders stay separate programs, since it needs them for formats that have no such library.
- **A file is read back by another decoder than the encoder's own.** An encoder and decoder that share a mistake would agree with each other.
- **A rip waits for its drive.** A drive powered over USB can drop off the bus as it spins up or while it reads. The rip goes on where it was once the drive is back, and waits until then or until it is stopped.
- **A drive may turn the server away at first.** Linux lists a drive that was just plugged in up to a second before it says who may use it, so a rip that begins just then tries 5 times before it says that it lacks permission.
- **A disc is known by its table of contents,** not by its drive's name or model. A drive can come back under another name, and there can be two of one model.
- **A drive that went away is let go of before it is looked for.** macOS keeps it listed, marked inactive, for as long as anything holds it open.
- **One copy of Ritornel reads a drive at a time.** It holds a lock on a file in the system's temporary folder, which the system gives up with the process. Two readers would pull the drive back and forth across the disc.
- **A disc is not ripped until it is identified.** The rip would otherwise have no names and nothing to be checked against. If a service does not answer, the disc can be ripped without it, and the server asks again every 20 seconds until the rip begins.

- **What the services say is kept within bounds.** An offset too large to be checked is not believed, and parity is fetched from CTDB's own hosts alone. AccurateRip is asked over HTTPS. CTDB answers only HTTP, as every ripper asks it, so its word can be forged on the way, but a forged repair cannot change a track that AccurateRip vouches for.
- **Looking at a disc looks it up.** Identifying a disc sends its table of contents to MusicBrainz, AccurateRip and CTDB, whether or not lookups are turned on for the library or the server, because that is what a drive with a disc in it is opened for. `musicbrainz = false` under `[lookups]` leaves MusicBrainz out, and the disc is then ripped without names.

## Known limits

- A held rip is lost when the server stops or another disc goes in.
- Only the drives of the hub's own machine are offered, and not those of a satellite.
- A drive missing from AccurateRip's list is read as though its offset were 0. Its tracks can still match at another shift.
- A mixed-mode or enhanced CD gives its audio tracks only.
- AccurateRip's older sum (v1) misses an error in the highest bits of some samples. One that the drive does not flag either passes as verified.
- A disc shorter than about a minute can fit in a drive's cache, so without a database's word its tracks stay uncertain.
