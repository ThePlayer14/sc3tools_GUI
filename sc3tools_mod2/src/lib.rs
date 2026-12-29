#[macro_use]
extern crate lazy_static;
extern crate byteorder;
extern crate clap;
extern crate glob;
extern crate nom;
extern crate rust_embed;
extern crate termcolor;

pub mod coz;
pub mod format;
pub mod gamedef;
pub mod sc3;
pub mod text;

use clap::{Arg, ArgAction, Command};
use core::fmt;
use coz::CozString;
use gamedef::GameDef;
use glob::Paths;
use itertools::{EitherOrBoth, Itertools};
use sc3::Sc3String;
use std::{
    collections::HashMap,
    error,
    fs::{self, OpenOptions},
    io,
    io::{BufRead, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
};
use std::{error::Error, fs::File};
use termcolor::{Color, ColorChoice, ColorSpec, StandardStream, WriteColor};

/// Loads game definitions from `resources_dir` (which must contain `gamedefs.json`),
/// or from the resources embedded at compile time when `None`.
pub fn load_gamedefs(resources_dir: Option<&Path>) -> Vec<GameDef> {
    let json = gamedef::load_gamedefs_json(resources_dir);
    gamedef::build_gamedefs_from_json_with_base(&json, resources_dir)
}

/// An error tied to a 0-based line index, or a plain I/O error.
/// Display forwards to the underlying cause so callers can supply file context.
#[derive(Debug)]
pub enum LineError {
    Script(usize, Box<dyn Error>),
    Text(usize, Box<dyn Error>),
    Io(Box<dyn Error>),
}

impl fmt::Display for LineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LineError::Script(_, err) | LineError::Text(_, err) | LineError::Io(err) => err.fmt(f),
        }
    }
}

impl error::Error for LineError {}

/// Decodes every string in `script` into one displayable line per string-index entry.
pub fn read_lines(
    script: &dyn format::MagesScript,
    gamedef: &GameDef,
    keep_fullwidth_chars: bool,
) -> Result<Vec<String>, LineError> {
    script
        .string_index()
        .iter()
        .enumerate()
        .map(|(i, handle)| {
            let line = script
                .read_string(handle)
                .map_err(|err| LineError::Script(i, Box::new(err)))?;
            line.serialize(gamedef, keep_fullwidth_chars)
                .map(|s| s.0.into_owned())
                .map_err(|err| LineError::Script(i, Box::new(err)))
        })
        .collect()
}

/// Same as `read_lines`, in MagesTools-compatible raw-byte form.
pub fn read_lines_mgs(
    script: &dyn format::MagesScript,
    gamedef: &GameDef,
) -> Result<Vec<String>, LineError> {
    script
        .string_index()
        .iter()
        .enumerate()
        .map(|(i, handle)| {
            let line = script
                .read_string(handle)
                .map_err(|err| LineError::Script(i, Box::new(err)))?;
            line.serialize_mgs(gamedef)
                .map(|s| s.0.into_owned())
                .map_err(|err| LineError::Script(i, Box::new(err)))
        })
        .collect()
}

/// Encodes `edits` (keyed by 0-based string-index position) into `script`.
/// Omitted indices keep their original bytes; returns the number of lines changed.
/// `script` must come from a read+write `File` (see `format::open`), and
/// `script.flush()` should be called afterwards to make writes durable without closing it.
pub fn save_lines(
    script: &mut dyn format::MagesScript,
    gamedef: &GameDef,
    edits: &HashMap<usize, String>,
    keep_fullwidth_chars: bool,
) -> Result<usize, LineError> {
    let count = script.string_index().count();
    let candidates: Vec<Option<CozString<'_>>> = (0..count)
        .map(|i| edits.get(&i).map(|s| CozString(s.as_str().into())))
        .collect();
    let mut changes = HashMap::new();

    for i in 0..count {
        let coz = match &candidates[i] {
            Some(coz) => coz,
            None => continue,
        };
        let orig = script
            .read_string(script.string_index().get(i).unwrap())
            .map_err(|err| LineError::Script(i, Box::new(err)))?;

        let mut differs = false;
        for pair in orig.iter().zip_longest(coz.iter()) {
            match pair {
                EitherOrBoth::Both(sc3, seg) => {
                    let sc3 = sc3.map_err(|err| LineError::Script(i, Box::new(err)))?;
                    if !equivalent(&sc3, &seg, gamedef, keep_fullwidth_chars)
                        .map_err(|err| LineError::Script(i, Box::new(err)))?
                    {
                        differs = true;
                        break;
                    }
                }
                EitherOrBoth::Left(sc3) => {
                    sc3.map_err(|err| LineError::Script(i, Box::new(err)))?;
                    differs = true;
                    break;
                }
                EitherOrBoth::Right(seg) => {
                    sc3::StringToken::deserialize(&seg, gamedef, false)
                        .map_err(|err| LineError::Text(i, Box::new(err)))?;
                    differs = true;
                    break;
                }
            }
        }
        if !differs {
            continue;
        }

        // Per-line width heuristic based on the original line (matches the CLI's legacy behavior).
        let mut fullwidth = false;
        for tk in orig.iter() {
            let tk = tk.map_err(|err| LineError::Script(i, Box::new(err)))?;
            if let sc3::StringToken::Text(text) = tk {
                let decoded = text::decode_str(&text, gamedef, true)
                    .map_err(|err| LineError::Text(i, Box::new(err)))?;
                fullwidth = decoded.iter(&gamedef.encoding_maps).any(|ch| {
                    if let text::Char::Regular(c) = ch {
                        c != text::FULLWIDTH_SPACE
                            && text::is_fullwidth_ch(c)
                            && text::replace_fullwidth(c).is_ascii_alphanumeric()
                    } else {
                        false
                    }
                });
                if fullwidth {
                    break;
                }
            }
        }

        let encoded = Sc3String::deserialize(coz, gamedef, fullwidth)
            .map_err(|err| LineError::Text(i, Box::new(err)))?;
        changes.insert(i, encoded);
    }

    let replaced = changes.len();
    script
        .replace_strings(&changes)
        .map_err(|err| LineError::Io(Box::new(err)))?;
    Ok(replaced)
}

