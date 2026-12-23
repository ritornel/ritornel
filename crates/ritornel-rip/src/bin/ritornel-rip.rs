//! A tool that rips the disc in a drive into a folder of FLAC files.

use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::Parser;
use ritornel_rip::album::{self, Album};
use ritornel_rip::drive::{Drive, Extras, Fault};
use ritornel_rip::extract::{self, Event, Options, Phase, Rip, State, Watch};
use ritornel_rip::lookup::Lookup;
use ritornel_rip::platform;
use ritornel_rip::sim::{Damage, SimDrive};
use ritornel_rip::toc::{DiscToc, Entry, msf};
use ritornel_rip::write::{self, About};

/// Rips an audio CD exactly, checked against other people's rips.
#[derive(Debug, Parser)]
struct Args {
    /// Where the album's folder goes.
    #[arg(long, default_value = ".")]
    to: PathBuf,
    /// The drive to read, such as disk4. The first with a disc if not given.
    #[arg(long)]
    drive: Option<String>,
    /// Samples the drive reads late, if AccurateRip's list is wrong or silent.
    #[arg(long, allow_hyphen_values = true)]
    offset: Option<i32>,
    /// Which release it is, by its MusicBrainz ID.
    #[arg(long)]
    release: Option<String>,
    /// Shows what the disc is and stops there.
    #[arg(long)]
    look: bool,
    /// Checks the rip and keeps nothing.
    #[arg(long)]
    check: bool,
    /// Reads raw audio from a file in place of a drive.
    #[arg(long, requires = "toc")]
    image: Option<PathBuf>,
    /// Its table of contents: each track's start, then the lead-out.
    #[arg(long, value_delimiter = ' ')]
    toc: Vec<u32>,
    /// Damages the image: dead:, lies: or flaky:, then the sectors as 100-200.
    #[arg(long)]
    damage: Vec<String>,
}

fn main() -> ExitCode {
    match run(&Args::parse()) {
        Ok(sure) => {
            if sure {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(2)
            }
        }
        Err(error) => {
            eprintln!("\nritornel-rip: {error}");
            ExitCode::FAILURE
        }
    }
}

type Failure = Box<dyn std::error::Error>;

