pub mod camera;
pub mod convert;
pub mod detect;
pub mod files;
pub mod gate;
pub mod ids;
pub mod mail;
pub mod mp4;
pub mod pipeline;
pub mod schedule;
pub mod settings;
pub mod shared;
#[cfg(test)]
mod small_disk;
pub mod setup;
pub mod sight;
pub mod sysinfo;
pub mod usage;
pub mod visits;
pub mod web;

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;

/// The repository's own tmp directory (ignored by Git).
#[cfg(test)]
fn test_dir() -> std::path::PathBuf {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tmp");
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
