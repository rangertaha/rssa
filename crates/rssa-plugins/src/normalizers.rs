//! A normalizer per property KIND.
//!
//! # Why kind, and not type or property name
//!
//! Extraction produces an **item**: a map whose keys are the property names of
//! a type. Turning that into an object means normalizing each value — and the
//! question "how should this value be cleaned up" is answered by what KIND of
//! value it is, not by what it is called or which type it belongs to.
//!
//! `text` is prose and wants its markup stripped and its entities decoded,
//! whether it is an article's `content` or a company's `about`. `url` wants
//! canonicalising and resolving against the page it came from, whether it is
//! `url`, `image`, `icon` or `homepage`. `datetime` wants parsing to one format
//! and a sanity check against the future.
//!
//! That is why this is the right axis. Earlier attempts keyed the same work on
//! a property's NAME (`"content"`, `"summary"`) or on a semantic role invented
//! to stand in for the name, and both are the same mistake: they make the
//! pipeline know what an article is. A kind is a statement about the SHAPE of a
//! value, the set is small and closed, and every type that declares
//! `kind = text` gets prose handling for free — including one declared an hour
//! ago by an agent.
//!
//! # What a normalizer may do
//!
//! Return a value, or return `None` to say the property should not be set at
//! all. `None` is not a failure: a value cleaned down to nothing, a URL that
//! cannot be resolved, a date that does not parse. An absent property is
//! visibly absent, while a value that looks right and is not costs somebody an
//! afternoon — which is why a date that will not parse is dropped rather than
//! stored as the string it arrived as.

use rssa_core::entity::{PropertyKind, PropertyValue};

/// What the normalizers need to know about where an item came from.
///
/// The base URL is the page the item was extracted from, and it is the reason
/// relative-URL resolution belongs here rather than in a later stage: an
/// attribute saying `href="/logo.png"` is correct HTML, and the ONLY moment
/// anything knows which document it is relative to is while that document is
/// still in hand.
#[derive(Debug, Clone)]
pub struct Context {
    /// The page this item came from, when there is one.
    pub base: Option<url::Url>,
    /// Now, for judging a date against the future. Passed rather than read so
    /// a test can state the moment it is reasoning about.
    pub now: chrono::DateTime<chrono::Utc>,
}

impl Default for Context {
    fn default() -> Self {
        Self {
            base: None,
            now: chrono::Utc::now(),
        }
    }
}

/// How far ahead a date may be before it is treated as a publisher's guess.
///
/// A feed dating an item in the future is guessing — clocks, timezones, and
/// scheduled posts that leaked early. Left alone it sorts above everything
/// real, for as long as the guess is wrong.
const FUTURE_TOLERANCE_HOURS: i64 = 24;

/// Every normalizer, by the name a rule uses to ask for one.
///
/// The names are the kinds, because the kinds ARE the normalizers — this is a
/// way to ask for one explicitly, not a second set. A rule naming `datetime`
/// gets exactly what a `datetime` property would have got.
pub const NAMES: &[&str] = &["text", "string", "url", "datetime", "int", "float", "bool"];

/// Look one up by the name a rule gave.
///
/// `None` for a name that is not a normalizer, which the rule writer is told
/// about when the rule is SAVED rather than by the value quietly arriving
/// unnormalized.
pub fn by_name(name: &str) -> Option<PropertyKind> {
    Some(match name {
        "text" => PropertyKind::Text,
        "string" => PropertyKind::String,
        "url" => PropertyKind::Url,
        "datetime" => PropertyKind::Datetime,
        "int" => PropertyKind::Int,
        "float" => PropertyKind::Float,
        "bool" => PropertyKind::Bool,
        _ => return None,
    })
}

/// Normalize one extracted value according to the kind its property declares.
///
/// `None` means do not set the property.
pub fn normalize(kind: PropertyKind, raw: &str, ctx: &Context) -> Option<PropertyValue> {
    match kind {
        // Prose: strip markup, decode entities, collapse whitespace.
        PropertyKind::Text => {
            let cleaned = crate::stages::normalize::clean_text(raw);
            non_empty(cleaned).map(PropertyValue::Text)
        }

        // A short single-line value — a byline, a language tag, a category.
        // Whitespace-collapsed but NOT markup-stripped: it is not prose, and a
        // name containing an angle bracket is a name, not a tag.
        PropertyKind::String => {
            let trimmed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
            non_empty(trimmed).map(PropertyValue::Text)
        }

        // Absolute, canonical, or absent. A path stored as-is looks like a URL
        // and 404s for whoever finally fetches it, long after the crawl that
        // could have said where it came from has finished.
        //
        // Canonical because the URL is an item's IDENTITY: the key is computed
        // from the normalized item, so one story reached by two spellings of
        // its URL — a tracking parameter, an upper-case host, a trailing slash
        // — must normalize to one string here or it is stored twice.
        PropertyKind::Url => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            let absolute = match url::Url::parse(trimmed) {
                Ok(absolute) => absolute,
                // Relative. Resolvable only against the page it came from.
                Err(_) => ctx.base.as_ref()?.join(trimmed).ok()?,
            };
            Some(PropertyValue::Text(
                canonical(absolute, &Canonical::default()).to_string(),
            ))
        }

        // One format, so two contributions to the same date compare equal.
        PropertyKind::Datetime => {
            let parsed = parse_datetime(raw.trim())?;
            let settled = if parsed > ctx.now + chrono::Duration::hours(FUTURE_TOLERANCE_HOURS) {
                ctx.now
            } else {
                parsed
            };
            // `Z`, not `+00:00`. Both are RFC 3339 and mean the same instant,
            // and the choice is arbitrary right up until two of them have to
            // compare equal as strings — which is what normalizing a date is
            // FOR. `Z` because it is what publishers emit and what the recorded
            // fixtures carry, so the canonical form is the common form.
            Some(PropertyValue::Text(
                settled.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
            ))
        }

        PropertyKind::Int => raw.trim().parse::<i64>().ok().map(PropertyValue::Int),
        PropertyKind::Float => raw.trim().parse::<f64>().ok().map(PropertyValue::Float),
        PropertyKind::Bool => match raw.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "1" => Some(PropertyValue::Bool(true)),
            "false" | "no" | "0" => Some(PropertyValue::Bool(false)),
            _ => None,
        },
    }
}

