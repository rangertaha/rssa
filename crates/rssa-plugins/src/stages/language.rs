//! The `language` stage: detect the language of an item.

use async_trait::async_trait;
use rssa_core::entity::Column;
use rssa_core::plugin::*;
use rssa_core::Result;
use serde::Deserialize;

pub const NAME: &str = "language";

static META: PluginMeta = PluginMeta {
    name: NAME,
    kind: PluginKind::Stage,
    version: env!("CARGO_PKG_VERSION"),
    description: "Detects the language of each item",
};

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LanguageOptions {
    /// Below this confidence the detection is discarded rather than guessed at.
    ///
    /// The default is **0.9, which is `whatlang`'s own bar**: its
    /// `Info::is_reliable()` is exactly `confidence > 0.9`, so anything under it
    /// is an answer the library itself does not stand behind.
    ///
    /// It used to be 0.5, and the gap between the two is not theoretical. A
    /// real crawl of an Icelandic newspaper labelled 48 articles **Welsh** and
    /// 19 **Tagalog** — one of them scoring 0.751, comfortably past 0.5 and
    /// nowhere near reliable. Icelandic is not one of the 69 languages
    /// `whatlang` knows, so those were not unlucky detections: for text in any
    /// of the hundred-odd languages outside its set, confidence measures which
    /// wrong answer fits best and nothing else.
    ///
    /// Raising it costs recall — on that crawl, 14% of the labels — and a
    /// wrong label costs more than a missing one, because a missing language is
    /// visibly unknown while a wrong one is what `only` filters on.
    pub min_confidence: f64,
    /// Detection needs a reasonable amount of text; a five-word headline is not
    /// enough to tell Danish from Norwegian.
    pub min_chars: usize,
    /// Keep only items in these languages. Empty keeps everything.
    ///
    /// Either spelling works: two-letter ISO 639-1 (`"en"`) or the three-letter
    /// ISO 639-3 (`"eng"`) that detection actually reports. Accepting both is
    /// not politeness — the field used to be compared against the detected code
    /// verbatim, so `only = ["en"]` matched nothing and silently discarded every
    /// item the stage managed to identify.
    pub only: Vec<String>,
}

impl Default for LanguageOptions {
    fn default() -> Self {
        Self {
            min_confidence: 0.9,
            min_chars: 40,
            only: Vec::new(),
        }
    }
}

/// ISO 639-1 spellings of the languages `whatlang` can detect, paired with the
/// ISO 639-3 code it reports. Users reach for the two-letter form because it is
/// what `<html lang>` and every feed's `<language>` element use; detection only
/// speaks the three-letter one. This table is what lets the config say either.
const ISO_639_1_TO_3: &[(&str, &str)] = &[
    ("af", "afr"),
    ("ak", "aka"),
    ("am", "amh"),
    ("ar", "ara"),
    ("az", "aze"),
    ("be", "bel"),
    ("bg", "bul"),
    ("bn", "ben"),
    ("ca", "cat"),
    ("cs", "ces"),
    ("cy", "cym"),
    ("da", "dan"),
    ("de", "deu"),
    ("el", "ell"),
    ("en", "eng"),
    ("eo", "epo"),
    ("es", "spa"),
    ("et", "est"),
    ("fa", "pes"),
    ("fi", "fin"),
    ("fr", "fra"),
    ("gu", "guj"),
    ("he", "heb"),
    ("hi", "hin"),
    ("hr", "hrv"),
    ("hu", "hun"),
    ("hy", "hye"),
    ("id", "ind"),
    ("it", "ita"),
    ("ja", "jpn"),
    ("jv", "jav"),
    ("ka", "kat"),
    ("km", "khm"),
    ("kn", "kan"),
    ("ko", "kor"),
    ("la", "lat"),
    ("lt", "lit"),
    ("lv", "lav"),
    ("mk", "mkd"),
    ("ml", "mal"),
    ("mr", "mar"),
    ("my", "mya"),
    ("nb", "nob"),
    ("ne", "nep"),
    ("nl", "nld"),
    ("no", "nob"),
    ("or", "ori"),
    ("pa", "pan"),
    ("pl", "pol"),
    ("pt", "por"),
    ("ro", "ron"),
    ("ru", "rus"),
    ("si", "sin"),
    ("sk", "slk"),
    ("sl", "slv"),
    ("sn", "sna"),
    ("sr", "srp"),
    ("sv", "swe"),
    ("ta", "tam"),
    ("te", "tel"),
    ("tg", "tgk"),
    ("th", "tha"),
    ("tk", "tuk"),
    ("tl", "tgl"),
    ("tr", "tur"),
    ("uk", "ukr"),
    ("ur", "urd"),
    ("uz", "uzb"),
    ("vi", "vie"),
    ("yi", "yid"),
    ("zh", "cmn"),
    ("zu", "zul"),
];

