//! `rssa seed --from <file>` — turn a published feed directory into a portable
//! export.
//!
//! # Why this is a generator and not a checked-in file
//!
//! The intent is for rssa to ship knowing about the world's news sites. Two
//! thousand domains with live feed URLs cannot come from anybody's memory:
//! **a generated URL that 404s is worse than an empty database**, because it
//! looks like a tracked feed and fails on every poll for ever, charging the
//! publisher's backoff curve for a mistake of ours.
//!
//! So the list is *data*, ingested from a real directory, and this is the
//! program that ingests it. The output is an ordinary portable export — the
//! same format `rssa export` writes and `rssa import` reads — so a seed is
//! reviewable as a diff, versionable as a file, and applied through exactly one
//! code path. There is no second importer to keep in step.
//!
//! # Seeded disabled
//!
//! Every URI comes out `enabled = false`. Two thousand feeds scheduled on first
//! launch would fire thousands of requests before the user has chosen anything,
//! and the per-host limiter does not help when every host is different. `rssa
//! feed update <url> --enable`, or `--enabled` here, is the deliberate act.
//!
//! # Verification
//!
//! `--verify` fetches each feed once and keeps only the ones that parse. It is
//! slow and it is the whole point: a directory is a snapshot of somebody else's
//! research, and a proportion of any such list is dead. Without it the seed
//! ships that proportion as tracked feeds.

use anyhow::{Context, Result};
use clap::Args;
use rssa_core::portable::{DomainRecord, Header, Record, UriRecord};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use url::Url;

/// One publication, as any of the input formats describes it.
#[derive(Debug)]
struct Entry {
    /// The publication's own name — `BBC News`, not `feeds.bbci.co.uk`.
    name: String,
    feed: Url,
    /// BCP-47, when the directory says. Absent is unknown, which is not English.
    lang: Option<String>,
    /// ISO 3166-1 alpha-3, when the directory is organised by country.
    country: Option<String>,
}

/// What to ingest, and how.
///
/// A struct rather than eight positional arguments: clap fills it, `main`
/// passes it whole, and the next flag is a named field instead of a ninth
/// thing to get in the right order.
#[derive(Debug, Args)]
pub struct SeedArgs {
    /// A feed directory to ingest. Repeatable.
    ///
    /// Several sources merge into one export, deduplicated by feed URL: a wire
    /// service appears in every directory that lists it, and `uri.url` is
    /// UNIQUE, so a duplicate would be refused on import and counted as
    /// skipped. Dropping it here means the report says what actually happened.
    #[arg(long, value_name = "FILE")]
    pub from: Vec<PathBuf>,

    /// A list of URLs whose HOSTS are news sites — article URLs, a crawl log,
    /// anything.
    ///
    /// Their hosts become domains with no feed, tagged `no-feed`, which is what
    /// `rssa domain scan` turns into feeds. The URLs themselves are individual
    /// stories: polling one on a schedule would fetch the same unchanging page
    /// for ever.
    #[arg(long, value_name = "FILE")]
    pub sites: Option<PathBuf>,

    /// Write here instead of standard output.
    #[arg(long, short, value_name = "FILE")]
    pub out: Option<PathBuf>,

    /// Enable the seeded feeds. Off by default: thousands of feeds scheduled on
    /// first launch would fire thousands of requests before the user has chosen
    /// anything.
    #[arg(long)]
    pub enabled: bool,

    /// Take only the first N feeds, for a smaller seed.
    #[arg(long, value_name = "N")]
    pub limit: Option<usize>,

    /// Schedule to give each feed.
    #[arg(long, default_value = "@hourly")]
    pub schedule: String,

    /// Fetch each feed once and drop the ones that do not parse.
    ///
    /// Slow, and the point: a directory is a snapshot of somebody else's
    /// research, and a proportion of any such list is dead.
    #[arg(long)]
    pub verify: bool,

