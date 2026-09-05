//! `rssa domain …`

use super::format;
use anyhow::Result;
use clap::Subcommand;
use rssa_client::Client;

#[derive(Debug, Subcommand)]
pub enum DomainCommand {
    /// List domains with their feed and item totals.
    List,

    /// Discover the feeds and URIs beneath a domain.
    ///
    /// The same call as `rssa feed scan`, which reads better when you are
    /// thinking in feeds; this one reads better when you are thinking in sites.
    Scan {
        /// A bare host, or any URL on it.
        host: String,

        #[arg(short = 's', long = "schedule", value_name = "EXPR")]
        schedule: Vec<String>,
    },

    /// Stop tracking a domain, deleting every feed beneath it.
    Remove {
        /// The host, or the domain's id.
        host: String,

        /// Do not ask for confirmation.
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

pub async fn run(client: &Client, command: DomainCommand, json: bool) -> Result<()> {
    match command {
        DomainCommand::List => {
            // Two calls because the totals are per-feed facts: the domains
            // record supplies the hosts, the feed list supplies the counts.
            let domains = client.domains().await?;
            if json {
                format::print_json(&domains)?;
            } else {
                format::print_domains(&domains, &client.feeds().await?);
            }
        }

        DomainCommand::Scan { host, schedule } => {
            let result = client.scan(&host, &schedule).await?;
            if json {
                format::print_json(&result)?;
            } else {
                println!("scanning {host} — discovered feeds will appear in `rssa feed list`");
            }
        }

        DomainCommand::Remove { host, yes } => {
            // Removing a domain takes every feed under it, which is a much
            // bigger deletion than `rssa feed remove` — so count them first and
            // say the number out loud.
            if !yes {
                let domain = client
                    .domains()
                    .await?
                    .into_iter()
                    .find(|d| d.host == host || d.id.as_str() == host);

                let feeds = match &domain {
                    Some(domain) => client
                        .feeds()
                        .await?
                        .iter()
                        .filter(|f| f.domain == domain.id.as_str())
                        .count(),
                    // Let the server be the one to say it does not exist; it
                    // resolves hosts more forgivingly than an equality test.
                    None => 0,
                };

                if !format::confirm(&format!("Remove {host} and its {feeds} feed(s)?"))? {
                    println!("cancelled");
                    return Ok(());
                }
            }

            client.remove_domain(&host).await?;
            println!("removed {host}");
        }
    }

    Ok(())
}
