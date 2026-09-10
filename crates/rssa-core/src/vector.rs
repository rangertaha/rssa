//! Text as a vector, so that "how alike are these" is a number.
//!
//! # What this is for
//!
//! Mapping a value an item carries to the object it names is a similarity
//! question: is `Reuters` the organization already stored as `Reuters Ltd`,
//! and is `J. Smith` the person stored as `John Smith`? A vector turns each
//! text into a point, and the store's vector index answers "which stored
//! objects are nearest to this point" in one indexed query rather than a
//! scan. See `rssa_core::classify` for what is done with the answer.
//!
//! # The built-in vectorizer knows no language and no model
//!
//! [`embed`] is the *hashing trick*: every word and every character trigram
//! of the text is hashed into one of [`DIMENSION`] buckets, with a sign taken
//! from the hash, and the result is normalised to unit length. It needs no
//! model file, no download and no network, it is deterministic across
//! machines, and it is good at exactly the thing names need — two spellings
//! of one name share most of their trigrams. What it cannot do is semantics:
//! `car` and `automobile` are unrelated to it. An [`Embedder`] backed by a
//! model does that, and every vector records the [`Embedder::space`] it came
//! from so that vectors of two embedders are never compared.

use async_trait::async_trait;

/// How many components a vector has. Fixed by the store's index definition,
/// so an embedder that produces another width is fitted to this one — see
/// [`fit`].
pub const DIMENSION: usize = 256;

/// The name of the built-in vector space. An object whose `space` is not the
/// current embedder's is invisible to the nearest-neighbour query until it is
/// re-embedded.
pub const HASH_SPACE: &str = "hash256-v1";

/// Something that turns texts into vectors.
///
/// The built-in [`HashEmbedder`] is the default. A model-backed embedder over
/// HTTP lives with the other network code, in `rssa-plugins`, because this
/// crate does no I/O.
#[async_trait]
pub trait Embedder: Send + Sync {
    /// The vector space these vectors live in. Vectors from two spaces are not
    /// comparable, and the store keeps them apart by this name.
    fn space(&self) -> &str;

    /// One vector per text, each of [`DIMENSION`] components and unit length
    /// (or all zeros for an empty text).
    async fn embed(&self, texts: &[String]) -> crate::Result<Vec<Vec<f32>>>;
}

/// The built-in vectorizer. See the module doc.
#[derive(Debug, Default, Clone, Copy)]
pub struct HashEmbedder;

#[async_trait]
impl Embedder for HashEmbedder {
    fn space(&self) -> &str {
        HASH_SPACE
    }

    async fn embed(&self, texts: &[String]) -> crate::Result<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|t| embed(t)).collect())
    }
}

/// The hashing-trick vector of a text. Deterministic; unit length; all zeros
/// for a text with no letters or digits in it.
pub fn embed(text: &str) -> Vec<f32> {
    let mut v = vec![0f32; DIMENSION];
    for token in tokens(text) {
        // The whole word, and its character trigrams with boundary markers.
        // Words catch exact vocabulary; trigrams catch spelling variants and
        // survive a typo or an initial. Words weigh more, so two texts sharing
        // whole words outrank two merely sharing letters.
        bump(&mut v, b"w:", token.as_bytes(), 1.0);
        let padded: Vec<char> = std::iter::once('^')
            .chain(token.chars())
            .chain(std::iter::once('$'))
            .collect();
        for gram in padded.windows(3) {
            let gram: String = gram.iter().collect();
            bump(&mut v, b"c:", gram.as_bytes(), 0.5);
        }
    }
    normalise(&mut v);
    v
}

fn bump(v: &mut [f32], prefix: &[u8], feature: &[u8], weight: f32) {
    let h = fnv1a(prefix, feature);
    let index = (h % DIMENSION as u64) as usize;
    let sign = if (h >> 63) == 0 { 1.0 } else { -1.0 };
    v[index] += sign * weight;
}

/// FNV-1a, 64-bit. Not cryptographic and not meant to be: it only has to be
/// fast, stable across builds and platforms, and spread features evenly.
fn fnv1a(prefix: &[u8], bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in prefix.iter().chain(bytes) {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Lowercased runs of letters and digits.
fn tokens(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_lowercase())
        .collect()
}

/// The form two texts are compared in for an EXACT match: lowercased,
/// punctuation dropped, whitespace collapsed. `"Reuters, Ltd."` and
/// `"reuters ltd"` are the same key.
pub fn key(text: &str) -> String {
    tokens(text).join(" ")
}

/// Scale a vector to unit length, leaving an all-zero vector alone.
pub fn normalise(v: &mut [f32]) {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in v.iter_mut() {
            *x /= norm;
        }
    }
}

/// Make a vector of any width into one of [`DIMENSION`] components.
///
/// A model that produces wider vectors is truncated — for models trained with
/// Matryoshka representation, the leading components carry the most meaning,
/// and for any other model this loses some precision but keeps the vectors
/// comparable among themselves. A narrower one is zero-padded. Either way the
/// result is renormalised.
pub fn fit(mut v: Vec<f32>) -> Vec<f32> {
    v.resize(DIMENSION, 0.0);
    normalise(&mut v);
    v
}

/// Cosine similarity of two unit vectors: 1 for identical, 0 for unrelated.
/// Clamped to `[0, 1]`, because a negative similarity means nothing here.
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let na = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let nb = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if na == 0.0 || nb == 0.0 {
        return 0.0;
    }
    (dot / (na * nb)).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_vector_is_deterministic_and_unit_length() {
        let a = embed("Reuters");
        let b = embed("Reuters");
        assert_eq!(a, b);
        assert_eq!(a.len(), DIMENSION);
        let norm: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-4, "norm was {norm}");
    }

    #[test]
    fn spelling_variants_are_nearer_than_strangers() {
        let smith = embed("John Smith");
        let variant = embed("J. Smith");
        let other = embed("Reuters Ltd");
        assert!(
            cosine(&smith, &variant) > cosine(&smith, &other),
            "a variant spelling must be nearer than an unrelated name"
        );
        assert!(cosine(&smith, &embed("john smith")) > 0.999);
    }

    #[test]
    fn empty_text_is_the_zero_vector() {
        let z = embed(" -- ");
        assert!(z.iter().all(|x| *x == 0.0));
        assert_eq!(cosine(&z, &embed("anything")), 0.0);
    }

    #[test]
    fn the_key_drops_case_and_punctuation() {
        assert_eq!(key("Reuters, Ltd."), "reuters ltd");
        assert_eq!(key("  Donald   Trump "), "donald trump");
    }

    #[test]
    fn fit_makes_any_width_the_index_width() {
        assert_eq!(fit(vec![1.0; 768]).len(), DIMENSION);
        let short = fit(vec![3.0, 4.0]);
        assert_eq!(short.len(), DIMENSION);
        assert!((short[0] - 0.6).abs() < 1e-6 && (short[1] - 0.8).abs() < 1e-6);
    }
}
