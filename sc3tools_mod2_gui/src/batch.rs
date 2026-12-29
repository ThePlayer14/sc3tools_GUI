use sc3tools::{format, LineError};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Seek};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct Pair {
    pub script: PathBuf,
    pub text: PathBuf,
    pub text_lines: usize,
}

#[derive(Debug, Clone)]
pub struct UnmatchedText {
    pub path: PathBuf,
}

#[derive(Debug, Clone)]
pub enum Event {
    Started {
        total: usize,
    },
    FileDone {
        name: String,
        changed: usize,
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

pub(crate) fn is_script_file(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("scr" | "scx" | "msb")
    )
}

pub(crate) fn collect_files(dir: &Path, recursive: bool) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in fs::read_dir(&current)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                if recursive {
                    stack.push(path);
                }
            } else if path.is_file() {
                out.push(path);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Matches `{name}.scr.txt` (or `{stem}.txt`) translation files to their original scripts.
pub fn scan_pairs(
    originals_dir: &Path,
    text_dir: &Path,
    recursive: bool,
) -> io::Result<(Vec<Pair>, Vec<UnmatchedText>)> {
    let mut texts_by_name: HashMap<String, PathBuf> = HashMap::new();
    let mut texts_by_stem: HashMap<String, PathBuf> = HashMap::new();
    for path in collect_files(text_dir, recursive)? {
        if path.extension().and_then(|e| e.to_str()) != Some("txt") {
            continue;
        }
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            texts_by_name.insert(name.to_ascii_lowercase(), path.clone());
        }
        if let Some(stem) = path.file_stem().and_then(|n| n.to_str()) {
            texts_by_stem.insert(stem.to_ascii_lowercase(), path.clone());
        }
    }

    let mut pairs = Vec::new();
    for script in collect_files(originals_dir, recursive)? {
        if !is_script_file(&script) {
            continue;
        }
        let file_name = script
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let expected_txt = format!("{}.txt", file_name).to_ascii_lowercase();
        let stem = script
            .file_stem()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let text = texts_by_name
            .get(&expected_txt)
            .or_else(|| texts_by_stem.get(&stem));
        if let Some(text) = text {
            let count = BufReader::new(File::open(text)?).lines().count();
            pairs.push(Pair {
                script,
                text: text.clone(),
                text_lines: count,
            });
        }
    }

    let matched: Vec<&Path> = pairs.iter().map(|p| p.text.as_path()).collect();
    let unmatched = texts_by_name
        .values()
        .filter(|p| !matched.contains(&p.as_path()))
        .map(|p| UnmatchedText { path: p.clone() })
        .collect();

    Ok((pairs, unmatched))
}

pub(crate) fn format_line_error(err: LineError) -> String {
    match err {
        LineError::Script(i, e) | LineError::Text(i, e) => format!("line {}: {}", i + 1, e),
        LineError::Io(e) => format!("I/O error: {}", e),
    }
}

fn load_edits(text: &Path) -> io::Result<HashMap<usize, String>> {
    let reader = BufReader::new(File::open(text)?);
    let mut edits = HashMap::new();
    for (i, line) in reader.lines().enumerate() {
        edits.insert(i, line?);
    }
    Ok(edits)
}

pub(crate) fn import_one(
    pair: &Pair,
    gamedef: &sc3tools::gamedef::GameDef,
    out_dir: &Path,
    keep_fullwidth: bool,
) -> Result<(usize, usize, PathBuf), String> {
    let mut dst = out_dir.join(pair.script.file_name().unwrap_or_default());
    if dst == pair.script {
        // Never overwrite the original if the user points output at the source folder.
        dst = sc3tools::new_script_path(&pair.script);
    }

    let mut src = File::open(&pair.script).map_err(|e| e.to_string())?;
    fs::create_dir_all(dst.parent().unwrap_or(out_dir)).map_err(|e| e.to_string())?;
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(&dst)
        .map_err(|e| e.to_string())?;
    io::copy(&mut src, &mut file).map_err(|e| e.to_string())?;
    file.seek(io::SeekFrom::Start(0))
        .map_err(|e| e.to_string())?;

    let mut script = format::open(file).map_err(|e| e.to_string())?;
    let expected = script.string_index().count();
    let edits = load_edits(&pair.text).map_err(|e| e.to_string())?;
    if edits.len() != expected {
        return Err(format!(
            "line count mismatch: {} text lines vs {} script strings",
            edits.len(),
            expected
        ));
    }

    let changed = sc3tools::save_lines(&mut *script, gamedef, &edits, keep_fullwidth)
        .map_err(format_line_error)?;
    script.flush().map_err(|e| e.to_string())?;
    Ok((changed, expected, dst))
}

