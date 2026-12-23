use std::{io::IsTerminal, path::PathBuf};

use anyhow::Context;
use cantus_server::{api, config::Config, healthcheck, server};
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
    /// Exit successfully if the server on this machine is healthy
    Healthcheck,
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().command.unwrap_or(Command::Serve) {
        Command::Serve => serve(),
        Command::Openapi { output } => std::fs::write(&output, api::openapi_json())
            .with_context(|| format!("cannot write {}", output.display())),
        Command::Healthcheck => healthcheck::check(Config::from_env()?.listen),
    }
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
