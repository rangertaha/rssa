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

    /// Stop tracking a feed and delete the objects only it found.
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

    /// Show or set a feed's extraction rules.
    ///
    /// Rules say where a field's real value is when the feed's own is HTML —
    /// a CSS selector, an XPath expression or a regex, per field, nested when
    /// the data is. See `docs/pipeline.md`.
    Rules {
        /// The feed's URL or id.
        url: String,

        /// Read the rules from a TOML file, replacing whatever is stored.
        #[arg(long, value_name = "FILE")]
        from: Option<std::path::PathBuf>,

        /// Remove every rule.
        #[arg(long, conflicts_with = "from")]
        clear: bool,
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
                extract_rules: None,
                config: None,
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
            // Deleting a feed deletes the objects nothing else holds, so say
            // so before doing it. The count is what this feed found; a story
            // another feed also carries survives the deletion.
            if !yes {
                let feed = client.feed(&url).await?;
                if !format::confirm(&format!(
                    "Remove {} and the objects only it found (it found {})?",
                    feed.url, feed.object_count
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

        FeedCommand::Rules { url, from, clear } => {
            // No `--from` and no `--clear` is a read. That is the common case,
            // and making it the default means the rules can be inspected
            // without a flag that could be mistyped into a write.
            let replacement = match (&from, clear) {
                (Some(path), _) => Some(read_rules(path)?),
                (None, true) => Some(Vec::new()),
                (None, false) => None,
            };

            let feed = match replacement {
                Some(rules) => {
                    client
                        .update_feed(
                            &url,
                            &UpdateFeed {
                                extract_rules: Some(rules),
                                ..Default::default()
                            },
                        )
                        .await?
                }
                None => client.feed(&url).await?,
            };

            if json {
                format::print_json(&feed.extract_rules)?;
            } else {
                println!("{}", feed.url);
                format::print_extract_rules(&feed.extract_rules);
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

/// The rules in a TOML file.
///
/// The file is a list of rules, each `field`, `type` and `value`, with `rules`
/// for the ones asked of what this one matched:
///
/// ```toml
/// [[rules]]
/// field = "title"
/// type  = "css"
/// value = "article.post h1"
///
/// # A rule with children narrows and assigns nothing itself.
/// [[rules]]
/// type  = "css"
/// value = "article.post"
///
///   [[rules.rules]]
///   field = "author"
///   type  = "css"
///   value = ".byline"
/// ```
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RulesFile {
    /// `rule` is accepted too, because `[[rule]]` is the spelling people reach
    /// for first and a silently empty rule set is the worst answer available.
    #[serde(default, alias = "rule")]
    rules: Vec<rssa_core::model::ExtractRule>,
}

fn read_rules(path: &std::path::Path) -> Result<Vec<rssa_core::model::ExtractRule>> {
    use anyhow::Context;
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let file: RulesFile =
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;

    // A file with no rules in it parses perfectly and would replace the whole
    // set with nothing — the same destruction `--clear` asks for by name,
    // reached by a truncated edit or a mistyped table header, with the same
    // output afterwards. Deleting a rule set is a thing to say on purpose.
    if file.rules.is_empty() {
        anyhow::bail!(
            "{} defines no rules. Rules are written as `[[rules]]` tables; \
             if you meant to remove the feed's rules, say `--clear`.",
            path.display()
        );
    }

    Ok(file.rules)
}