    /// How many feeds to verify at once.
    #[arg(long, default_value_t = 16)]
    pub concurrency: usize,
}

pub async fn run(args: SeedArgs) -> Result<()> {
    let SeedArgs {
        from,
        sites,
        out,
        enabled,
        limit,
        schedule,
        verify,
        concurrency,
    } = args;
    let mut entries = Vec::new();
    for path in &from {
        let found = read(path)?;
        eprintln!(
            "{}: {} feed url(s) across {} publication(s)",
            path.display(),
            found.len(),
            found
                .iter()
                .map(|e| e.name.as_str())
                .collect::<std::collections::BTreeSet<_>>()
                .len()
        );
        entries.extend(found);
    }

    // Sites, which are not feeds. A list of article URLs identifies the
    // publishers rssa should know about; the URLs themselves are individual
    // stories and polling one on a schedule would fetch the same page for ever.
    // So they become DOMAINS with no URI, which is what `rssa domain scan`
    // exists to turn into feeds.
    let known_sites = match &sites {
        Some(path) => {
            let hosts = read_hosts(path)?;
            eprintln!("{}: {} unique host(s)", path.display(), hosts.len());
            hosts
        }
        None => Vec::new(),
    };

    if from.is_empty() && sites.is_none() {
        anyhow::bail!("nothing to read: pass --from, --sites, or both");
    }

    let mut entries = dedupe(entries);
    if let Some(limit) = limit {
        entries.truncate(limit);
    }

    let entries = if verify {
        self::verify(entries, concurrency).await?
    } else {
        if !entries.is_empty() {
            eprintln!(
                "not verified — pass --verify to fetch each feed once and drop the dead ones"
            );
        }
        entries
    };

    let records = to_records(&entries, &known_sites, enabled, &schedule);

    let mut sink: Box<dyn Write> = match &out {
        Some(path) => Box::new(
            std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?,
        ),
        None => Box::new(std::io::stdout()),
    };
    let mut written = 0usize;
    for record in &records {
        serde_json::to_writer(&mut sink, record).context("serialising a record")?;
        writeln!(sink).context("writing a record")?;
        written += 1;
    }
    sink.flush().context("flushing")?;

    // To stderr, so `rssa seed --from … | rssa import -` is not corrupted by a
    // progress line landing in the middle of the data.
    eprintln!(
        "wrote {written} record(s): {} domain(s), {} uri(s){}",
        records
            .iter()
            .filter(|r| matches!(r, Record::Domain(_)))
            .count(),
        records
            .iter()
            .filter(|r| matches!(r, Record::Uri(_)))
            .count(),
        if enabled { "" } else { ", all disabled" }
    );
    if let Some(path) = &out {
        eprintln!("apply it with: rssa import {}", path.display());
    }
    Ok(())
}

/// Every distinct host in a list of URLs, in order.
///
/// Deliberately lossy: a list of nine hundred thousand article URLs describes
/// sixteen thousand publishers, and it is the publishers that are worth
/// knowing. Keeping the URLs would add a million URIs that each fetch one
/// unchanging page for ever.
fn read_hosts(path: &Path) -> Result<Vec<String>> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;

    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Ok(url) = Url::parse(line) else { continue };
        let Some(host) = host_of(&url) else { continue };
        if seen.insert(host.clone()) {
            out.push(host);
        }
    }
    Ok(out)
}

/// Read whichever directory format the file is in.
fn read(path: &Path) -> Result<Vec<Entry>> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;

    match path.extension().and_then(|e| e.to_str()) {
        Some("json") => from_country_json(&text),
        Some("opml") | Some("xml") => from_opml(&text),
        // A bare list of URLs, one per line — the lowest common denominator,
        // and what most people have to hand.
        _ => Ok(from_url_list(&text)),
    }
}

