//! `rssa mapping …` — the review queue.
//!
//! A mapping is one value an item carried and what the classifier made of
//! it. Reviewing is how the classifier learns: `review <id> --valid --kind
//! writer` creates the object the value names; `--valid --target <object>`
//! picks an existing one; `--invalid` says it names nothing, or that what
//! the classifier did was wrong.

use super::format;
use anyhow::Result;
use clap::Subcommand;
use rssa_client::Client;
use rssa_core::model::{MappingDecision, MappingFilter, ObjectId, Review};

#[derive(Debug, Subcommand)]
pub enum MappingCommand {
    /// List the queue, most recently touched first.
    List {
        /// `unreviewed` (the default), `valid`, `invalid`, or `all`.
        #[arg(long, default_value = "unreviewed")]
        status: String,

        /// Only rows the classifier decided this way: proposed, mapped,
        /// created or none.
        #[arg(long)]
        decision: Option<String>,

        /// Only values of this property.
        #[arg(long)]
        property: Option<String>,

        #[arg(long, default_value_t = 50)]
        limit: usize,

        #[arg(long, default_value_t = 0)]
        offset: usize,
    },

    /// One mapping in full, with its candidates.
    Show {
        /// The mapping id, as `rssa mapping list` prints it.
        id: String,
    },

    /// Say what a value means, or that it means nothing.
    Review {
        /// The mapping id.
        id: String,

        /// The value does name an object — say which with --target, or
        /// what to create with --kind.
        #[arg(long, conflicts_with = "invalid")]
        valid: bool,

        /// The value names nothing, or the classifier's answer was wrong.
        #[arg(long, conflicts_with = "valid")]
        invalid: bool,

        /// The object the value names.
        #[arg(long, value_name = "OBJECT-ID", conflicts_with = "kind")]
        target: Option<String>,

        /// The kind to create an object of, when none exists yet.
        #[arg(long, value_name = "TYPE")]
        kind: Option<String>,

        /// The relationship from the item's kind. Needed only when the
        /// catalog has more than one to the target's kind.
        #[arg(long, value_name = "NAME")]
        relation: Option<String>,
    },
}

pub async fn run(client: &Client, command: MappingCommand, json: bool) -> Result<()> {
    match command {
        MappingCommand::List {
            status,
            decision,
            property,
            limit,
            offset,
        } => {
            let decision = match decision.as_deref() {
                Some(d) => Some(MappingDecision::parse(d).ok_or_else(|| {
                    anyhow::anyhow!("--decision must be proposed, mapped, created or none")
                })?),
                None => None,
            };
            let filter = MappingFilter {
                status: (status != "all").then_some(status),
                decision,
                property,
                limit,
                offset,
            };
            let rows = client.mappings(&filter).await?;
            if json {
                format::print_json(&rows)?;
            } else {
                format::print_mappings(&rows);
            }
        }

        MappingCommand::Show { id } => {
            let mapping = client.mapping(&id).await?;
            if json {
                format::print_json(&mapping)?;
            } else {
                format::print_mapping(&mapping);
            }
        }

        MappingCommand::Review {
            id,
            valid,
            invalid,
            target,
            kind,
            relation,
        } => {
            if !valid && !invalid {
                anyhow::bail!("say --valid or --invalid");
            }
            let review = Review {
                valid,
                target: target.map(ObjectId::new),
                kind,
                relation,
            };
            let mapping = client.review_mapping(&id, &review).await?;
            if json {
                format::print_json(&mapping)?;
            } else {
                format::print_mapping(&mapping);
            }
        }
    }
    Ok(())
}
