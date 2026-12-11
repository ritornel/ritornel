use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};

#[derive(Parser)]
#[command(about = "Offline restore verification for Ritornel databases.")]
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
    /// Verify the first startup of a whole-database, on-demand backup.
    OnDemand {
        #[arg(long)]
        source: PathBuf,
        #[arg(long)]
        restored: PathBuf,
    },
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

fn run() -> Result<bool, Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let report = match cli.command {
        Command::OnDemand { source, restored } => Ok(ritornel_diff::on_demand(&source, &restored)),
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