/// Reduce a language code to the three-letter form detection reports, so a
/// config written either way compares equal to what `detect` returns.
pub fn to_iso_639_3(code: &str) -> String {
    let code = code.trim().to_ascii_lowercase();
    // The REGION is dropped first. `lang` is BCP-47 wherever it comes from: the
    // shipped `html` rule reads it off `<html lang="en-GB">`, and a curated
    // site stamps its own — `sites/bbc.co.uk/site.toml` says `en-GB`. Detection
    // reports a bare three-letter code, so the two only compare equal after the
    // subtag goes.
    //
    // Without this, `only = ["en"]` normalised to `["eng"]` and then compared
    // against `"en-gb"`, which is nothing, so `retain` dropped EVERY article
    // from every `en-GB`, `pt-BR` or `zh-CN` source. The filter looked like it
    // was working — the objects were counted in `stats.filtered` — and the
    // sites simply produced nothing, for ever.
    let code = code.split('-').next().unwrap_or(&code);
    match ISO_639_1_TO_3.iter().find(|(two, _)| *two == code) {
        Some((_, three)) => (*three).to_string(),
        // Already three letters, or a code we do not know. Leaving it alone
        // means an unrecognised entry filters nothing rather than everything.
        None => code.to_string(),
    }
}

/// The two-letter spelling of a language code, where one exists.
///
/// **What gets stored.** Every other language in the system is BCP-47 — a
/// feed's own `<language>`, an HTTP `Content-Language`, `domain.lang`, and what
/// anybody types — while `whatlang` speaks only ISO 639-3. Writing the
/// detector's spelling straight through meant a corpus where most objects said
/// `en` and the detected ones said `eng`, which is one property with two
/// alphabets: a grouping is wrong, a filter written by hand misses half, and
/// nothing reports it.
///
/// Filtering was never affected — the allow-list normalises both sides
/// before comparing — which is exactly why this would have gone unnoticed.
///
/// A code with no two-letter form is left as it is. Some languages genuinely
/// have none, and mangling one is worse than a longer string.
pub fn to_iso_639_1(code: &str) -> String {
    let code = code.trim().to_ascii_lowercase();
    match ISO_639_1_TO_3.iter().find(|(_, three)| *three == code) {
        Some((two, _)) => (*two).to_string(),
        None => code,
    }
}

pub struct Language {
    options: LanguageOptions,
    /// `options.only`, reduced to ISO 639-3 once at build time rather than per
    /// item. Empty means "keep everything".
    only: Vec<String>,
}

impl Language {
    pub fn new(options: LanguageOptions) -> Self {
        let only = options.only.iter().map(|c| to_iso_639_3(c)).collect();
        Self { options, only }
    }

    /// Whether an item in `lang` survives the allow-list.
    fn keeps(&self, lang: Option<&str>) -> bool {
        if self.only.is_empty() {
            return true;
        }
        match lang {
            // An undetected language is kept: dropping it would silently
            // discard short items in the wanted language.
            None => true,
            Some(l) => self.only.contains(&to_iso_639_3(l)),
        }
    }

