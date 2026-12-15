//! ExifViewer: a simple, fast and secure EXIF viewer for Linux.

use clap::Parser;
use std::path::PathBuf;

/// Command line interface.
#[derive(Debug, Parser)]
#[command(version, about)]
struct Cli {
    /// Photographs to open (JPEG, PNG, TIFF, WebP, HEIF or camera RAW).
    files: Vec<PathBuf>,
}

fn main() -> anyhow::Result<()> {
    env_logger::init();
    let cli = Cli::parse();
    log::info!("starting with {} file(s)", cli.files.len());
    Ok(())
}
