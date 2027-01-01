//! Local side: tree server, platform layer, predictor and result applier.

pub mod apply;
pub mod breadth;
pub mod deleted;
pub mod delta;
pub mod exec;
pub mod identity;
pub mod node;
pub mod platform;
pub mod serve;
pub mod templog;

// These need permission bits, FIFOs and `*at` calls.
#[cfg(all(test, unix))]
mod tests;
#[cfg(all(test, windows))]
mod windows_tests;

pub use apply::{Applier, Failure, Op, Report, Sums};
pub use breadth::Breadth;
pub use identity::{Registry, TreeEntry, git_top, tree_root};
pub use node::Tree;
pub use serve::{Pool, Request, Transport, push_path, root_attr, serve};
