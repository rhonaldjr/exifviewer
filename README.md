# SnapInfo

**A simple, fast and secure photo metadata (EXIF) viewer for Linux.**

Open one or more photographs (JPEG, PNG, TIFF, WebP, HEIF or camera RAW), see a preview, and browse their metadata, neatly grouped. SnapInfo opens on the information photographers look for first: **camera and lens**. One click switches to exposure settings, date & time, GPS location, image details or the full tag list.

> **Status:** early development. Track progress in [GitHub Issues](https://github.com/rhonaldjr/exifviewer/issues).

---

## Features

- **Many formats**: JPEG, PNG, TIFF, WebP, HEIF/HEIC and camera RAW files (Canon CR2/CR3, Nikon NEF, Sony ARW, Adobe DNG, Fujifilm RAF, Olympus ORF, Panasonic RW2, Pentax PEF and other TIFF-based RAW formats).
- **Previews**: JPEG/PNG/TIFF/WebP are decoded directly. RAW files show the JPEG preview the camera embedded in the file. If no preview can be produced, SnapInfo says *"No preview available"* and still shows the metadata.
- **Grouped metadata**: Camera · Lens · Exposure · Date & Time · Image · GPS · Description · Maker Notes · Other. Opens on *Camera & Lens*.
- **Readable values**: `1/250 s`, `f/2.8`, `ISO 400`, `50 mm`, GPS coordinates as decimal degrees. The raw values are still available.
- **Multiple files**: open several photos at once (file dialog, drag & drop or command line) and step through them with the arrow keys.
- **Search, copy, export**: filter tags by name or value, copy values to the clipboard, and export a file's metadata as JSON.
- **Optional ExifTool backend**: if [ExifTool](https://exiftool.org) is installed, SnapInfo can use it to decode manufacturer *maker notes* (lens IDs, shutter count, focus details…).
- **Command line mode**: `snapinfo --print photo.jpg` prints grouped metadata (or `--json`) without opening a window. This is handy in scripts.
- **Native Linux app**: a single binary, packaged as `.deb`, `.rpm` and AppImage. Works on both Wayland and X11.

## Why not just ExifTool?

[ExifTool](https://github.com/exiftool/exiftool) is the gold standard for metadata, but it is a Perl command-line tool. SnapInfo is built differently:

| | SnapInfo (native engine) | ExifTool |
|---|---|---|
| Language | Rust (memory-safe) | Perl |
| Runtime dependencies | none | Perl interpreter |
| Interface | desktop GUI with preview, plus CLI | CLI |
| Standard EXIF / GPS / TIFF tags | ✅ | ✅ |
| Proprietary maker notes | basic | ✅ exhaustive |

SnapInfo reads standard metadata itself with the pure-Rust [`kamadak-exif`](https://crates.io/crates/kamadak-exif) library. When you need every vendor-specific detail, switch to the ExifTool backend: SnapInfo runs ExifTool safely in the background and shows its results in the same grouped view.

## Installation

Download the package for your distribution from the [latest release](https://github.com/rhonaldjr/exifviewer/releases/latest).

**Debian / Ubuntu / Linux Mint / Pop!_OS**
```bash
sudo apt install ./snapinfo_*_amd64.deb
```

**Fedora / RHEL / openSUSE**
```bash
sudo dnf install ./snapinfo-*.x86_64.rpm
```

**Any distribution (AppImage)**
```bash
chmod +x SnapInfo-*-x86_64.AppImage
./SnapInfo-*-x86_64.AppImage
```

Every release includes a `SHA256SUMS` file. Check your download with `sha256sum -c SHA256SUMS --ignore-missing`.

**Optional:** install ExifTool for maker-note support: `sudo apt install libimage-exiftool-perl` or `sudo dnf install perl-Image-ExifTool`.

## Usage

```bash
snapinfo                         # open the window, then use File ▸ Open or drag photos in
snapinfo IMG_0001.CR2 *.jpg      # open specific files
snapinfo --print photo.jpg       # print grouped metadata to the terminal
snapinfo --json photo.NEF        # print metadata as JSON
snapinfo --backend exiftool x.ARW  # use ExifTool for full maker notes
```

| Shortcut | Action |
|---|---|
| `Ctrl+O` | Open files |
| `←` / `→` | Previous / next photo |
| `Ctrl+F` | Filter tags |
| `Ctrl+Q` | Quit |

## Security

Photos can come from anywhere, so SnapInfo treats every file as untrusted input:

- Parsing is done in memory-safe Rust. Container and RAW parsing code checks every offset and length and limits loops and recursion.
- File size and image decoding are limited, so a malicious file cannot exhaust memory.
- A file that crashes a parser only fails *that* file; the app keeps running.
- SnapInfo never connects to the network and has no telemetry.
- ExifTool (if used) is started without a shell and with its config file disabled, behind a timeout and an output size limit.
- Dependencies are audited in CI with `cargo-deny`.

To report a vulnerability, see [SECURITY.md](SECURITY.md).

## Building from source

Requires Rust 1.95 or newer ([rustup.rs](https://rustup.rs)). No system development libraries are needed.

```bash
git clone https://github.com/rhonaldjr/exifviewer.git
cd exifviewer
cargo build --release
./target/release/snapinfo
```

Run the checks that CI runs:

```bash
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

## Contributing

Bug reports and feature requests are welcome in [Issues](https://github.com/rhonaldjr/exifviewer/issues). If a photo shows wrong or missing metadata, please mention the camera model and file format. Attach a sample file only if you are comfortable sharing it publicly, since photos may contain GPS location.

## License

[MIT](LICENSE) © 2026 Akrogoniaios Technologies Corp.
