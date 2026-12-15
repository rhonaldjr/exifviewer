# Security policy

SnapInfo opens files that may come from anywhere: downloads, memory cards, messages. A file that makes SnapInfo crash, hang, use unbounded memory, run code, or show misleading text is a security bug. We want to hear about it.

## Supported versions

Security fixes go into the latest release. Please check that the problem still happens there, or on `main`, before reporting it.

## Reporting a vulnerability

**Please do not open a public issue for a security problem.**

Report it privately through GitHub instead:

1. Go to the repository's **Security** tab.
2. Choose **Report a vulnerability**.

If possible, include:

- the SnapInfo version (`snapinfo --version`) and how you installed it (deb, rpm, AppImage or source);
- the engine you used (built-in or ExifTool);
- a file that triggers the problem, or how to build one. Please strip personal data, such as GPS positions, from photos before attaching them.

What to expect:

- an acknowledgement within 7 days;
- an assessment and, where needed, a fix plan within 30 days;
- credit in the release notes once the fix is released, if you want it.

We ask that you give us reasonable time to release a fix before you disclose the problem publicly.

## Scope

In scope:

- crashes, panics that take down the app, hangs, or runaway memory or CPU use caused by a file;
- metadata or file names that inject terminal escape sequences or disguise text in the GUI or CLI;
- problems in the ExifTool download (integrity check, archive unpacking) or in how ExifTool is started;
- packaging problems, such as wrong permissions in the deb, rpm or AppImage.

Out of scope:

- bugs in ExifTool or Perl themselves (report those [upstream](https://exiftool.org/)), unless SnapInfo makes them exploitable;
- attacks that need an attacker who can already write to your home folder or to `/usr`.

## How SnapInfo defends itself

- **Size limits.** Files over 2 GB are refused, both when checked and while reading. Image decoding is limited to 32768 px per side and 1 GiB of memory. Files over 256 MB are processed one at a time.
- **Bounded parsing.** The container and RAW parsers check every offset and length and cap the number of IFDs, entries, boxes and embedded images. They detect loops in IFD chains.
- **Panic containment.** Each file is parsed under `catch_unwind`, in the GUI and the CLI, so a bug triggered by one file fails only that file.
- **Safe text.** Control characters and Unicode bidirectional overrides in metadata, file names and error messages are replaced before display, so a file cannot send escape sequences to your terminal or make a name look like something else.
- **No network by default.** There is no telemetry and no update check. The one exception is the ExifTool download you start yourself. It uses a fixed HTTPS URL and is checked against a SHA-256 fingerprint built into SnapInfo. It is unpacked without following links or leaving the target folder.
- **ExifTool isolation.** ExifTool runs without a shell, with its config file disabled, a cleared environment, a timeout and an output size limit. Only absolute `PATH` entries are searched. A bundled or downloaded copy that others can write to is ignored.
- **Testing.** Mutation tests run every parser against hundreds of thousands of damaged files. A longer run:
  `SNAPINFO_FUZZ_ITERATIONS=30000 SNAPINFO_FUZZ_SEED=7 cargo test --release fuzz`
- **Dependencies.** CI checks advisories, licenses and sources with `cargo-deny`. Dependabot proposes updates weekly. The bundled ExifTool, Perl and packaging tools are pinned by SHA-256.
