mod batch;
mod convert;
mod export;

use batch::{scan_pairs, Pair, UnmatchedText};
use convert::{convert_document, detect_format, Format, Preview};
use eframe::egui;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, RwLock};
use std::thread::JoinHandle;

#[derive(PartialEq, Eq, Clone, Copy)]
enum Tab {
    ExtractExport,
    BatchImport,
}

struct Worker<E> {
    cancel: Option<Arc<AtomicBool>>,
    tx: Option<Sender<E>>,
    rx: Option<Receiver<E>>,
    handle: Option<JoinHandle<()>>,
    done: usize,
    total: usize,
}

impl<E> Default for Worker<E> {
    fn default() -> Self {
        Self {
            cancel: None,
            tx: None,
            rx: None,
            handle: None,
            done: 0,
            total: 0,
        }
    }
}

impl<E> Worker<E> {
    fn spawn(
        &mut self,
        total: usize,
        f: impl FnOnce(Arc<AtomicBool>, Sender<E>) -> JoinHandle<()>,
    ) {
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        self.handle = Some(f(Arc::clone(&cancel), tx.clone()));
        self.cancel = Some(cancel);
        self.tx = Some(tx);
        self.rx = Some(rx);
        self.done = 0;
        self.total = total;
    }

    fn is_running(&self) -> bool {
        self.handle.as_ref().is_some_and(|h| !h.is_finished())
    }

    fn stop(&self) {
        if let Some(cancel) = &self.cancel {
            cancel.store(true, Ordering::Relaxed);
        }
    }

    fn take_events(&mut self) -> Vec<E> {
        let mut events = Vec::new();
        if let Some(rx) = self.rx.as_ref() {
            while let Ok(event) = rx.try_recv() {
                events.push(event);
            }
        }
        if !self.is_running() {
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
            self.cancel = None;
            self.tx = None;
            self.rx = None;
        }
        events
    }

    fn progress_ui(&self, ui: &mut egui::Ui) {
        if self.total > 0 {
            ui.add(
                egui::ProgressBar::new(self.done as f32 / self.total as f32)
                    .text(format!("{}/{}", self.done, self.total)),
            );
        }
    }
}

