//! The `language` stage: detect the language of an item.

use async_trait::async_trait;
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
            min_confidence: 0.5,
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
    match ISO_639_1_TO_3.iter().find(|(two, _)| *two == code) {
        Some((_, three)) => (*three).to_string(),
        // Already three letters, or a code we do not know. Leaving it alone
        // means an unrecognised entry filters nothing rather than everything.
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
        Some(info.lang().code().to_string())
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

    async fn process(&self, _ctx: &PipeCtx, mut batch: Batch) -> Result<Batch> {
        for object in &mut batch.objects {
            if object.text("lang").is_some() {
                continue;
            }
            // A bounded sample: trigram detection converges long before this,
            // and a `<content:encoded>` may be megabytes. `format!` copied the
            // whole body a second time and `whatlang` then scanned all of it,
            // for one item, synchronously, in the lane every other source's
            // batches queue behind.
            let body = object
                .text("content")
                .or_else(|| object.text("summary"))
                .unwrap_or_default();
            let head = match body.char_indices().nth(SAMPLE_CHARS) {
                Some((cut, _)) => &body[..cut],
                None => body,
            };
            let sample = if head.is_empty() {
                object.title().to_string()
            } else {
                format!("{} {}", object.title(), head)
            };

            if let Some(lang) = self.detect(&sample) {
                object.set_text("lang", lang);
            }
        }

        if !self.only.is_empty() {
            let before = batch.objects.len();
            batch
                .objects
                .retain(|object| self.keeps(object.text("lang")));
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