/// Rips, and says whether every track is sure.
#[expect(
    clippy::disallowed_methods,
    reason = "a program of its own, with no runtime above it"
)]
fn run(args: &Args) -> Result<bool, Failure> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let lookup = Lookup::new()?;
    let mut drive = open(args)?;
    let toc = drive.toc()?;
    let extras = drive.extras();
    let simulated = args.image.is_some();

    let ((known, failed), albums, listed) = runtime.block_on(async {
        tokio::join!(lookup.known(&toc), lookup.albums(&toc), async {
            match args.offset {
                Some(offset) => Ok(Some(offset)),
                None if simulated => Ok(Some(IMAGE_OFFSET)),
                None => lookup.offset(drive.model()).await,
            }
        })
    });
    for failure in &failed {
        println!("! {failure}");
    }
    let unnamed = albums.is_err();
    let mut albums = albums.unwrap_or_else(|failure| {
        println!("! {failure}");
        Vec::new()
    });
    album::rank(&mut albums, None);
    let offset = listed.unwrap_or_else(|failure| {
        println!("! {failure}");
        None
    });

    println!(
        "Drive   {} {}",
        drive.model(),
        drive.model().revision.trim()
    );
    println!(
        "        offset {}, error pointers {}, subchannel {}",
        offset.map_or("not listed, taken as 0".to_owned(), |o| format!("{o:+}")),
        yes(extras.c2),
        yes(extras.subcode)
    );
    println!(
        "Disc    {}, {} tracks, {}",
        toc.musicbrainz().unwrap_or_default(),
        toc.audio().len(),
        msf(toc.lead_out)
    );
    println!(
        "Known   {} pressings in AccurateRip, {} rips in CTDB{}",
        known.pressings.len(),
        known.entries.iter().map(|e| e.confidence).sum::<u32>(),
        if known.entries.iter().any(|e| e.parity.is_some()) {
            ", with parity to repair from"
        } else {
            ""
        }
    );
    for album in &albums {
        println!("Album   {}", describe(album));
    }
    if args.look {
        return Ok(true);
    }

    let options = Options {
        offset: offset.unwrap_or(0),
        ..Options::default()
    };
    let began = Instant::now();
    let mut screen = Screen::new(&toc, options.offset);
    let mut parity = |entry: &ritornel_rip::ctdb::Entry| {
        runtime
            .block_on(lookup.parity(entry))
            .unwrap_or_else(|failure| {
                println!("! {failure}");
                None
            })
    };
    let mut rip = extract::rip(drive.as_mut(), options, &known, &mut parity, &mut screen)?;
    screen.draw();
    println!("\nRead in {}\n", clock(began.elapsed()));

    if unnamed && let Ok(found) = runtime.block_on(lookup.albums(&toc)) {
        albums = found;
    }
    album::rank(&mut albums, rip.barcode.as_deref());
    let chosen = match &args.release {
        Some(id) => albums.iter().find(|a| a.release_id == *id),
        None => albums.first(),
    };
    report(&rip, chosen);
    if !args.check {
        let cover = match chosen {
            Some(album) => runtime
                .block_on(lookup.cover(album))
                .unwrap_or_else(|failure| {
                    println!("! {failure}");
                    None
                }),
            None => None,
        };
        let when = jiff::ZonedDateTime::now()
            .strftime("%Y-%m-%d %H:%M %:z")
            .to_string();
        let about = About {
            album: chosen,
            cover: cover.as_ref(),
            drive: drive.model(),
            when: &when,
        };
        let began = Instant::now();
        let folder = write::write(&mut rip, &about, &args.to)?;
        println!(
            "\nEncoded and read back in {}\n{}",
            clock(began.elapsed()),
            folder.display()
        );
    }
    Ok(rip.tracks.iter().all(extract::Track::sure))
}

/// What a simulated drive is off by, so that taking it out is exercised too.
const IMAGE_OFFSET: i32 = 6;

fn open(args: &Args) -> Result<Box<dyn Drive>, Failure> {
    if let Some(image) = &args.image {
        let (lead_out, starts) = args.toc.split_last().ok_or("no table of contents")?;
        let entry = |(number, start): (u8, &u32)| Entry {
            number,
            start: *start,
            data: false,
            pre_emphasis: false,
            copy_permitted: false,
        };
        let toc = DiscToc::checked((1..).zip(starts).map(entry).collect(), *lead_out)
            .ok_or("no disc has that table of contents")?;
        let audio = std::fs::read(image)?
            .as_chunks::<4>()
            .0
            .iter()
            .map(|sample| u32::from_le_bytes(*sample))
            .collect();
        let extras = Extras {
            c2: true,
            subcode: true,
        };
        let mut drive = SimDrive::new(toc, audio, IMAGE_OFFSET, extras);
        drive.damage = args
            .damage
            .iter()
            .map(|d| damage(d))
            .collect::<Result<_, _>>()?;
        return Ok(Box::new(drive));
    }
    let first = || platform::drives().into_iter().next().map(|(name, _)| name);
    let mut name = match &args.drive {
        Some(name) => name.clone(),
        None => first().ok_or("no drive holds an audio CD")?,
    };
    // A drive that takes its power from the computer may drop off as it spins
    // up, and be back with its disc some seconds later.
    let began = Instant::now();
    loop {
        match platform::open(&name) {
            Ok(drive) => return Ok(drive),
            Err(Fault::Unreadable | Fault::Gone) if began.elapsed() < SPIN_UP => {
                if began.elapsed() < Duration::from_secs(1) {
                    println!("The drive is not ready yet, waiting for it");
                }
                std::thread::sleep(Duration::from_secs(1));
                // It may come back under another name.
                name = first().unwrap_or(name);
            }
            Err(fault) => return Err(fault.into()),
        }
    }
}

