//! TypeAside's entry point: the schema-3 path of hex's `cleanup-eval` (eval.rs) for one transcript.
use super::super::guard::ProtectedTerms;
use super::{atoms::Atoms, live, pipeline, post, v3};
use std::{
    path::Path,
    time::{Duration, Instant},
};

/// The recognizer family, which sets how much the model may change punctuation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Asr {
    /// Parakeet and Nemotron: punctuation may be added between unpunctuated words.
    Parakeet,
    /// Every other recognizer: Hex's conservative punctuated policy.
    Punctuated,
}

pub struct WordFixer(v3::runtime::Runtime);

impl WordFixer {
    /// Loads the schema-3 bundle (`tokenizer.json`, `runtime.json`, `cleanup_tagger_v3.int8.onnx`)
    /// and warms it up.
    pub fn load(folder: &Path) -> Result<Self, String> {
        if live::schema_at(folder)? != 3 {
            return Err("unsupported cleanup schema".into());
        }
        v3::runtime::Runtime::load(folder)
            .map(Self)
            .map_err(|skip| skip.reason())
    }

    /// Like Hex, any failing line fails the whole transcript so the caller keeps it as heard.
    pub fn clean(
        &self,
        text: &str,
        asr: Asr,
        casual: bool,
        terms: &[String],
    ) -> Result<String, String> {
        let asr = match asr {
            Asr::Parakeet => v3::config::Asr::Parakeet,
            Asr::Punctuated => v3::config::Asr::Qwen3,
        };
        let deadline = Instant::now() + Duration::from_secs(1);
        let protected = ProtectedTerms::new(terms.iter().map(String::as_str));
        let compounds = post::CompoundVocabulary::new(terms.iter().map(String::as_str));
        let mut rendered = Vec::new();
        for line in text.split('\n') {
            if line.trim().is_empty() {
                rendered.push(line.to_owned());
                continue;
            }
            let atoms = Atoms::new(line);
            let logits = self
                .0
                .score(&atoms.model_words(), asr, casual, Some(deadline))?;
            let (line, _, _) = v3::decode(&atoms, &logits, &self.0.config, asr, &protected)?;
            if Instant::now() >= deadline {
                return Err("cleanup deadline expired".into());
            }
            rendered.push(compounds.join(&line));
        }
        Ok(pipeline::finish(&rendered.join("\n")))
    }
}
