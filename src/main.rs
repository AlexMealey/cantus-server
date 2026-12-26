use std::{io::IsTerminal, path::PathBuf};

use anyhow::Context;
use cantus_server::{api, backup, config::Config, healthcheck, s3::Storage, server};
use clap::{Parser, Subcommand};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
};
use tracing_subscriber::EnvFilter;

/// Cantus music server. Configured through CANTUS_* environment variables.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run the server (default)
    Serve,
    /// Write the OpenAPI document
    Openapi {
        #[arg(default_value = "openapi.json")]
        output: PathBuf,
    },
    /// Copy the database into the backup folder. The server can keep running
    Backup,
    /// Go back to a backup. Stop the server first
    Restore {
        /// Name in the backup folder, or a path. Lists the backups if left out
        backup: Option<String>,
    },
    /// Exit successfully if the server on this machine is healthy
    Healthcheck,
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().command.unwrap_or(Command::Serve) {
        Command::Serve => serve(),
        Command::Backup => back_up(),
        Command::Restore { backup } => restore(backup),
        Command::Openapi { output } => std::fs::write(&output, api::openapi_json())
            .with_context(|| format!("cannot write {}", output.display())),
        Command::Healthcheck => healthcheck::check(Config::from_env()?.listen),
    }
}

#[tokio::main(flavor = "current_thread")]
async fn back_up() -> anyhow::Result<()> {
    let path = backup::create(&Config::from_env()?.data_dir).await?;
    println!("Wrote {}", path.display());
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn restore(name: Option<String>) -> anyhow::Result<()> {
    let Config { data_dir, s3, .. } = Config::from_env()?;
    let bucket = s3.as_ref().map(Storage::new).transpose()?;
    let Some(name) = name else {
        let all = backup::Backups::new(&data_dir).list()?;
        if all.is_empty() {
            println!("There are no backups in {}.", data_dir.display());
        }
        for backup in all {
            println!("{}  ({} KB)", backup.name, backup.size.div_ceil(1000));
        }
        return Ok(());
    };
    let restored = backup::restore(&data_dir, &name, bucket.as_ref()).await?;
    println!(
        "Restored {name}: {} accounts, {} songs. Everyone has to sign in again.",
        restored.accounts, restored.songs
    );
    if let Some(previous) = restored.previous {
        println!("The previous database is now {}.", previous.display());
    }
    if let Some(error) = restored.bucket_error {
        println!("Could not check which music is in the bucket: {error:#}");
    }
    if !restored.missing.is_empty() {
        println!(
            "{} music or cover files are missing. Copy them from your other backup:",
            restored.missing.len()
        );
        for path in restored.missing.iter().take(20) {
            println!("  {}", path.display());
        }
    }
    Ok(())
}

#[tokio::main]
async fn serve() -> anyhow::Result<()> {
    let filter = match std::env::var("CANTUS_LOG") {
        Ok(value) if !value.trim().is_empty() => {
            EnvFilter::try_new(value).context("CANTUS_LOG is invalid")?
        }
        _ => EnvFilter::new("info"),
    };
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .init();

    let config = Config::from_env()?;
    // Installed before startup so that an early signal is not lost.
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let listener = TcpListener::bind(config.listen)
        .await
        .with_context(|| format!("cannot listen on {}", config.listen))?;
    server::run(config, listener, async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    })
    .await
}
