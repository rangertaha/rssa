//! `rssa topic …`

use super::format;
use anyhow::Result;
use clap::Subcommand;
use rssa_client::Client;

#[derive(Debug, Subcommand)]
pub enum TopicCommand {
    /// List topics.
    List,

    /// Create a topic.
    Create {
        /// The topic name.
        name: String,

        /// What the topic is for.
        #[arg(short = 'd', long)]
        description: Option<String>,
    },

    /// Change a topic's description.
    Update {
        /// The topic name.
        name: String,

        /// The new description.
        #[arg(short = 'd', long, conflicts_with = "clear")]
        description: Option<String>,

        /// Remove the description.
        #[arg(long)]
        clear: bool,
    },

    /// Rename a topic, keeping every item already tagged with it.
    Rename {
        /// Current name.
        from: String,
        /// New name.
        to: String,
    },

    /// Delete a topic and untag its items.
    Remove {
        /// The topic name.
        name: String,

        #[arg(short = 'y', long)]
        yes: bool,
    },
}

pub async fn run(client: &Client, command: TopicCommand, json: bool) -> Result<()> {
    match command {
        TopicCommand::List => {
            let topics = client.topics().await?;
            if json {
                format::print_json(&topics)?;
            } else {
                format::print_topics(&topics);
            }
        }

        TopicCommand::Create { name, description } => {
            let topic = client.create_topic(&name, description.as_deref()).await?;
            if json {
                format::print_json(&topic)?;
            } else {
                println!("created topic `{}`", topic.name);
            }
        }

        TopicCommand::Update {
            name,
            description,
            clear,
        } => {
            if description.is_none() && !clear {
                anyhow::bail!("nothing to update — pass -d/--description, or --clear to remove it");
            }
            let topic = client
                .describe_topic(&name, if clear { None } else { description.as_deref() })
                .await?;
            if json {
                format::print_json(&topic)?;
            } else {
                match topic.description.as_deref() {
                    Some(d) => println!("topic `{}`: {d}", topic.name),
                    None => println!("cleared the description of `{}`", topic.name),
                }
            }
        }

        TopicCommand::Rename { from, to } => {
            let topic = client.rename_topic(&from, &to).await?;
            if json {
                format::print_json(&topic)?;
            } else {
                println!("renamed `{from}` to `{}`", topic.name);
            }
        }

        TopicCommand::Remove { name, yes } => {
            if !yes && !format::confirm(&format!("Remove topic `{name}` and untag its items?"))? {
                println!("cancelled");
                return Ok(());
            }
            client.remove_topic(&name).await?;
            if json {
                format::print_json(&serde_json::json!({ "removed": name }))?;
            } else {
                println!("removed topic `{name}`");
            }
        }
    }

    Ok(())
}
