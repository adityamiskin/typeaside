# Hex cleanup (Word Fixer)

On-device dictation cleanup from [anomalyco/hex](https://github.com/anomalyco/hex) at commit
`4ae633ee0a47c0731aace5a464a34cfe50a39320` (MIT, see LICENSE): BPE tokenizer, Tract INT8 ONNX
tagger, 15-state Span-CRF decoder, permanent safety vetoes, punctuation readout, ITN and clock
formatting, post-processing, and rendering, as specified in hex's
`docs/cleanup-v3-runtime.md`. The model bundle (`model-cleanup-tagger-3`, Apache-2.0) is
downloaded by TypeAside, not vendored.

`src/dictation/cleanup/{guard,tagger}.rs`, `src/dictation/short_terms.rs` and
`src/dictation/cleanup/v2/**` come from hex unchanged except:

- `v2/mod.rs` and `cleanup/mod.rs` are replaced: same decoder submodules, `api.rs` (TypeAside's
  entry point, the schema-3 path of hex's `eval.rs`) instead of `eval.rs`.
- macOS uses the ONNX/Tract path like Linux and Windows: `cfg(target_os = "macos")` branches
  (Core ML) are compiled out and the Tract window sizes (140 words, 256 tokens) apply everywhere.
- `v3::config::Asr` drops its `clap::ValueEnum` derive and `runtime::folder` drops color-eyre.
- Test modules and fixtures are omitted.
- `cleanup/stage.rs` and `screen_vocabulary.rs` are verbatim excerpts (`Skip`,
  `is_technical_kebab`).

`lib.rs` holds stand-ins for hex app modules that only its live dictation path references.
