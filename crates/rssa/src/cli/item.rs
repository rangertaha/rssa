//! `rssa item …`

use super::format;
use anyhow::Result;
use clap::Subcommand;
use rssa_client::{Client, ItemQuery};

#[derive(Debug, Subcommand)]
pub enum ItemCommand {
    /// List stored items, newest first.
    List {
        /// Only items from this feed.
        #[arg(long, value_name = "URL-OR-ID")]
        feed: Option<String>,

        /// Only items tagged with this topic.
        #[arg(long, value_name = "NAME")]
        topic: Option<String>,

        /// Only items not yet marked read.
        #[arg(long)]
        unread: bool,

        /// Only starred items.
        #[arg(long)]
        starred: bool,

        /// How many to return. Matches the API's own default.
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },

    /// Show one item in full, including its body.
    Show {
        /// The item id, as printed by `rssa item list --json`.
        id: String,
    },

    /// Mark an item read.
    Read {
        /// The item id.
        id: String,
    },

    /// Mark an item unread again.
    Unread {
        /// The item id.
        id: String,
    },

    /// Star an item. Starred items survive retention pruning.
    Star {
        /// The item id.
        id: String,
    },

    /// Remove an item's star.
    Unstar {
        /// The item id.
        id: String,
    },

    /// Put a topic on an item.
    Tag {
        /// The item id.
        id: String,
        /// The topic's name or slug.
        topic: String,
    },

    /// Take a topic off an item.
    Untag {
        /// The item id.
        id: String,
        /// The topic's name or slug.
        topic: String,
    },
}

pub async fn run(client: &Client, command: ItemCommand, json: bool) -> Result<()> {
    match command {
        ItemCommand::List {
            feed,
            topic,
            unread,
            starred,
            limit,
        } => {
            // Whether the request was narrowed, so an empty result can say
            // which kind of empty it is.
            let narrowed = feed.is_some() || topic.is_some() || unread || starred;
            let items = client
                .items(&ItemQuery {
                    feed,
                    topic,
                    unread,
                    starred,
                    limit,
                    offset: 0,
                })
                .await?;

            if json {
                format::print_json(&items)?;
            } else {
                format::print_items(&items, narrowed);
            }
        }

        ItemCommand::Show { id } => {
            let item = client.item(&id).await?;
            if json {
                format::print_json(&item)?;
            } else {
                format::print_item(&item);
            }
        }

        // The four flag verbs are one PATCH each. `None` means "leave this flag
        // alone", so starring an item never quietly marks it read as well.
        ItemCommand::Read { id } => flag(client, &id, Some(true), None, json, "read").await?,
        ItemCommand::Unread { id } => flag(client, &id, Some(false), None, json, "unread").await?,
        ItemCommand::Star { id } => flag(client, &id, None, Some(true), json, "starred").await?,
        ItemCommand::Unstar { id } => {
            flag(client, &id, None, Some(false), json, "unstarred").await?
        }

        ItemCommand::Tag { id, topic } => {
            client.tag_item(&id, &topic).await?;
            if json {
                format::print_json(&serde_json::json!({ "item": id, "tagged": topic }))?;
            } else {
                println!("tagged {id} with `{topic}`");
            }
        }

        ItemCommand::Untag { id, topic } => {
            client.untag_item(&id, &topic).await?;
            if json {
                format::print_json(&serde_json::json!({ "item": id, "untagged": topic }))?;
            } else {
                println!("removed `{topic}` from {id}");
            }
        }
    }

    Ok(())
}

/// Set one flag and report it, echoing the item's title rather than its id —
/// an id tells the user nothing about which story they just changed.
async fn flag(
    client: &Client,
    id: &str,
    read: Option<bool>,
    starred: Option<bool>,
    json: bool,
    verb: &str,
) -> Result<()> {
    let item = client.set_item_flags(id, read, starred).await?;
    if json {
        format::print_json(&item)?;
    } else {
        println!("{verb}: {}", format::truncate(&item.title, 70));
    }
    Ok(())
}
