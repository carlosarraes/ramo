//! Turning the review cursor into an LSP position in the head (new) version of a file.

use unicode_width::UnicodeWidthChar;

/// The head-side source line under the review cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeadCursor {
    /// Repository-relative path of the head version.
    pub path: String,
    /// 1-based line number in the head version, as diff line numbers are.
    pub line: u32,
    /// The raw line text from the diff, tabs and all.
    pub content: String,
    /// Display cell inside the rendered code text where the reviewer last clicked this row.
    pub click_cell: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorRefusal {
    /// The cursor is on a header, note, placeholder or nothing at all.
    NoCodeLine,
    /// A deleted line has no position in the head version.
    RemovedLine,
}

impl CursorRefusal {
    pub fn message(self, action: &str) -> String {
        match self {
            Self::NoCodeLine => format!("no {action} here: move the cursor to a code line"),
            Self::RemovedLine => format!("no {action} on a removed line"),
        }
    }
}

/// `new_line` is the head line of the focused cell. Without one the line was removed (or the
/// row carries no code at all), and the head version has nothing to ask about.
pub fn head_line(old_line: Option<u32>, new_line: Option<u32>) -> Result<u32, CursorRefusal> {
    match (old_line, new_line) {
        (_, Some(line)) => Ok(line),
        (Some(_), None) => Err(CursorRefusal::RemovedLine),
        (None, None) => Err(CursorRefusal::NoCodeLine),
    }
}

/// Keywords skipped when choosing the identifier on a line, so `def load(` asks about `load`.
const KEYWORDS: &[&str] = &[
    "abstract",
    "and",
    "as",
    "assert",
    "async",
    "await",
    "break",
    "case",
    "class",
    "const",
    "continue",
    "crate",
    "declare",
    "def",
    "default",
    "del",
    "do",
    "dyn",
    "elif",
    "else",
    "enum",
    "except",
    "export",
    "extends",
    "extern",
    "false",
    "False",
    "finally",
    "fn",
    "for",
    "from",
    "function",
    "global",
    "if",
    "impl",
    "implements",
    "import",
    "in",
    "interface",
    "is",
    "lambda",
    "let",
    "loop",
    "match",
    "mod",
    "module",
    "move",
    "mut",
    "namespace",
    "new",
    "None",
    "nonlocal",
    "not",
    "null",
    "or",
    "pass",
    "private",
    "protected",
    "pub",
    "public",
    "raise",
    "readonly",
    "ref",
    "return",
    "self",
    "Self",
    "static",
    "struct",
    "super",
    "switch",
    "this",
    "trait",
    "true",
    "True",
    "try",
    "type",
    "typeof",
    "undefined",
    "unsafe",
    "use",
    "var",
    "void",
    "where",
    "while",
    "with",
    "yield",
];

fn is_identifier_start(character: char) -> bool {
    character.is_alphabetic() || character == '_' || character == '$'
}

fn is_identifier_continue(character: char) -> bool {
    character.is_alphanumeric() || character == '_' || character == '$'
}

/// Character index of the first identifier on the line, using `[\p{Alpha}_$][\p{Alnum}_$]*` at a
/// word boundary. Keywords are skipped; a line of nothing but keywords falls back to the first.
pub fn first_identifier(content: &str) -> Option<usize> {
    let characters: Vec<char> = content.chars().collect();
    let mut first_keyword = None;
    let mut index = 0;
    while index < characters.len() {
        let character = characters[index];
        let boundary = index == 0 || !is_identifier_continue(characters[index - 1]);
        if boundary && is_identifier_start(character) {
            let end = characters[index..]
                .iter()
                .position(|character| !is_identifier_continue(*character))
                .map_or(characters.len(), |offset| index + offset);
            let word: String = characters[index..end].iter().collect();
            if !KEYWORDS.contains(&word.as_str()) {
                return Some(index);
            }
            first_keyword.get_or_insert(index);
            index = end;
        } else {
            index += 1;
        }
    }
    first_keyword
}

/// Width of one source character as the review renders it: a tab is two cells.
fn display_width(character: char) -> usize {
    if character == '\t' {
        2
    } else {
        character.width().unwrap_or(0)
    }
}

/// Character index of the source character drawn at display `cell`, clamped to the last one.
pub fn cell_to_char(content: &str, cell: usize) -> usize {
    let mut start = 0usize;
    let mut last = 0usize;
    for (index, character) in content.chars().enumerate() {
        let end = start.saturating_add(display_width(character));
        if cell < end {
            return index;
        }
        if end > start {
            last = index;
        }
        start = end;
    }
    last
}

/// LSP positions count UTF-16 code units by default.
pub fn utf16_column(content: &str, char_index: usize) -> u32 {
    content
        .chars()
        .take(char_index)
        .map(char::len_utf16)
        .sum::<usize>() as u32
}

/// The 0-based LSP position for the cursor: the clicked character when the reviewer clicked
/// this row, otherwise the first identifier, otherwise the start of the line.
pub fn lsp_position(cursor: &HeadCursor) -> lsp_types::Position {
    let character = cursor
        .click_cell
        .map(|cell| cell_to_char(&cursor.content, cell))
        .or_else(|| first_identifier(&cursor.content))
        .unwrap_or(0);
    lsp_types::Position {
        line: cursor.line.saturating_sub(1),
        character: utf16_column(&cursor.content, character),
    }
}
