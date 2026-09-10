//! `rssa classifier …` — the models behind the review queue.

use super::format;
use anyhow::Result;
use clap::Subcommand;
use rssa_client::Client;

#[derive(Debug, Subcommand)]
pub enum ClassifierCommand {
    /// The models, their accuracy, and the size of the queue.
    Show,

    /// Refit the models on every reviewed mapping. A fit replaces the live
    /// model only if it is not worse held-out.
    Train,

    /// Embed every object and mapping not in the current embedder's space.
    /// Run after changing `[classifier.embedder]`. Waits until done.
    Reindex,
}

pub async fn run(client: &Client, command: ClassifierCommand, json: bool) -> Result<()> {
    match command {
        ClassifierCommand::Show => {
            let status = client.classifier().await?;
            if json {
                format::print_json(&status)?;
            } else {
                format::print_classifier(&status);
            }
        }
        ClassifierCommand::Train => {
            let report = client.train_classifier().await?;
            if json {
                format::print_json(&report)?;
            } else {
                format::print_training(&report);
            }
        }
        ClassifierCommand::Reindex => {
            let done = client.reindex_classifier().await?;
            if json {
                format::print_json(&done)?;
            } else {
                println!(
                    "re-embedded {} object(s) and {} mapping(s)",
                    done.get("objects").and_then(|v| v.as_u64()).unwrap_or(0),
                    done.get("mappings").and_then(|v| v.as_u64()).unwrap_or(0)
                );
            }
        }
    }
    Ok(())
}
