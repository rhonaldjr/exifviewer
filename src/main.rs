//! SnapInfo: a simple, fast and secure EXIF viewer for Linux.

mod app;
mod format;
#[cfg(test)]
mod fuzz_tests;
mod install;
mod io_gate;
mod library;
mod limits;
mod metadata;
mod paths;
mod preview;
mod source;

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

    /// Download ExifTool (pinned version, SHA-256 verified) into your user
    /// data folder so the ExifTool engine can be used. Needs Perl.
    #[arg(long)]
    install_exiftool: bool,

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
    let data = read_file(path)?;
    contain(|| metadata::read(path, &data, backend))
}

/// Read the parts of a photo file that metadata and previews need.
fn read_file(path: &Path) -> Result<Vec<u8>, String> {
    source::read(
        path,
        limits::MAX_FILE_SIZE,
        io_gate::Priority::Foreground,
        &mut source::quietly,
    )
    .map_err(|e| e.to_string())
}

/// Run a parser, turning a panic (a bug triggered by a malformed file) into
/// an error for that one file instead of aborting the whole run.
fn contain<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .map_err(|_| "internal error while reading this file (please report it)".to_owned())
}

fn print_text(path: &Path, md: &Metadata, out: &mut impl Write) -> std::io::Result<()> {
    writeln!(out, "== {} ==", limits::display_path(path))?;
    writeln!(out, "Engine: {}", md.engine)?;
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
                eprintln!("snapinfo: {}", limits::sanitize(&e.to_string()));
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
    let data = read_file(input)?;
    let format = format::FileFormat::detect(&data, input.extension().and_then(|e| e.to_str()));
    match contain(|| preview::generate(&data, format, 2560))? {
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

fn install_exiftool_cli() -> ExitCode {
    if metadata::exiftool::system_perl().is_none() {
        eprintln!("snapinfo: ExifTool needs Perl, which was not found. Install `perl` first.");
        return ExitCode::FAILURE;
    }
    let Some(dest) = metadata::exiftool::download_dir() else {
        eprintln!("snapinfo: could not determine your data folder (is HOME set?)");
        return ExitCode::FAILURE;
    };
    eprintln!(
        "Downloading ExifTool {} from {}\ninto {} …",
        install::VERSION,
        install::URL,
        dest.display()
    );
    let last = std::cell::Cell::new(0u64);
    let progress = |done: u64, total: Option<u64>| {
        if done - last.get() >= 1_000_000 || Some(done) == total {
            last.set(done);
            eprint!("\r  {:.1} MB", done as f64 / 1e6);
        }
    };
    let cancel = std::sync::atomic::AtomicBool::new(false);
    match install::download_exiftool(&dest, &progress, &cancel) {
        Ok(_) => match metadata::exiftool::refresh() {
            Some(i) => {
                eprintln!(
                    "\n{} installed and verified ({}).",
                    i.name(),
                    i.kind.label()
                );
                ExitCode::SUCCESS
            }
            None => {
                let _ = std::fs::remove_dir_all(&dest);
                eprintln!("\nsnapinfo: ExifTool was downloaded but could not be started.");
                ExitCode::FAILURE
            }
        },
        Err(e) => {
            eprintln!("\nsnapinfo: {e}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    env_logger::init();
    let cli = Cli::parse();
    if cli.install_exiftool {
        return install_exiftool_cli();
    }
    if let Some(out) = &cli.export_preview {
        let [input] = cli.files.as_slice() else {
            eprintln!("snapinfo: --export-preview needs exactly one input file");
            return ExitCode::FAILURE;
        };
        return match export_preview(input, out) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("snapinfo: {}", limits::sanitize(&e.to_string()));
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
