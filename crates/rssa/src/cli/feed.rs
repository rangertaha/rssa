//! `rssa feed …`

use super::format;
use anyhow::Result;
use clap::Subcommand;
use rssa_client::{Client, CreateFeed, UpdateFeed};

#[derive(Debug, Subcommand)]
pub enum FeedCommand {
    /// List tracked feeds.
    List {
        /// Only feeds under this domain.
        #[arg(long, value_name = "HOST")]
        domain: Option<String>,

        /// Only feeds in this state: new, ok, error, backoff, disabled.
        #[arg(long, value_name = "STATE")]
        status: Option<String>,

        /// Substring match on the URL or title.
        #[arg(long, value_name = "TEXT")]
        filter: Option<String>,
    },

    /// Track a new feed.
    Create {
        /// The feed URL.
        url: String,

        /// Cron expression or @macro. Repeat for several schedules.
        #[arg(short = 's', long = "schedule", value_name = "EXPR")]
        schedule: Vec<String>,

        /// Downloader plugin to use. Repeat to fan out and merge the results.
        #[arg(short = 'd', long = "downloader", value_name = "NAME")]
        downloader: Vec<String>,

        /// Fetch immediately rather than waiting for the first scheduled run.
        #[arg(long)]
        now: bool,
    },

    /// Change a feed. Repeating -s replaces the whole schedule set.
    Update {
        /// The feed URL, or its id.
        url: String,

        #[arg(short = 's', long = "schedule", value_name = "EXPR")]
        schedule: Vec<String>,

        #[arg(short = 'd', long = "downloader", value_name = "NAME")]
        downloader: Vec<String>,

        /// Resume scheduling this feed.
        #[arg(long, conflicts_with = "disable")]
        enable: bool,

        /// Stop scheduling this feed without deleting it or its items.
        #[arg(long, conflicts_with = "enable")]
        disable: bool,
    },

    /// Stop tracking a feed and delete its items.
    Remove {
        /// The feed URL, or its id.
        url: String,

        /// Do not ask for confirmation.
        #[arg(short = 'y', long)]
        yes: bool,
    },

    /// Discover the feeds and URIs beneath a domain.
    Scan {
        /// A bare host, or any URL on it.
        url: String,

        #[arg(short = 's', long = "schedule", value_name = "EXPR")]
        schedule: Vec<String>,
    },

    /// Fetch a feed now, ignoring its schedule and any backoff.
    Fetch {
        /// The feed URL, or its id.
        url: String,
    },

    /// Show recent fetches of a feed.
    Runs {
        /// The feed URL, or its id.
        url: String,

        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
}

pub async fn run(client: &Client, command: FeedCommand, json: bool) -> Result<()> {
    match command {
        FeedCommand::List {
            domain,
            status,
            filter,
        } => {
            let feeds = client
                .feeds_filtered(domain.as_deref(), status.as_deref(), filter.as_deref())
                .await?;
            if json {
                format::print_json(&feeds)?;
            } else {
                // An empty result means something different when the caller
                // narrowed the list — and the server does not validate
                // `?status=`, so a typo produces an empty list rather than an
                // error.
                let narrowed = domain.is_some() || status.is_some() || filter.is_some();
                format::print_feeds_filtered(&feeds, narrowed);
            }
        }

        FeedCommand::Create {
            url,
            schedule,
            downloader,
            now,
        } => {
            let feed = client
                .create_feed(&CreateFeed {
                    url,
                    schedules: schedule,
                    downloaders: downloader,
                    fetch_now: now,
                    ..Default::default()
                })
                .await?;

            if json {
                format::print_json(&feed)?;
            } else {
                println!(
                    "tracking {} on {} via {}",
                    feed.url,
                    format::join(&feed.schedules),
                    format::join(&feed.downloaders)
                );
            }
        }

        FeedCommand::Update {
            url,
            schedule,
            downloader,
            enable,
            disable,
        } => {
            let request = UpdateFeed {
                // An empty vec means "not given"; a non-empty one replaces the set.
                schedules: (!schedule.is_empty()).then_some(schedule),
                downloaders: (!downloader.is_empty()).then_some(downloader),
                enabled: enable.then_some(true).or(disable.then_some(false)),
                title: None,
            };

            if request.schedules.is_none()
                && request.downloaders.is_none()
                && request.enabled.is_none()
            {
                anyhow::bail!(
                    "nothing to update — pass -s/--schedule, -d/--downloader, --enable or --disable"
                );
            }

            let feed = client.update_feed(&url, &request).await?;
            if json {
                format::print_json(&feed)?;
            } else {
                println!(
                    "{} is now {} on {}",
                    feed.url,
                    if feed.enabled { "enabled" } else { "disabled" },
                    format::join(&feed.schedules)
                );
            }
        }

        FeedCommand::Remove { url, yes } => {
            // Deleting a feed deletes its items too, so say so before doing it.
            if !yes {
                let feed = client.feed(&url).await?;
                if !format::confirm(&format!(
                    "Remove {} and its {} stored item(s)?",
                    feed.url, feed.item_count
                ))? {
                    println!("cancelled");
                    return Ok(());
                }
            }
            client.remove_feed(&url).await?;
            if json {
                format::print_json(&serde_json::json!({ "removed": url }))?;
            } else {
                println!("removed {url}");
            }
        }

        FeedCommand::Scan { url, schedule } => {
            let result = client.scan(&url, &schedule).await?;
            if json {
                format::print_json(&result)?;
            } else {
                println!("scanning {url} — discovered feeds will appear in `rssa feed list`");
            }
        }

        FeedCommand::Fetch { url } => {
            let queued = client.fetch_feed(&url).await?;
            if json {
                format::print_json(&queued)?;
            } else {
                println!("queued a fetch of {url}");
            }
        }

        FeedCommand::Runs { url, limit } => {
            let runs = client.feed_runs(&url, limit).await?;
            if json {
                format::print_json(&runs)?;
            } else {
                format::print_runs(&runs);
            }
        }
    }

    Ok(())
}
