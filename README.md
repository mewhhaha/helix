<div align="center">

<h1>
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="logo_dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="logo_light.svg">
  <img alt="Helix" height="128" src="logo_light.svg">
</picture>
</h1>

[![Build status](https://github.com/helix-editor/helix/actions/workflows/build.yml/badge.svg)](https://github.com/helix-editor/helix/actions)
[![GitHub Release](https://img.shields.io/github/v/release/helix-editor/helix)](https://github.com/helix-editor/helix/releases/latest)
[![Documentation](https://shields.io/badge/-documentation-452859)](https://docs.helix-editor.com/)
[![GitHub contributors](https://img.shields.io/github/contributors/helix-editor/helix)](https://github.com/helix-editor/helix/graphs/contributors)
[![Matrix Space](https://img.shields.io/matrix/helix-community:matrix.org)](https://matrix.to/#/#helix-community:matrix.org)

</div>

# Changes in this fork

This fork adds a Neovide-inspired cursor smear, richer LSP color previews, and
performance improvements throughout editing, rendering, and background work.

## Cursor smear and color previews

- **Neovide-inspired cursor smear:** a pixel-rendered cursor whose corners stretch
  and settle as it moves, using the Kitty graphics protocol in direct Kitty and
  Ghostty sessions. It follows the configured block, bar, or underline shape and
  animates long jumps, including `gw` jumps that scroll the destination into view.
  Ghostty 1.4.0 and newer play prepared animation clips without editor frame
  timers; Kitty and older or unidentified Ghostty versions use editor-driven
  frames. Playback runs independently of full editor redraws and stops when the
  cursor settles. The feature is opt-in; other terminals and sessions inside
  tmux, GNU Screen, or Zellij use the ordinary cursor.
- **Tailwind CSS and LSP colors:** inline color swatches in both hover popups and
  editor text, using the referenced text's background so cursorline and selection
  highlighting stay visible. Hover previews recognize CSS
  colors, including hex, named colors, RGB/HSL, and modern Lab/LCH/OKLab/OKLCH
  values, plus Tailwind v4 resolved-color comments. Editor previews use colors
  reported by the language server. Swatches are enabled by default;
  optional color-value backgrounds are disabled by default.

Add this to your Helix `config.toml` to enable the cursor animation and color
swatches:

```toml
[editor.cursor-smear]
enabled = true
duration = 120 # milliseconds
max-distance = 40

[editor.lsp]
display-color-swatches = true
display-color-values = false
```

See the [cursor configuration](./book/src/configuration.md) and
[LSP display settings](./book/src/editor.md#editorlsp-section) for details.

Cursor smear recorded in Ghostty with a 120 ms animation duration:

![Helix cursor smear moving through Rust code](./docs/demos/cursor-smear.gif)

## Local review CLI

The standalone `hx review` commands store threads beside each source file in
`filename.review.json`.

The version 2 JSON records the selected target, its resolved commit, the merge
base, the reviewed HEAD, and SHA-256 hashes of the actual current and base text.
Each thread keeps its original snapshot and anchor even when its current
position moves. Messages have stable IDs, authors, and Unix timestamps in
seconds. Switching targets isolates their threads; updating a review on the
same branch keeps its IDs. PR reviews use the PR identity across local branch
renames. Version 1 comments load automatically and migrate on the next save;
their unavailable original commits and authors remain unknown.

For an agent review, check out the PR branch and start a local review for each
file being reviewed. Supply a PR URL to associate its identity with the review:

```sh
hx review start src/widget.rs --target origin/main \
  --pr https://github.com/owner/repo/pull/42
hx review add src/widget.rs --review REVIEW_ID --line 12 --end-line 15 \
  --author codex --quote 'input.is_empty()' --body 'Check the empty-input case.'
hx review reply src/widget.rs --thread 1 --author developer \
  --body 'Fixed; please check the new test.'
hx review resolve src/widget.rs --thread 1
hx review list src/widget.rs --all
```

Replace `REVIEW_ID` with the `review.id` returned by `start`. Review operations
write JSON to stdout on success or a JSON error to stderr on failure. Pass the
review ID explicitly to keep another agent's target selection from affecting
an `add`. The captured HEAD and file hash must still match. Use `--quote` to
check the selected text and `--body-file FILE` or `--body-file -` for multiline
input.

Use `--side base` for a range starting on a removed or replaced line. If a
later edit restores that line, `list` reports the base-side thread as
`outside_diff`. For files too large to diff, it reports `diff_unavailable`.
Repeat `start` after code changes to refresh the snapshot. Existing threads
keep their originals. Missing or ambiguous anchors are reported as `outdated`.
An open base-side thread reports `base_unavailable` when its base cannot be
read. The `base_errors` object gives the error by review ID. A thread reports
`search_exhausted` when relocation reaches its work limit before it can
establish a unique match.

`hx review status [DIR] [--all]` summarizes files, reviews, and thread counts.
Add `--all` for session details. `hx review clean [DIR] [--resolved] [--dry-run]`
removes empty sidecars and orphan locks. Add `--resolved` to include files
whose threads are all resolved, or `--dry-run` to preview removals. Both
commands default to the current directory and skip `.git` and `target`.

`hx review --help` documents all options, including
message editing, reopening, and removal. A fully deleted file can still receive
base-side comments through its original path.

## Performance improvements

- **Editor rendering:** reuse unchanged view contents and cache visible syntax
  highlights, rainbow brackets, textobject queries, and decorations to reduce
  repeated parsing, queries, and drawing.
- **Scrolling and cursor positioning:** cache layout and grapheme checkpoints
  so movement and scrolling through long, soft-wrapped lines can resume near
  the target instead of repeatedly scanning from the line's start.
- **Text layout:** reuse annotation measurements and paragraph wrapping, with
  ASCII fast paths for common text and grapheme-aware handling for Unicode.
- **Popups and documentation:** cache parsed Markdown, styled content, dimensions,
  and signature-help layouts across redraws.
- **Pickers and completion menus:** cache rendered rows and previews, limit work
  to visible rows, reuse fuzzy matchers, and score large completion sets in
  parallel while preserving candidate order. Stale background requests are
  canceled.
- **Word completion:** update the word index incrementally from changed regions,
  stream ASCII word extraction, and prepare updates for different documents
  concurrently. Superseded revisions are coalesced or canceled before their
  results reach the index.
- **Background concurrency:** share a bounded CPU worker pool between indexing,
  completion scoring, and large LSP decoding jobs. Picker, search, and Git work
  also have worker limits to reduce contention with interactive editing.
- **LSP decoding:** use SIMD-assisted JSON parsing, retain incoming parameters
  and results as raw JSON, and decode directly into their target types. Large
  payloads are decoded on background workers.
- **Language-server updates:** coalesce queued full-document changes and
  serialize their snapshots in the background while preserving request order.
- **Diagnostics:** batch incoming updates, coalesce superseded publications,
  prepare large batches off the editor loop, and reuse diagnostic range and
  annotation data during rendering.
- **Debugger responsiveness:** fetch thread lists and stack traces asynchronously
  and discard replies that belong to an outdated debugger session or request.
- **Input and terminal output:** process bursts of ready events before drawing,
  skip unchanged terminal rows, and stream changed cells to the backend without
  allocating a separate diff vector.
- **Cursor graphics:** fill solid image regions in bulk, reserve antialiasing
  work for edges, and reuse a SIMD-capable zlib compressor and output buffers
  in Kitty and identified Ghostty 1.4+ releases. Older or unidentified Ghostty
  versions use uncompressed RGBA transfers to avoid crashes in the old decoder.
- **Search and multiple selections:** cache repeated reverse-search scans and
  reuse grapheme traversal when mapping many selection endpoints through edits.
- **Diffs and Git integration:** skip equal text edges, bound expensive character
  diffs, reuse diff storage, and prepare Git baselines and changed-file scans on
  cancellable background workers.
- **Optimized builds:** provide native CPU builds and a profile-guided
  optimization (PGO) workflow that builds, trains on editing workloads, merges
  profiles, and installs the resulting binary.

The fork also includes correctness fixes for LSP/DAP request cancellation and
cleanup, workspace edits and queued saves, Unicode handling, stale asynchronous
results, and cache invalidation when configuration or themes change.

## Building this fork

From the repository root, with Rust and `just` installed:

```sh
just install
```

This uses the `opt` profile and `target-cpu=native` for the build machine's CPU.
The repository pins a dated nightly in [rust-toolchain.toml](./rust-toolchain.toml).
CI checks the optimized build alongside the minimum stable Rust version.
To build with PGO, also install Python 3 and the matching LLVM tools:

```sh
rustup component add llvm-tools-preview
just install-pgo
```

PGO runs two builds, and its benefit depends on how closely the training matches
your editing workload. See [building from source](./book/src/building-from-source.md)
for runtime setup, requirements, and training with your own projects.

The [terminal smoke tests](./docs/CONTRIBUTING.md#terminal-smoke-tests) check
cursor graphics and terminal fallback through the real terminal
backend without requiring a display server.

![Screenshot](./screenshot.png)

A [Kakoune](https://github.com/mawww/kakoune) / [Neovim](https://github.com/neovim/neovim) inspired editor, written in Rust.

The editing model is very heavily based on Kakoune; during development I found
myself agreeing with most of Kakoune's design decisions.

For more information, see the [website](https://helix-editor.com) or
[documentation](https://docs.helix-editor.com/).

All shortcuts/keymaps can be found [in the documentation on the website](https://docs.helix-editor.com/keymap.html).

[Troubleshooting](https://github.com/helix-editor/helix/wiki/Troubleshooting)

# Features

- Vim-like modal editing
- Multiple selections
- Built-in language server support
- Smart, incremental syntax highlighting and code editing via tree-sitter

Although it's primarily a terminal-based editor, I am interested in exploring
a custom renderer (similar to Emacs) using wgpu.

Note: Only certain languages have indentation definitions at the moment. Check
`runtime/queries/<lang>/` for `indents.scm`.

# Installation

[Installation documentation](https://docs.helix-editor.com/install.html).

[![Packaging status](https://repology.org/badge/vertical-allrepos/helix-editor.svg?exclude_unsupported=1)](https://repology.org/project/helix-editor/versions)

# Contributing

Contributing guidelines can be found [here](./docs/CONTRIBUTING.md).

# Getting help

Your question might already be answered on the [FAQ](https://github.com/helix-editor/helix/wiki/FAQ).

Discuss the project on the community [Matrix Space](https://matrix.to/#/#helix-community:matrix.org) (make sure to join `#helix-editor:matrix.org` if you're on a client that doesn't support Matrix Spaces yet).

# Credits

Thanks to [@jakenvac](https://github.com/jakenvac) for designing the logo!
