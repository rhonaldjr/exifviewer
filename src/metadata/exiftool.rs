//! Optional ExifTool backend.
//!
//! ExifTool is looked up in this order: the copy bundled with the SnapInfo
//! package (with its own Perl), a copy the user downloaded from inside
//! SnapInfo (run with the system Perl), then `exiftool` on the PATH.
//!
//! ExifTool (by Phil Harvey) decodes manufacturer maker notes far beyond
//! what the native parser offers. It is run as a separate process with:
//! - an argument vector (no shell), and the file given as a canonical
//!   absolute path (always starting with `/`) so it can never be mistaken
//!   for an option;
//! - `-config ''` so no user/site config file (Perl code) is loaded;
//! - a cleared environment (no `PERL5OPT`, `PERL5LIB`, ...);
//! - a hard timeout and a cap on the amount of output read.

use super::groups::{classify, humanize, label_override};
use super::{Backend, Entry, Group, Metadata};
use crate::format::FileFormat;
use crate::limits::{MAX_VALUE_CHARS, truncate_chars};
use serde_json::Value as Json;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Maximum time ExifTool may take for one file.
pub const TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum JSON output accepted from ExifTool.
pub const MAX_OUTPUT: u64 = 32 * 1024 * 1024;

/// Where a usable ExifTool was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallKind {
    /// Shipped with the SnapInfo package (ExifTool + Perl runtime).
    Bundled,
    /// Downloaded by the user from inside SnapInfo.
    Downloaded,
    /// An `exiftool` installed on the system.
    System,
}

impl InstallKind {
    pub fn label(self) -> &'static str {
        match self {
            InstallKind::Bundled => "bundled with SnapInfo",
            InstallKind::Downloaded => "downloaded by SnapInfo",
            InstallKind::System => "installed on this system",
        }
    }
}

/// A usable ExifTool: either an executable, or a Perl interpreter + script.
#[derive(Debug, Clone)]
pub struct Install {
    pub kind: InstallKind,
    perl: Option<PathBuf>,
    program: PathBuf,
    pub version: String,
}

impl Install {
    /// A command with a hardened environment, ready for ExifTool arguments.
    fn command(&self) -> Command {
        let mut cmd = match &self.perl {
            Some(perl) => {
                let mut c = Command::new(perl);
                // -T would refuse the cleared environment; plain run is fine
                // because no environment or config is passed through.
                c.arg(&self.program);
                c
            }
            None => Command::new(&self.program),
        };
        cmd.arg("-config")
            .arg("") // must be the first ExifTool option: no config file
            .env_clear()
            .env("PATH", "/usr/local/bin:/usr/bin:/bin")
            .env("LC_ALL", "C.UTF-8");
        cmd
    }

    /// Display name, e.g. `ExifTool 13.69`.
    pub fn name(&self) -> String {
        format!("ExifTool {}", self.version)
    }
}

static INSTALL: Mutex<Option<Option<Install>>> = Mutex::new(None);

/// The ExifTool SnapInfo will use, if any (looked up once, see [`refresh`]).
pub fn find() -> Option<Install> {
    let mut guard = INSTALL.lock().unwrap_or_else(|e| e.into_inner());
    guard.get_or_insert_with(discover).clone()
}

/// Look for ExifTool again (after a download).
pub fn refresh() -> Option<Install> {
    let found = discover();
    *INSTALL.lock().unwrap_or_else(|e| e.into_inner()) = Some(found.clone());
    found
}

/// Whether the ExifTool backend can be used.
pub fn available() -> bool {
    find().is_some()
}

/// Directory where SnapInfo keeps a downloaded ExifTool.
pub fn download_dir() -> Option<PathBuf> {
    crate::paths::user_data_dir().map(|d| d.join("exiftool").join(PINNED_VERSION))
}

/// The ExifTool version SnapInfo downloads / bundles.
pub const PINNED_VERSION: &str = env!("SNAPINFO_EXIFTOOL_VERSION");

/// Perl interpreter on the system (absolute PATH entries only).
pub fn system_perl() -> Option<PathBuf> {
    search_path(std::env::var_os("PATH")?.as_os_str(), "perl")
}