struct App {
    tab: Tab,
    resources_dir: String,
    games: Vec<String>,
    game: String,
    scripts_dir: String,
    text_dir: String,
    export_text_dir: String,
    out_dir: String,
    keep_fullwidth: bool,
    recursive: bool,
    mgs_format: bool,
    pairs: Vec<Pair>,
    unmatched: Vec<UnmatchedText>,
    scripts: Vec<PathBuf>,
    log: Vec<String>,
    import_worker: Worker<batch::Event>,
    export_worker: Worker<export::Event>,
    preview: Arc<RwLock<Option<Preview>>>,
    preview_open: Arc<AtomicBool>,
    preview_pending_open: bool,
    preview_was_open: bool,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
        install_cjk_font(&cc.egui_ctx);
        let games = load_game_aliases(None);
        Self {
            tab: Tab::ExtractExport,
            resources_dir: String::new(),
            game: games.first().cloned().unwrap_or_default(),
            games,
            scripts_dir: String::new(),
            text_dir: String::new(),
            export_text_dir: String::new(),
            out_dir: String::new(),
            keep_fullwidth: false,
            recursive: false,
            mgs_format: false,
            pairs: Vec::new(),
            unmatched: Vec::new(),
            scripts: Vec::new(),
            log: vec!["Ready. Choose a game and an original scripts folder.".into()],
            import_worker: Worker::default(),
            export_worker: Worker::default(),
            preview: Arc::new(RwLock::new(None)),
            preview_open: Arc::new(AtomicBool::new(false)),
            preview_pending_open: false,
            preview_was_open: false,
        }
    }

    fn say(&mut self, line: impl Into<String>) {
        self.log.push(line.into());
        if self.log.len() > 500 {
            self.log.drain(..self.log.len() - 500);
        }
    }

    fn resources_dir(&self) -> Option<PathBuf> {
        if self.resources_dir.trim().is_empty() {
            None
        } else {
            Some(PathBuf::from(self.resources_dir.trim()))
        }
    }

    fn scripts_dir(&self) -> Option<PathBuf> {
        if self.scripts_dir.trim().is_empty() {
            None
        } else {
            Some(PathBuf::from(self.scripts_dir.trim()))
        }
    }

    fn reload_games(&mut self) {
        let dir = if self.resources_dir.trim().is_empty() {
            None
        } else {
            let p = PathBuf::from(self.resources_dir.trim());
            if !p.join("gamedefs.json").is_file() {
                self.say(format!("Error: {} has no gamedefs.json", p.display()));
                return;
            }
            Some(p)
        };
        self.games = load_game_aliases(dir.as_deref());
        if !self.games.contains(&self.game) {
            self.game = self.games.first().cloned().unwrap_or_default();
        }
        self.say(format!("Loaded {} game aliases.", self.games.len()));
    }

    fn scan_export(&mut self) {
        let Some(dir) = self.scripts_dir() else {
            self.say("Error: choose an original scripts folder first.");
            return;
        };
        if !dir.is_dir() {
            self.say("Error: original scripts folder does not exist.");
            return;
        }
        match export::scan_scripts(&dir, self.recursive) {
            Ok(scripts) => {
                self.say(format!("Scan: {} script files.", scripts.len()));
                self.scripts = scripts;
            }
            Err(e) => self.say(format!("Scan failed: {}", e)),
        }
    }

    fn scan_import(&mut self) {
        let Some(originals) = self.scripts_dir() else {
            self.say("Error: choose an original scripts folder first.");
            return;
        };
        let texts = PathBuf::from(self.text_dir.trim());
        if !originals.is_dir() || !texts.is_dir() {
            self.say("Error: choose valid original and text folders first.");
            return;
        }
        match scan_pairs(&originals, &texts, self.recursive) {
            Ok((pairs, unmatched)) => {
                self.say(format!(
                    "Scan: {} matched pairs, {} unmatched text files.",
                    pairs.len(),
                    unmatched.len()
                ));
                self.pairs = pairs;
                self.unmatched = unmatched;
            }
            Err(e) => self.say(format!("Scan failed: {}", e)),
        }
    }

    fn start_export(&mut self) {
        if self.export_worker.is_running() || self.import_worker.is_running() {
            return;
        }
        if self.scripts.is_empty() {
            self.say("Nothing to export. Run Scan scripts first.");
            return;
        }
        let out_dir = if self.export_text_dir.trim().is_empty() {
            self.scripts_dir().unwrap().join("txt")
        } else {
            PathBuf::from(self.export_text_dir.trim())
        };
        let game = self.game.clone();
        let resources_dir = self.resources_dir();
        let keep_fullwidth = self.keep_fullwidth || self.mgs_format;
        let mgs_format = self.mgs_format;
        let scripts = self.scripts.clone();

        self.export_worker.spawn(scripts.len(), move |cancel, tx| {
            std::thread::spawn(move || {
                export::run_export(
                    scripts,
                    game,
                    resources_dir,
                    out_dir,
                    keep_fullwidth,
                    mgs_format,
                    cancel,
                    tx,
                );
            })
        });
        self.say(format!(
            "Export started ({} files, game '{}').",
            self.scripts.len(),
            self.game
        ));
    }

    fn load_preview_file(&mut self) {
        let Some(path) = rfd::FileDialog::new()
            .add_filter("Text", &["txt"])
            .pick_file()
        else {
            return;
        };
        let content = match std::fs::read_to_string(&path) {
            Ok(s) => s,
            Err(e) => {
                self.say(format!("FAIL read {}: {}", path.display(), e));
                return;
            }
        };
        let defs = sc3tools::load_gamedefs(self.resources_dir().as_deref());
        let Some(gamedef) = defs
            .iter()
            .find(|d| d.aliases.iter().any(|a| a.eq_ignore_ascii_case(&self.game)))
        else {
            self.say(format!("FAIL unknown game alias '{}'", self.game));
            return;
        };

        let from = detect_format(&content);
        let to = from.other();
        let keep_fullwidth = self.keep_fullwidth || from == Format::MagesTools;
        let mut preview = convert_document(&content, from, to, gamedef, keep_fullwidth);
        preview.file_name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let errors = preview.lines.iter().filter(|l| l.error.is_some()).count();
        self.say(format!(
            "Preview: {} ({} -> {}, {} lines, {} errors). No files modified.",
            preview.file_name,
            from.label(),
            to.label(),
            preview.lines.len(),
            errors
        ));
        *self.preview.write().unwrap() = Some(preview);
        self.request_preview();
    }

    fn request_preview(&mut self) {
        if self.preview.read().unwrap().is_some() {
            self.preview_open.store(true, Ordering::Relaxed);
            self.preview_pending_open = true;
        } else {
            self.say("No preview loaded yet.");
        }
    }

    fn start_import(&mut self) {
        if self.import_worker.is_running() || self.export_worker.is_running() {
            return;
        }
        if self.pairs.is_empty() {
            self.say("Nothing to import. Run Scan files first.");
            return;
        }
        let out_dir = if self.out_dir.trim().is_empty() {
            self.scripts_dir().unwrap().join("out")
        } else {
            PathBuf::from(self.out_dir.trim())
        };
        let game = self.game.clone();
        let resources_dir = self.resources_dir();
        let keep_fullwidth = self.keep_fullwidth;
        let pairs = self.pairs.clone();

        self.import_worker.spawn(pairs.len(), move |cancel, tx| {
            std::thread::spawn(move || {
                batch::run_batch(
                    pairs,
                    game,
                    resources_dir,
                    out_dir,
                    keep_fullwidth,
                    cancel,
                    tx,
                );
            })
        });
        self.say(format!(
            "Batch import started ({} files, game '{}').",
            self.pairs.len(),
            self.game
        ));
    }

    fn poll_events(&mut self) {
        for event in self.export_worker.take_events() {
            match event {
                export::Event::Started { total } => self.export_worker.total = total,
                export::Event::FileDone {
                    name,
                    lines,
                    output,
                } => {
                    self.export_worker.done += 1;
                    self.say(format!(
                        "OK   {}: {} lines -> {}",
                        name,
                        lines,
                        output.display()
                    ));
                }
                export::Event::FileError { name, error } => {
                    self.export_worker.done += 1;
                    self.say(format!("FAIL {}: {}", name, error));
                }
                export::Event::Finished {
                    ok,
                    failed,
                    cancelled,
                } => {
                    self.say(format!(
                        "Export finished: {} OK, {} failed{}.",
                        ok,
                        failed,
                        if cancelled { " (stopped)" } else { "" }
                    ));
                }
            }
        }
        for event in self.import_worker.take_events() {
            match event {
                batch::Event::Started { total } => self.import_worker.total = total,
                batch::Event::FileDone {
                    name,
                    changed,
                    lines,
                    output,
                } => {
                    self.import_worker.done += 1;
                    self.say(format!(
                        "OK   {}: {} of {} lines changed -> {}",
                        name,
                        changed,
                        lines,
                        output.display()
                    ));
                }
                batch::Event::FileError { name, error } => {
                    self.import_worker.done += 1;
                    self.say(format!("FAIL {}: {}", name, error));
                }
                batch::Event::Finished {
                    ok,
                    failed,
                    cancelled,
                } => {
                    self.say(format!(
                        "Import finished: {} OK, {} failed{}.",
                        ok,
                        failed,
                        if cancelled { " (stopped)" } else { "" }
                    ));
                }
            }
        }
    }

    fn ui_common(&mut self, ui: &mut egui::Ui) {
        folder_row(ui, "Resources dir:", &mut self.resources_dir);
        ui.horizontal(|ui| {
            if ui.button("Reload games").clicked() {
                self.reload_games();
            }
            egui::ComboBox::from_label("Game")
                .selected_text(self.game.as_str())
                .show_ui(ui, |ui| {
                    for alias in self.games.clone() {
                        ui.selectable_value(&mut self.game, alias.clone(), alias);
                    }
                });
        });
        folder_row(ui, "Original scripts:", &mut self.scripts_dir);
        ui.separator();
    }

    fn ui_export(&mut self, ui: &mut egui::Ui) {
        folder_row(ui, "Text output dir: ", &mut self.export_text_dir);
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.keep_fullwidth, "Preserve full-width");
            ui.checkbox(&mut self.recursive, "Search subfolders");
            ui.checkbox(&mut self.mgs_format, "MagesTools format");
        });
        ui.horizontal(|ui| {
            if ui.button("Scan scripts").clicked() && !self.export_worker.is_running() {
                self.scan_export();
            }
            if ui.button("Run Export").clicked() {
                self.start_export();
            }
            if ui.button("Stop").clicked() && self.export_worker.is_running() {
                self.export_worker.stop();
                self.say("Stop requested...");
            }
        });
        self.export_worker.progress_ui(ui);
        ui.separator();

        ui.label(format!("Scripts found: {}", self.scripts.len()));
        egui::ScrollArea::vertical()
            .id_salt("script_list")
            .max_height(160.0)
            .show(ui, |ui| {
                for p in &self.scripts {
                    ui.label(p.display().to_string());
                }
            });
    }

    fn ui_import(&mut self, ui: &mut egui::Ui) {
        folder_row(ui, "Translated text:", &mut self.text_dir);
        folder_row(ui, "Output folder:   ", &mut self.out_dir);
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.keep_fullwidth, "Preserve full-width");
            ui.checkbox(&mut self.recursive, "Search subfolders");
        });
        ui.horizontal(|ui| {
            if ui.button("Scan files").clicked() && !self.import_worker.is_running() {
                self.scan_import();
            }
            if ui.button("Load .txt for preview...").clicked() {
                self.load_preview_file();
            }
            if ui.button("Run Batch Import").clicked() {
                self.start_import();
            }
            if ui.button("Stop").clicked() && self.import_worker.is_running() {
                self.import_worker.stop();
                self.say("Stop requested...");
            }
        });
        if ui.button("Reopen preview window").clicked() {
            self.request_preview();
        }
        ui.label("In-memory tag preview window: load a .txt file to compare MagesTools / sc3tools tags without modifying it.");
        self.import_worker.progress_ui(ui);
        ui.separator();

        ui.label(format!(
            "Matched pairs: {}    Unmatched text files: {}",
            self.pairs.len(),
            self.unmatched.len()
        ));
        egui::ScrollArea::vertical()
            .id_salt("pairs_list")
            .max_height(160.0)
            .show(ui, |ui| {
                for p in &self.pairs {
                    ui.label(format!(
                        "{}  <-  {}  ({} lines)",
                        p.script.file_name().unwrap_or_default().to_string_lossy(),
                        p.text.file_name().unwrap_or_default().to_string_lossy(),
                        p.text_lines
                    ));
                }
                for u in &self.unmatched {
                    ui.colored_label(
                        egui::Color32::from_rgb(220, 160, 80),
                        format!("unmatched: {}", u.path.display()),
                    );
                }
            });
    }
}

