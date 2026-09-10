//! `rssa event …` — what crawls collected, as the feeds said it.

use super::format;
use anyhow::Result;
use clap::Subcommand;
use rssa_client::Client;

#[derive(Debug, Subcommand)]
pub enum EventCommand {
    /// List collected stories, most recently collected first.
    List {
        /// Only what this feed collected.
        #[arg(long, value_name = "URL-OR-ID")]
        feed: Option<String>,

        #[arg(long, default_value_t = 50)]
        limit: usize,

        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
}

pub async fn run(client: &Client, command: EventCommand, json: bool) -> Result<()> {
    match command {
        EventCommand::List {
            feed,
            limit,
            offset,
        } => {
            let events = client.collected(feed.as_deref(), limit, offset).await?;
            if json {
                format::print_json(&events)?;
            } else {
                format::print_events(&events);
            }
        }
    }
    Ok(())
}