fn discover() -> Option<Install> {
    let mut candidates = Vec::new();
    if let Some(dir) = crate::paths::bundle_dir() {
        candidates.push((
            InstallKind::Bundled,
            Some(dir.join("perl/bin/perl")),
            dir.join("exiftool/exiftool"),
        ));
    }
    if let (Some(dir), Some(perl)) = (download_dir(), system_perl()) {
        candidates.push((InstallKind::Downloaded, Some(perl), dir.join("exiftool")));
    }
    if let Some(path) = std::env::var_os("PATH")
        && let Some(exe) = search_path(&path, "exiftool")
    {
        candidates.push((InstallKind::System, None, exe));
    }
    candidates.into_iter().find_map(|(kind, perl, program)| {
        let files_ok = program.is_file() && perl.as_ref().is_none_or(|p| is_safe_executable(p));
        if !files_ok || (kind != InstallKind::System && !is_not_world_writable(&program)) {
            return None;
        }
        let mut install = Install {
            kind,
            perl,
            program,
            version: String::new(),
        };
        install.version = probe_version(&install)?;
        Some(install)
    })
}

/// Ask ExifTool for its version; `None` if it does not run correctly.
fn probe_version(install: &Install) -> Option<String> {
    let mut cmd = install.command();
    cmd.arg("-ver");
    let out = run_limited(cmd, Duration::from_secs(10), 1024).ok()?;
    let v = String::from_utf8_lossy(&out).trim().to_owned();
    (!v.is_empty() && v.len() < 32 && v.chars().all(|c| c.is_ascii_digit() || c == '.'))
        .then_some(v)
}

fn is_safe_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p)
        .map(|m| {
            m.is_file()
                && m.permissions().mode() & 0o111 != 0
                && m.permissions().mode() & 0o002 == 0
        })
        .unwrap_or(false)
}

fn is_not_world_writable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p)
        .map(|m| m.permissions().mode() & 0o002 == 0)
        .unwrap_or(false)
}

/// Search absolute `PATH` entries only: a relative entry such as `.` would
/// let a file in the current directory pose as ExifTool.
fn search_path(path_var: &std::ffi::OsStr, name: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(path_var)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|p| {
            std::fs::metadata(p)
                .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
        })
}

/// Read metadata of `path` with ExifTool.
pub fn read(path: &Path, data: &[u8]) -> Result<Metadata, String> {
    let install = find().ok_or("ExifTool is not available")?;
    let abs = path
        .canonicalize()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut cmd = install.command();
    cmd.args(["-json", "-G1", "-a", "-s", "-charset", "filename=utf8"])
        .arg(&abs);
    let stdout = run_limited(cmd, TIMEOUT, MAX_OUTPUT)?;
    let ext = path.extension().and_then(|e| e.to_str());
    let format = FileFormat::detect(data, ext);
    let mut md = parse_json(&stdout, format)?;
    md.engine = install.name();
    md.sort();
    Ok(md)
}

/// Run a command, returning its stdout. Kills it after `timeout` and fails
/// if it writes more than `max_output` bytes.
pub fn run_limited(
    mut cmd: Command,
    timeout: Duration,
    max_output: u64,
) -> Result<Vec<u8>, String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("could not start ExifTool: {e}"))?;
    let mut stdout = child.stdout.take().ok_or("no stdout")?;
    let mut stderr = child.stderr.take().ok_or("no stderr")?;
    let out_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let res = (&mut stdout).take(max_output + 1).read_to_end(&mut buf);
        // Keep draining so the child never blocks on a full pipe.
        let _ = std::io::copy(&mut stdout, &mut std::io::sink());
        res.map(|_| buf)
    });
    let err_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = (&mut stderr).take(64 * 1024).read_to_end(&mut buf);
        let _ = std::io::copy(&mut stderr, &mut std::io::sink());
        String::from_utf8_lossy(&buf).into_owned()
    });

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() >= timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("ExifTool timed out after {} s", timeout.as_secs()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(format!("ExifTool failed: {e}")),
        }
    };
    let stdout = out_reader
        .join()
        .map_err(|_| "reader thread panicked")?
        .map_err(|e| format!("reading ExifTool output: {e}"))?;
    let stderr = err_reader.join().unwrap_or_default();
    if stdout.len() as u64 > max_output {
        return Err("ExifTool output exceeded the size limit".into());
    }
    // ExifTool exits non-zero for files it cannot read but may still have
    // printed useful JSON (e.g. with an Error tag); only fail without output.
    if !status.success() && stdout.is_empty() {
        let msg = stderr.lines().next().unwrap_or("unknown error").trim();
        return Err(format!("ExifTool failed: {msg}"));
    }
    Ok(stdout)
}

