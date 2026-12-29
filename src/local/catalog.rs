use super::{AVAILABLE, assets::Asset, inventory};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    str::FromStr,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelId {
    #[default]
    ParakeetV3,
    #[serde(rename = "cohere-2")]
    Cohere2,
    #[serde(rename = "cohere-2-nano")]
    Cohere2Nano,
    WhisperTurbo,
    ParakeetUnifiedEn,
    NemotronEn,
}
impl ModelId {
    pub const ALL: [Self; 6] = [
        Self::ParakeetV3,
        Self::Cohere2,
        Self::Cohere2Nano,
        Self::WhisperTurbo,
        Self::ParakeetUnifiedEn,
        Self::NemotronEn,
    ];
    pub fn key(self) -> &'static str {
        match self {
            Self::ParakeetV3 => "parakeet-v3",
            Self::Cohere2 => "cohere-2",
            Self::Cohere2Nano => "cohere-2-nano",
            Self::WhisperTurbo => "whisper-turbo",
            Self::ParakeetUnifiedEn => "parakeet-unified-en",
            Self::NemotronEn => "nemotron-en",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::ParakeetV3 => "Parakeet v3",
            Self::Cohere2 => "Cohere Transcribe 2",
            Self::Cohere2Nano => "Cohere Transcribe 2 Nano",
            Self::WhisperTurbo => "Whisper large-v3-turbo",
            Self::ParakeetUnifiedEn => "Parakeet Unified",
            Self::NemotronEn => "Nemotron English",
        }
    }
    pub fn description(self) -> &'static str {
        match self {
            Self::ParakeetV3 => "25 European languages",
            Self::Cohere2 => "14 languages incl. CJK, most accurate",
            Self::Cohere2Nano => "14 languages incl. CJK, fast on CPU",
            Self::WhisperTurbo => "99 languages",
            Self::ParakeetUnifiedEn => "English, GPU accelerated",
            Self::NemotronEn => "English, fastest, streams while you speak",
        }
    }
    pub fn index(self) -> usize {
        Self::ALL.iter().position(|id| *id == self).unwrap()
    }
    pub(super) fn assets(self) -> &'static [Asset] {
        use super::assets::*;
        match self {
            Self::ParakeetV3 => &PARAKEET_V3,
            Self::Cohere2 => &COHERE_2,
            Self::Cohere2Nano => &COHERE_2_NANO,
            Self::WhisperTurbo => &WHISPER_TURBO,
            Self::ParakeetUnifiedEn => &PARAKEET_UNIFIED_EN,
            Self::NemotronEn => &NEMOTRON_EN,
        }
    }
    pub fn size_mb(self) -> u64 {
        self.assets()
            .iter()
            .map(|a| a.size)
            .sum::<u64>()
            .div_ceil(1_000_000)
    }
    pub fn directory(self) -> Result<PathBuf> {
        Ok(super::models_directory()?.join(self.key()))
    }
    pub fn installed(self) -> bool {
        AVAILABLE && self.directory().is_ok_and(|dir| self.installed_in(&dir))
    }
    pub(super) fn installed_in(self, dir: &Path) -> bool {
        fs::read_to_string(dir.join("installed"))
            .ok()
            .zip(inventory(self, dir).ok())
            .is_some_and(|(saved, current)| saved == current)
    }
    pub fn available(self) -> Option<Self> {
        std::iter::once(self)
            .chain(Self::ALL)
            .find(|model| model.installed())
    }
}
impl FromStr for ModelId {
    type Err = anyhow::Error;
    fn from_str(key: &str) -> Result<Self> {
        // Cohere Transcribe 2 replaced Cohere Transcribe 03-2026, with the same languages.
        if key == "cohere" {
            return Ok(Self::Cohere2);
        }
        // How 0.8.0 to 0.8.3 saved the Cohere Transcribe 2 models.
        let key = match key {
            "cohere2" => "cohere-2",
            "cohere2-nano" => "cohere-2-nano",
            key => key,
        };
        Self::ALL
            .into_iter()
            .find(|id| id.key() == key)
            .ok_or_else(|| anyhow::anyhow!("Unknown on-device model: {key}"))
    }
}
