use crate::batch::{collect_files, format_line_error, is_script_file};
use sc3tools::format;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub enum Event {
    Started {
        total: usize,
    },
    FileDone {
        name: String,
        lines: usize,
        output: PathBuf,
    },
    FileError {
        name: String,
        error: String,
    },
    Finished {
        ok: usize,
        failed: usize,
        cancelled: bool,
    },
}

pub fn scan_scripts(dir: &Path, recursive: bool) -> io::Result<Vec<PathBuf>> {
    let mut scripts: Vec<PathBuf> = collect_files(dir, recursive)?
        .into_iter()
        .filter(|p| is_script_file(p))
        .collect();
    scripts.sort();
    Ok(scripts)
}

fn export_one(
    script_path: &Path,
    gamedef: &sc3tools::gamedef::GameDef,
    out_dir: &Path,
    keep_fullwidth: bool,
    mgs_format: bool,
) -> Result<(usize, PathBuf), String> {
    let file = File::open(script_path).map_err(|e| e.to_string())?;
    let script = format::open(file).map_err(|e| e.to_string())?;
    let lines = if mgs_format {
        sc3tools::read_lines_mgs(&*script, gamedef)
    } else {
        sc3tools::read_lines(&*script, gamedef, keep_fullwidth)
    }
    .map_err(format_line_error)?;

    let file_name = script_path.file_name().unwrap_or_default();
    let dst = out_dir.join(format!("{}.txt", file_name.to_string_lossy()));
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    let mut writer = BufWriter::new(File::create(&dst).map_err(|e| e.to_string())?);
    for line in &lines {
        writeln!(writer, "{}", line).map_err(|e| e.to_string())?;
    }
    writer.flush().map_err(|e| e.to_string())?;
    Ok((lines.len(), dst))
}

/// Extracts readable (or MagesTools-format) text from every script on a worker thread.
pub fn run_export(
    scripts: Vec<PathBuf>,
    game_alias: String,
    resources_dir: Option<PathBuf>,
    out_dir: PathBuf,
    keep_fullwidth: bool,
    mgs_format: bool,
    cancel: Arc<AtomicBool>,
    tx: Sender<Event>,
) {
    let defs = sc3tools::load_gamedefs(resources_dir.as_deref());
    let gamedef = match defs.iter().find(|d| {
        d.aliases
            .iter()
            .any(|a| a.eq_ignore_ascii_case(&game_alias))
    }) {
        Some(d) => d,
        None => {
            let _ = tx.send(Event::FileError {
                name: game_alias.clone(),
                error: "unknown game alias".into(),
            });
            let _ = tx.send(Event::Finished {
                ok: 0,
                failed: scripts.len(),
                cancelled: false,
            });
            return;
        }
    };

    let total = scripts.len();
    let _ = tx.send(Event::Started { total });
    let mut ok = 0;
    let mut failed = 0;

    for script in &scripts {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let name = script
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("?")
            .to_string();
        match export_one(script, gamedef, &out_dir, keep_fullwidth, mgs_format) {
            Ok((lines, output)) => {
                ok += 1;
                let _ = tx.send(Event::FileDone {
                    name,
                    lines,
                    output,
                });
            }
            Err(error) => {
                failed += 1;
                let _ = tx.send(Event::FileError { name, error });
            }
        }
    }

    let _ = tx.send(Event::Finished {
        ok,
        failed,
        cancelled: cancel.load(Ordering::Relaxed),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::batch;

    #[test]
    fn export_feeds_batch_import() {
        let root =
            std::env::temp_dir().join(format!("sc3tools_gui_export_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let orig = root.join("orig");
        let text = root.join("text");
        let out = root.join("out");
        fs::create_dir_all(&orig).unwrap();

        let sample = Path::new(env!("CARGO_MANIFEST_DIR")).join("../eleveneyes-script/SC000.scr");
        let script_path = orig.join("SC000.scr");
        fs::copy(&sample, &script_path).unwrap();

        let scripts = scan_scripts(&orig, false).unwrap();
        assert_eq!(scripts.len(), 1);

        let defs = sc3tools::load_gamedefs(None);
        let gamedef = defs
            .iter()
            .find(|d| d.aliases.iter().any(|a| a == "11eyes"))
            .unwrap();
        let (lines, dst) = export_one(&scripts[0], gamedef, &text, true, false).unwrap();
        assert!(lines > 10);
        assert_eq!(dst, text.join("SC000.scr.txt"));

        let (pairs, _) = batch::scan_pairs(&orig, &text, false).unwrap();
        assert_eq!(pairs.len(), 1);
        let (changed, total, imported) = batch::import_one(&pairs[0], gamedef, &out, true).unwrap();
        assert_eq!(changed, 0);
        assert_eq!(total, lines);
        assert_eq!(imported, out.join("SC000.scr"));

        let _ = fs::remove_dir_all(&root);
    }
}
