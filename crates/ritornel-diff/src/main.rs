use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand, ValueEnum};
use ritornel_diff::{Scope, Stage};

#[derive(Parser)]
#[command(about = "Compare offline Ritornel database snapshots")]
struct Cli {
    #[command(subcommand)]
    command: Command,
    #[arg(long, value_enum, global = true, default_value = "text")]
    format: Format,
}

#[derive(Clone, Copy, ValueEnum)]
enum Format {
    Text,
    Json,
}

#[derive(Subcommand)]
enum Command {
    Hub(Pair),
    Library(Pair),
    Server(Pair),
    Restore {
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        backup: PathBuf,
        #[arg(long)]
        restored: PathBuf,
        /// Post-protection reference for rebuilt projections (defaults to the source).
        #[arg(long)]
        expected: Option<PathBuf>,
    },
}

#[derive(Args)]
struct Pair {
    #[arg(long)]
    v1: PathBuf,
    #[arg(long)]
    v2: PathBuf,
    /// 1 before the migrated hub first starts; 2 on a snapshot taken after its first start.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=2))]
    stage: u8,
}

fn run() -> Result<bool, Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let compare = |scope, pair: Pair| {
        let stage = if pair.stage == 1 {
            Stage::BeforeStart
        } else {
            Stage::AfterStart
        };
        ritornel_diff::parity(scope, stage, &pair.v1, &pair.v2)
    };
    let report = match cli.command {
        Command::Hub(p) => compare(Scope::Hub, p),
        Command::Library(p) => compare(Scope::Library, p),
        Command::Server(p) => compare(Scope::Server, p),
        Command::Restore {
            source,
            backup,
            restored,
            expected,
        } => ritornel_diff::restore(&source, &backup, &restored, expected.as_deref()),
    }?;
    let mut out = io::stdout().lock();
    match cli.format {
        Format::Text => write!(out, "{report}")?,
        Format::Json => {
            serde_json::to_writer(&mut out, &report)?;
            writeln!(out)?;
        }
    }
    Ok(report.clean())
}

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            let _ = writeln!(io::stderr().lock(), "verification failed: {e}");
            ExitCode::FAILURE
        }
    }
}