fn detect_external_resources() -> Option<PathBuf> {
    let args: Vec<String> = std::env::args().collect();
    for (i, arg) in args.iter().enumerate() {
        if arg == "--resources-dir" {
            if let Some(path) = args.get(i + 1) {
                let pb = PathBuf::from(path);
                if !pb.exists() {
                    eprintln!("Warning: --resources-dir path does not exist: {:?}", pb);
                }
                return Some(pb);
            } else {
                eprintln!("Warning: --resources-dir requires a path argument");
            }
        }
    }
    None
}

#[derive(Debug)]
enum ProcessingError {
    Script(PathBuf, usize, Box<dyn Error>),
    Text(PathBuf, usize, Box<dyn Error>),
    Io(io::Error),
    LineCountMismatch,
}

impl error::Error for ProcessingError {}

fn line_error(err: LineError, script: &Path, text: &Path) -> ProcessingError {
    match err {
        LineError::Script(i, e) => ProcessingError::Script(script.to_owned(), i, e),
        LineError::Text(i, e) => ProcessingError::Text(text.to_owned(), i, e),
        LineError::Io(e) => match e.downcast::<io::Error>() {
            Ok(io_err) => ProcessingError::Io(*io_err),
            Err(e) => ProcessingError::Script(script.to_owned(), 0, e),
        },
    }
}

