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
    /// Keep only items in these ISO 639-1 codes. Empty keeps everything.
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

pub struct Language {
    options: LanguageOptions,
}

impl Language {
    pub fn new(options: LanguageOptions) -> Self {
        Self { options }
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

#[async_trait]
impl Stage for Language {
    fn meta(&self) -> &'static PluginMeta {
        &META
    }

    async fn process(&self, _ctx: &PipeCtx, mut batch: Batch) -> Result<Batch> {
        for item in &mut batch.items {
            if item.lang.is_some() {
                continue;
            }
            // Longest available text gives the best signal.
            let sample = item
                .content
                .as_deref()
                .or(item.summary.as_deref())
                .map(|body| format!("{} {}", item.title, body))
                .unwrap_or_else(|| item.title.clone());

            item.lang = self.detect(&sample);
        }

        if !self.options.only.is_empty() {
            let before = batch.items.len();
            batch.items.retain(|item| {
                // An undetected language is kept: dropping it would silently
                // discard short items in the wanted language.
                item.lang
                    .as_ref()
                    .is_none_or(|l| self.options.only.contains(l))
            });
            batch.stats.filtered += (before - batch.items.len()) as u64;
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
    fn common_languages_are_detected_from_a_paragraph() {
        let l = Language::new(LanguageOptions::default());
        assert_eq!(
            l.detect("The quick brown fox jumps over the lazy dog, and then it runs away into the woods."),
            Some("eng".into())
        );
        assert_eq!(
            l.detect("El rápido zorro marrón salta sobre el perro perezoso y luego corre hacia el bosque."),
            Some("spa".into())
        );
    }

    #[test]
    fn a_short_headline_yields_no_guess_rather_than_a_bad_one() {
        let l = Language::new(LanguageOptions::default());
        assert_eq!(l.detect("Hi there"), None);
        assert_eq!(l.detect(""), None);
    }
}
