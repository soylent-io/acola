//! Remote side: FUSE file system, caches, staging and the remote platform layer.

#[cfg(target_os = "linux")]
pub mod agent;
pub mod fs;
#[cfg(target_os = "linux")]
mod fuse;
#[cfg(target_os = "linux")]
pub mod lanes;
#[cfg(target_os = "linux")]
mod meter;
pub mod platform;
pub mod pull;
pub mod samepath;
pub mod staging;
pub mod store;
pub mod workdir;

#[cfg(test)]
mod tests;