pub fn run() -> Result<(), Box<dyn Error>> {

    let external_resources = detect_external_resources();
    let defs = load_gamedefs(external_resources.as_deref());
    let supported_games: Vec<String> = defs.iter()
        .flat_map(|v| v.aliases.iter().cloned()) // Clone the strings to own them
        .collect();

    fn parse_glob(arg: &str, pattern: &str) -> Result<Paths, String> {
        glob::glob(pattern).map_err(|err| format!("Invalid value for '<{}>'\n{}", arg, err))
    }

    fn game_arg(idx: usize, supported_games: &Vec<String>) -> Arg {   
        Arg::new("game")
            .index(idx)
            .required(true)
            .value_parser(clap::builder::PossibleValuesParser::new(supported_games))
    }

    let after_help: String = {
        let games = defs
            .iter()
            .map(|x| format!("{} ({})", x.full_name, x.aliases.join("|")))
            .collect::<Vec<_>>()
            .join("\n    ");
        "SUPPORTED GAMES:\n    ".to_owned() + &games
    };

    let matches = Command::new("sc3tools")
        .subcommand_required(true)
        .disable_version_flag(true)
        .author("Committee of Zero")
        .version("2.1")
        .after_help(&after_help)
        .arg(
            Arg::new("resources-dir")
                .long("resources-dir")
                .help("Path to external game resources directory (contains gamedefs.json and game subdirs)")
                .required(false)
                .global(true),
        )
        .subcommand(
            Command::new("extract-text")
                .about("Extracts text from one or multiple script files")
                .display_order(1)
                .disable_version_flag(true)
                .args(&[
                    Arg::new("input")
                        .help("Path to the input file or a glob pattern")
                        .index(1)
                        .required(true),
                    game_arg(2, &supported_games),
                    Arg::new("preserve-fullwidth")
                        .long("preserve-fullwidth")
                        .action(ArgAction::SetTrue)
                        .help("Preserve fullwidth characters")
                        .required(false),
                    Arg::new("mgs-format")
                        .long("mgs-format")
                        .action(ArgAction::SetTrue)
                        .help("Output in MAGES-compatible raw byte format ([0x..] tags, raw compound chars, [0xFF] terminator)")
                        .required(false)
                        .overrides_with("preserve-fullwidth"),
                ]),
        )
        .subcommand(
            Command::new("replace-text")
                .about("Replaces the contents of one or multiple script files")
                .display_order(2)
                .disable_version_flag(true)
                .args(&[
                    Arg::new("scripts")
                        .help("Path to the input script file or a glob pattern")
                        .index(1)
                        .required(true),
                    Arg::new("text-files")
                        .help("Path to the input text file or a glob pattern")
                        .index(2)
                        .required(true),
                        game_arg(3, &supported_games),
                    Arg::new("preserve-fullwidth")
                            .long("preserve-fullwidth")
                            .action(ArgAction::SetTrue)
                            .help("Preserve fullwidth characters")
                            .required(false),
                ]),
        )
        .get_matches();
    
    match matches.subcommand() {
        Some(("extract-text", sub_m)) => {
            let input = sub_m.get_one::<String>("input").unwrap();
            let game = sub_m.get_one::<String>("game").unwrap();
            let gamedef = gamedef::get_by_alias(&defs, game).unwrap();
            let keep_fullwidth_chars = sub_m.get_flag("preserve-fullwidth");
            let mgs_format = sub_m.get_flag("mgs-format");
            run_extract_text(parse_glob("input", input)?, gamedef, keep_fullwidth_chars, mgs_format)
        }
        Some(("replace-text", sub_m)) => {
            let scripts = sub_m.get_one::<String>("scripts").unwrap();
            let txts = sub_m.get_one::<String>("text-files").unwrap();
            let game = sub_m.get_one::<String>("game").unwrap();
            let gamedef = gamedef::get_by_alias(&defs, game).unwrap();
            let keep_fullwidth_chars = sub_m.get_flag("preserve-fullwidth");

            run_replace_text(
                parse_glob("scripts", scripts)?,
                parse_glob("text-files", txts)?,
                &gamedef, keep_fullwidth_chars
            )
        }
        _ => Ok(()),
    }
}

fn run_extract_text(
    paths: Paths,
    gamedef: &GameDef,
    keep_fullwidth_chars: bool,
    mgs_format: bool,
) -> Result<(), Box<dyn Error>> {
    Ok(for entry in paths {
        let path = entry?;
        let out_dir = if let Some(script_dir) = path.parent() {
            let out_dir = script_dir.join("txt");
            fs::create_dir_all(&out_dir)?;
            out_dir
        } else {
            continue;
        };

        let stem = if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            stem.to_owned()
        } else {
            continue;
        };

        println!("Processing {:?}...", path);
        let ext = ".".to_owned() + &path.extension().unwrap_or_default().to_str().unwrap() + ".txt";
        let output = out_dir.join(stem + &ext);
        if let Err(err) = extract_text(&path, &output, gamedef, keep_fullwidth_chars, mgs_format) {
            report_err(err)
        }
    })
}

fn run_replace_text(
    scripts: Paths,
    text_files: Paths,
    game: &GameDef,
    keep_fullwidth_chars: bool,
) -> Result<(), Box<dyn Error>> {
    let text_files: Vec<_> = text_files.map(|x| x.unwrap()).collect();
    Ok(for res in scripts {
        let script_path = res?;
        println!("Processing {:?}", script_path);
        let script_fname = script_path.file_name();
        let script_stem = script_path.file_stem();
        let txt_path = text_files.iter().find(|p| {
            let stem = p.file_stem();
            stem == script_stem || stem == script_fname
        });
        if let Some(txt_path) = txt_path {
            if let Err(err) = replace_text(script_path, txt_path, &game, keep_fullwidth_chars) {
                report_err(err)
            }
        }
    })
}