/// Convert `exiftool -json -G1 -a -s` output to our model.
pub fn parse_json(bytes: &[u8], format: FileFormat) -> Result<Metadata, String> {
    let json: Json =
        serde_json::from_slice(bytes).map_err(|e| format!("invalid ExifTool output: {e}"))?;
    let obj = json
        .as_array()
        .and_then(|a| a.first())
        .and_then(Json::as_object)
        .ok_or("unexpected ExifTool output")?;
    let mut entries = Vec::new();
    let mut warnings = Vec::new();
    for (key, val) in obj {
        if key == "SourceFile" {
            continue;
        }
        let (group1, name) = key.split_once(':').unwrap_or(("", key.as_str()));
        let value = truncate_chars(&json_to_string(val), MAX_VALUE_CHARS);
        if group1 == "ExifTool" && (name == "Warning" || name == "Error") {
            warnings.push(value);
            continue;
        }
        if value.trim().is_empty() {
            continue;
        }
        entries.push(Entry {
            group: exiftool_group(group1, name),
            name: name.to_owned(),
            label: label_override(name).map_or_else(|| humanize(name), str::to_owned),
            value,
            raw: None,
            source: group1.to_owned(),
        });
    }
    Ok(Metadata {
        format,
        backend: Backend::ExifTool,
        engine: "ExifTool".into(),
        entries,
        warnings,
    })
}

fn json_to_string(v: &Json) -> String {
    match v {
        Json::String(s) => s.clone(),
        Json::Array(a) => a.iter().map(json_to_string).collect::<Vec<_>>().join(", "),
        Json::Null => String::new(),
        other => other.to_string(),
    }
}

/// Groups that hold standard (non vendor-specific) metadata.
const STANDARD_GROUPS: &[&str] = &[
    "IFD0",
    "IFD1",
    "IFD2",
    "IFD3",
    "SubIFD",
    "SubIFD1",
    "SubIFD2",
    "ExifIFD",
    "InteropIFD",
    "GPS",
    "Composite",
    "File",
    "System",
    "ExifTool",
    "JFIF",
    "ICC_Profile",
    "ICC-header",
    "ICC-meas",
    "ICC-view",
    "IPTC",
    "Photoshop",
    "PNG",
    "MPF0",
    "MPImage2",
    "MPImage3",
    "Track1",
    "QuickTime",
];

