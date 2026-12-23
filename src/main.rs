mod config;

use anyhow::Result;
use clap::Parser;
use lfs_dal::Agent;
use log::error;
use tokio::io::{self, AsyncBufReadExt, AsyncWriteExt};

#[derive(Parser)]
#[command(author, version, about, long_about = None)]
struct Cli {
    /// Set log file name
    #[arg(long, value_name = "PATH")]
    log_output: Option<std::path::PathBuf>,

    /// Set log level
    #[arg(long, value_name = "LEVEL", default_value = "info")]
    log_level: log::Level,

    /// List enabled schemes
    #[arg(long)]
    list: bool,

    /// Exit immediately (for debugging OpenDAL settings)
    #[arg(long)]
    exit: bool,
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    if let Some(log_output) = cli.log_output {
        simplelog::WriteLogger::init(
            cli.log_level.to_level_filter(),
            simplelog::Config::default(),
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log_output)?,
        )?;
    }
    if cli.list {
        let mut schemes: Vec<_> = opendal::Scheme::enabled()
            .into_iter()
            .map(|s| s.to_string())
            .collect();
        schemes.sort();
        println!("{}", schemes.join("\n"));
        return Ok(());
    }

    let (remote_op, staging_dir) = config::remote_operator()?;

    if cli.exit {
        return Ok(());
    }

    // setup agent
    let (tx, mut rx) = tokio::sync::mpsc::channel(32);
    let mut agent = Agent::new(remote_op, tx).with_staging_dir(staging_dir);
    let output = tokio::spawn(async move { drain_output(&mut rx, io::stdout()).await });

    let mut lines = io::BufReader::new(io::stdin()).lines();
    let input_result: Result<()> = async {
        while let Some(line) = lines.next_line().await? {
            agent.process(&line).await?;
        }
        Ok(())
    }.await;
    // Even if a transfer worker failed, release the final sender and drain
    // queued replies for the other workers before returning the failure.
    drop(agent);
    let output_result = output.await?;
    input_result?;
    output_result?;
    Ok(())
}

async fn drain_output<W: AsyncWriteExt + Unpin>(
    rx: &mut tokio::sync::mpsc::Receiver<String>,
    mut output: W,
) -> io::Result<()> {
    while let Some(msg) = rx.recv().await {
        output.write_all(msg.as_bytes()).await?;
        output.write_all(b"\n").await?;
        output.flush().await?;
    }
    Ok(())
}

#[cfg(test)]
mod output_tests {
    use super::*;

    #[tokio::test]
    async fn drains_queued_replies_after_final_sender_closes() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        tx.send("first".into()).await.unwrap();
        tx.send("complete".into()).await.unwrap();
        drop(tx);
        let mut bytes = Vec::new();
        drain_output(&mut rx, &mut bytes).await.unwrap();
        assert_eq!(bytes, b"first\ncomplete\n");
    }

    #[tokio::test]
    async fn failed_output_is_not_reported_as_success() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        tx.send("complete".into()).await.unwrap();
        drop(tx);
        let (writer, reader) = tokio::io::duplex(64);
        drop(reader);
        assert!(drain_output(&mut rx, writer).await.is_err());
    }
}

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("{}", e);
        error!("{}", e);
        std::process::exit(1);
    }
}
