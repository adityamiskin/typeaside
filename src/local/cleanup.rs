use super::{AVAILABLE, ModelId, assets::WORD_FIXER, download_assets, inventory_assets};
use crate::config::{AppCategory, AppConfig, SpeechSource, Tone};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};
use typeaside_hex_cleanup::{Asr, WordFixer};

const FILES: [&str; 3] = [
    "tokenizer.json",
    "runtime.json",
    "cleanup_tagger_v3.int8.onnx",
];

pub struct CleanupModel;
impl CleanupModel {
    pub const LABEL: &str = "Hex Word Fixer";
    pub fn size_mb() -> u64 {
        WORD_FIXER.size.div_ceil(1_000_000)
    }
    pub fn directory() -> Result<PathBuf> {
        Ok(super::models_directory()?.join("word-fixer"))
    }
    pub fn installed() -> bool {
        AVAILABLE
            && Self::directory().is_ok_and(|dir| {
                fs::read_to_string(dir.join("installed"))
                    .ok()
                    .zip(inventory_assets(&dir, FILES.into_iter()).ok())
                    .is_some_and(|(saved, current)| saved == current)
            })
    }
    pub fn download(cancel: &AtomicBool, progress: impl Fn(u8)) -> Result<()> {
        let dir = Self::directory()?;
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(download_assets(&dir, &[WORD_FIXER], cancel, progress))?;
        extract(&dir)
    }
    pub fn remove() -> Result<()> {
        super::unload();
        let dir = Self::directory()?;
        if dir.exists() {
            fs::remove_dir_all(dir)?;
        }
        Ok(())
    }
    /// Deletes S1-mini by Superwhisper, which Word Fixer replaced. True when it was installed,
    /// so its user's on-device editing should download Word Fixer.
    pub fn remove_previous() -> bool {
        super::models_directory()
            .map(|dir| dir.join("s1-mini"))
            .is_ok_and(|dir| dir.exists() && fs::remove_dir_all(dir).is_ok())
    }
}

/// Unpacks the verified archive and marks the bundle installed.
fn extract(dir: &Path) -> Result<()> {
    let archive = dir.join(WORD_FIXER.name);
    let mut zip = zip::ZipArchive::new(fs::File::open(&archive)?)?;
    let _ = fs::remove_file(dir.join("installed"));
    for name in FILES {
        let mut entry = zip
            .by_name(&format!("cleanup-v3/{name}"))
            .with_context(|| format!("Word Fixer archive lacks {name}"))?;
        let part = dir.join(format!("{name}.part"));
        std::io::copy(&mut entry, &mut fs::File::create(&part)?)?;
        fs::rename(part, dir.join(name))?;
    }
    fs::remove_file(archive)?;
    fs::write(
        dir.join("installed.part"),
        inventory_assets(dir, FILES.into_iter())?,
    )?;
    fs::rename(dir.join("installed.part"), dir.join("installed"))?;
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CleanupSettings {
    /// Parakeet-family transcripts may gain punctuation between unpunctuated words.
    parakeet: bool,
    casual: bool,
    /// Dictionary words, which Word Fixer never deletes or splits.
    terms: Vec<String>,
}
impl CleanupSettings {
    /// Whether a dictation into this app can reach Word Fixer, before its transcript is known.
    pub fn may_apply(config: &AppConfig, app_id: Option<&str>) -> bool {
        config.editing()
            && config.language.as_deref().is_none_or(english)
            && AppCategory::of(app_id) != AppCategory::Code
            && CleanupModel::installed()
    }
    pub fn for_app(config: &AppConfig, app_id: Option<&str>, text: &str) -> Option<Self> {
        // Word Fixer is English-only. Parakeet v3, Cohere Transcribe 2 and API speech report no
        // detected language, so Auto checks the transcript itself; the English-only models
        // always transcribe English.
        let local = |models: &[ModelId]| {
            config.transcription == SpeechSource::Local && models.contains(&config.local_model)
        };
        let english = config.language.is_some()
            || local(&[ModelId::ParakeetUnifiedEn, ModelId::NemotronEn])
            || whatlang::detect_lang(text) == Some(whatlang::Lang::Eng);
        let category = AppCategory::of(app_id);
        (english && Self::may_apply(config, app_id)).then(|| Self {
            parakeet: local(&[
                ModelId::ParakeetV3,
                ModelId::ParakeetUnifiedEn,
                ModelId::NemotronEn,
            ]),
            casual: config.styles.get(category) == Tone::VeryCasual,
            terms: config.dictionary.clone(),
        })
    }
}

fn english(language: &str) -> bool {
    language
        .split(['-', '_'])
        .next()
        .is_some_and(|s| s.eq_ignore_ascii_case("en"))
}

pub(super) struct Model(WordFixer);
impl Model {
    pub fn load() -> Result<Self> {
        ensure!(
            CleanupModel::installed(),
            "Download Hex Word Fixer in Settings first"
        );
        WordFixer::load(&CleanupModel::directory()?)
            .map(Self)
            .map_err(anyhow::Error::msg)
    }

    pub fn clean(&self, raw: &str, settings: CleanupSettings) -> Result<String> {
        let asr = if settings.parakeet {
            Asr::Parakeet
        } else {
            Asr::Punctuated
        };
        self.0
            .clean(raw, asr, settings.casual, &settings.terms)
            .map_err(anyhow::Error::msg)
    }
}
