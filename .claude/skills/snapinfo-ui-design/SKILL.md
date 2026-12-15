---
name: snapinfo-ui-design
description: Use before designing, building, changing or reviewing ANY SnapInfo user interface (egui windows, panels, dialogs, slideshow, progress/loading states, keyboard shortcuts, error messages, CLI output wording). Applies Jakob Nielsen's 10 usability heuristics as concrete, checkable rules for this app, with special emphasis on progress feedback when loading many files or a single large file.
---

# SnapInfo UI design rules (Nielsen's 10 heuristics)

Every UI change in SnapInfo must satisfy the checklist below. When you finish a UI change,
walk the checklist explicitly and note any heuristic you consciously traded off (in the
commit message or issue), then run the `ux-workflow-review` skill if it is available.

## 1. Visibility of system status
The user must always know what SnapInfo is doing, within 100 ms of any action.
- **Scanning a folder:** show "Scanning <folder>… N photos found" with a live count and a
  spinner; finish with "Found N photos (M skipped)".
- **Loading many files:** a global progress bar "Loading 12 of 48 photos" (determinate),
  plus per-item state in the filmstrip/list: *Queued → Reading → Previewing → Ready* or *Error*.
- **Large single file (> ~20 MB, e.g. RAW):** determinate progress for reading bytes
  ("Reading DSCF9257.RAF — 84 MB of 210 MB"), then an indeterminate spinner labelled with
  the current step ("Extracting embedded preview…", "Reading metadata…").
- Never show a blank panel: placeholders say *why* they are empty ("Loading preview…",
  "No preview available", "No EXIF metadata in this file").
- Show the active backend (Built-in / ExifTool) and the current position ("3 / 48").
- Long operations run off the UI thread; the window must stay responsive and repaint.

## 2. Match between system and the real world
- Photographer language: "Aperture f/2.8", "Shutter 1/250 s", "ISO 400", "Lens", "Date taken".
  Technical names (FNumber, IFD0) are secondary (tooltip / detail column), never primary.
- Group names match how photographers think: Camera, Lens, Exposure, Date & Time, GPS…
- Dates as `YYYY-MM-DD HH:MM:SS`; sizes as "210 MB"; GPS as decimal degrees.

## 3. User control and freedom
- Every long operation is cancellable (Esc or a visible "Cancel" button) without losing
  already-loaded photos.
- Closing/removing a photo from the set is one click; "Clear all" asks no confirmation
  but nothing on disk is ever modified (SnapInfo is read-only).
- Slideshow auto-advance can be paused at any time (Space); Esc leaves fullscreen.

## 4. Consistency and standards
- Follow desktop conventions shared by GNOME, KDE and COSMIC: Ctrl+O open, Ctrl+Shift+O
  open folder, Ctrl+F find, Ctrl+C copy, Ctrl+Q quit, F11 fullscreen, ←/→ navigate.
- Use the system file chooser via the XDG portal (never a custom dialog).
- Follow the system light/dark preference. Same widget for the same job everywhere.

## 5. Error prevention
- Only offer actions that can work (disable "Use ExifTool" with a tooltip explaining how
  to install it when it is missing).
- Filter folder scans to supported formats; warn before loading more than the soft limit
  of files instead of failing later.

## 6. Recognition rather than recall
- Group tabs always visible with entry counts ("Lens (7)"); default to **Camera & Lens**.
- Show keyboard shortcuts in menus and tooltips. Filmstrip thumbnails show where you are.
- Remember last folder, window size, selected group and backend between sessions.

## 7. Flexibility and efficiency of use
- Keyboard shortcuts for everything frequent; drag & drop files *and* folders.
- Filter box searches tag names and values across all groups.
- CLI (`--print`, `--json`) for power users and scripts.

## 8. Aesthetic and minimalist design
- Preview first, metadata second, chrome last. No decorative elements.
- Hide empty groups (or show them dimmed with "0"). Show the important 5–10 values of a
  group before the long tail; raw values live in tooltips.

## 9. Help users recognize, diagnose, and recover from errors
- Plain-language errors that say what happened, why, and what to do next:
  "Could not read IMG_1.CR2: file is larger than 512 MB. SnapInfo limits files to
  512 MB to protect your system." Never show raw Rust error/Debug output alone.
- A failed file shows its error in place; other files keep working.

## 10. Help and documentation
- Tooltips on every control and on each metadata label (tag name + source IFD/group).
- Help ▸ Keyboard shortcuts overlay (F1 or ?), Help ▸ About with version and backend info.
- README documents everything the UI can do.

## Progress implementation notes (egui)
- Workers send `LoadEvent`s (Progress { bytes, total }, Stage(..), Done(..), Failed(..))
  over a channel; the UI drains it every frame and calls `ctx.request_repaint()` while
  work is pending.
- Use `egui::ProgressBar` with `.show_percentage()` and a text label for determinate work,
  `egui::Spinner` for indeterminate steps; always pair a spinner with text.
- Read large files in chunks (e.g. 1 MiB) so byte progress is real, not simulated.
