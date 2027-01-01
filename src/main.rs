//! `log-notify` CLI entry point.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;

use log_notify::runtime::{Runtime, RuntimeOptions};

#[derive(Debug, Parser)]
#[command(
    name = "log-notify",
    version,
    about = "Tail log files and emit freedesktop notifications"
)]
struct Cli {
    /// Config file. Defaults to /etc/log-notify/log-notify.toml, then
    /// ~/.config/log-notify/log-notify.toml.
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,

    /// Validate the configuration file and exit without starting the daemon.
    #[arg(long)]
    validate: bool,

    /// Print matched events to stdout instead of notifying.
    #[arg(long)]
    dry_run: bool,

    /// Exit after the first match is processed.
    #[arg(long)]
    once: bool,

    /// Add tail-debug lines to stderr.
    #[arg(long)]
    verbose: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if cli.validate {
        return match log_notify::config::load_from(cli.config.as_deref()) {
            Ok(_) => {
                println!("log-notify: config valid");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("log-notify: {error}");
                ExitCode::FAILURE
            }
        };
    }
    let options = RuntimeOptions {
        dry_run: cli.dry_run,
        once: cli.once,
        verbose: cli.verbose,
    };
    match Runtime::new(cli.config, options).and_then(Runtime::run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("log-notify: {error}");
            ExitCode::FAILURE
        }
    }
}