const SPIN_UP: Duration = Duration::from_secs(60);

fn damage(text: &str) -> Result<Damage, Failure> {
    let wrong = || format!("{text} is not damage: dead:100-200, lies:100-200, flaky:100-200");
    let (kind, sectors) = text.split_once(':').ok_or_else(wrong)?;
    let (from, to) = sectors.split_once('-').ok_or_else(wrong)?;
    let sectors = from.parse()?..to.parse()?;
    match kind {
        "dead" => Ok(Damage::Dead(sectors)),
        "lies" => Ok(Damage::Lies(sectors)),
        "flaky" => Ok(Damage::Flaky {
            sectors,
            share: 0.02,
            flagged: true,
        }),
        _ => Err(wrong().into()),
    }
}

fn yes(on: bool) -> &'static str {
    if on { "yes" } else { "no" }
}

fn clock(time: Duration) -> String {
    let seconds = time.as_secs();
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

fn describe(album: &Album) -> String {
    let mut text = format!("{} / {}", album.artist.text, album.title);
    let facts: Vec<&str> = [&album.date, &album.country, &album.barcode, &album.note]
        .into_iter()
        .filter_map(|fact| fact.as_deref())
        .collect();
    if !facts.is_empty() {
        text.push_str(&format!(" ({})", facts.join(", ")));
    }
    text
}

fn report(rip: &Rip, album: Option<&Album>) {
    if let Some(barcode) = &rip.barcode {
        println!("The disc carries the barcode {barcode}");
    }
    if let Some(album) = album {
        println!("Taken as {}\n", describe(album));
    }
    for (at, track) in rip.tracks.iter().enumerate() {
        let title = album
            .and_then(|a| a.songs.get(at))
            .map_or("", |song| song.title.as_str());
        let mut proof = Vec::new();
        if let Some(found) = track.proof.accurate_rip {
            let mut text = format!("AccurateRip {}", found.confidence);
            if found.shift != 0 {
                text.push_str(&format!(" at {:+}", found.shift));
            }
            proof.push(text);
        }
        if track.proof.ctdb > 0 {
            proof.push(format!("CTDB {}", track.proof.ctdb));
        }
        if track.reread > 0 {
            proof.push(format!("{} sectors re-read", track.reread));
        }
        if track.repaired > 0 {
            proof.push(format!("{} samples repaired", track.repaired));
        }
        if track.doubtful > 0 {
            proof.push(format!("{} sectors IN DOUBT", track.doubtful));
        } else if track.odd_one_out {
            proof.push("DIFFERS from every other rip, though most of the disc matches".to_owned());
        } else if !track.proof.found() {
            proof.push("no one else's rip, but read the same twice".to_owned());
        }
        println!(
            "{} {:02} {title:<34} {:08X}  {}",
            if track.sure() { "✓" } else { "✗" },
            track.entry.number,
            track.crc,
            proof.join(", ")
        );
    }
}

/// The disc as it is read: a map of its sectors, redrawn in place, or a line
/// for each thing that happens if this is not a terminal.
struct Screen {
    states: Vec<State>,
    from: u32,
    phase: Option<Phase>,
    proven: Vec<u8>,
    tracks: usize,
    away: bool,
    live: bool,
    lines: usize,
    drawn: Option<Instant>,
    began: Instant,
}

const COLUMNS: usize = 72;
const ROWS: usize = 6;

impl Screen {
    fn new(toc: &DiscToc, offset: i32) -> Self {
        Self {
            states: Vec::with_capacity(toc.lead_out as usize),
            from: toc.audio().first().map_or(0, |(entry, _)| {
                if toc.hidden_sectors() > 0 {
                    0
                } else {
                    entry.start
                }
                .saturating_add_signed(offset.div_euclid(588))
            }),
            phase: None,
            proven: Vec::new(),
            tracks: toc.audio().len(),
            away: false,
            live: io::stdout().is_terminal(),
            lines: 0,
            drawn: None,
            began: Instant::now(),
        }
        .sized(toc.lead_out)
    }

    fn sized(mut self, lead_out: u32) -> Self {
        self.states
            .resize((lead_out + 1 - self.from) as usize, State::Unread);
        self
    }

    fn draw(&mut self) {
        if !self.live {
            return;
        }
        let mut text = String::new();
        if self.lines > 0 {
            text.push_str(&format!("\x1b[{}A", self.lines));
        }
        let each = self.states.len().div_ceil(COLUMNS * ROWS).max(1);
        let cells: Vec<State> = self
            .states
            .chunks(each)
            .map(|cell| {
                cell.iter()
                    .copied()
                    .max_by_key(|s| weight(*s))
                    .unwrap_or(State::Unread)
            })
            .collect();
        for row in cells.chunks(COLUMNS) {
            for cell in row {
                text.push_str(paint(*cell));
            }
            text.push_str("\x1b[0m\x1b[K\n");
        }
        let doing = if self.away {
            "The drive went away, waiting for it"
        } else {
            self.phase.map_or("", phase_name)
        };
        text.push_str(&format!(
            "{doing}, {}, {} of {} tracks match\x1b[K\n",
            clock(self.began.elapsed()),
            self.proven.len(),
            self.tracks
        ));
        self.lines = cells.len().div_ceil(COLUMNS) + 1;
        print!("{text}");
        let _ = io::stdout().flush();
        self.drawn = Some(Instant::now());
    }
}

/// Of the sectors in one cell, the one that most needs seeing.
fn weight(state: State) -> u8 {
    match state {
        State::Proven => 0,
        State::Settled => 1,
        State::Read => 2,
        State::Unread => 3,
        State::Repaired => 4,
        State::Suspect => 5,
        State::Doubtful => 6,
    }
}

fn paint(state: State) -> &'static str {
    match state {
        State::Unread => "\x1b[90m·",
        State::Read => "\x1b[34m▪",
        State::Settled => "\x1b[36m■",
        State::Proven => "\x1b[32m■",
        State::Suspect => "\x1b[33m▲",
        State::Repaired => "\x1b[35m◆",
        State::Doubtful => "\x1b[31m✗",
    }
}

