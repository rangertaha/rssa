//! `rssa topic …`

use super::format;
use anyhow::Result;
use clap::Subcommand;
use rssa_client::Client;
use rssa_core::model::{TopicField, TopicRule, TopicRuleKind};

#[derive(Debug, Subcommand)]
pub enum TopicCommand {
    /// List topics and their rules.
    List,

    /// Create a topic.
    Create {
        /// The topic name.
        name: String,

        /// A keyword an item must contain. Repeatable.
        #[arg(short = 'r', long = "rule", value_name = "TEXT")]
        rule: Vec<String>,

        /// A regular expression an item must match. Repeatable.
        #[arg(short = 'e', long = "regex", value_name = "PATTERN")]
        regex: Vec<String>,
    },

    /// Replace a topic's rules.
    Update {
        /// The topic name.
        name: String,

        #[arg(short = 'r', long = "rule", value_name = "TEXT")]
        rule: Vec<String>,

        #[arg(short = 'e', long = "regex", value_name = "PATTERN")]
        regex: Vec<String>,

        /// Remove every rule, leaving the topic manual-only.
        ///
        /// Refused alongside `-r`/`-e` rather than quietly winning over them:
        /// `topic update sports --clear -r football` reads like "replace the
        /// rules with this one" and used to discard the `-r` without a word.
        #[arg(long, conflicts_with_all = ["rule", "regex"])]
        clear: bool,
    },

    /// Rename a topic, keeping every item already tagged with it.
    Rename {
        /// Current name.
        from: String,
        /// New name.
        to: String,
    },

    /// Apply topic rules to items already stored.
    ///
    /// The pipeline tags items as they arrive, so a rule created today does not
    /// reach yesterday's items. This walks what is stored and applies the rules
    /// to it. Names one or more topics, or every topic if given none.
    Apply {
        /// Topics to apply. Omit for all of them.
        names: Vec<String>,
    },

    /// Delete a topic and untag its items.
    Remove {
        /// The topic name.
        name: String,

        #[arg(short = 'y', long)]
        yes: bool,
    },
}

/// Build rules from the repeatable flags.
fn rules(keywords: Vec<String>, patterns: Vec<String>) -> Vec<TopicRule> {
    keywords
        .into_iter()
        .map(|pattern| TopicRule {
            field: TopicField::Any,
            kind: TopicRuleKind::Contains,
            pattern,
        })
        .chain(patterns.into_iter().map(|pattern| TopicRule {
            field: TopicField::Any,
            kind: TopicRuleKind::Regex,
            pattern,
        }))
        .collect()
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

        TopicCommand::Create { name, rule, regex } => {
            let topic = client.create_topic(&name, rules(rule, regex)).await?;
            if json {
                format::print_json(&topic)?;
            } else {
                println!(
                    "created topic `{}` with {} rule(s)",
                    topic.name,
                    topic.rules.len()
                );
            }
        }

        TopicCommand::Update {
            name,
            rule,
            regex,
            clear,
        } => {
            let new_rules = if clear {
                Vec::new()
            } else {
                rules(rule, regex)
            };
            if new_rules.is_empty() && !clear {
                anyhow::bail!(
                    "nothing to update — pass -r/--rule, -e/--regex, or --clear to remove every rule"
                );
            }
            let topic = client.update_topic(&name, new_rules).await?;
            if json {
                format::print_json(&topic)?;
            } else {
                println!(
                    "topic `{}` now has {} rule(s)",
                    topic.name,
                    topic.rules.len()
                );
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

        TopicCommand::Apply { names } => {
            let report = client.retag(&names).await?;
            if json {
                format::print_json(&serde_json::json!({
                    "scanned": report.scanned,
                    "tagged": report.tagged,
                    "topics": report.topics,
                }))?;
            } else if report.topics.is_empty() {
                println!("no topics to apply — create one with `rssa topic create <name>`");
            } else {
                println!(
                    "applied {} to {} stored item(s); {} newly tagged",
                    report.topics.join(", "),
                    report.scanned,
                    report.tagged
                );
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
