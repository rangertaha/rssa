//! `rssa object …`

use super::format;
use anyhow::Result;
use clap::Subcommand;
use rssa_client::{Client, ObjectQuery};

#[derive(Debug, Subcommand)]
pub enum ObjectCommand {
    /// List stored objects, newest first.
    List {
        /// Only objects of this entity type, e.g. `article` or `person`.
        #[arg(long, value_name = "TYPE")]
        kind: Option<String>,

        /// Only objects from this feed.
        #[arg(long, value_name = "URL-OR-ID")]
        feed: Option<String>,

        /// Only objects tagged with this topic.
        #[arg(long, value_name = "NAME")]
        topic: Option<String>,

        /// Only objects not yet marked read.
        #[arg(long)]
        unread: bool,

        /// Only starred objects.
        #[arg(long)]
        starred: bool,

        /// How many to return. Matches the API's own default.
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },

    /// Show one object in full, including its body.
    Show {
        /// The object id, as printed by `rssa object list --json`.
        id: String,
    },

    /// Mark an object read.
    Read {
        /// The object id.
        id: String,
    },

    /// Mark an object unread again.
    Unread {
        /// The object id.
        id: String,
    },

    /// Star an object. Starred objects survive retention pruning.
    Star {
        /// The object id.
        id: String,
    },

    /// Remove an object's star.
    Unstar {
        /// The object id.
        id: String,
    },

    /// Put a topic on an object.
    Tag {
        /// The object id.
        id: String,
        /// The topic's name or slug.
        topic: String,
    },

    /// Take a topic off an object.
    Untag {
        /// The object id.
        id: String,
        /// The topic's name or slug.
        topic: String,
    },
}

pub async fn run(client: &Client, command: ObjectCommand, json: bool) -> Result<()> {
    match command {
        ObjectCommand::List {
            kind,
            feed,
            topic,
            unread,
            starred,
            limit,
        } => {
            // Whether the request was narrowed, so an empty result can say
            // which kind of empty it is.
            let narrowed = kind.is_some() || feed.is_some() || topic.is_some() || unread || starred;
            let objects = client
                .objects(&ObjectQuery {
                    kind,
                    feed,
                    topic,
                    unread,
                    starred,
                    limit,
                    offset: 0,
                })
                .await?;

            if json {
                format::print_json(&objects)?;
            } else {
                format::print_objects(&objects, narrowed);
            }
        }

        ObjectCommand::Show { id } => {
            let object = client.object(&id).await?;
            if json {
                format::print_json(&object)?;
            } else {
                format::print_object(&object);
            }
        }

        // The four flag verbs are one PATCH each. `None` means "leave this flag
        // alone", so starring an object never quietly marks it read as well.
        ObjectCommand::Read { id } => flag(client, &id, Some(true), None, json, "read").await?,
        ObjectCommand::Unread { id } => {
            flag(client, &id, Some(false), None, json, "unread").await?
        }
        ObjectCommand::Star { id } => flag(client, &id, None, Some(true), json, "starred").await?,
        ObjectCommand::Unstar { id } => {
            flag(client, &id, None, Some(false), json, "unstarred").await?
        }

        ObjectCommand::Tag { id, topic } => {
            client.tag_object(&id, &topic).await?;
            if json {
                format::print_json(&serde_json::json!({ "object": id, "tagged": topic }))?;
            } else {
                println!("tagged {id} with `{topic}`");
            }
        }

        ObjectCommand::Untag { id, topic } => {
            client.untag_object(&id, &topic).await?;
            if json {
                format::print_json(&serde_json::json!({ "object": id, "untagged": topic }))?;
            } else {
                println!("removed `{topic}` from {id}");
            }
        }
    }

    Ok(())
}

/// Set one flag and report it, echoing the object's title rather than its id —
/// an id tells the user nothing about which story they just changed.
async fn flag(
    client: &Client,
    id: &str,
    read: Option<bool>,
    starred: Option<bool>,
    json: bool,
    verb: &str,
) -> Result<()> {
    let object = client.set_object_flags(id, read, starred).await?;
    if json {
        format::print_json(&object)?;
    } else {
        println!("{verb}: {}", format::truncate(object.title(), 70));
    }
    Ok(())
}
