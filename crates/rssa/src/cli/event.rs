//! `rssa event …` — what crawls collected, and the reader's flags on it.

use super::format;
use anyhow::Result;
use clap::Subcommand;
use rssa_client::{Client, EventQuery};

#[derive(Debug, Subcommand)]
pub enum EventCommand {
    /// List collected events, most recently collected first.
    List {
        /// Only what this feed (URL or id) collected.
        #[arg(long, value_name = "URL-OR-ID")]
        feed: Option<String>,

        /// Only what this site's feeds collected.
        #[arg(long, value_name = "HOST")]
        domain: Option<String>,

        /// Only events not yet marked read.
        #[arg(long)]
        unread: bool,

        /// Only starred events.
        #[arg(long)]
        starred: bool,

        /// How many to return. Matches the API's own default.
        #[arg(long, default_value_t = 50)]
        limit: usize,

        #[arg(long, default_value_t = 0)]
        offset: usize,
    },

    /// Show one event in full, including its body.
    Show {
        /// The event's URL.
        url: String,
    },

    /// Mark an event read.
    Read { url: String },

    /// Mark an event unread again.
    Unread { url: String },

    /// Star an event. Starred events survive retention pruning.
    Star { url: String },

    /// Remove an event's star.
    Unstar { url: String },

    /// Say the event is good — overruling a stage that doubted it.
    Valid { url: String },

    /// Say the event is not a story: a terms page, a duplicate, noise.
    Invalid { url: String },
}

pub async fn run(client: &Client, command: EventCommand, json: bool) -> Result<()> {
    match command {
        EventCommand::List {
            feed,
            domain,
            unread,
            starred,
            limit,
            offset,
        } => {
            let narrowed = feed.is_some() || domain.is_some() || unread || starred;
            let events = client
                .events(&EventQuery {
                    feed,
                    domain,
                    unread,
                    starred,
                    limit,
                    offset,
                })
                .await?;
            if json {
                format::print_json(&events)?;
            } else {
                format::print_events(&events, narrowed);
            }
        }

        EventCommand::Show { url } => {
            let event = client.event(&url).await?;
            if json {
                format::print_json(&event)?;
            } else {
                format::print_event(&event);
            }
        }

        // Each flag verb is one PATCH. `None` means "leave this flag alone",
        // so starring an event never quietly marks it read as well.
        EventCommand::Read { url } => {
            flag(client, &url, Some(true), None, None, json, "read").await?
        }
        EventCommand::Unread { url } => {
            flag(client, &url, Some(false), None, None, json, "unread").await?
        }
        EventCommand::Star { url } => {
            flag(client, &url, None, Some(true), None, json, "starred").await?
        }
        EventCommand::Unstar { url } => {
            flag(client, &url, None, Some(false), None, json, "unstarred").await?
        }
        EventCommand::Valid { url } => {
            flag(client, &url, None, None, Some(true), json, "valid").await?
        }
        EventCommand::Invalid { url } => {
            flag(client, &url, None, None, Some(false), json, "invalid").await?
        }
    }
    Ok(())
}

/// Set one flag and report it, echoing the event's title rather than its
/// URL — a URL tells the user little about which story they just changed.
async fn flag(
    client: &Client,
    url: &str,
    read: Option<bool>,
    starred: Option<bool>,
    valid: Option<bool>,
    json: bool,
    verb: &str,
) -> Result<()> {
    let event = client.set_event_flags(url, read, starred, valid).await?;
    if json {
        format::print_json(&event)?;
    } else {
        println!("{verb}: {}", format::truncate(&event.title, 70));
    }
    Ok(())
}