/// The country-keyed directory: `{ "GBR": [ { publication_name, … } ] }`.
fn from_country_json(text: &str) -> Result<Vec<Entry>> {
    #[derive(serde::Deserialize)]
    struct Publication {
        publication_name: Option<String>,
        publication_website_uri: Option<String>,
        publication_rss_feed_uris: Option<Vec<FeedUri>>,
    }
    #[derive(serde::Deserialize)]
    struct FeedUri {
        uri: String,
        language_code: Option<String>,
    }

    let by_country: BTreeMap<String, Vec<Publication>> =
        serde_json::from_str(text).context("this is not a country-keyed feed directory")?;

    let mut out = Vec::new();
    for (country, publications) in by_country {
        // "GLOBAL" is the directory's bucket for wire services and anything
        // that is not one country's. Carrying it as a country tag would be a
        // lie; leaving it out says "unknown", which is true.
        let country = (country != "GLOBAL").then(|| country.clone());
        for publication in publications {
            let name = publication
                .publication_name
                .or(publication.publication_website_uri)
                .unwrap_or_else(|| "unnamed".into());
            for feed in publication.publication_rss_feed_uris.unwrap_or_default() {
                let Ok(url) = Url::parse(feed.uri.trim()) else {
                    continue;
                };
                out.push(Entry {
                    name: name.clone(),
                    feed: url,
                    lang: feed.language_code.filter(|l| !l.trim().is_empty()),
                    country: country.clone(),
                });
            }
        }
    }
    Ok(out)
}

/// OPML, which is what a reader exports.
fn from_opml(text: &str) -> Result<Vec<Entry>> {
    let mut out = Vec::new();
    // Attribute scraping rather than a parser: an OPML outline is flat enough
    // that this reads the same feeds a parser would, and it does not care about
    // the nesting some readers use for folders.
    for outline in text.split("<outline").skip(1) {
        let Some(url) = attribute(outline, "xmlUrl").and_then(|u| Url::parse(&u).ok()) else {
            continue;
        };
        out.push(Entry {
            name: attribute(outline, "title")
                .or_else(|| attribute(outline, "text"))
                .unwrap_or_else(|| url.host_str().unwrap_or("unnamed").to_string()),
            feed: url,
            lang: attribute(outline, "language"),
            country: None,
        });
    }
    Ok(out)
}

fn attribute(fragment: &str, name: &str) -> Option<String> {
    let needle = format!("{name}=\"");
    let at = fragment.find(&needle)? + needle.len();
    let end = fragment[at..].find('"')?;
    let value = fragment[at..at + end].trim();
    (!value.is_empty()).then(|| html_unescape(value))
}

fn html_unescape(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
}

/// One URL per line; `#` comments and blanks ignored.
fn from_url_list(text: &str) -> Vec<Entry> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| Url::parse(l).ok())
        .map(|feed| Entry {
            name: feed.host_str().unwrap_or("unnamed").to_string(),
            feed,
            lang: None,
            country: None,
        })
        .collect()
}

/// One entry per feed URL.
///
/// Directories repeat themselves — the same wire service appears under several
/// countries, and a publication lists the same feed twice. `uri.url` is UNIQUE,
/// so a duplicate is refused on import and counted as skipped; dropping it here
/// means the report says what actually happened.
fn dedupe(entries: Vec<Entry>) -> Vec<Entry> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        if seen.insert(entry.feed.to_string()) {
            out.push(entry);
        }
    }
    out
}

