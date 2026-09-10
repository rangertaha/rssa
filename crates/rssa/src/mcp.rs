//! `rssa mcp` — the news service as a set of tools an agent can call.
//!
//! This is the [Model Context Protocol] server. It speaks JSON-RPC over stdio,
//! which is what every MCP client (Claude Code, Claude Desktop, an SDK agent)
//! knows how to launch, and every tool it offers is one call against the same
//! HTTP API the CLI uses. It holds no logic and never opens the database, so an
//! agent can do exactly what a person at the terminal can do, no more:
//!
//! ```json
//! { "mcpServers": { "rssa": { "command": "rssa", "args": ["mcp"] } } }
//! ```
//!
//! # Read-only mode
//!
//! `rssa mcp --read-only` serves only the tools that read. The filter is not a
//! second list of names to keep in step — it is the tools' own
//! `readOnlyHint` annotation, which the protocol requires anyway and which
//! clients show to users. A new tool is therefore *excluded* until it says it
//! only reads, which is the safe direction to be wrong in: forgetting the
//! annotation costs a tool in read-only mode, not an agent that can delete
//! feeds when it was told it could not.
//!
//! # Adding a tool
//!
//! Add one method to the `#[tool_router]` block below. Its doc comment becomes
//! the description the agent reads, its argument struct becomes the JSON
//! Schema, and it is routed automatically — there is no registry to update.
//! Two things are on you: annotate it (`read_only_hint` for a reader,
//! `destructive_hint` for anything that removes data), and add a line for it to
//! `docs/mcp.md`, which a test in this file enforces so the reference cannot
//! silently fall behind the server.
//!
//! Argument and result types come from `rssa-core` and `rssa-client` rather
//! than being restated here; a second definition of `ExtractRule` shaped for
//! the schema would drift from the one the daemon stores.
//!
//! [Model Context Protocol]: https://modelcontextprotocol.io

use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerInfo};
use rmcp::{tool, tool_handler, tool_router, ErrorData, ServerHandler, ServiceExt};
use rssa_client::{Client, ClientError, CreateFeed, ObjectQuery, UpdateFeed};
use schemars::JsonSchema;
use serde::Deserialize;

/// Serve the tools on stdin/stdout until the client disconnects.
pub async fn run(client: Client, read_only: bool) -> anyhow::Result<()> {
    // stdout is the protocol. Anything else printed there is a parse error at
    // the other end, so the logs go to stderr — which is also where an MCP
    // client shows them to the user.
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("RSSA_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .try_init();

    let server = if read_only {
        Rssa::read_only(client)
    } else {
        Rssa::new(client)
    };

    let service = server.serve(rmcp::transport::stdio()).await?;
    service.waiting().await?;
    Ok(())
}

/// The MCP server: an API client and the tools that call it.
#[derive(Clone)]
pub struct Rssa {
    client: Client,
    tool_router: ToolRouter<Self>,
}

impl Rssa {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            tool_router: Self::tool_router(),
        }
    }

    /// The same server with every tool that writes removed.
    ///
    /// Removal is driven by the annotation rather than by a list of names, so
    /// this cannot fall out of step with the tools themselves.
    pub fn read_only(client: Client) -> Self {
        let mut tool_router = Self::tool_router();
        let writers: Vec<String> = tool_router
            .list_all()
            .into_iter()
            .filter(|t| !reads_only(t))
            .map(|t| t.name.to_string())
            .collect();
        for name in writers {
            tool_router.remove_route(&name);
        }
        Self {
            client,
            tool_router,
        }
    }
}

/// Whether a tool has declared that it only reads.
///
/// Absent means no: a tool that has not said it is safe is treated as unsafe,
/// so `--read-only` cannot be widened by forgetting an annotation.
fn reads_only(tool: &rmcp::model::Tool) -> bool {
    tool.annotations
        .as_ref()
        .and_then(|a| a.read_only_hint)
        .unwrap_or(false)
}

/// A tool's answer: the same JSON the CLI's `--json` prints.
///
/// One helper rather than a `format!` per tool, because the shape of a tool
/// result is the part an agent parses and twenty hand-rolled ones would differ
/// in the details.
fn ok<T: serde::Serialize>(value: T) -> Result<CallToolResult, ErrorData> {
    let json = serde_json::to_string_pretty(&value)
        .map_err(|e| ErrorData::internal_error(format!("serialising the result: {e}"), None))?;
    Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
}

