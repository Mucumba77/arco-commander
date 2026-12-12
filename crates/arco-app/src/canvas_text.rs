//! Display-only colour runs. Source text always remains independent of rendering.
use std::sync::{
    OnceLock,
    atomic::{AtomicBool, Ordering},
};
use syntect::{easy::HighlightLines, highlighting::ThemeSet, parsing::SyntaxSet};
use unicode_width::UnicodeWidthChar;

#[derive(Clone, Debug, PartialEq)]
pub struct Run {
    pub text: String,
    pub column: usize,
    pub width: usize,
    pub ink: u32,
    pub background: u32,
    pub bold: bool,
}
#[derive(Default, Debug)]
pub struct Line {
    pub runs: Vec<Run>,
    pub width: usize,
}
impl Line {
    pub fn push(&mut self, text: &str, width: usize, ink: u32, background: u32, bold: bool) {
        if let Some(last) = self.runs.last_mut()
            && (last.ink, last.background, last.bold) == (ink, background, bold)
        {
            last.text.push_str(text);
            last.width += width;
        } else {
            self.runs.push(Run {
                text: text.into(),
                column: self.width,
                width,
                ink,
                background,
                bold,
            });
        }
        self.width += width;
    }
}
pub struct Document {
    pub language: String,
    pub lines: Vec<Line>,
}
pub fn highlight(
    path: &std::path::Path,
    body: &str,
    light: bool,
    stop: &AtomicBool,
) -> Option<Document> {
    static SYNTAX: OnceLock<SyntaxSet> = OnceLock::new();
    static THEMES: OnceLock<ThemeSet> = OnceLock::new();
    let syntax = SYNTAX.get_or_init(SyntaxSet::load_defaults_newlines);
    let ext = path
        .extension()
        .or_else(|| path.file_name())?
        .to_str()?
        .to_lowercase();
    let alias = match ext.as_str() {
        "jsx" | "mjs" | "cjs" | "ts" | "tsx" => "js",
        "jsonc" => "json",
        "rs" => "rs",
        "ps1" | "psm1" => "powershell",
        "h" => "cpp",
        "toml" => "ini",
        other => other,
    };
    let language = syntax
        .find_syntax_by_extension(&ext)
        .or_else(|| syntax.find_syntax_by_token(alias))
        .or_else(|| syntax.find_syntax_by_first_line(body.lines().next().unwrap_or_default()))?;
    if language.name == "Plain Text" {
        return None;
    }
    let themes = THEMES.get_or_init(ThemeSet::load_defaults);
    let theme = themes.themes.get(if light {
        "InspiredGitHub"
    } else {
        "base16-ocean.dark"
    })?;
    let mut engine = HighlightLines::new(language, theme);
    let mut lines = Vec::new();
    for line in body.split_inclusive('\n') {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        let mut row = Line::default();
        for (style, text) in engine.highlight_line(line, syntax).ok()? {
            let c = style.foreground;
            let ink = u32::from_be_bytes([255, c.r, c.g, c.b]);
            let bold = style
                .font_style
                .contains(syntect::highlighting::FontStyle::BOLD);
            for ch in text.chars() {
                match ch {
                    '\r' | '\n' => (),
                    '\t' => {
                        let w = 4 - row.width % 4;
                        row.push(&"    "[..w], w, ink, 0, bold);
                    }
                    _ => row.push(
                        ch.encode_utf8(&mut [0; 4]),
                        ch.width().unwrap_or(1),
                        ink,
                        0,
                        bold,
                    ),
                }
            }
        }
        lines.push(row);
    }
    Some(Document {
        language: language.name.clone(),
        lines,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rust_json_and_python_keep_source_and_colours() {
        for (name, body) in [
            ("mod.rs", "fn main() { /* Ä */ }"),
            ("data.json", r#"{"count": 42}"#),
            ("x.py", "print('Hallo') # Test"),
        ] {
            for light in [false, true] {
                let doc = highlight(name.as_ref(), body, light, &AtomicBool::new(false)).unwrap();
                let runs = &doc.lines[0].runs;
                assert_eq!(
                    runs.iter().map(|r| r.text.as_str()).collect::<String>(),
                    body
                );
                assert!(runs.iter().any(|r| r.ink != runs[0].ink), "{name}");
            }
        }
    }
    #[test]
    fn tabs_wide_characters_and_cancel() {
        let text = "\t// 水\n\nlet a=1;";
        let doc = highlight("x.rs".as_ref(), text, false, &AtomicBool::new(false)).unwrap();
        assert_eq!(doc.lines.len(), 3);
        assert_eq!(doc.lines[0].width, 9);
        assert!(highlight("x.rs".as_ref(), text, true, &AtomicBool::new(true)).is_none());
    }
}