fn extract_text(
    script_path: &impl AsRef<Path>,
    out: &impl AsRef<Path>,
    gamedef: &GameDef,
    keep_fullwidth_chars: bool,
    mgs_format: bool,
) -> Result<(), Box<dyn Error>> {
    let script = format::open(File::open(script_path)?)?;
    let out_path = out.as_ref();
    let result = (|| -> Result<(), Box<dyn Error>> {
        let txt = File::create(out_path)?;
        let mut writer = BufWriter::new(txt);

        let lines = if mgs_format {
            read_lines_mgs(&*script, gamedef)
        } else {
            read_lines(&*script, gamedef, keep_fullwidth_chars)
        }
        .map_err(|err| line_error(err, script_path.as_ref(), script_path.as_ref()))?;
        for line in lines {
            writeln!(writer, "{}", line)?;
        }
        writer.flush()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(out_path);
    }
    result?;

    let count = script.string_index().count();
    if count > 0 {
        report_ok(&format!("Sucessfully extracted {} lines.", count));
    } else {
        report_ok("No text data to be extracted.");
    }
    Ok(())
}

/// Returns `<stem>_new.<ext>` beside `path` — the non-destructive output name
/// used by `replace-text` and GUI saves.
pub fn new_script_path(path: &Path) -> PathBuf {
    let mut name = std::ffi::OsString::from(path.file_stem().unwrap_or_default());
    name.push("_new");
    if let Some(ext) = path.extension() {
        name.push(".");
        name.push(ext);
    }
    path.with_file_name(name)
}

fn replace_text(
    script_file: impl AsRef<Path>,
    text_file: impl AsRef<Path>,
    gamedef: &GameDef,
    keep_fullwidth_chars: bool
) -> Result<(), Box<dyn Error>> {
    let script_path = script_file.as_ref();
    let text_path = text_file.as_ref();
    let out_path = new_script_path(script_path);

    let result = (|| -> Result<(), Box<dyn Error>> {
        // Work on a writable copy so the original script is never modified.
        let mut src = File::open(script_path)?;
        let mut dst = File::create(&out_path)?;
        io::copy(&mut src, &mut dst)?;
        drop(dst);

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&out_path)?;
        let mut script = format::open(file)?;
        let txt = BufReader::new(File::open(text_path)?);

        let mut edits = HashMap::new();
        for pair in script.string_index().iter().enumerate()
            .zip_longest(txt.lines().map(|res| res.map(String::into)))
        {
            match pair {
                EitherOrBoth::Both((i, _), line) => {
                    edits.insert(i, line?);
                }
                _ => return Err(Box::new(ProcessingError::LineCountMismatch)),
            }
        }

        let changed = save_lines(&mut *script, gamedef, &edits, keep_fullwidth_chars)
            .map_err(|err| line_error(err, script_path, text_path))?;
        script.flush()?;

        println!("Saved {:?}", out_path);
        if changed > 0 {
            report_ok(&format!(
                "Successfully replaced {} out of {} lines.",
                changed,
                script.string_index().count()
            ));
        } else {
            report_ok("No changes found.");
        }
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&out_path);
    }
    result
}

fn equivalent(
    scr_tk: &sc3::StringToken,
    txt_seg: &coz::StringSegment,
    gamedef: &GameDef,
    width_insensitive: bool,
) -> Result<bool, text::EncodingError> {
    if let coz::StringSegment::Text(txt_str) = txt_seg {
        if let sc3::StringToken::Text(scr_str) = scr_tk {
            if width_insensitive {
                let scr_str = text::decode_str(&scr_str, &gamedef, false)?;
                let txt_str = text::to_halfwidth(&txt_str, &gamedef.encoding_maps);
                return Ok(txt_str == scr_str);
            } else {
                let scr_str = text::decode_str(&scr_str, &gamedef, true)?;
                return Ok(*txt_str == scr_str);
            }
        }
    }

    Ok(
        if let Ok(txt_tk) = sc3::StringToken::deserialize(txt_seg, &gamedef, false) {
            *scr_tk == txt_tk
        } else {
            false
        },
    )
}

fn report(message: &str) {
    let mut stderr = StandardStream::stderr(ColorChoice::Always);
    stderr
        .set_color(ColorSpec::new().set_fg(Some(Color::Red)))
        .unwrap();
    writeln!(&mut stderr, "{}\n", message).unwrap();
    stderr.set_color(&ColorSpec::default()).unwrap();
}

fn report_err(err: Box<dyn Error>) {
    let message = format!("Error: {}.", err);
    report(&message);
}

fn report_ok(message: &str) {
    let mut stdout = StandardStream::stdout(ColorChoice::Always);
    stdout
        .set_color(ColorSpec::new().set_fg(Some(Color::Green)))
        .unwrap();
    writeln!(&mut stdout, "{}\n", message).unwrap();
    stdout.set_color(&ColorSpec::default()).unwrap();
}

impl fmt::Display for ProcessingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProcessingError::Script(path, line, err) => write!(
                f,
                "{}, line {}: {}",
                path.file_name().unwrap().to_string_lossy(),
                line + 1,
                err
            ),
            ProcessingError::Text(path, line, err) => write!(
                f,
                "{}, line {}: {}",
                path.file_name().unwrap().to_string_lossy(),
                line + 1,
                err
            ),
            ProcessingError::Io(err) => fmt::Display::fmt(err, f),
            ProcessingError::LineCountMismatch => write!(
                f,
                "The number of lines in the text file has to match that of the script file"
            ),
        }
    }
}

impl From<io::Error> for ProcessingError {
    fn from(err: io::Error) -> Self {
        ProcessingError::Io(err)
    }
}