fn folder_row(ui: &mut egui::Ui, label: &str, value: &mut String) {
    ui.horizontal(|ui| {
        ui.label(label);
        ui.text_edit_singleline(value);
        if ui.button("Browse...").clicked() {
            if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                *value = dir.display().to_string();
            }
        }
    });
}

fn preview_viewport_id() -> egui::ViewportId {
    egui::ViewportId::from_hash_of("tag_converter_preview")
}

fn show_preview_window(
    ctx: &egui::Context,
    preview: Arc<RwLock<Option<Preview>>>,
    open: Arc<AtomicBool>,
) {
    ctx.show_viewport_deferred(
        preview_viewport_id(),
        egui::ViewportBuilder::default()
            .with_title("Tag Converter Preview")
            .with_inner_size([1000.0, 700.0]),
        move |ui, _class| {
            let guard = preview.read().unwrap();
            let Some(state) = guard.as_ref() else {
                ui.label("No file loaded.");
                return;
            };
            let errors = state.lines.iter().filter(|l| l.error.is_some()).count();
            ui.horizontal(|ui| {
                ui.heading(format!("{} — in-memory preview", state.file_name));
                if ui.button("Close preview").clicked() {
                    open.store(false, Ordering::Relaxed);
                }
            });
            ui.label(format!(
                "{}  ->  {}    |    {} lines, {} errors    |    No files are modified",
                state.source_format.label(),
                state.target_format.label(),
                state.lines.len(),
                errors
            ));
            if ui.button("Copy all converted").clicked() {
                let all: String = state
                    .lines
                    .iter()
                    .map(|l| l.converted.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                ui.ctx().copy_text(all);
            }
            ui.separator();
            egui::ScrollArea::vertical().show(ui, |ui| {
                for line in &state.lines {
                    ui.label(format!("Line {}", line.number));
                    ui.monospace(format!("source:    {}", line.source));
                    ui.monospace(format!("converted: {}", line.converted));
                    for tag in &line.parsed {
                        ui.colored_label(
                            egui::Color32::from_rgb(130, 200, 255),
                            format!("  {}", tag),
                        );
                    }
                    if let Some(err) = &line.error {
                        ui.colored_label(
                            egui::Color32::from_rgb(255, 120, 120),
                            format!("  ERROR: {}", err),
                        );
                    }
                    ui.separator();
                }
            });
        },
    );
}

fn cjk_font_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(path) = std::env::var("SC3TOOLS_GUI_FONT") {
        let p = PathBuf::from(path);
        if p.is_file() {
            paths.push(p);
        }
    }
    let candidates = [
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/google-noto-sans-cjk-vf-fonts/NotoSansCJK-VF.ttc",
        "/home/userf/.local/share/fonts/ipagp-mona.ttf",
        "/home/userf/.local/share/fonts/ipag-mona.ttf",
        "/usr/share/fonts/truetype/ipafont-gothic/ipag.ttf",
        "/usr/share/fonts/truetype/takao-gothic/TakaoGothic.ttf",
        "/usr/share/fonts/google-droid-sans-fonts/DroidSansFallbackFull.ttf",
        "C:/Windows/Fonts/msgothic.ttc",
        "C:/Windows/Fonts/YuGothM.ttc",
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
        "/System/Library/Fonts/AppleSDGothicNeo.ttc",
    ];
    for candidate in candidates {
        let p = PathBuf::from(candidate);
        if p.is_file() && !paths.contains(&p) {
            paths.push(p);
        }
    }
    paths
}

