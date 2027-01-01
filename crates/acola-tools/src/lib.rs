//! Tool knowledge for acola (openspec change tool-integration): presets (design.md T3) and the
//! `.acola` model for output directories, pull and push rules and the output store (T4, T10).
//! Wired into the binary for the tree's own output directories, `push_files` and `pull_files`;
//! presets are not yet.

pub mod config;
pub mod hints;
pub mod plan;
pub mod preset;
pub mod pull;

pub use config::{Config, Error, PathPatterns, PresetOverride, PullList, Settings, Store};
pub use plan::{Mode, Plan};
pub use preset::{Kind, OutputDir, Preset, Pull, RootFiles, Rules, Transfer, Var, detect};
pub use pull::PullRules;

#[cfg(test)]
mod tests;