    /// Detect a language code, or `None` when there is too little to go on.
    pub fn detect(&self, text: &str) -> Option<String> {
        if text.chars().count() < self.options.min_chars {
            return None;
        }
        let info = whatlang::detect(text)?;
        if info.confidence() < self.options.min_confidence {
            return None;
        }
        // Stored as BCP-47, like every other language in the system. See
        // `to_iso_639_1`.
        Some(to_iso_639_1(info.lang().code()))
    }
}

/// How much of an item's text is enough to tell what language it is in.
///
/// Trigram detection converges on a couple of sentences; everything past that
/// is copied and scanned for nothing.
const SAMPLE_CHARS: usize = 2_000;

#[async_trait]
impl Stage for Language {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    async fn process(&self, ctx: &PipeCtx, mut batch: Batch) -> Result<Batch> {
        let catalog = &ctx.catalog;

        for object in &mut batch.objects {
            // Which property HOLDS the language, which hold the prose to read
            // it from, and which names the thing — all asked of the type. They
            // were `"lang"`, `"content"`, `"summary"` and `Object::title()`,
            // which made the stage article-only: a `person` an agent declared
            // never had a language detected from its `bio`, and nothing said so.
            let kind = object.kind.clone();
            let Some(lang) = catalog.role(&kind, Column::Lang).map(str::to_string) else {
                // A type with nowhere to put a language is not a failure. It
                // is a type this stage has nothing to do for.
                continue;
            };
            if object.text(&lang).is_some() {
                continue;
            }

            // The body, then the teaser: the type's `Content` role first, its
            // `Summary` role second. A bounded sample either way — trigram
            // detection converges long before this, and a `<content:encoded>`
            // may be megabytes. `format!` copied the whole body a second time
            // and `whatlang` then scanned all of it, for one item,
            // synchronously, in the lane every other source's batches queue
            // behind.
            let body = catalog
                .role(&kind, Column::Content)
                .and_then(|n| object.text(n))
                .or_else(|| {
                    catalog
                        .role(&kind, Column::Summary)
                        .and_then(|n| object.text(n))
                })
                .unwrap_or_default();
            let head = match body.char_indices().nth(SAMPLE_CHARS) {
                Some((cut, _)) => &body[..cut],
                None => body,
            };
            let title = catalog
                .role(&kind, Column::Title)
                .and_then(|n| object.text(n))
                .unwrap_or_default();
            let sample = if head.is_empty() {
                title.to_string()
            } else {
                format!("{title} {head}")
            };

            if let Some(detected) = self.detect(&sample) {
                object.set_text(&lang, detected);
            }
        }

        if !self.only.is_empty() {
            let before = batch.objects.len();
            batch.objects.retain(|object| {
                let lang = catalog
                    .role(&object.kind, Column::Lang)
                    .and_then(|n| object.text(n));
                self.keeps(lang)
            });
            batch.stats.filtered += (before - batch.objects.len()) as u64;
        }

        Ok(batch)
    }
}

pub struct LanguageFactory;