fn install_cjk_font(ctx: &egui::Context) {
    let paths = cjk_font_paths();
    if paths.is_empty() {
        eprintln!("Warning: no CJK fallback font found; set SC3TOOLS_GUI_FONT to a .ttf/.otf with Japanese glyphs.");
        return;
    }
    for (i, path) in paths.iter().enumerate() {
        match std::fs::read(path) {
            Ok(bytes) => {
                let data = egui::FontData::from_owned(bytes);
                ctx.add_font(egui::FontInsert::new(
                    &format!("CJK-{}", i),
                    data,
                    vec![
                        egui::InsertFontFamily {
                            family: egui::FontFamily::Proportional,
                            priority: egui::FontPriority::Lowest,
                        },
                        egui::InsertFontFamily {
                            family: egui::FontFamily::Monospace,
                            priority: egui::FontPriority::Lowest,
                        },
                    ],
                ));
            }
            Err(e) => eprintln!("Warning: could not load CJK font {}: {}", path.display(), e),
        }
    }
}

#[cfg(test)]
mod cjk_tests {
    use super::*;

    #[test]
    fn cjk_fallback_font_has_japanese_glyphs() {
        let ctx = egui::Context::default();
        install_cjk_font(&ctx);
        let has_cjk = ctx.fonts_mut(|f| {
            f.has_glyphs(
                &egui::FontId::proportional(14.0),
                "日本語テスト漢字　「」『』①・―♪髑髏，",
            )
        });
        assert!(has_cjk, "CJK fallback font did not provide Japanese glyphs");
    }
}