/// Fetch each feed once and keep the ones that parse.
///
/// Through the same policed client the crawler uses, so this obeys robots.txt,
/// carries the configured user agent, refuses to follow redirects blindly and
/// caps the body — a seed generator that fetched a thousand strangers' servers
/// on its own terms would be the one place in rssa that did.
async fn verify(entries: Vec<Entry>, concurrency: usize) -> Result<Vec<Entry>> {
    use futures::stream::StreamExt;
    use rssa_core::plugin::HttpRequest;

    let http = rssa_plugins::http::build(&rssa_core::config::HttpConfig::default())
        .context("building the http client")?;
    let total = entries.len();
    eprintln!("verifying {total} feed(s), {concurrency} at a time…");

    let checked = futures::stream::iter(entries.into_iter().map(|entry| {
        let http = http.clone();
        async move {
            // The downloader's own parser, not a second opinion. A verifier
            // that used a different library would bless feeds the daemon then
            // fails on, which is exactly what verification exists to prevent.
            let ok = match http.get(&entry.feed, HttpRequest::default()).await {
                Ok(response) => rssa_plugins::downloaders::feed::parse(
                    response.body.as_slice(),
                    &response.final_url,
                )
                .is_ok(),
                Err(_) => false,
            };
            (entry, ok)
        }
    }))
    .buffer_unordered(concurrency.max(1))
    .collect::<Vec<_>>()
    .await;

    let mut out = Vec::new();
    let mut dead = 0;
    for (entry, ok) in checked {
        if ok {
            out.push(entry);
        } else {
            dead += 1;
        }
    }
    eprintln!(
        "{} of {total} feeds are live; {dead} did not fetch or did not parse and were dropped",
        out.len()
    );
    Ok(out)
}

/// Build the export, domains before their URIs.
fn to_records(
    entries: &[Entry],
    known_sites: &[String],
    enabled: bool,
    schedule: &str,
) -> Vec<Record> {
    // A domain per feed HOST, not per publication website. `uri.domain` is a
    // record link and the store derives it from the URL, so a publication whose
    // feed lives on `feeds.example.com` belongs to that host — filing it under
    // the website's host would put the URI under a domain it is not on.
    let mut domains: BTreeMap<String, DomainRecord> = BTreeMap::new();
    let mut uris = Vec::with_capacity(entries.len());

    for entry in entries {
        let Some(host) = host_of(&entry.feed) else {
            continue;
        };

        let domain = domains.entry(host.clone()).or_insert_with(|| DomainRecord {
            host: host.clone(),
            title: None,
            lang: None,
            tags: Vec::new(),
            enabled: true,
        });
        // The domain's language and country come from whichever of its feeds
        // declared one first. A host serving two languages gets one of them,
        // which is what a single column can say; the alternative is leaving it
        // empty, and "unknown" is worse than "one of the two".
        if domain.lang.is_none() {
            domain.lang.clone_from(&entry.lang);
        }
        if let Some(country) = &entry.country {
            let tag = format!("country:{}", country.to_lowercase());
            if !domain.tags.contains(&tag) {
                domain.tags.push(tag);
            }
        }

        uris.push(UriRecord {
            url: entry.feed.to_string(),
            domain: host,
            title: Some(entry.name.clone()),
            parent: None,
            downloaders: vec!["feed".into()],
            schedules: vec![schedule.to_string()],
            config: Default::default(),
            rules: Vec::new(),
            // Disabled unless asked. See the module header.
            enabled,
        });
    }

    // Sites with no feed. Added after the feeds' own domains so that a host
    // appearing in both keeps the language and country its feed gave it —
    // `or_insert_with` leaves an existing entry alone.
    for host in known_sites {
        domains.entry(host.clone()).or_insert_with(|| DomainRecord {
            host: host.clone(),
            title: None,
            lang: None,
            // Says what it is: a publisher rssa knows about and has no feed
            // for. `rssa domain list --tag no-feed` is the queue of sites worth
            // scanning, and without the tag they are indistinguishable from a
            // site whose feeds were all deleted.
            tags: vec!["no-feed".into()],
            enabled: true,
        });
    }

    let mut records = Vec::with_capacity(domains.len() + uris.len() + 1);
    records.push(Record::Header(Header {
        note: Some("seeded from a published feed directory by `rssa seed`".into()),
        contains: vec!["domain".into(), "uri".into()],
        ..Default::default()
    }));
    records.extend(domains.into_values().map(Record::Domain));
    records.extend(uris.into_iter().map(Record::Uri));
    records
}

