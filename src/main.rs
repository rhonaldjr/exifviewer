//! SnapInfo: a simple, fast and secure EXIF viewer for Linux.

mod app;
mod format;
mod limits;
mod metadata;
mod preview;

use clap::Parser;
use metadata::{Backend, Group, Metadata};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// Command line interface.
#[derive(Debug, Parser)]
#[command(version, about)]
struct Cli {
    /// Photographs to open (JPEG, PNG, TIFF, WebP, HEIF or camera RAW).
    files: Vec<PathBuf>,

    /// Print grouped metadata to the terminal instead of opening a window.
    #[arg(long, conflicts_with = "json")]
    print: bool,

    /// Print metadata as JSON instead of opening a window.
    #[arg(long)]
    json: bool,

    /// Write the preview of the (single) input file as PNG to this path.
    #[arg(long, value_name = "PNG", hide = true)]
    export_preview: Option<PathBuf>,

    /// Metadata engine to use (default: built-in kamadak-exif, or the
    /// engine last chosen in the window).
    #[arg(long, value_enum)]
    backend: Option<Backend>,
}

/// Load a file and read its metadata.
pub fn load_metadata(path: &Path, backend: Backend) -> Result<Metadata, String> {
    let data = limits::read_file_limited(path, limits::MAX_FILE_SIZE).map_err(|e| e.to_string())?;
    Ok(metadata::read(path, &data, backend))
}

fn print_text(path: &Path, md: &Metadata, out: &mut impl Write) -> std::io::Result<()> {
    writeln!(out, "== {} ==", path.display())?;
    for group in Group::ALL {
        let entries: Vec<_> = md.group(group).collect();
        if entries.is_empty() {
            continue;
        }
        writeln!(out, "[{}]", group.label())?;
        let width = entries
            .iter()
            .map(|e| e.label.chars().count())
            .max()
            .unwrap_or(0);
        for e in entries {
            writeln!(out, "  {:width$} : {}", e.label, e.value)?;
        }
    }
    for w in &md.warnings {
        writeln!(out, "  ! {w}")?;
    }
    writeln!(out)
}

fn run_cli(cli: &Cli) -> ExitCode {
    if cli.backend == Some(Backend::ExifTool) && !metadata::exiftool::available() {
        eprintln!(
            "snapinfo: ExifTool is not installed. Install it with \
             `sudo apt install libimage-exiftool-perl` (Debian/Ubuntu) or \
             `sudo dnf install perl-Image-ExifTool` (Fedora), or use --backend native."
        );
        return ExitCode::FAILURE;
    }
    let mut failed = false;
    let mut json = Vec::new();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    for path in &cli.files {
        match load_metadata(path, cli.backend.unwrap_or_default()) {
            Ok(md) if cli.json => json.push(serde_json::json!({
                "file": path.display().to_string(),
                "metadata": md,
            })),
            Ok(md) => {
                if print_text(path, &md, &mut out).is_err() {
                    return ExitCode::FAILURE;
                }
            }
            Err(e) => {
                eprintln!("snapinfo: {e}");
                failed = true;
            }
        }
    }
    if cli.json {
        let _ = serde_json::to_writer_pretty(&mut out, &json);
        let _ = writeln!(out);
    }
    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// Write the preview of `input` to `out` as PNG (debugging aid).
fn export_preview(input: &Path, out: &Path) -> Result<(), String> {
    let data =
        limits::read_file_limited(input, limits::MAX_FILE_SIZE).map_err(|e| e.to_string())?;
    let format = format::FileFormat::detect(&data, input.extension().and_then(|e| e.to_str()));
    match preview::generate(&data, format, 2560) {
        preview::Outcome::Ready(p) => {
            eprintln!(
                "{:?} preview, source {}x{}, shown {}x{}",
                p.origin,
                p.source_size.0,
                p.source_size.1,
                p.image.width(),
                p.image.height()
            );
            p.image.save(out).map_err(|e| e.to_string())
        }
        preview::Outcome::Unavailable(why) => Err(format!("No preview available: {why}")),
    }
}

fn main() -> ExitCode {
    env_logger::init();
    let cli = Cli::parse();
    if let Some(out) = &cli.export_preview {
        let [input] = cli.files.as_slice() else {
            eprintln!("snapinfo: --export-preview needs exactly one input file");
            return ExitCode::FAILURE;
        };
        return match export_preview(input, out) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("snapinfo: {e}");
                ExitCode::FAILURE
            }
        };
    }
    if cli.print || cli.json {
        if cli.files.is_empty() {
            eprintln!("snapinfo: --print/--json need at least one file");
            return ExitCode::FAILURE;
        }
        return run_cli(&cli);
    }
    match app::run(cli.files, cli.backend) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("snapinfo: could not open the window: {e}");
            ExitCode::FAILURE
        }
    }
}