fn load_game_aliases(resources_dir: Option<&std::path::Path>) -> Vec<String> {
    let mut aliases: Vec<String> = sc3tools::load_gamedefs(resources_dir)
        .into_iter()
        .flat_map(|d| d.aliases)
        .collect();
    aliases.sort();
    aliases.dedup();
    aliases
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_events();

        // Deferred viewports are removed if they are not marked "used" every pass.
        // Keep refreshing the preview while it is open, and stop on "Close preview".
        let exists = ctx.viewport_for(preview_viewport_id(), |v| {
            v.class == egui::ViewportClass::Deferred
        });
        let want_open =
            self.preview_open.load(Ordering::Relaxed) && self.preview.read().unwrap().is_some();
        if self.preview_pending_open {
            show_preview_window(
                ctx,
                Arc::clone(&self.preview),
                Arc::clone(&self.preview_open),
            );
            self.preview_pending_open = false;
            self.preview_was_open = true;
        } else if want_open && exists {
            show_preview_window(
                ctx,
                Arc::clone(&self.preview),
                Arc::clone(&self.preview_open),
            );
        } else if !want_open && exists {
            // "Close preview" was clicked; skipping show_viewport_deferred lets eframe close it.
            self.preview_was_open = false;
        } else if !exists && self.preview_was_open {
            // Viewport closed via the OS window button.
            self.preview_was_open = false;
            self.preview_open.store(false, Ordering::Relaxed);
            self.say("Preview window closed.");
        }

        if self.export_worker.is_running() || self.import_worker.is_running() {
            ctx.request_repaint();
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        ui.heading("sc3tools_mod2 GUI");
        ui.horizontal(|ui| {
            if ui
                .selectable_label(self.tab == Tab::ExtractExport, "Extract / Export")
                .clicked()
            {
                self.tab = Tab::ExtractExport;
            }
            if ui
                .selectable_label(self.tab == Tab::BatchImport, "Batch Import")
                .clicked()
            {
                self.tab = Tab::BatchImport;
            }
        });
        ui.separator();
        self.ui_common(ui);

        match self.tab {
            Tab::ExtractExport => self.ui_export(ui),
            Tab::BatchImport => self.ui_import(ui),
        }

        ui.separator();
        ui.label("Log");
        egui::ScrollArea::vertical()
            .stick_to_bottom(true)
            .show(ui, |ui| {
                for line in &self.log {
                    ui.label(line.as_str());
                }
            });
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        viewport: egui::ViewportBuilder::default().with_inner_size([900.0, 700.0]),
        ..Default::default()
    };
    eframe::run_native(
        "sc3tools GUI",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
}
