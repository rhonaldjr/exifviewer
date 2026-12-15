# SnapInfo

**A simple, fast and secure photo metadata (EXIF) viewer for Linux.**

Open one or more photographs (JPEG, PNG, TIFF, WebP, HEIF or camera RAW), see a preview, and browse their metadata, neatly grouped. SnapInfo opens on the information photographers look for first: **camera and lens**. One click switches to exposure settings, date & time, GPS location, image details or the full tag list.

> **Status:** early development: the first release is being prepared. Track progress in [GitHub Issues](https://github.com/rhonaldjr/exifviewer/issues).

---

## Features

- **Many formats**: JPEG, PNG, TIFF, WebP, HEIF/HEIC and camera RAW files (Canon CR2/CR3, Nikon NEF, Sony ARW, Adobe DNG, Fujifilm RAF, Olympus ORF, Panasonic RW2, Pentax PEF and other TIFF-based RAW formats).
- **Previews**: JPEG/PNG/TIFF/WebP are decoded directly. RAW files show the JPEG preview the camera embedded in the file. If no preview can be produced, SnapInfo says *"No preview available"* and still shows the metadata.
- **Grouped metadata**: Camera · Lens · Exposure · Date & Time · Image · GPS · Description · Maker Notes · Other. Opens on *Camera & Lens*.
- **Readable values**: `1/250 s`, `f/2.8`, `ISO 400`, `50 mm`, GPS coordinates as decimal degrees. The raw values are still available.
- **Folders and slideshows**: open several photos at once (file dialog, drag & drop or command line), or a whole folder, optionally with its subfolders. Step through them with the arrow keys or play them as a slideshow, with each photo's metadata alongside it. During a slideshow a countdown in the corner shows the seconds until the next photo (click it to pause), and photos dissolve gently into each other (turn this off with **View ▸ Slideshow Transitions**). While you look at a photo, SnapInfo prepares the next few in the background, so stepping through a shoot or playing a slideshow shows each photo at once.
- **Always tells you what's happening**: progress while a folder is scanned, a "Loading photos: 12 of 140" bar for large batches and a byte-by-byte progress bar for big RAW files. Any loading can be cancelled.
- **Search, copy, export**: filter tags by name or value, copy values to the clipboard, and export a file's metadata as JSON.
- **Two metadata engines, switchable at any time**: the built-in **kamadak-exif** (default) or **ExifTool** for manufacturer *maker notes* (lens IDs, shutter count, focus details…). The active library and its version are always shown (e.g. `Engine: kamadak-exif 0.6.2` or `ExifTool 13.69`). Release packages include ExifTool and its own Perl runtime. If ExifTool isn't available, SnapInfo offers a one-click, checksum-verified download.
- **Photo library**: everything you open is remembered in a local library with a thumbnail grid, folders, sorting, missing-file detection and filters by camera, lens, date taken, exposure and text. It's private, can be cleared at any time, and recording can be switched off.
- **Command line mode**: `snapinfo --print photo.jpg` prints grouped metadata (or `--json`) without opening a window. This is handy in scripts.
- **Native Linux app**: a single binary, packaged as `.deb`, `.rpm` and AppImage for x86_64 and ARM64. Works on COSMIC, GNOME, KDE Plasma, XFCE and other desktops, on Wayland and X11. File dialogs use your desktop's own (XDG portal).

## Screenshots

![A photo with its camera and lens details, and the filmstrip of the folder](docs/screenshots/viewer.png)

| Slideshow with countdown | Library with filters |
|---|---|
| ![Slideshow with a countdown to the next photo in the corner](docs/screenshots/slideshow.png) | ![Library grid with the folder list and the camera, lens, date and exposure filters](docs/screenshots/library.png) |

![Start screen with Open Photos, Open Folder and the recently opened photos](docs/screenshots/welcome.png)

*The photos in these screenshots are generated landscapes with made-up camera details, not real photographs. Make your own with `cargo run --release --example sample_photos -- <folder>`.*

## Why not just ExifTool?

[ExifTool](https://github.com/exiftool/exiftool) is the gold standard for metadata, but it is a Perl command-line tool. SnapInfo is built differently:

| | SnapInfo (native engine) | ExifTool |
|---|---|---|
| Language | Rust (memory-safe) | Perl |
| Runtime dependencies | none | Perl interpreter |
| Interface | desktop GUI with preview, plus CLI | CLI |
| Standard EXIF / GPS / TIFF tags | ✅ | ✅ |
| Proprietary maker notes | basic | ✅ exhaustive |

SnapInfo reads standard metadata itself with the pure-Rust [`kamadak-exif`](https://crates.io/crates/kamadak-exif) library. When you need every vendor-specific detail, switch the engine to ExifTool (toolbar ▸ *Engine*, or the *Metadata* menu): SnapInfo runs ExifTool safely in the background and shows its results in the same grouped view.

**Which engine should I use?** Stay on the built-in engine for everyday use: it starts instantly and covers camera, lens, exposure, date and GPS data for every supported format. Switch to ExifTool when you need manufacturer details such as the lens name on some RAW files, shutter count, focus points or film simulation. The choice is remembered.

ExifTool is found in this order:
1. the copy bundled with the SnapInfo package (ExifTool + Perl runtime),
2. a copy SnapInfo downloaded for you (`~/.local/share/snapinfo/exiftool/`, run with your system Perl),
3. `exiftool` installed on your system.

## Installation

Download the file for your system from the [latest release](https://github.com/rhonaldjr/exifviewer/releases/latest). `x.y.z` below stands for the version number.

| System | x86_64 (most PCs) | ARM64 (e.g. Raspberry Pi 4/5, ARM laptops) |
|---|---|---|
| Debian, Ubuntu, Linux Mint, Pop!_OS | `snapinfo_x.y.z-1_amd64.deb` | `snapinfo_x.y.z-1_arm64.deb` |
| Fedora, RHEL, openSUSE | `snapinfo-x.y.z-1.x86_64.rpm` | `snapinfo-x.y.z-1.aarch64.rpm` |
| Any distribution | `SnapInfo-x.y.z-x86_64.AppImage` | `SnapInfo-x.y.z-aarch64.AppImage` |
| Any distribution (plain archive) | `snapinfo-x.y.z-linux-x86_64.tar.gz` | `snapinfo-x.y.z-linux-aarch64.tar.gz` |

Not sure which you have? `uname -m` prints `x86_64` or `aarch64`. Packages need glibc 2.35 or newer (Ubuntu 22.04, Debian 12, Fedora 36 or later).

**Debian / Ubuntu / Linux Mint / Pop!_OS**
```bash
sudo apt install ./snapinfo_*_amd64.deb
```

**Fedora / RHEL / openSUSE**
```bash
sudo dnf install ./snapinfo-*.x86_64.rpm      # openSUSE: sudo zypper install ./snapinfo-*.rpm
```

**AppImage (any distribution, no installation)**
```bash
chmod +x SnapInfo-*-x86_64.AppImage
./SnapInfo-*-x86_64.AppImage
```
If it reports that FUSE is missing, run it with `--appimage-extract-and-run`, or install your distribution's `fuse` package.

After installing the deb or rpm, SnapInfo appears in your application menu, and `snapinfo` is available in the terminal.

**Check your download.** Every release includes a `SHA256SUMS` file:
```bash
sha256sum -c SHA256SUMS --ignore-missing
```

**ExifTool is included.** The deb, rpm, AppImage and archive all bundle ExifTool with its own Perl runtime, so there is nothing else to install. If you built SnapInfo from source, choose *ExifTool* in the app and click **Download and Install**, or run `snapinfo --install-exiftool`.

**Uninstall**
```bash
sudo apt remove snapinfo      # Debian/Ubuntu
sudo dnf remove snapinfo      # Fedora/RHEL
rm -rf ~/.local/share/snapinfo   # optional: settings and any downloaded ExifTool
```

## Usage

```bash
snapinfo                         # open the window, then use File ▸ Open or drag photos in
snapinfo IMG_0001.CR2 *.jpg      # open specific files
snapinfo --print photo.jpg       # print grouped metadata to the terminal
snapinfo --json photo.NEF        # print metadata as JSON
snapinfo --backend exiftool x.ARW  # use ExifTool for full maker notes
snapinfo --install-exiftool      # download ExifTool (SHA-256 verified) for your user
```

**Library.** Every photo you open is added to your library. Press `Ctrl+L`, or click **Library** in the toolbar, to browse it as a thumbnail grid by folder, sorted by date taken, name or date added. Double-click a photo, or press `Enter`, to open the grid's photos in the viewer and slideshow. At startup, and when you click **Refresh** (`F5`), SnapInfo checks the library folders in the background: it adds new photos, updates changed ones, and marks deleted or moved photos as *missing*. Missing photos are never removed automatically, because they may be on a drive that isn't plugged in.

**Filters.** Above the grid you can narrow the library by **Camera**, **Lens**, **Date taken** (by year and month, a custom range, or "No date") and **Exposure** (ranges of ISO, aperture, shutter speed and focal length). The search box (`Ctrl+F`) finds any tag value or file name, such as "Velvia" or "Capture One". Every choice shows how many photos it would give. Photos without camera or lens data are listed as *Unknown*. Active filters appear as chips you can click to remove, and SnapInfo remembers them. The slideshow follows the filtered set.

SnapInfo remembers what you open. Reopen it from **File ▸ Open Recent** or the start screen. Right-click a recent item, or a photo in the filmstrip, to remove it from the library. **File ▸ Clear History & Library…** lets you choose what to forget: the recent list, the library, cached thumbnails or settings. Your photo files are never changed.

Opening a folder shows the photos it contains. Tick **Include subfolders** in the toolbar to scan subfolders too (hidden folders are skipped, and links to other folders are not followed). Files SnapInfo can't read are listed in the status bar; the rest still open.

| Shortcut | Action |
|---|---|
| `Ctrl+O` | Open photos |
| `Ctrl+Shift+O` | Open a folder |
| `←` / `→` | Previous / next photo |
| `Home` / `End` | First / last photo |
| `Space` | Play / pause slideshow |
| `F11` | Fullscreen |
| `Esc` | Leave fullscreen, stop the slideshow or cancel loading |
| `Ctrl+L` | Switch between viewer and library |
| `F5` | Refresh the library |
| `Enter` / `Delete` | Library: open / remove the selected photos (files on disk are never touched) |
| `Ctrl+F` | Filter tags |
| `Ctrl+Shift+C` | Copy all metadata of the photo (also in the Metadata menu, the panel's **Copy** button and the filmstrip's right-click menu) |
| `Ctrl+E` | Export metadata as JSON |
| `Ctrl+W` | Close photo |
| `Ctrl+Q` | Quit |
| `F1` | Show all shortcuts |

## Security

Photos can come from anywhere, so SnapInfo treats every file as untrusted input:

- Parsing is done in memory-safe Rust. Container and RAW parsing code checks every offset and length and limits loops and recursion.
- File size (2 GB) and image decoding are limited, and very large files load one at a time, so a malicious file cannot exhaust memory.
- A file that crashes a parser only fails *that* file; the app keeps running. Every parser is tested against hundreds of thousands of damaged files.
- Control characters and Unicode direction overrides in metadata and file names are neutralised, so a file can't inject terminal escape sequences or disguise its name.
- SnapInfo has no telemetry and never connects to the network, with one exception: when *you* ask it to download ExifTool. That download uses a fixed HTTPS URL, is checked against a SHA-256 fingerprint built into SnapInfo, and is unpacked with path-traversal protection.
- ExifTool is started without a shell, with its config file disabled and a cleared environment, behind a timeout and an output size limit. Only absolute `PATH` entries are searched.
- Dependencies are audited in CI with `cargo-deny`.

**Privacy.** To build your photo library, SnapInfo remembers the photos and folders you open, with their camera, lens, date and exposure, in `~/.local/share/snapinfo/library.db`, with small thumbnails in `~/.cache/snapinfo/thumbs` (limited to 500 MB). Both stay on your computer and are readable only by you. Turn recording off with **File ▸ Remember Opened Photos**, and erase what was stored with **File ▸ Clear History & Library…**.

To report a vulnerability, see [SECURITY.md](SECURITY.md).

## Building from source

Requires Rust 1.95 or newer ([rustup.rs](https://rustup.rs)). No system development libraries are needed.

```bash
git clone https://github.com/rhonaldjr/exifviewer.git
cd exifviewer
cargo build --release
./target/release/snapinfo
```

To use the ExifTool engine with a source build, run `snapinfo --install-exiftool` once (needs `perl`).

Run the checks that CI runs:

```bash
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

## Contributing

Bug reports and feature requests are welcome in [Issues](https://github.com/rhonaldjr/exifviewer/issues). If a photo shows wrong or missing metadata, please mention the camera model and file format. Attach a sample file only if you are comfortable sharing it publicly, since photos may contain GPS location.

To work on the code, see [CONTRIBUTING.md](CONTRIBUTING.md). Report security problems privately, as described in [SECURITY.md](SECURITY.md).

## License

[MIT](LICENSE) © 2026 Akrogoniaios Technologies Corp.