impl StageFactory for LanguageFactory {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    fn build(&self, cfg: &PluginConfig) -> Result<std::sync::Arc<dyn Stage>> {
        Ok(std::sync::Arc::new(Language::new(cfg.get()?)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_two_letter_code_maps_forward() {
        // The table is the only thing letting the config say `en` while
        // detection says `eng`, and a gap in it filters nothing rather than
        // everything — silent either way.
        for (two, three) in ISO_639_1_TO_3 {
            assert_eq!(to_iso_639_3(two), *three, "{two} -> {three}");
        }
    }

    #[test]
    fn a_detected_code_survives_the_round_trip() {
        // The property filtering actually depends on: a code stored in BCP-47
        // must normalise back to the same ISO 639-3 the detector reported, or
        // `only = ["nb"]` would stop matching an object the detector labelled.
        //
        // NOT a bijection, which is what this test asserted first and what
        // caught the difference: `nb` and `no` both mean `nob`, so the reverse
        // lookup has to pick one. It picks `nb` — Bokmål — which is the more
        // precise of the two and the one `whatlang` actually detects.
        for (_, three) in ISO_639_1_TO_3 {
            assert_eq!(
                to_iso_639_3(&to_iso_639_1(three)),
                *three,
                "{three} did not survive the round trip"
            );
        }
    }

    #[test]
    fn norwegian_is_the_one_ambiguous_case() {
        // Written down because it is a fact about the data rather than about
        // the code, and the next person to assert a bijection should find this
        // instead of rediscovering it.
        let mut targets: Vec<&str> = ISO_639_1_TO_3.iter().map(|(_, three)| *three).collect();
        targets.sort_unstable();
        let before = targets.len();
        targets.dedup();
        assert_eq!(
            before - targets.len(),
            1,
            "the number of two-letter codes sharing a three-letter one changed"
        );
        assert_eq!(to_iso_639_1("nob"), "nb");
    }

    #[test]
    fn the_allow_list_keeps_a_regional_variant_of_the_language_it_names() {
        // `only` had NO test at all, and it silently emptied whole sites.
        //
        // `lang` is BCP-47 wherever it comes from: the shipped `html` rule
        // reads it off `<html lang="en-GB">`, and `sites/bbc.co.uk/site.toml`
        // stamps `en-GB` on every article before one is even fetched.
        // Detection reports a bare three-letter code. So `only = ["en"]`
        // became `["eng"]` and was compared against `"en-gb"` — never equal —
        // and `retain` dropped every BBC article there has ever been. The
        // objects were counted in `stats.filtered`, the run read as healthy,
        // and the site simply produced nothing.
        let stage = Language::new(LanguageOptions {
            only: vec!["en".into()],
            ..Default::default()
        });

        for kept in ["en", "eng", "en-GB", "en-US", "EN-gb"] {
            assert!(
                stage.keeps(Some(kept)),
                "`only = [\"en\"]` must keep `{kept}` — a region is not a \
                 different language"
            );
        }
        for dropped in ["fr", "fra", "fr-CA", "de"] {
            assert!(
                !stage.keeps(Some(dropped)),
                "`only = [\"en\"]` must still drop `{dropped}`"
            );
        }
    }

    #[test]
    fn an_allow_list_written_with_a_region_still_matches() {
        // The other direction: an operator who writes the config the way the
        // sites do. `pt-BR` and `pt` are the same language to a filter.
        let stage = Language::new(LanguageOptions {
            only: vec!["pt-BR".into()],
            ..Default::default()
        });
        assert!(stage.keeps(Some("pt")));
        assert!(stage.keeps(Some("por")));
        assert!(!stage.keeps(Some("es")));
    }

    #[test]
    fn a_code_already_in_the_wanted_spelling_is_left_alone() {
        assert_eq!(to_iso_639_3("eng"), "eng");
        assert_eq!(to_iso_639_1("en"), "en");
    }

    #[test]
    fn an_unknown_code_is_passed_through_rather_than_mangled() {
        // Some languages genuinely have no two-letter form, and inventing one
        // is worse than a longer string. An unrecognised entry then filters
        // nothing rather than everything.
        assert_eq!(to_iso_639_1("xyz"), "xyz");
        assert_eq!(to_iso_639_3("xyz"), "xyz");
    }

    #[test]
    fn case_and_space_do_not_change_the_answer() {
        assert_eq!(to_iso_639_3("  EN "), "eng");
        assert_eq!(to_iso_639_1(" ENG  "), "en");
    }

    #[test]
    fn the_shipped_default_is_the_detectors_own_bar() {
        // `whatlang::Info::is_reliable()` is exactly `confidence > 0.9`, so
        // anything below it is an answer the library does not stand behind.
        // The article that was filed as Welsh scored 0.751.
        assert_eq!(LanguageOptions::default().min_confidence, 0.9);
    }
}