/// The host as the store keys it: lowercased, with the port when there is one.
///
/// Derived here the same way `DomainKey::of` does it, because a seed that filed
/// `host:8080` under `host` would create a domain the daemon then never matches.
fn host_of(url: &Url) -> Option<String> {
    let host = url.host_str()?.to_ascii_lowercase();
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse(s).expect("a url")
    }

    #[test]
    fn a_host_key_matches_how_the_store_derives_one() {
        // Lowercased, with the port when there is one. A seed that filed
        // `host:8080` under `host` would create a domain the daemon then never
        // matches — the exact defect `DomainKey` exists to prevent, reproduced
        // one layer up where it cannot see it.
        assert_eq!(
            host_of(&url("https://Example.COM/x")).as_deref(),
            Some("example.com")
        );
        assert_eq!(
            host_of(&url("http://example.com:8080/x")).as_deref(),
            Some("example.com:8080")
        );
        // The default port is not part of the key, because `Url` does not
        // report one — and the store agrees, which is what matters.
        assert_eq!(
            host_of(&url("https://example.com:443/x")).as_deref(),
            Some("example.com")
        );
        assert_eq!(host_of(&url("file:///tmp/x")), None);
    }

    #[test]
    fn a_url_list_ignores_blanks_and_comments() {
        let text = "\n# a comment\nhttps://a.example/x\n\n  https://b.example/y  \nnot a url\n";
        let entries = from_url_list(text);
        let urls: Vec<String> = entries.iter().map(|e| e.feed.to_string()).collect();
        assert_eq!(urls, vec!["https://a.example/x", "https://b.example/y"]);
    }

    #[test]
    fn a_url_list_entry_is_named_after_its_host() {
        // A bare list carries no publication names, and a hostname is a better
        // placeholder than nothing: `rssa feed list` shows the title column.
        let entries = from_url_list("https://news.example.co.uk/rss");
        assert_eq!(entries[0].name, "news.example.co.uk");
    }

    #[test]
    fn duplicate_feed_urls_are_dropped_once() {
        // Directories repeat themselves — a wire service appears under every
        // country that lists it. `uri.url` is UNIQUE, so a duplicate is refused
        // on import and counted as skipped; dropping it here means the report
        // says what actually happened.
        let entries = vec![
            Entry {
                name: "A".into(),
                feed: url("https://a.example/f"),
                lang: None,
                country: None,
            },
            Entry {
                name: "B".into(),
                feed: url("https://a.example/f"),
                lang: None,
                country: None,
            },
            Entry {
                name: "C".into(),
                feed: url("https://c.example/f"),
                lang: None,
                country: None,
            },
        ];
        let kept = dedupe(entries);
        assert_eq!(kept.len(), 2);
        assert_eq!(
            kept[0].name, "A",
            "the first occurrence wins, so the richer directory's metadata survives"
        );
    }

    #[test]
    fn an_opml_outline_yields_its_feeds() {
        let opml = r#"<opml><body>
          <outline text="Folder">
            <outline type="rss" text="Example &amp; Co" xmlUrl="https://a.example/rss"/>
            <outline type="rss" title="Other" xmlUrl="https://b.example/rss"/>
            <outline text="not a feed"/>
          </outline>
        </body></opml>"#;
        let entries = from_opml(opml).expect("parsed");
        assert_eq!(entries.len(), 2, "an outline with no xmlUrl is a folder");
        assert_eq!(entries[0].name, "Example & Co", "entities are decoded");
        assert_eq!(
            entries[1].name, "Other",
            "title wins over text when both exist"
        );
    }

    #[test]
    fn a_country_directory_carries_language_and_country_through() {
        let json = r#"{
          "GBR": [{"publication_name":"The Herald",
                   "publication_website_uri":"https://herald.example/",
                   "publication_rss_feed_uris":[{"uri":"https://herald.example/rss","language_code":"en"}]}],
          "GLOBAL": [{"publication_name":"Wire",
                      "publication_rss_feed_uris":[{"uri":"https://wire.example/rss"}]}]
        }"#;
        let mut entries = from_country_json(json).expect("parsed");
        entries.sort_by(|a, b| a.name.cmp(&b.name));

        assert_eq!(entries[0].name, "The Herald");
        assert_eq!(entries[0].lang.as_deref(), Some("en"));
        assert_eq!(entries[0].country.as_deref(), Some("GBR"));

        assert_eq!(entries[1].name, "Wire");
        assert_eq!(
            entries[1].country, None,
            "GLOBAL is the directory's bucket for wire services, not a country \
             — carrying it as one would be a lie, and leaving it out says \
             `unknown`, which is true"
        );
    }

    #[test]
    fn sites_become_domains_with_no_feed() {
        let records = to_records(
            &[],
            &["a.example".into(), "b.example".into()],
            false,
            "@hourly",
        );
        let domains: Vec<&rssa_core::portable::DomainRecord> = records
            .iter()
            .filter_map(|r| match r {
                Record::Domain(d) => Some(d),
                _ => None,
            })
            .collect();
        assert_eq!(domains.len(), 2);
        assert!(domains
            .iter()
            .all(|d| d.tags == vec!["no-feed".to_string()]));
        assert!(
            !records.iter().any(|r| matches!(r, Record::Uri(_))),
            "an article URL is one unchanging page; polling it on a schedule \
             fetches the same bytes for ever"
        );
    }

    #[test]
    fn a_feeds_own_metadata_survives_a_site_of_the_same_host() {
        // The seed adds sites AFTER the feeds' domains, so a host in both keeps
        // the language and country its feed gave it. Reversed, 15,935 bare
        // hosts would overwrite the richer records with nothing.
        let entries = vec![Entry {
            name: "The Herald".into(),
            feed: url("https://herald.example/rss"),
            lang: Some("en".into()),
            country: Some("GBR".into()),
        }];
        let records = to_records(&entries, &["herald.example".into()], false, "@hourly");
        let domain = records
            .iter()
            .find_map(|r| match r {
                Record::Domain(d) if d.host == "herald.example" => Some(d),
                _ => None,
            })
            .expect("the domain");
        assert_eq!(domain.lang.as_deref(), Some("en"));
        assert!(domain.tags.contains(&"country:gbr".to_string()));
        assert!(!domain.tags.contains(&"no-feed".to_string()));
    }

    #[test]
    fn every_seeded_feed_is_disabled_unless_asked() {
        let entries = vec![Entry {
            name: "A".into(),
            feed: url("https://a.example/f"),
            lang: None,
            country: None,
        }];
        for enabled in [false, true] {
            let records = to_records(&entries, &[], enabled, "@daily");
            let uri = records
                .iter()
                .find_map(|r| match r {
                    Record::Uri(u) => Some(u),
                    _ => None,
                })
                .expect("the uri");
            assert_eq!(uri.enabled, enabled);
            assert_eq!(uri.schedules, vec!["@daily".to_string()]);
        }
    }

    #[test]
    fn the_stream_starts_with_a_header_and_is_in_dependency_order() {
        let entries = vec![Entry {
            name: "A".into(),
            feed: url("https://a.example/f"),
            lang: None,
            country: None,
        }];
        let records = to_records(&entries, &["b.example".into()], false, "@hourly");
        assert!(matches!(records.first(), Some(Record::Header(_))));
        let orders: Vec<u8> = records.iter().map(Record::order).collect();
        let mut sorted = orders.clone();
        sorted.sort_unstable();
        assert_eq!(
            orders, sorted,
            "a uri before its domain is a stream that cannot be imported in one pass"
        );
    }
}
