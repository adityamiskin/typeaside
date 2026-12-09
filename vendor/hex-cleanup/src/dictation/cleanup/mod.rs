//! Replaces hex's cleanup/mod.rs: only the modules the v2 decoder needs.
mod guard;
mod model {
    pub(crate) fn start_install() {}
}
mod stage;
mod tagger;
pub(crate) mod v2;
