//! Local side: tree server, platform layer, predictor and result applier.

pub mod apply;
pub mod breadth;
pub mod delta;
pub mod identity;
pub mod node;
pub mod platform;
pub mod serve;
pub mod templog;

#[cfg(test)]
mod tests;

pub use apply::{Applier, Failure, Op, Report, Sums};
pub use breadth::Breadth;
pub use identity::{Registry, TreeEntry, tree_root};
pub use node::Tree;
pub use serve::{Pool, Request, Transport, push_path, root_attr, serve};
