//! Replaces hex's v2/mod.rs: the same submodules, with `api` in place of `eval`; the live
//! dictation entry points are omitted because TypeAside calls `api` directly.
#![allow(dead_code, unused_imports)]
mod atoms;
mod bpe;
mod budget;
mod clock;
mod crf;
mod decode;
pub(crate) mod api;
mod itn;
mod live;
#[cfg(all())]
mod onnx;
mod pipeline;
mod post;
mod render;
mod runtime;
mod safety;
mod v3;

/// Live-only install check; never reached by cleanup-eval.
pub(super) fn is_installed(_: &std::path::Path) -> bool {
    true
}
