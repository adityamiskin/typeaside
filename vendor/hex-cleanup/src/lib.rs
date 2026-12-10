//! Hex's on-device dictation cleanup, vendored from anomalyco/hex. See README.md.
// Hex's app-side paths stay unpatched so upstream diffs remain small.
#![allow(dead_code)]
mod dictation;
pub use dictation::cleanup::v2::api::{Asr, WordFixer};

// Stand-ins for Hex app modules referenced only by its live dictation path, which is not built
// into an entry point here.
mod app_settings {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum DictationStyle {
        #[default]
        Polished,
        Casual,
    }
}

mod labs {
    pub(crate) fn unload_idle() -> Option<std::time::Duration> {
        None
    }
}

mod transcription {
    pub(crate) mod models {
        #[derive(Clone, Copy)]
        pub(crate) enum TranscriptionModelId {}
        pub(crate) struct Artifact {
            pub architecture: &'static str,
        }
        pub(crate) enum ModelRuntime {
            AppleSpeech,
            Gguf(Artifact),
        }
        pub(crate) struct Definition {
            pub runtime: ModelRuntime,
        }
        pub(crate) fn definition(model: TranscriptionModelId) -> &'static Definition {
            match model {}
        }
    }
}