/// The server's own error, in the terms the protocol has for them.
///
/// A 404 or a 400 is the agent's mistake to correct — a feed it invented, a
/// schedule it mistyped — and `invalid_params` is what tells it to try
/// something else rather than to give up on the server.
fn failed(e: ClientError) -> ErrorData {
    match &e {
        ClientError::Api { status, .. } if (400..500).contains(status) => {
            ErrorData::invalid_params(e.to_string(), None)
        }
        _ => ErrorData::internal_error(e.to_string(), None),
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FeedRef {
    /// The feed's URL, or the id `list_feeds` reported.
    pub feed: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListFeeds {
    /// Only feeds under this host, e.g. `example.com`.
    pub domain: Option<String>,
    /// Only feeds in this state: `new`, `ok`, `error`, `backoff`, `disabled`.
    pub status: Option<String>,
    /// Substring match on the URL or the title.
    pub filter: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CreateFeedArgs {
    /// The feed's URL.
    pub url: String,
    /// Cron expressions or `@macro`s. Defaults to the server's own default.
    pub schedules: Option<Vec<String>>,
    /// Downloader plugins to fetch with; several are merged. Defaults to `feed`.
    pub downloaders: Option<Vec<String>>,
    /// Fetch once immediately rather than waiting for the first scheduled run.
    pub fetch_now: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UpdateFeedArgs {
    /// The feed's URL or id.
    pub feed: String,
    /// Replaces the whole schedule set when given.
    pub schedules: Option<Vec<String>>,
    /// Replaces the whole downloader set when given.
    pub downloaders: Option<Vec<String>>,
    /// Resume or stop scheduling this feed.
    pub enabled: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SetRulesArgs {
    /// The feed's URL or id.
    pub feed: String,
    /// The complete rule set, replacing whatever is stored. A rule with
    /// `rules` beneath it narrows the document for its children and assigns
    /// nothing itself.
    pub rules: Vec<rssa_core::model::ExtractRule>,
    /// Pass `true` with an empty `rules` to remove every rule.
    ///
    /// Deleting a rule set is a thing to say on purpose: an empty list on its
    /// own is far more likely to be an agent that built the array and lost it
    /// than an agent that meant to wipe the feed's extraction rules. The CLI
    /// asks for the same explicitness with `--clear`; this door was added
    /// without it.
    pub clear: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunsArgs {
    /// The feed's URL or id.
    pub feed: String,
    /// How many recent runs to return. Defaults to 20.
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ScanArgs {
    /// A bare host, or any URL on it.
    pub url: String,
    /// Schedules to give whatever is discovered.
    pub schedules: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DomainArgs {
    /// The domain's host, e.g. `example.com`, or its id.
    pub domain: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SetDomainEnabledArgs {
    /// The domain's host or id.
    pub domain: String,
    /// Switches every feed beneath the domain as well.
    pub enabled: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListObjects {
    /// Only objects of this entity type, e.g. `article` or `person`. Omit for
    /// every kind — each object carries its own `kind`, which is how to see
    /// which types are actually in use. A kind no type declares is refused
    /// rather than answered with an empty list, so a typo says so.
    pub kind: Option<String>,
    /// Only objects from this feed (URL or id).
    pub feed: Option<String>,
    /// Only objects tagged with this topic (name, slug or id).
    pub topic: Option<String>,
    /// Only unread objects.
    pub unread: Option<bool>,
    /// Only starred objects.
    pub starred: Option<bool>,
    /// How many to return. Defaults to the server's page size.
    pub limit: Option<usize>,
    /// How many to skip, for paging.
    pub offset: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ObjectRef {
    /// The object's id, as `list_objects` and `search` report it.
    pub object: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SetObjectFlags {
    /// The object's id.
    pub object: String,
    /// Mark read or unread. Omit to leave it alone.
    pub read: Option<bool>,
    /// Star or unstar. Omit to leave it alone.
    pub starred: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchArgs {
    /// Full-text query.
    pub query: String,
    /// Narrow to one topic.
    pub topic: Option<String>,
    /// How many hits. Defaults to 20.
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TopicArgs {
    /// The topic's name, slug or id.
    pub topic: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CreateTopicArgs {
    /// The display name, e.g. `sports`.
    pub name: String,
    /// What the topic is for, in your own words.
    pub description: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RenameTopicArgs {
    /// The topic to rename, by name, slug or id.
    pub from: String,
    /// Its new display name. Objects keep their tag.
    pub to: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListMappings {
    /// `unreviewed` (the queue), `valid` or `invalid`. Omit for every row.
    pub status: Option<String>,
    /// `proposed`, `mapped`, `created` or `none`.
    pub decision: Option<String>,
    /// Only values of this property, e.g. `author`.
    pub property: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MappingRef {
    /// The mapping's id, as `list_mappings` reports it.
    pub mapping: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReviewMapping {
    /// The mapping's id.
    pub mapping: String,
    /// Whether the value names an object. `false` says it names nothing, or
    /// that what the classifier did with it was wrong.
    pub valid: bool,
    /// The object the value names, from the mapping's `candidates` or from
    /// `search`. Give this OR `kind`.
    pub target: Option<String>,
    /// The kind to create an object of, when no object exists for it yet.
    pub kind: Option<String>,
    /// The relationship from the item's kind to the target. Needed only when
    /// the catalog has more than one to the target's kind.
    pub relation: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TagArgs {
    /// The object's id.
    pub object: String,
    /// The topic's name, slug or id. It must already exist.
    pub topic: String,
}

#[tool_router(router = tool_router)]
impl Rssa {
    // ---- reading -------------------------------------------------------

    /// List the tracked feeds, with their schedules, health and item counts.
    #[tool(annotations(read_only_hint = true, title = "List feeds"))]
    async fn list_feeds(
        &self,
        Parameters(args): Parameters<ListFeeds>,
    ) -> Result<CallToolResult, ErrorData> {
        let feeds = self
            .client
            .feeds_filtered(
                args.domain.as_deref(),
                args.status.as_deref(),
                args.filter.as_deref(),
            )
            .await
            .map_err(failed)?;
        ok(feeds)
    }

    /// One feed in full, including its extraction rules and last error.
    #[tool(annotations(read_only_hint = true, title = "Get a feed"))]
    async fn get_feed(
        &self,
        Parameters(args): Parameters<FeedRef>,
    ) -> Result<CallToolResult, ErrorData> {
        ok(self.client.feed(&args.feed).await.map_err(failed)?)
    }

    /// Recent fetches of a feed: when, how long, what came back, what failed.
    #[tool(annotations(read_only_hint = true, title = "Feed run history"))]
    async fn feed_runs(
        &self,
        Parameters(args): Parameters<RunsArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let runs = self
            .client
            .feed_runs(&args.feed, args.limit.unwrap_or(20))
            .await
            .map_err(failed)?;
        ok(runs)
    }

    /// List the sites feeds have been found on.
    #[tool(annotations(read_only_hint = true, title = "List domains"))]
    async fn list_domains(&self) -> Result<CallToolResult, ErrorData> {
        ok(self.client.domains().await.map_err(failed)?)
    }

    /// List stored objects, newest first, narrowed by type, feed, topic or
    /// flag.
    #[tool(annotations(read_only_hint = true, title = "List objects"))]
    async fn list_objects(
        &self,
        Parameters(args): Parameters<ListObjects>,
    ) -> Result<CallToolResult, ErrorData> {
        let objects = self
            .client
            .objects(&ObjectQuery {
                kind: args.kind,
                feed: args.feed,
                topic: args.topic,
                unread: args.unread.unwrap_or(false),
                starred: args.starred.unwrap_or(false),
                limit: args.limit.unwrap_or(0),
                offset: args.offset.unwrap_or(0),
            })
            .await
            .map_err(failed)?;
        ok(objects)
    }

    /// One object in full, with its properties, topics and provenance.
    #[tool(annotations(read_only_hint = true, title = "Get an object"))]
    async fn get_object(
        &self,
        Parameters(args): Parameters<ObjectRef>,
    ) -> Result<CallToolResult, ErrorData> {
        ok(self.client.object(&args.object).await.map_err(failed)?)
    }

    /// Full-text search across stored objects, ranked, optionally within a
    /// topic.
    #[tool(annotations(read_only_hint = true, title = "Search objects"))]
    async fn search(
        &self,
        Parameters(args): Parameters<SearchArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let hits = self
            .client
            .search(&args.query, args.topic.as_deref(), args.limit.unwrap_or(20))
            .await
            .map_err(failed)?;
        ok(hits)
    }

    /// List the topic vocabulary: names, slugs and descriptions.
    #[tool(annotations(read_only_hint = true, title = "List topics"))]
    async fn list_topics(&self) -> Result<CallToolResult, ErrorData> {
        ok(self.client.topics().await.map_err(failed)?)
    }

    /// List the downloader, stage and exporter plugins this server has.
    #[tool(annotations(read_only_hint = true, title = "List plugins"))]
    async fn list_plugins(&self) -> Result<CallToolResult, ErrorData> {
        ok(self.client.plugins().await.map_err(failed)?)
    }

    /// Counts, queue depths and health for the running daemon.
    #[tool(annotations(read_only_hint = true, title = "Server stats"))]
    async fn stats(&self) -> Result<CallToolResult, ErrorData> {
        ok(self.client.stats().await.map_err(failed)?)
    }

    /// The review queue: values items carried (a byline, a publisher, a
    /// place) and what the classifier made of each — linked to an object,
    /// made into one, or proposed with the nearest candidates for you to
    /// decide. Reviewing with `review_mapping` is how the classifier learns.
    #[tool(annotations(read_only_hint = true, title = "List mappings"))]
    async fn list_mappings(
        &self,
        Parameters(args): Parameters<ListMappings>,
    ) -> Result<CallToolResult, ErrorData> {
        let decision = match args.decision.as_deref() {
            Some(d) => Some(rssa_core::model::MappingDecision::parse(d).ok_or_else(|| {
                ErrorData::invalid_params(
                    "decision must be proposed, mapped, created or none".to_string(),
                    None,
                )
            })?),
            None => None,
        };
        let rows = self
            .client
            .mappings(&rssa_core::model::MappingFilter {
                status: args.status,
                decision,
                property: args.property,
                limit: args.limit.unwrap_or(50),
                offset: args.offset.unwrap_or(0),
            })
            .await
            .map_err(failed)?;
        ok(rows)
    }

    /// One mapping in full: the value, where it was seen, the topics it was
    /// seen with, the nearest objects with their similarity, and what the
    /// classifier predicted.
    #[tool(annotations(read_only_hint = true, title = "Get a mapping"))]
    async fn get_mapping(
        &self,
        Parameters(args): Parameters<MappingRef>,
    ) -> Result<CallToolResult, ErrorData> {
        ok(self.client.mapping(&args.mapping).await.map_err(failed)?)
    }

    /// The classifier's models — trained or not, on how many reviews, how
    /// accurate held-out — and the size of the review queue.
    #[tool(annotations(read_only_hint = true, title = "Classifier status"))]
    async fn classifier(&self) -> Result<CallToolResult, ErrorData> {
        ok(self.client.classifier().await.map_err(failed)?)
    }

    // ---- writing -------------------------------------------------------

    /// Track a new feed.
    #[tool(annotations(
        read_only_hint = false,
        destructive_hint = false,
        title = "Track a feed"
    ))]
    async fn create_feed(
        &self,
        Parameters(args): Parameters<CreateFeedArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let feed = self
            .client
            .create_feed(&CreateFeed {
                url: args.url,
                schedules: args.schedules.unwrap_or_default(),
                downloaders: args.downloaders.unwrap_or_default(),
                fetch_now: args.fetch_now.unwrap_or(false),
                ..Default::default()
            })
            .await
            .map_err(failed)?;
        ok(feed)
    }

    /// Change a feed's schedules, downloaders or enabled state. Each list
    /// given replaces the whole set.
    #[tool(annotations(
        read_only_hint = false,
        destructive_hint = false,
        idempotent_hint = true,
        title = "Update a feed"
    ))]
    async fn update_feed(
        &self,
        Parameters(args): Parameters<UpdateFeedArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        // An empty list is not "no schedules" — the server would take it as a
        // replacement and leave the feed with nothing to run on. The CLI reads
        // an empty `-s` as "not given"; this door must not differ.
        if args.schedules.as_ref().is_some_and(Vec::is_empty)
            || args.downloaders.as_ref().is_some_and(Vec::is_empty)
        {
            return Err(ErrorData::invalid_params(
                "an empty `schedules` or `downloaders` list would leave the                  feed with none. Omit the field to leave it alone."
                    .to_string(),
                None,
            ));
        }

        let feed = self
            .client
            .update_feed(
                &args.feed,
                &UpdateFeed {
                    schedules: args.schedules,
                    downloaders: args.downloaders,
                    enabled: args.enabled,
                    ..Default::default()
                },
            )
            .await
            .map_err(failed)?;
        ok(feed)
    }

    /// Replace a feed's extraction rules — where each field's real value is
    /// when the feed puts it inside HTML. Every expression is compiled before
    /// anything is stored.
    #[tool(annotations(
        read_only_hint = false,
        destructive_hint = false,
        idempotent_hint = true,
        title = "Set extraction rules"
    ))]
    async fn set_feed_rules(
        &self,
        Parameters(args): Parameters<SetRulesArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        if args.rules.is_empty() && args.clear != Some(true) {
            return Err(ErrorData::invalid_params(
                "no rules given. To remove every rule from this feed, send                  `clear: true` as well — an empty list on its own is refused                  because it is more often a lost array than a deletion."
                    .to_string(),
                None,
            ));
        }

        let feed = self
            .client
            .update_feed(
                &args.feed,
                &UpdateFeed {
                    extract_rules: Some(args.rules),
                    ..Default::default()
                },
            )
            .await
            .map_err(failed)?;
        ok(feed)
    }

    /// Fetch a feed now, ignoring its schedule and any backoff.
    #[tool(annotations(read_only_hint = false, destructive_hint = false, title = "Fetch now"))]
    async fn fetch_feed(
        &self,
        Parameters(args): Parameters<FeedRef>,
    ) -> Result<CallToolResult, ErrorData> {
        ok(self.client.fetch_feed(&args.feed).await.map_err(failed)?)
    }

    /// Stop tracking a feed. Objects only this feed found go with it; an
    /// object another feed also found, or one an article elsewhere still
    /// links to, stays.
    #[tool(annotations(
        read_only_hint = false,
        destructive_hint = true,
        title = "Remove a feed"
    ))]
    async fn remove_feed(
        &self,
        Parameters(args): Parameters<FeedRef>,
    ) -> Result<CallToolResult, ErrorData> {
        self.client.remove_feed(&args.feed).await.map_err(failed)?;
        ok(serde_json::json!({ "removed": args.feed }))
    }

    /// Discover the feeds a site advertises and track them.
    #[tool(annotations(
        read_only_hint = false,
        destructive_hint = false,
        title = "Scan a site"
    ))]
    async fn scan_domain(
        &self,
        Parameters(args): Parameters<ScanArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let result = self
            .client
            .scan(&args.url, &args.schedules.unwrap_or_default())
            .await
            .map_err(failed)?;
        ok(result)
    }

    /// Enable or disable a whole site, and every feed beneath it.
    #[tool(annotations(
        read_only_hint = false,
        destructive_hint = false,
        idempotent_hint = true,
        title = "Switch a domain"
    ))]
    async fn set_domain_enabled(
        &self,
        Parameters(args): Parameters<SetDomainEnabledArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let domain = self
            .client
            .set_domain_enabled(&args.domain, args.enabled)
            .await
            .map_err(failed)?;
        ok(domain)
    }

    /// Remove a site and every feed beneath it. Objects only those feeds
    /// found go with them; one another site also found stays.
    #[tool(annotations(
        read_only_hint = false,
        destructive_hint = true,
        title = "Remove a domain"
    ))]
    async fn remove_domain(
        &self,
        Parameters(args): Parameters<DomainArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.client
            .remove_domain(&args.domain)
            .await
            .map_err(failed)?;
        ok(serde_json::json!({ "removed": args.domain }))
    }

    /// Mark an object read or unread, starred or not. The two are independent.
    #[tool(annotations(
        read_only_hint = false,
        destructive_hint = false,
        idempotent_hint = true,
        title = "Flag an object"
    ))]
    async fn set_object_flags(
        &self,
        Parameters(args): Parameters<SetObjectFlags>,
    ) -> Result<CallToolResult, ErrorData> {
        let object = self
            .client
            .set_object_flags(&args.object, args.read, args.starred)
            .await
            .map_err(failed)?;
        ok(object)
    }

    /// Say what a value means. `valid` with a `target` links every object
    /// that carried the value to it; `valid` with a `kind` (and a `relation`
    /// if the catalog has several) creates the object first; `valid: false`
    /// says the value names nothing, and takes back an edge the classifier
    /// made. Refused, with the reason, when the catalog cannot apply it.
    #[tool(annotations(
        read_only_hint = false,
        destructive_hint = false,
        title = "Review a mapping"
    ))]
    async fn review_mapping(
        &self,
        Parameters(args): Parameters<ReviewMapping>,
    ) -> Result<CallToolResult, ErrorData> {
        let review = rssa_core::model::Review {
            valid: args.valid,
            target: args.target.map(rssa_core::model::ObjectId::new),
            kind: args.kind,
            relation: args.relation,
        };
        ok(self
            .client
            .review_mapping(&args.mapping, &review)
            .await
            .map_err(failed)?)
    }

    /// Refit the classifier on every reviewed mapping. Each model is scored
    /// held-out and replaces the live one only if it is not worse; the
    /// result says what happened to each.
    #[tool(annotations(
        read_only_hint = false,
        destructive_hint = false,
        idempotent_hint = true,
        title = "Train the classifier"
    ))]
    async fn train_classifier(&self) -> Result<CallToolResult, ErrorData> {
        ok(self.client.train_classifier().await.map_err(failed)?)
    }

    /// Put a topic on an object.
    #[tool(annotations(
        read_only_hint = false,
        destructive_hint = false,
        idempotent_hint = true,
        title = "Tag an object"
    ))]
    async fn tag_object(
        &self,
        Parameters(args): Parameters<TagArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.client
            .tag_object(&args.object, &args.topic)
            .await
            .map_err(failed)?;
        ok(serde_json::json!({ "object": args.object, "topic": args.topic, "tagged": true }))
    }

    /// Take a topic off an object.
    #[tool(annotations(
        read_only_hint = false,
        destructive_hint = false,
        idempotent_hint = true,
        title = "Untag an object"
    ))]
    async fn untag_object(
        &self,
        Parameters(args): Parameters<TagArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.client
            .untag_object(&args.object, &args.topic)
            .await
            .map_err(failed)?;
        ok(serde_json::json!({ "object": args.object, "topic": args.topic, "tagged": false }))
    }

    /// Add a topic to the vocabulary. Nothing derives topics; they are applied
    /// by hand, or by you.
    #[tool(annotations(
        read_only_hint = false,
        destructive_hint = false,
        title = "Create a topic"
    ))]
    async fn create_topic(
        &self,
        Parameters(args): Parameters<CreateTopicArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let topic = self
            .client
            .create_topic(&args.name, args.description.as_deref())
            .await
            .map_err(failed)?;
        ok(topic)
    }

    /// Change what a topic says it is for. Omit the description to clear it.
    #[tool(annotations(
        read_only_hint = false,
        destructive_hint = false,
        idempotent_hint = true,
        title = "Describe a topic"
    ))]
    async fn describe_topic(
        &self,
        Parameters(args): Parameters<CreateTopicArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let topic = self
            .client
            .describe_topic(&args.name, args.description.as_deref())
            .await
            .map_err(failed)?;
        ok(topic)
    }

    /// Rename a topic. The objects tagged with it keep their tag.
    #[tool(annotations(
        read_only_hint = false,
        destructive_hint = false,
        title = "Rename a topic"
    ))]
    async fn rename_topic(
        &self,
        Parameters(args): Parameters<RenameTopicArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        let topic = self
            .client
            .rename_topic(&args.from, &args.to)
            .await
            .map_err(failed)?;
        ok(topic)
    }

    /// Delete a topic and take it off every object carrying it.
    #[tool(annotations(
        read_only_hint = false,
        destructive_hint = true,
        title = "Remove a topic"
    ))]
    async fn remove_topic(
        &self,
        Parameters(args): Parameters<TopicArgs>,
    ) -> Result<CallToolResult, ErrorData> {
        self.client
            .remove_topic(&args.topic)
            .await
            .map_err(failed)?;
        ok(serde_json::json!({ "removed": args.topic }))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Rssa {
    fn get_info(&self) -> ServerInfo {
        ServerInfo::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("rssa", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "rssa is a global news service. Feeds are fetched on a schedule and \
                 what they yield is stored as typed OBJECTS — an `article` by \
                 default, and whatever else the entity catalog declares. \
                 `search` and `list_objects` are how you read them, `list_feeds` \
                 and `create_feed` how you manage what is tracked. Topics are \
                 tags applied by hand — nothing derives them, so `create_topic` \
                 and `tag_object` are how an object gets one. Objects and feeds \
                 are addressable by id, and feeds by URL as well.",
            )
    }
}