fn exiftool_group(group1: &str, name: &str) -> Group {
    match group1 {
        "System" | "File" | "ExifTool" => return Group::File,
        "IFD1" => return Group::Thumbnail,
        _ => {}
    }
    // Names ExifTool uses that differ from the EXIF specification names.
    let by_name = match name {
        "ISO" | "ShutterSpeed" | "Aperture" | "LightValue" | "ExposureCompensation" => {
            Some(Group::Exposure)
        }
        "LensID"
        | "LensType"
        | "Lens"
        | "LensInfo"
        | "LensSpec"
        | "FocalLength35efl"
        | "FocalLengthIn35mmFormat"
        | "ScaleFactor35efl"
        | "FOV"
        | "HyperfocalDistance"
        | "CircleOfConfusion" => Some(Group::Lens),
        "SerialNumber"
        | "InternalSerialNumber"
        | "FirmwareVersion"
        | "ShutterCount"
        | "CameraType"
        | "OwnerName" => Some(Group::Camera),
        "CreateDate"
        | "ModifyDate"
        | "SubSecDateTimeOriginal"
        | "SubSecCreateDate"
        | "SubSecModifyDate" => Some(Group::DateTime),
        "ImageHeight" | "ExifImageWidth" | "ExifImageHeight" | "ImageSize" | "Megapixels" => {
            Some(Group::Image)
        }
        _ => None,
    };
    if let Some(g) = by_name {
        return g;
    }
    let g = classify(name, group1.starts_with("GPS"), false);
    if g != Group::Other {
        return g;
    }
    if group1.starts_with("XMP") || STANDARD_GROUPS.contains(&group1) {
        Group::Other
    } else {
        // Canon, Nikon, Sony, FujiFilm, Olympus, Panasonic, MakerNotes, ...
        Group::MakerNotes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"[{
        "SourceFile": "/photos/a.CR2",
        "ExifTool:ExifToolVersion": 13.1,
        "ExifTool:Warning": "Minor issue",
        "System:FileSize": "25 MB",
        "IFD0:Make": "Canon",
        "IFD0:Model": "Canon EOS 5D Mark IV",
        "ExifIFD:ExposureTime": "1/200",
        "ExifIFD:ISO": 800,
        "ExifIFD:CreateDate": "2026:01:01 10:00:00",
        "Canon:LensType": "Canon EF 24-70mm f/2.8L II USM",
        "Canon:ShutterCount": 12345,
        "Canon:AFPointsInFocus": [1, 2, 3],
        "Composite:LensID": "Canon EF 24-70mm f/2.8L II USM",
        "GPS:GPSLatitude": "51 deg 30' 0.00\" N",
        "XMP-dc:Creator": "Someone",
        "IFD0:Artist": "",
        "ExifIFD:FNumber": 8.0,
        "IFD1:ThumbnailLength": 12000
    }]"#;

    #[test]
    fn maps_exiftool_groups() {
        let md = parse_json(SAMPLE.as_bytes(), FileFormat::TiffRaw).unwrap();
        let g = |n: &str| md.entries.iter().find(|e| e.name == n).unwrap().group;
        assert_eq!(g("Make"), Group::Camera);
        assert_eq!(g("ISO"), Group::Exposure);
        assert_eq!(g("ExposureTime"), Group::Exposure);
        assert_eq!(g("CreateDate"), Group::DateTime);
        assert_eq!(g("LensType"), Group::Lens);
        assert_eq!(g("LensID"), Group::Lens);
        assert_eq!(g("ShutterCount"), Group::Camera);
        assert_eq!(g("AFPointsInFocus"), Group::MakerNotes);
        assert_eq!(g("GPSLatitude"), Group::Gps);
        assert_eq!(g("Creator"), Group::Other);
        assert_eq!(g("ThumbnailLength"), Group::Thumbnail);
        assert_eq!(g("FileSize"), Group::File);
        assert_eq!(md.value("AFPointsInFocus"), Some("1, 2, 3"));
        assert_eq!(md.warnings, vec!["Minor issue".to_string()]);
        assert!(md.entries.iter().all(|e| e.name != "SourceFile"));
        let lens = md.entries.iter().find(|e| e.name == "LensID").unwrap();
        assert_eq!(lens.label, "Lens ID");
        assert_eq!(lens.source, "Composite");
        assert!(md.entries.iter().all(|e| e.name != "Artist"));
        let f = md.entries.iter().find(|e| e.name == "FNumber").unwrap();
        assert_eq!((f.label.as_str(), f.value.as_str()), ("Aperture", "8.0"));
    }

    #[test]
    fn rejects_bad_json() {
        assert!(parse_json(b"not json", FileFormat::Jpeg).is_err());
        assert!(parse_json(b"[]", FileFormat::Jpeg).is_err());
        assert!(parse_json(b"{}", FileFormat::Jpeg).is_err());
    }

    #[test]
    fn path_search_ignores_relative_entries() {
        let dir = std::env::temp_dir().join(format!("snapinfo-path-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("fake-tool");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let abs = std::ffi::OsString::from(dir.as_os_str());
        assert_eq!(search_path(&abs, "fake-tool"), Some(exe.clone()));
        // The same directory given relatively must be ignored.
        let prev = std::env::current_dir().unwrap();
        let rel = std::ffi::OsString::from(".");
        std::env::set_current_dir(&dir).unwrap();
        let found = search_path(&rel, "fake-tool");
        std::env::set_current_dir(prev).unwrap();
        assert_eq!(found, None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn run_limited_enforces_timeout_and_size() {
        let mut slow = Command::new("sleep");
        slow.arg("5");
        let t = Instant::now();
        let err = run_limited(slow, Duration::from_millis(200), 1024).unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(t.elapsed() < Duration::from_secs(3));

        let mut big = Command::new("head");
        big.args(["-c", "5000", "/dev/zero"]);
        let err = run_limited(big, Duration::from_secs(5), 1000).unwrap_err();
        assert!(err.contains("size limit"), "{err}");

        let mut ok = Command::new("echo");
        ok.arg("hi");
        assert_eq!(
            run_limited(ok, Duration::from_secs(5), 1000).unwrap(),
            b"hi\n"
        );
    }
}