fn non_empty(s: String) -> Option<String> {
    (!s.trim().is_empty()).then_some(s)
}

/// The date formats publishers actually emit.
///
/// RFC 3339 first because it is what a well-formed feed carries and what this
/// function returns, so a re-normalized value is unchanged. RFC 2822 next
/// because RSS 2.0 requires it. The bare date last, because a `<meta>` tag
/// carrying `2026-09-09` is common and dropping it loses a real fact.
fn parse_datetime(raw: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    if let Ok(at) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Some(at.with_timezone(&chrono::Utc));
    }
    if let Ok(at) = chrono::DateTime::parse_from_rfc2822(raw) {
        return Some(at.with_timezone(&chrono::Utc));
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        return Some(date.and_hms_opt(0, 0, 0)?.and_utc());
    }
    None
}

/// Query parameters that identify a campaign, not a document. Stripping them
/// is what stops the same article being stored once per referrer.
const TRACKING_PREFIXES: &[&str] = &["utm_", "mc_", "pk_", "ga_"];
const TRACKING_PARAMS: &[&str] = &[
    "fbclid", "gclid", "dclid", "msclkid", "igshid", "mkt_tok", "ref", "referrer", "source",
    "cmpid", "spm", "yclid", "_hsenc", "_hsmi", "vero_id", "wt_zmc",
];

/// Which of the canonicalizations to apply. All of them, by default.
#[derive(Debug, Clone)]
pub struct Canonical {
    /// Drop `utm_*` and the rest of the campaign parameters.
    pub strip_tracking_params: bool,
    /// Drop a trailing slash, so `/post/` and `/post` are one document.
    pub strip_trailing_slash: bool,
    /// Lowercase the host. Hosts are case-insensitive; paths are not.
    pub lowercase_host: bool,
}

impl Default for Canonical {
    fn default() -> Self {
        Self {
            strip_tracking_params: true,
            strip_trailing_slash: true,
            lowercase_host: true,
        }
    }
}

/// Canonicalize a URL so two spellings of one document agree.
///
/// The ONE implementation: the `url` normalizer applies it to every URL-valued
/// property at extraction, and the `normalize` stage applies it again with the
/// operator's options. Two copies of this list drifted once — a parameter
/// added to one and not the other is a story stored twice — so a new caller
/// routes through here rather than keeping its own.
///
/// Only `http` and `https` are touched. A `mailto:` or a `tag:` has no host to
/// lowercase and no query to strip, and is returned as it came.
pub fn canonical(mut url: url::Url, options: &Canonical) -> url::Url {
    if !matches!(url.scheme(), "http" | "https") {
        return url;
    }

    if options.lowercase_host {
        if let Some(host) = url.host_str() {
            let lower = host.to_ascii_lowercase();
            if lower != host && url.set_host(Some(&lower)).is_err() {
                return url;
            }
        }
    }

    if options.strip_tracking_params {
        let kept: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(k, _)| !is_tracking_param(k))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();

        if kept.is_empty() {
            url.set_query(None);
        } else {
            let mut serializer = form_urlencoded::Serializer::new(String::new());
            for (k, v) in &kept {
                serializer.append_pair(k, v);
            }
            url.set_query(Some(&serializer.finish()));
        }
    }

    // A fragment addresses a place within a document, not a document.
    url.set_fragment(None);

    if options.strip_trailing_slash {
        let path = url.path().to_string();
        if path.len() > 1 && path.ends_with('/') {
            url.set_path(path.trim_end_matches('/'));
        }
    }

    url
}

fn is_tracking_param(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    TRACKING_PREFIXES.iter().any(|p| key.starts_with(p)) || TRACKING_PARAMS.contains(&key.as_str())
}
