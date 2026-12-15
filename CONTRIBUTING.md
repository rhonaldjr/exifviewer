# Contributing to SnapInfo

Thanks for helping. SnapInfo is a small project, so the process is light.

## How work is tracked

- Every change starts as a [GitHub issue](https://github.com/rhonaldjr/exifviewer/issues). Open one before a larger change, so we can agree on the approach first.
- Progress is shown on the **SnapInfo** GitHub Project board: *Backlog → Ready → In progress → In review → Done*.
- **One commit per finished issue.** The commit message summarizes the change and ends with `Closes #N`. GitHub then closes the issue when the commit lands on `main`. In a pull request, put `Closes #N` in the description instead.
- Security problems go through [SECURITY.md](SECURITY.md), not public issues.

## Getting started

```bash
git clone https://github.com/rhonaldjr/exifviewer.git
cd exifviewer
cargo run -- path/to/photo.jpg          # GUI
cargo run -- --print path/to/photo.jpg  # CLI
```

Rust 1.95 or newer is the only requirement. To try the ExifTool engine, run `cargo run -- --install-exiftool` once; it needs `perl`.

## Before you commit

CI runs these checks, and they must pass:

```bash
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

CI also runs `cargo deny check` (licenses, advisories, sources) and builds with the minimum supported Rust version (1.95).

## Ground rules

- **Treat every input file as hostile.** Bounds-check every offset and length, cap loops, recursion and allocations, and never `unwrap()` on file data. When you add or change a parser, add it to the mutation tests in `src/fuzz_tests.rs`, and do a longer run:
  `SNAPINFO_FUZZ_ITERATIONS=30000 cargo test --release fuzz`
- **Show untrusted text only after sanitizing it.** Metadata is sanitized centrally in `metadata::read`. For file names, use `limits::display_path` or `limits::sanitize`.
- **No GTK or Qt dependencies.** SnapInfo must work on any desktop, on Wayland and X11. File dialogs go through the XDG portal (`rfd`).
- **Keep platform code small and isolated.** macOS support is planned ([#13](https://github.com/rhonaldjr/exifviewer/issues/13)). Put paths, packaging and process lookups behind small `cfg`-gated functions (see `src/paths.rs`).
- **No network access**, apart from the ExifTool download the user starts. No telemetry.
- **UI changes** follow Nielsen's 10 usability heuristics, as written in `.claude/skills/snapinfo-ui-design/SKILL.md`. Above all, keep the user informed during long operations, make everything cancellable, and write error messages that say what happened and what to do next.
- **Test files:** never commit personal photos. Build test inputs in code (see the helpers in `src/metadata/native.rs`), or use files that are clearly licensed for redistribution.

## Packaging

The release workflow (`.github/workflows/release.yml`) builds the deb, rpm, AppImage and tar.gz for x86_64 and ARM64. It runs when a `v*` tag is pushed or a release is published. To build locally:

```bash
cargo build --release
packaging/stage.sh amd64 target/release/snapinfo "$PWD/dist/root"   # also bundles ExifTool + Perl
packaging/appimage.sh amd64 dist/root dist/SnapInfo.AppImage
```

The deb and rpm need [nfpm](https://nfpm.goreleaser.com/), run from inside `dist/root` (see the workflow). All downloaded tools and bundled components are pinned by version and SHA-256 in `packaging/versions.env`.

## Releasing

1. Bump `version` in `Cargo.toml` and commit.
2. Tag the commit `vX.Y.Z` (it must match `Cargo.toml`) and push the tag.
3. The workflow builds every package, creates the GitHub Release with generated notes, and uploads the files and `SHA256SUMS`.