fn phase_name(phase: Phase) -> &'static str {
    match phase {
        Phase::Reading => "Reading",
        Phase::ReadingAgain => "Reading again what no database covers",
        Phase::Settling => "Reading damaged sectors until they agree",
        Phase::Repairing => "Repairing from CTDB's parity",
    }
}

impl Watch for Screen {
    fn on(&mut self, event: Event<'_>) -> bool {
        match event {
            Event::Phase(phase) => {
                self.phase = Some(phase);
                if !self.live {
                    println!("[{}] {}", clock(self.began.elapsed()), phase_name(phase));
                }
            }
            Event::Sectors(from, states) => {
                let at = from.saturating_sub(self.from) as usize;
                for (slot, state) in self.states.iter_mut().skip(at).zip(states) {
                    *slot = *state;
                }
            }
            Event::Proven(track, proof) => {
                self.proven.push(track);
                if !self.live {
                    println!(
                        "[{}] track {track:02} matches: AccurateRip {}, CTDB {}",
                        clock(self.began.elapsed()),
                        proof.accurate_rip.map_or(0, |found| found.confidence),
                        proof.ctdb
                    );
                }
            }
            Event::Away(away) => {
                if away != self.away && !self.live {
                    println!(
                        "[{}] the drive {}",
                        clock(self.began.elapsed()),
                        if away { "went away" } else { "is back" }
                    );
                }
                self.away = away;
            }
        }
        if self
            .drawn
            .is_none_or(|at| at.elapsed() > Duration::from_millis(100))
        {
            self.draw();
        }
        true
    }
}
