# SnapInfo – notes for Claude

- Rust desktop EXIF viewer for Linux (egui/eframe, kamadak-exif, optional ExifTool backend).
- Work is tracked in GitHub issues (rhonaldjr/exifviewer) and the "SnapInfo" GitHub Project.
  One commit per finished issue, message ending with `Closes #N`; move the project card.
- **Before any UI work** (layout, widgets, dialogs, progress/loading states, messages,
  shortcuts) load the `snapinfo-ui-design` skill and follow Nielsen's 10 heuristics as
  written there. Run `ux-workflow-review` on finished UI changes when available.
- Treat every input file as hostile: bounds-check offsets, cap sizes/loops, never panic.
- macOS will be targeted later (issue #13): keep platform-specific code (paths, packaging,
  process lookup) behind small cfg-gated functions; avoid Linux-only APIs elsewhere.
- Must work across desktops (COSMIC, GNOME, KDE, XFCE) on Wayland and X11: no GTK/Qt
  dependency, file dialogs via XDG portal.
- Before committing: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test`.
