use sc3tools::{coz, gamedef::GameDef, sc3, text};
use std::borrow::Cow;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    MagesTools,
    Sc3Tools,
}

impl Format {
    pub fn label(self) -> &'static str {
        match self {
            Format::MagesTools => "MagesTools",
            Format::Sc3Tools => "sc3tools (CoZ)",
        }
    }

    pub fn other(self) -> Format {
        match self {
            Format::MagesTools => Format::Sc3Tools,
            Format::Sc3Tools => Format::MagesTools,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PreviewLine {
    pub number: usize,
    pub source: String,
    pub converted: String,
    pub parsed: Vec<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Preview {
    pub file_name: String,
    pub source_format: Format,
    pub target_format: Format,
    pub lines: Vec<PreviewLine>,
}

/// Heuristic detection from a text document: MagesTools output uses `[0xHH...]` and `:[`/`]:`.
pub fn detect_format(doc: &str) -> Format {
    let upper = doc.to_ascii_uppercase();
    if upper.contains("[0X") || upper.contains("]:") || upper.contains(":[") {
        Format::MagesTools
    } else {
        Format::Sc3Tools
    }
}

fn token_label(tk: &sc3::StringToken<'_>) -> String {
    use sc3::StringToken;
    match tk {
        StringToken::Text(_) => "Text".into(),
        StringToken::LineBreak => "LineBreak (0x00)".into(),
        StringToken::NameStart => "NameStart (0x01)".into(),
        StringToken::LineStart => "LineStart (0x02)".into(),
        StringToken::Present(action) => format!("Present ({:?})", action),
        StringToken::Color(bytes) => format!("Color ({})", hex::encode_upper(bytes)),
        StringToken::RubyBaseStart => "RubyBaseStart (0x09)".into(),
        StringToken::RubyTextStart => "RubyTextStart (0x0A)".into(),
        StringToken::RubyTextEnd => "RubyTextEnd (0x0B)".into(),
        StringToken::FontSize(v) => format!("FontSize ({})", v),
        StringToken::Parallel => "Parallel (0x0E)".into(),
        StringToken::Center => "Center (0x0F)".into(),
        StringToken::MarginTop(v) => format!("MarginTop ({})", v),
        StringToken::MarginLeft(v) => format!("MarginLeft ({})", v),
        StringToken::HardcodedValue(v) => format!("HardcodedValue ({})", v),
        StringToken::Eval(expr) => format!("Eval ({})", hex::encode_upper(&expr.0)),
        StringToken::AutoForward => "AutoForward (0x19)".into(),
        StringToken::AutoForward_1A => "AutoForward (0x1A)".into(),
        StringToken::RubyCenterPerChar => "RubyCenterPerChar (0x1E)".into(),
        StringToken::AltLineBreak => "AltLineBreak (0x1F)".into(),
        StringToken::Terminator => "Terminator (0xFF)".into(),
    }
}

/// Parses a MagesTools line into raw SC3 string bytes and a list of parsed tag descriptions.
fn mgs_to_bytes(line: &str, gamedef: &GameDef) -> Result<(Vec<u8>, Vec<String>), String> {
    let mut bytes = Vec::new();
    let mut parsed = Vec::new();
    let mut rest = line;

    while !rest.is_empty() {
        let next_tag = [rest.find("[0x"), rest.find(":["), rest.find("]:")]
            .into_iter()
            .flatten()
            .min();

        let tag_start = match next_tag {
            Some(i) => i,
            None => {
                append_text(&mut bytes, rest, gamedef)?;
                break;
            }
        };
        if tag_start > 0 {
            append_text(&mut bytes, &rest[..tag_start], gamedef)?;
        }
        rest = &rest[tag_start..];

        let (tag_len, tag_bytes, tag_str) = if rest.starts_with(":[") {
            (2, vec![0x01], ":[".to_string())
        } else if rest.starts_with("]:") {
            (2, vec![0x02], "]:".to_string())
        } else {
            let close = rest.find(']').ok_or("unterminated [0x... tag")?;
            let inner = &rest[3..close];
            if inner.is_empty() || inner.len() % 2 != 0 {
                return Err(format!("invalid hex tag [0x{}]", inner));
            }
            let tag_bytes = hex::decode(inner).map_err(|e| format!("invalid hex tag: {}", e))?;
            (close + 1, tag_bytes, rest[..close + 1].to_string())
        };

        let token_start = bytes.len();
        bytes.extend_from_slice(&tag_bytes);
        let label = match sc3::StringToken::decode(&bytes[token_start..]) {
            Ok((_, tk)) => format!("{}  ->  {}", tag_str, token_label(&tk)),
            Err(_) => format!("{}  ->  <unparsed>", tag_str),
        };
        parsed.push(label);
        rest = &rest[tag_len..];
    }

    Ok((bytes, parsed))
}

fn append_text(bytes: &mut Vec<u8>, chunk: &str, gamedef: &GameDef) -> Result<(), String> {
    let codes = text::encode_str(&text::Text(Cow::Borrowed(chunk)), gamedef, false)
        .map_err(|e| e.to_string())?;
    for code in codes {
        bytes.extend_from_slice(&code.to_be_bytes());
    }
    Ok(())
}

fn coz_to_bytes(line: &str, gamedef: &GameDef) -> Result<(Vec<u8>, Vec<String>), String> {
    let coz_str = coz::CozString(Cow::Borrowed(line));
    let mut parsed = Vec::new();
    for seg in coz_str.iter() {
        if let coz::StringSegment::Tag(ref tag) = seg {
            let label = match sc3::StringToken::from_tag(&tag) {
                Ok(Some(tk)) => format!("{}  ->  {}", seg, token_label(&tk)),
                _ => format!("{}  ->  <unknown tag>", seg),
            };
            parsed.push(label);
        }
    }
    let sc3_str =
        sc3::Sc3String::deserialize(&coz_str, gamedef, false).map_err(|e| e.to_string())?;
    Ok((sc3_str.0.into_owned(), parsed))
}

fn to_coz(bytes: &[u8], gamedef: &GameDef, keep_fullwidth: bool) -> Result<String, String> {
    let sc3_str = sc3::Sc3String(Cow::Borrowed(bytes));
    let mut out = String::new();
    for tk in sc3_str.iter() {
        let tk = tk.map_err(|e| e.to_string())?;
        let seg = tk
            .serialize(gamedef, keep_fullwidth)
            .map_err(|e| e.to_string())?;
        out.push_str(&seg.to_string());
    }
    Ok(out)
}

fn to_mgs(bytes: &[u8], gamedef: &GameDef) -> Result<String, String> {
    let sc3_str = sc3::Sc3String(Cow::Borrowed(bytes));
    let out = sc3_str.serialize_mgs(gamedef).map_err(|e| e.to_string())?;
    Ok(out.0.into_owned())
}

/// Converts one line in memory, without touching any files on disk.
pub fn convert_line(
    line: &str,
    from: Format,
    to: Format,
    gamedef: &GameDef,
    keep_fullwidth: bool,
) -> Result<(String, Vec<String>), String> {
    let (bytes, parsed) = match from {
        Format::MagesTools => mgs_to_bytes(line, gamedef)?,
        Format::Sc3Tools => coz_to_bytes(line, gamedef)?,
    };
    let converted = match to {
        Format::Sc3Tools => to_coz(&bytes, gamedef, keep_fullwidth)?,
        Format::MagesTools => to_mgs(&bytes, gamedef)?,
    };
    Ok((converted, parsed))
}

/// Converts every line independently, preserving line numbers and collecting per-line errors.
pub fn convert_document(
    doc: &str,
    from: Format,
    to: Format,
    gamedef: &GameDef,
    keep_fullwidth: bool,
) -> Preview {
    let mut lines = Vec::new();
    for (i, line) in doc.lines().enumerate() {
        let (converted, parsed, error) = match convert_line(line, from, to, gamedef, keep_fullwidth)
        {
            Ok((converted, parsed)) => (converted, parsed, None),
            Err(err) => (String::new(), Vec::new(), Some(err)),
        };
        lines.push(PreviewLine {
            number: i + 1,
            source: line.to_string(),
            converted,
            parsed,
            error,
        });
    }
    Preview {
        file_name: String::new(),
        source_format: from,
        target_format: to,
        lines,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mages_to_coz_and_back() {
        let defs = sc3tools::load_gamedefs(None);
        let gamedef = defs
            .iter()
            .find(|d| d.aliases.iter().any(|a| a == "sghd"))
            .unwrap();
        let (coz, parsed) = convert_line(
            ":[フェイリス]:[0x00]テスト[0x03][0x0402][0xFF]",
            Format::MagesTools,
            Format::Sc3Tools,
            gamedef,
            true,
        )
        .unwrap();
        assert_eq!(
            coz,
            "[name]フェイリス[line][linebreak]テスト[%p][color index=\"02\"]"
        );
        assert!(parsed.iter().any(|p| p.contains("NameStart")));
        assert!(parsed.iter().any(|p| p.contains("Color (02)")));

        let (back, _) =
            convert_line(&coz, Format::Sc3Tools, Format::MagesTools, gamedef, true).unwrap();
        assert_eq!(back, ":[フェイリス]:[0x00]テスト[0x03][0x0402][0xFF]");
    }

    #[test]
    fn detect_and_convert_real_mages_file() {
        let defs = sc3tools::load_gamedefs(None);
        let gamedef = defs
            .iter()
            .find(|d| d.aliases.iter().any(|a| a == "11eyes"))
            .unwrap();
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../eleveneyes-script-decompiled-magestools/SC000.scr.txt");
        let doc = std::fs::read_to_string(path).unwrap();
        assert_eq!(detect_format(&doc), Format::MagesTools);

        let preview = convert_document(&doc, Format::MagesTools, Format::Sc3Tools, gamedef, true);
        assert!(!preview.lines.is_empty());
        assert!(preview
            .lines
            .iter()
            .any(|l| l.error.is_none() && !l.parsed.is_empty()));
    }
}