/// Executes the batch on a worker thread, reporting progress through `tx`.
pub fn run_batch(
    pairs: Vec<Pair>,
    game_alias: String,
    resources_dir: Option<PathBuf>,
    out_dir: PathBuf,
    keep_fullwidth: bool,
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
                failed: pairs.len(),
                cancelled: false,
            });
            return;
        }
    };

    let total = pairs.len();
    let _ = tx.send(Event::Started { total });
    let mut ok = 0;
    let mut failed = 0;

    for pair in &pairs {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let name = pair
            .script
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("?")
            .to_string();
        match import_one(pair, gamedef, &out_dir, keep_fullwidth) {
            Ok((changed, lines, output)) => {
                ok += 1;
                let _ = tx.send(Event::FileDone {
                    name,
                    changed,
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

    #[test]
    fn scan_and_import_roundtrip() {
        let root = std::env::temp_dir().join(format!("sc3tools_gui_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let orig = root.join("orig");
        let text = root.join("text");
        let out = root.join("out");
        fs::create_dir_all(&orig).unwrap();
        fs::create_dir_all(&text).unwrap();
        fs::create_dir_all(&out).unwrap();

        let sample = Path::new(env!("CARGO_MANIFEST_DIR")).join("../eleveneyes-script/SC000.scr");
        let script_path = orig.join("SC000.scr");
        fs::copy(&sample, &script_path).unwrap();
        let original_bytes = fs::read(&script_path).unwrap();

        let defs = sc3tools::load_gamedefs(None);
        let gamedef = defs
            .iter()
            .find(|d| d.aliases.iter().any(|a| a == "11eyes"))
            .unwrap();

        let file = File::open(&script_path).unwrap();
        let script = format::open(file).unwrap();
        let lines = sc3tools::read_lines(&*script, gamedef, true).unwrap();
        assert!(lines.len() > 10);

        let txt_path = text.join("SC000.scr.txt");
        fs::write(&txt_path, lines.join("\n") + "\n").unwrap();

        let (pairs, unmatched) = scan_pairs(&orig, &text, false).unwrap();
        assert_eq!(pairs.len(), 1);
        assert!(unmatched.is_empty());
        assert_eq!(pairs[0].text_lines, lines.len());

        let (changed, total, dst) = import_one(&pairs[0], gamedef, &out, true).unwrap();
        assert_eq!(changed, 0);
        assert_eq!(total, lines.len());
        assert_eq!(dst, out.join("SC000.scr"));
        assert_eq!(
            fs::read(&script_path).unwrap(),
            original_bytes,
            "original must not be modified"
        );

        let imported = format::open(File::open(&dst).unwrap()).unwrap();
        assert_eq!(
            sc3tools::read_lines(&*imported, gamedef, true).unwrap(),
            lines
        );

        // A line count mismatch must be reported, not silently applied.
        fs::write(&txt_path, "only one line\n").unwrap();
        let (pairs, _) = scan_pairs(&orig, &text, false).unwrap();
        let err = import_one(&pairs[0], gamedef, &out, true).unwrap_err();
        assert!(
            err.contains("line count mismatch"),
            "unexpected error: {}",
            err
        );

        let _ = fs::remove_dir_all(&root);
    }
}
