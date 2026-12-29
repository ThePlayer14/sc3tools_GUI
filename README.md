# sc3tools GUI

A Rust (`eframe`/`egui`) graphical frontend for [`sc3tools_mod2`](https://github.com/ThePlayer14/sc3tools_GUI/tree/main/sc3tools_mod2),
with **Extract / Export** and **Batch Import** tabs. It links the `sc3tools` library
directly instead of spawning the CLI.

## Requirements

- Rust toolchain (1.95+ for `eframe` 0.38) and system Vulkan/X11/Wayland support on Linux (`wgpu` renderer)
- The library refactor in `/sc3tools_mod2/src/lib.rs` (`pub mod`, `load_gamedefs`, `save_lines`, `new_script_path`)

## Run

```sh
cargo run --release
```

The **Resources dir**, **Reload games**, **Game**, **Original scripts**, **Preserve full-width**,
and **Search subfolders** controls are shared across both tabs.

## Extract / Export tab

1. **Text output dir** — where extracted `.txt` files are written (defaults to `<Original scripts>/txt`).
2. **Scan scripts** — previews `.scr` / `.SCX` / `.msb` files found in the originals folder.
3. **Run Export** — extracts one `{name}.scr.txt` per script on a worker thread, with progress,
   a **Stop** button, and line-numbered errors via `LineError`.
4. **MagesTools format** — emits `--mgs-format`-compatible raw output (`read_lines_mgs`);
   implies full-width preservation. Leave it off if the text will be edited and re-imported.

## Batch Import tab

1. **Translated text** — folder containing extracted/edited `{name}.scr.txt` files.
   Matching is case-insensitive by `{name}.scr.txt` (or `{stem}.txt`); **Scan files** previews
   matched pairs and unmatched text files.
2. **Output folder** — where rebuilt scripts are written as `{name}.scr` (defaults to
   `<Original scripts>/out`). Originals are never overwritten (if output points at the source
   folder, `<stem>_new.<ext>` is used).
3. Click **Run Batch Import**. Line counts must match 1:1 between text file and script string
   table; mismatches are reported per file without modifying the output script.
4. **Load .txt for preview...** — opens a `.txt` file, auto-detects MagesTools vs sc3tools (CoZ)
   tag format, converts it in memory to the other format, and opens a separate **Tag Converter
   Preview** window showing per-line source, converted text, parsed tag/token breakdown, and
   line-specific errors. Nothing is written to disk; **Copy all converted** copies the result
   to the clipboard. The preview window stays open until **Close preview** is clicked (or the
   OS window is closed); use **Reopen preview window** to show it again.

### CJK fonts
The app registers all available system CJK fonts (Noto Sans CJK, IPA Gothic/Mona, Droid Sans
Fallback, MS Gothic, Hiragino) as low-priority fallbacks in `egui`, so Japanese text renders
instead of tofu blocks. To force a specific font, set `SC3TOOLS_GUI_FONT=/path/to/font.ttf`.

## Implementation

- `src/convert.rs` — in-memory MagesTools ↔ sc3tools line/document converter built on
  `sc3tools::coz`, `sc3tools::sc3`, and `sc3tools::text`, with format detection and tests.
- `src/export.rs` — script scanning, `format::open`, `sc3tools::read_lines` / `read_lines_mgs`,
  worker loop, progress events, and a test verifying export output feeds Batch Import.
- `src/batch.rs` — pair scanning, non-destructive copy, `sc3tools::save_lines`, `script.flush()`,
  worker loop, cancellation, and a headless round-trip test (`cargo test`).
- `src/main.rs` — `eframe` app with tab bar, shared `Worker<E>` plumbing, `rfd` folder pickers,
  game alias loading, progress bars, shared log, and the deferred preview viewport.

## Disclaimer
The library refactor and the GUI project was written with a coding assistant, but everything was tested and works well.
