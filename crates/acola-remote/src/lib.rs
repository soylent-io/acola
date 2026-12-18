//! Remote side: FUSE file system, caches, staging and the remote platform layer.

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub mod agent;
pub mod fs;
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
mod fuse;
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub mod lanes;
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
mod meter;
pub mod overlay;
pub mod platform;
pub mod pull;
pub mod replay;
pub mod samepath;
pub mod staging;
pub mod store;
pub mod workdir;

#[cfg(test)]
mod overlay_tests;
#[cfg(test)]
mod tests;
