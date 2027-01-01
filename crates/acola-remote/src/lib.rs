//! Remote side: FUSE file system, caches, staging and the remote platform layer.

#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
pub mod agent;
mod delta;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod exec;
pub mod feed;
pub mod fs;
#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
mod fuse;
#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
pub mod git;
mod git_index;
pub mod hostfile;
#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
pub mod lanes;
#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
mod meter;
#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
pub mod outdirs;
pub mod overlay;
pub mod platform;
pub mod pull;
pub mod replay;
pub mod samepath;
pub mod staging;
pub mod store;
pub mod stream;
#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "macos"))]
pub mod sweep;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod union;
pub mod workdir;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod xattr;

#[cfg(test)]
mod overlay_tests;
#[cfg(test)]
mod tests;
