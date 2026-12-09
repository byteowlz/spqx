//! Shared speech-project mechanism for CLI, Web and native renderers.
//!
//! This crate never loads models, starts playback, enrolls voices or contacts a network.
#![forbid(unsafe_code)]

mod command;
mod error;
mod model;
mod render;
mod store;

pub use command::{Command, TakeInput, TakeMetadata, Timing};
pub use error::{Error, Result};
pub use model::{Asset, Clip, Overlap, Passage, Project, Speaker, Take, Voice, RATE};
pub use render::Export;
pub use store::{Applied, Mutation, Store, View};

/// Machine-readable schema for the real-audio project format, not sample-backed r7 fixtures.
pub fn project_schema() -> serde_json::Value {
    let mut schema =
        serde_json::to_value(schemars::schema_for!(Project)).expect("schema serializes");
    schema["properties"]["version"]["const"] = serde_json::json!(2);
    schema
}

/// Machine-readable schema shared by human and agent edit operations.
pub fn command_schema() -> serde_json::Value {
    serde_json::to_value(schemars::schema_for!(Command)).expect("schema serializes")
}

#[cfg(test)]
mod tests;
