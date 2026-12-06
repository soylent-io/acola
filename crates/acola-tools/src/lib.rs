//! Tool knowledge for acola (openspec change tool-integration): presets (design.md T3) and the
//! `.acola` model for output directories, fetch and push rules and the output store (T4, T10).
//! Not yet wired into the binary, except for the agent's `--output-dirs`.

pub mod config;
pub mod hints;
pub mod plan;
pub mod preset;

pub use config::{Config, Error, PresetOverride, PushFiles, Settings, Store};
pub use plan::{Mode, Plan};
pub use preset::{Kind, OutputDir, Preset, Return, RootFiles, Rules, Transfer, Var, detect};

#[cfg(test)]
mod tests;
