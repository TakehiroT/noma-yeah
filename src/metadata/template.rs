//! Safe format template parser, evaluator, and capture-pattern matcher
//! implementing an Mp3tag-compatible subset (design doc §4.3.3).
//!
//! Supported placeholders:
//! `%title%`, `%artist%`, `%album%`, `%albumartist%`, `%track%`, `%tracktotal%`,
//! `%disc%`, `%disctotal%`, `%year%`, `%date%`, `%genre%`, `%composer%`,
//! `%comment%`, `%lyrics%`, `%bpm%`, `%key%`, `%copyright%`, `%publisher%`,
//! `%isrc%`, `%encoder%`, `%_filename%`, `%_filename_ext%`, `%_directory%`,
//! `%_parent_directory%`, `%_ext%`, `%dummy%`, plus arbitrary extended tags
//! `%CUSTOM_KEY%` or `%custom:CUSTOM_KEY%`.
//!
//! Supported pure functions (max nesting depth [`MAX_TEMPLATE_DEPTH`] = 8):
//! `$num(x, n)`, `$trim(x[, chars])`, `$lower(x)`, `$upper(x)`,
//! `$caps(x[, delims])`, `$caps2(x[, delims])`, `$replace(x, from, to, ...)`,
//! `$left(x, n)`, `$right(x, n)`, `$if(cond, then[, else])`, `$if2(a, b)`.
//!
//! Literal quoting uses Mp3tag-style single quotes (`'...'`, with `''` for a
//! literal `'`), so Windows backslashes (`\`) remain ordinary path characters
//! in patterns such as `%_directory%\%track% - %title%`.

use std::ffi::OsStr;
use std::path::Path;

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};

use crate::error::{AppError, AppResult};
use crate::metadata::model::{FieldPatch, TagPatch, TrackMetadata};

/// Why a pattern or tool step could not be applied to one file or line. The GUI
/// turns the kind into plain Japanese; `message` stays the English detail for MCP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MismatchKind {
    /// The file name did not match the pattern.
    FileName,
    /// A parent folder name did not match its pattern segment.
    Directory,
    /// The path has fewer folder levels than the pattern needs.
    MissingDirectory,
    /// The file or folder name is not valid Unicode.
    Encoding,
    /// A numeric field received text that is not a whole number.
    NotANumber,
    /// The pasted list has no line for this file.
    MissingLine,
    /// The list line did not match the pattern.
    Line,
    /// An extended tag name is empty.
    EmptyKey,
    #[default]
    Other,
}

/// A per-file pattern mismatch: a machine-readable kind plus the English detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mismatch {
    pub kind: MismatchKind,
    pub message: String,
}

impl Mismatch {
    pub(crate) fn new(kind: MismatchKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for Mismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Maximum permitted nesting depth for template function calls (design doc §4.3.3).
pub const MAX_TEMPLATE_DEPTH: usize = 8;
/// Maximum accepted template source length in bytes.
pub const MAX_TEMPLATE_LEN: usize = 4 * 1024;
/// Maximum rendered string length in bytes (guards against exponential `$replace` expansion).
pub const MAX_RENDERED_LEN: usize = 64 * 1024;
/// Maximum zero-padding width accepted by `$num(x, n)`.
pub const MAX_NUM_PAD_WIDTH: usize = 64;
/// Maximum compiled regex size in bytes (1 MiB, design doc §5.2 ReDoS/memory guard).
pub const MAX_REGEX_SIZE: usize = 1024 * 1024;

/// All built-in placeholder names (for documentation and error suggestions).
pub const KNOWN_PLACEHOLDERS: &[&str] = &[
    "%title%",
    "%artist%",
    "%album%",
    "%albumartist%",
    "%track%",
    "%tracktotal%",
    "%disc%",
    "%disctotal%",
    "%year%",
    "%date%",
    "%genre%",
    "%composer%",
    "%comment%",
    "%lyrics%",
    "%bpm%",
    "%key%",
    "%copyright%",
    "%publisher%",
    "%isrc%",
    "%encoder%",
    "%_filename%",
    "%_filename_ext%",
    "%_directory%",
    "%_parent_directory%",
    "%_ext%",
    "%dummy%",
];

/// All built-in template function names (for documentation and error suggestions).
pub const KNOWN_FUNCTIONS: &[&str] = &[
    "$num(x, n)",
    "$trim(x[, chars])",
    "$lower(x)",
    "$upper(x)",
    "$caps(x[, delims])",
    "$caps2(x[, delims])",
    "$replace(x, from, to, ...)",
    "$left(x, n)",
    "$right(x, n)",
    "$if(cond, then[, else])",
    "$if2(a, b)",
];

/// Input data supplied when evaluating a compiled [`Template`].
#[derive(Debug, Clone, Copy)]
pub struct TemplateContext<'a> {
    pub metadata: &'a TrackMetadata,
    pub path: Option<&'a Path>,
}

impl<'a> TemplateContext<'a> {
    #[must_use]
    pub const fn new(metadata: &'a TrackMetadata, path: Option<&'a Path>) -> Self {
        Self { metadata, path }
    }
}

/// Placeholder identifier inside a template or capture pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Placeholder {
    Title,
    Artist,
    Album,
    AlbumArtist,
    Track,
    TrackTotal,
    Disc,
    DiscTotal,
    Year,
    Date,
    Genre,
    Composer,
    Comment,
    Lyrics,
    Bpm,
    Key,
    Copyright,
    Publisher,
    Isrc,
    Encoder,
    Filename,
    FilenameExt,
    Directory,
    ParentDirectory,
    Ext,
    Dummy,
    Custom(String),
}

impl Placeholder {
    /// Parses a placeholder name (without surrounding `%` signs).
    pub fn parse_name(raw: &str) -> AppResult<Self> {
        if raw.is_empty() {
            return Err(AppError::InvalidTemplate(
                "empty placeholder `%%` is not allowed; use `'%'` for a literal percent sign"
                    .into(),
            ));
        }
        if !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':'))
        {
            return Err(AppError::InvalidTemplate(format!(
                "invalid placeholder name `%{raw}%`"
            )));
        }

        let lower = raw.to_ascii_lowercase();
        let parsed = match lower.as_str() {
            "title" => Self::Title,
            "artist" => Self::Artist,
            "album" => Self::Album,
            "albumartist" | "album_artist" => Self::AlbumArtist,
            "track" | "tracknumber" | "track_number" => Self::Track,
            "tracktotal" | "track_total" => Self::TrackTotal,
            "disc" | "discnumber" | "disc_number" => Self::Disc,
            "disctotal" | "disc_total" => Self::DiscTotal,
            "year" => Self::Year,
            "date" => Self::Date,
            "genre" => Self::Genre,
            "composer" => Self::Composer,
            "comment" => Self::Comment,
            "lyrics" => Self::Lyrics,
            "bpm" => Self::Bpm,
            "key" | "initialkey" | "initial_key" => Self::Key,
            "copyright" => Self::Copyright,
            "publisher" => Self::Publisher,
            "isrc" => Self::Isrc,
            "encoder" => Self::Encoder,
            "_filename" => Self::Filename,
            "_filename_ext" => Self::FilenameExt,
            "_directory" => Self::Directory,
            "_parent_directory" => Self::ParentDirectory,
            "_ext" => Self::Ext,
            "dummy" => Self::Dummy,
            other => {
                if other.starts_with('_') {
                    return Err(AppError::InvalidTemplate(format!(
                        "unknown system placeholder `%{raw}%`"
                    )));
                }
                let custom_raw = other.strip_prefix("custom:").unwrap_or(raw);
                let normalized = TrackMetadata::normalize_custom_key(custom_raw);
                if normalized.is_empty() || normalized.contains(':') {
                    return Err(AppError::InvalidTemplate(format!(
                        "invalid custom placeholder `%{raw}%`"
                    )));
                }
                Self::Custom(normalized)
            }
        };
        Ok(parsed)
    }

    /// Resolves this placeholder's string value against `ctx`.
    #[must_use]
    pub fn resolve(&self, ctx: &TemplateContext<'_>) -> String {
        let m = ctx.metadata;
        match self {
            Self::Title => m.title.clone().unwrap_or_default(),
            Self::Artist => m.artist.clone().unwrap_or_default(),
            Self::Album => m.album.clone().unwrap_or_default(),
            Self::AlbumArtist => m.album_artist.clone().unwrap_or_default(),
            Self::Track => m.track_number.map(|v| v.to_string()).unwrap_or_default(),
            Self::TrackTotal => m.track_total.map(|v| v.to_string()).unwrap_or_default(),
            Self::Disc => m.disc_number.map(|v| v.to_string()).unwrap_or_default(),
            Self::DiscTotal => m.disc_total.map(|v| v.to_string()).unwrap_or_default(),
            Self::Year => m.date.as_deref().map(extract_year_str).unwrap_or_default(),
            Self::Date => m.date.clone().unwrap_or_default(),
            Self::Genre => m.genre.clone().unwrap_or_default(),
            Self::Composer => m.composer.clone().unwrap_or_default(),
            Self::Comment => m.comment.clone().unwrap_or_default(),
            Self::Lyrics => m.lyrics.clone().unwrap_or_default(),
            Self::Bpm => m.bpm.map(|v| v.to_string()).unwrap_or_default(),
            Self::Key => m.initial_key.clone().unwrap_or_default(),
            Self::Copyright => m.copyright.clone().unwrap_or_default(),
            Self::Publisher => m.publisher.clone().unwrap_or_default(),
            Self::Isrc => m.isrc.clone().unwrap_or_default(),
            Self::Encoder => m.encoder.clone().unwrap_or_default(),
            Self::Filename => ctx
                .path
                .and_then(Path::file_stem)
                .and_then(OsStr::to_str)
                .unwrap_or_default()
                .to_owned(),
            Self::FilenameExt => ctx
                .path
                .and_then(Path::file_name)
                .and_then(OsStr::to_str)
                .unwrap_or_default()
                .to_owned(),
            Self::Directory => ctx
                .path
                .and_then(Path::parent)
                .and_then(Path::file_name)
                .and_then(OsStr::to_str)
                .unwrap_or_default()
                .to_owned(),
            Self::ParentDirectory => ctx
                .path
                .and_then(Path::parent)
                .and_then(Path::parent)
                .and_then(Path::file_name)
                .and_then(OsStr::to_str)
                .unwrap_or_default()
                .to_owned(),
            Self::Ext => ctx
                .path
                .and_then(Path::extension)
                .and_then(OsStr::to_str)
                .unwrap_or_default()
                .to_owned(),
            Self::Dummy => String::new(),
            Self::Custom(key) => m
                .custom
                .get(key)
                .map(|vals| vals.join("; "))
                .unwrap_or_default(),
        }
    }

    /// Returns `true` for read-only system placeholders or `%dummy%`.
    #[must_use]
    pub const fn is_discarded_on_capture(&self) -> bool {
        matches!(
            self,
            Self::Filename
                | Self::FilenameExt
                | Self::Directory
                | Self::ParentDirectory
                | Self::Ext
                | Self::Dummy
        )
    }

    /// Human-readable placeholder syntax for diagnostics.
    #[must_use]
    pub fn display_token(&self) -> String {
        match self {
            Self::Title => "%title%".into(),
            Self::Artist => "%artist%".into(),
            Self::Album => "%album%".into(),
            Self::AlbumArtist => "%albumartist%".into(),
            Self::Track => "%track%".into(),
            Self::TrackTotal => "%tracktotal%".into(),
            Self::Disc => "%disc%".into(),
            Self::DiscTotal => "%disctotal%".into(),
            Self::Year => "%year%".into(),
            Self::Date => "%date%".into(),
            Self::Genre => "%genre%".into(),
            Self::Composer => "%composer%".into(),
            Self::Comment => "%comment%".into(),
            Self::Lyrics => "%lyrics%".into(),
            Self::Bpm => "%bpm%".into(),
            Self::Key => "%key%".into(),
            Self::Copyright => "%copyright%".into(),
            Self::Publisher => "%publisher%".into(),
            Self::Isrc => "%isrc%".into(),
            Self::Encoder => "%encoder%".into(),
            Self::Filename => "%_filename%".into(),
            Self::FilenameExt => "%_filename_ext%".into(),
            Self::Directory => "%_directory%".into(),
            Self::ParentDirectory => "%_parent_directory%".into(),
            Self::Ext => "%_ext%".into(),
            Self::Dummy => "%dummy%".into(),
            Self::Custom(k) => format!("%{k}%"),
        }
    }
}

fn extract_year_str(date: &str) -> String {
    let trimmed = date.trim();
    if trimmed.len() >= 4 && trimmed.as_bytes()[..4].iter().all(u8::is_ascii_digit) {
        trimmed[..4].to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Pure built-in functions supported by [`Template`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FunctionKind {
    Num,
    Trim,
    Lower,
    Upper,
    Caps,
    Caps2,
    Replace,
    Left,
    Right,
    If,
    If2,
}

impl FunctionKind {
    fn parse_name(name: &str) -> AppResult<Self> {
        match name.to_ascii_lowercase().as_str() {
            "num" => Ok(Self::Num),
            "trim" => Ok(Self::Trim),
            "lower" => Ok(Self::Lower),
            "upper" => Ok(Self::Upper),
            "caps" => Ok(Self::Caps),
            "caps2" => Ok(Self::Caps2),
            "replace" => Ok(Self::Replace),
            "left" => Ok(Self::Left),
            "right" => Ok(Self::Right),
            "if" => Ok(Self::If),
            "if2" => Ok(Self::If2),
            _ => Err(AppError::InvalidTemplate(format!(
                "unknown template function `${name}`"
            ))),
        }
    }

    fn validate_arity(self, count: usize) -> AppResult<()> {
        let valid = match self {
            Self::Lower | Self::Upper => count == 1,
            Self::Trim | Self::Caps | Self::Caps2 => (1..=2).contains(&count),
            Self::Num | Self::Left | Self::Right | Self::If2 => count == 2,
            Self::If => (2..=3).contains(&count),
            Self::Replace => count >= 3 && count % 2 == 1,
        };
        if valid {
            Ok(())
        } else {
            Err(AppError::InvalidTemplate(format!(
                "invalid argument count ({count}) for function `${}`",
                self.as_str()
            )))
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Num => "num",
            Self::Trim => "trim",
            Self::Lower => "lower",
            Self::Upper => "upper",
            Self::Caps => "caps",
            Self::Caps2 => "caps2",
            Self::Replace => "replace",
            Self::Left => "left",
            Self::Right => "right",
            Self::If => "if",
            Self::If2 => "if2",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Expr {
    Literal(String),
    Placeholder(Placeholder),
    Call {
        kind: FunctionKind,
        args: Vec<Vec<Expr>>,
    },
}

/// A parsed and validated format template ready for repeated evaluation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    source: String,
    nodes: Vec<Expr>,
}

impl Template {
    /// Parses a template string, enforcing syntax, known functions, arity,
    /// length, and [`MAX_TEMPLATE_DEPTH`].
    pub fn parse(source: &str) -> AppResult<Self> {
        if source.len() > MAX_TEMPLATE_LEN {
            return Err(AppError::InvalidTemplate(format!(
                "template length {} exceeds maximum {} bytes",
                source.len(),
                MAX_TEMPLATE_LEN
            )));
        }
        let mut parser = Parser::new(source);
        let nodes = parser.parse_sequence(0, false)?;
        if !parser.is_eof() {
            return Err(AppError::InvalidTemplate(format!(
                "unexpected trailing token at byte {}",
                parser.pos
            )));
        }
        Ok(Self {
            source: source.to_owned(),
            nodes,
        })
    }

    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Evaluates this template against `ctx`.
    pub fn render(&self, ctx: &TemplateContext<'_>) -> AppResult<String> {
        eval_nodes(&self.nodes, ctx)
    }
}

/// Convenience helper to parse and immediately evaluate a template string.
pub fn render_template(pattern: &str, ctx: &TemplateContext<'_>) -> AppResult<String> {
    Template::parse(pattern)?.render(ctx)
}

struct Parser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn peek_byte(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_sequence(&mut self, depth: usize, in_arg: bool) -> AppResult<Vec<Expr>> {
        let mut nodes: Vec<Expr> = Vec::new();
        let mut lit_buf = String::new();
        // Track literal balanced parentheses inside a function argument so users
        // can write `$if(%album%,%title% (%album%),%title%)` naturally.
        let mut literal_paren_depth: usize = 0;

        let flush_lit = |buf: &mut String, out: &mut Vec<Expr>| {
            if !buf.is_empty() {
                out.push(Expr::Literal(std::mem::take(buf)));
            }
        };

        while let Some(b) = self.peek_byte() {
            match b {
                b',' if in_arg && literal_paren_depth == 0 => break,
                b')' if in_arg && literal_paren_depth == 0 => break,
                b'(' if in_arg => {
                    literal_paren_depth += 1;
                    lit_buf.push('(');
                    self.pos += 1;
                }
                b')' if in_arg => {
                    literal_paren_depth -= 1;
                    lit_buf.push(')');
                    self.pos += 1;
                }
                b'\'' => {
                    self.pos += 1;
                    if self.peek_byte() == Some(b'\'') {
                        // `''` outside quotes is a literal single quote.
                        lit_buf.push('\'');
                        self.pos += 1;
                    } else {
                        self.parse_quoted_literal(&mut lit_buf)?;
                    }
                }
                b'%' => {
                    flush_lit(&mut lit_buf, &mut nodes);
                    nodes.push(Expr::Placeholder(self.parse_placeholder()?));
                }
                b'$' => {
                    flush_lit(&mut lit_buf, &mut nodes);
                    nodes.push(self.parse_function_call(depth + 1)?);
                }
                _ => {
                    let ch = self.src[self.pos..]
                        .chars()
                        .next()
                        .expect("valid UTF-8 char at parser pos");
                    lit_buf.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }

        if in_arg && literal_paren_depth != 0 {
            return Err(AppError::InvalidTemplate(
                "unclosed literal `(` inside function argument".into(),
            ));
        }

        flush_lit(&mut lit_buf, &mut nodes);
        Ok(nodes)
    }

    fn parse_quoted_literal(&mut self, out: &mut String) -> AppResult<()> {
        let start = self.pos.saturating_sub(1);
        while let Some(b) = self.peek_byte() {
            if b == b'\'' {
                self.pos += 1;
                if self.peek_byte() == Some(b'\'') {
                    out.push('\'');
                    self.pos += 1;
                    continue;
                }
                return Ok(());
            }
            let ch = self.src[self.pos..]
                .chars()
                .next()
                .expect("valid UTF-8 char at parser pos");
            out.push(ch);
            self.pos += ch.len_utf8();
        }
        Err(AppError::InvalidTemplate(format!(
            "unclosed single-quoted literal starting at byte {start}"
        )))
    }

    fn parse_placeholder(&mut self) -> AppResult<Placeholder> {
        let start = self.pos;
        debug_assert_eq!(self.peek_byte(), Some(b'%'));
        self.pos += 1;
        let name_start = self.pos;
        while let Some(b) = self.peek_byte() {
            if b == b'%' {
                let raw = &self.src[name_start..self.pos];
                self.pos += 1;
                return Placeholder::parse_name(raw);
            }
            self.pos += 1;
        }
        Err(AppError::InvalidTemplate(format!(
            "unclosed placeholder starting at byte {start}"
        )))
    }

    fn parse_function_call(&mut self, next_depth: usize) -> AppResult<Expr> {
        if next_depth > MAX_TEMPLATE_DEPTH {
            return Err(AppError::InvalidTemplate(format!(
                "template function nesting exceeds maximum depth of {MAX_TEMPLATE_DEPTH}"
            )));
        }
        let start = self.pos;
        debug_assert_eq!(self.peek_byte(), Some(b'$'));
        self.pos += 1;
        let name_start = self.pos;
        while let Some(b) = self.peek_byte() {
            if b.is_ascii_alphanumeric() || b == b'_' {
                self.pos += 1;
            } else {
                break;
            }
        }
        let name = &self.src[name_start..self.pos];
        if name.is_empty() {
            return Err(AppError::InvalidTemplate(format!(
                "bare `$` at byte {start}; use `'$'` for a literal dollar sign"
            )));
        }
        if self.peek_byte() != Some(b'(') {
            return Err(AppError::InvalidTemplate(format!(
                "expected `(` after function `${name}` at byte {start}; use `'$'` for a literal dollar sign"
            )));
        }
        let kind = FunctionKind::parse_name(name)?;
        self.pos += 1; // consume '('

        let mut args: Vec<Vec<Expr>> = Vec::new();
        if self.peek_byte() == Some(b')') {
            self.pos += 1;
        } else {
            loop {
                let arg = self.parse_sequence(next_depth, true)?;
                args.push(arg);
                match self.peek_byte() {
                    Some(b',') => {
                        self.pos += 1;
                    }
                    Some(b')') => {
                        self.pos += 1;
                        break;
                    }
                    _ => {
                        return Err(AppError::InvalidTemplate(format!(
                            "unclosed function call `${name}(...` starting at byte {start}"
                        )));
                    }
                }
            }
        }

        kind.validate_arity(args.len())?;
        Ok(Expr::Call { kind, args })
    }
}

fn eval_nodes(nodes: &[Expr], ctx: &TemplateContext<'_>) -> AppResult<String> {
    let mut out = String::new();
    for node in nodes {
        let piece = match node {
            Expr::Literal(s) => s.clone(),
            Expr::Placeholder(ph) => ph.resolve(ctx),
            Expr::Call { kind, args } => eval_function(*kind, args, ctx)?,
        };
        if out.len().saturating_add(piece.len()) > MAX_RENDERED_LEN {
            return Err(AppError::InvalidTemplate(format!(
                "rendered template exceeds maximum output size of {MAX_RENDERED_LEN} bytes"
            )));
        }
        out.push_str(&piece);
    }
    Ok(out)
}

fn eval_function(
    kind: FunctionKind,
    args: &[Vec<Expr>],
    ctx: &TemplateContext<'_>,
) -> AppResult<String> {
    match kind {
        FunctionKind::If => {
            let cond = eval_nodes(&args[0], ctx)?;
            if !cond.is_empty() {
                eval_nodes(&args[1], ctx)
            } else if let Some(else_branch) = args.get(2) {
                eval_nodes(else_branch, ctx)
            } else {
                Ok(String::new())
            }
        }
        FunctionKind::If2 => {
            let first = eval_nodes(&args[0], ctx)?;
            if !first.is_empty() {
                Ok(first)
            } else {
                eval_nodes(&args[1], ctx)
            }
        }
        FunctionKind::Num => {
            let raw = eval_nodes(&args[0], ctx)?;
            let width_str = eval_nodes(&args[1], ctx)?;
            let width = parse_bounded_usize(&width_str, MAX_NUM_PAD_WIDTH, "$num width")?;
            Ok(format_num(&raw, width))
        }
        FunctionKind::Trim => {
            let text = eval_nodes(&args[0], ctx)?;
            if let Some(chars_expr) = args.get(1) {
                let chars = eval_nodes(chars_expr, ctx)?;
                let pat: Vec<char> = chars.chars().collect();
                Ok(text.trim_matches(pat.as_slice()).to_owned())
            } else {
                Ok(text.trim().to_owned())
            }
        }
        FunctionKind::Lower => Ok(eval_nodes(&args[0], ctx)?.to_lowercase()),
        FunctionKind::Upper => Ok(eval_nodes(&args[0], ctx)?.to_uppercase()),
        FunctionKind::Caps => {
            let text = eval_nodes(&args[0], ctx)?;
            let extra = match args.get(1) {
                Some(expr) => eval_nodes(expr, ctx)?,
                None => String::new(),
            };
            Ok(title_case(&text, &extra, true))
        }
        FunctionKind::Caps2 => {
            let text = eval_nodes(&args[0], ctx)?;
            let extra = match args.get(1) {
                Some(expr) => eval_nodes(expr, ctx)?,
                None => String::new(),
            };
            Ok(title_case(&text, &extra, false))
        }
        FunctionKind::Replace => {
            let mut value = eval_nodes(&args[0], ctx)?;
            let mut idx = 1;
            while idx + 1 < args.len() {
                let from = eval_nodes(&args[idx], ctx)?;
                let to = eval_nodes(&args[idx + 1], ctx)?;
                if !from.is_empty() {
                    let count = value.matches(&from).count();
                    let projected = value
                        .len()
                        .saturating_sub(count.saturating_mul(from.len()))
                        .saturating_add(count.saturating_mul(to.len()));
                    if projected > MAX_RENDERED_LEN {
                        return Err(AppError::InvalidTemplate(format!(
                            "$replace output would exceed maximum size of {MAX_RENDERED_LEN} bytes"
                        )));
                    }
                    value = value.replace(&from, &to);
                }
                idx += 2;
            }
            Ok(value)
        }
        FunctionKind::Left => {
            let text = eval_nodes(&args[0], ctx)?;
            let n_str = eval_nodes(&args[1], ctx)?;
            let n = parse_bounded_usize(&n_str, MAX_RENDERED_LEN, "$left count")?;
            Ok(text.chars().take(n).collect())
        }
        FunctionKind::Right => {
            let text = eval_nodes(&args[0], ctx)?;
            let n_str = eval_nodes(&args[1], ctx)?;
            let n = parse_bounded_usize(&n_str, MAX_RENDERED_LEN, "$right count")?;
            let chars: Vec<char> = text.chars().collect();
            let start = chars.len().saturating_sub(n);
            Ok(chars[start..].iter().collect())
        }
    }
}

fn parse_bounded_usize(raw: &str, max: usize, label: &str) -> AppResult<usize> {
    let trimmed = raw.trim();
    let parsed = trimmed.parse::<usize>().map_err(|_| {
        AppError::InvalidTemplate(format!("{label} `{trimmed}` is not a valid integer"))
    })?;
    if parsed > max {
        return Err(AppError::InvalidTemplate(format!(
            "{label} {parsed} exceeds maximum allowed value {max}"
        )));
    }
    Ok(parsed)
}

fn format_num(raw: &str, width: usize) -> String {
    let trimmed = raw.trim();
    let digits: String = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return String::new();
    }
    let stripped = digits.trim_start_matches('0');
    let canonical = if stripped.is_empty() { "0" } else { stripped };
    if width <= canonical.len() {
        canonical.to_owned()
    } else {
        format!("{:0>width$}", canonical, width = width)
    }
}

/// Title-cases `text`. When `lowercase_rest` is `true` (`$caps`), non-initial letters
/// are lowercased; when `false` (`$caps2`), existing uppercase letters are preserved.
#[must_use]
pub(crate) fn title_case(text: &str, extra_delims: &str, lowercase_rest: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut start_of_word = true;
    for ch in text.chars() {
        let is_delim = ch.is_whitespace()
            || matches!(ch, '-' | '_' | '/' | '\\' | '(' | ')' | '[' | ']' | '.')
            || extra_delims.contains(ch);
        if is_delim {
            out.push(ch);
            start_of_word = true;
        } else if start_of_word {
            for upper in ch.to_uppercase() {
                out.push(upper);
            }
            start_of_word = false;
        } else if lowercase_rest {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

// =========================================================================
// Capture patterns (`filename_to_tag` and `text_list_to_tags`)
// =========================================================================

#[derive(Debug, Clone)]
struct CompiledSegment {
    regex: Regex,
    placeholders: Vec<Placeholder>,
}

/// A compiled capture pattern supporting `%field%` extraction from filenames
/// (including parent directory segments like `%_directory%\%track% - %title%`)
/// or structured tracklist lines.
#[derive(Debug, Clone)]
pub struct CapturePattern {
    source: String,
    segments: Vec<CompiledSegment>,
}

/// Raw placeholder values captured from a single path or text line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedValues {
    pub pairs: Vec<(Placeholder, String)>,
}

impl CapturedValues {
    /// Converts captured string values into a [`TagPatch`].
    ///
    /// When `overwrite_existing` is `false`, fields already populated in `current`
    /// remain `FieldPatch::Keep`. Returns an explanatory reason string when a
    /// numeric placeholder (`%track%`, `%bpm%`, etc.) cannot be parsed.
    pub fn into_tag_patch(
        &self,
        current: &TrackMetadata,
        overwrite_existing: bool,
    ) -> Result<TagPatch, Mismatch> {
        let mut patch = TagPatch::default();
        for (ph, raw_val) in &self.pairs {
            if ph.is_discarded_on_capture() {
                continue;
            }
            let val = raw_val.trim();
            if val.is_empty() {
                continue;
            }
            match ph {
                Placeholder::Title => {
                    if overwrite_existing || current.title.is_none() {
                        patch.title = FieldPatch::Set(val.to_owned());
                    }
                }
                Placeholder::Artist => {
                    if overwrite_existing || current.artist.is_none() {
                        patch.artist = FieldPatch::Set(val.to_owned());
                    }
                }
                Placeholder::Album => {
                    if overwrite_existing || current.album.is_none() {
                        patch.album = FieldPatch::Set(val.to_owned());
                    }
                }
                Placeholder::AlbumArtist => {
                    if overwrite_existing || current.album_artist.is_none() {
                        patch.album_artist = FieldPatch::Set(val.to_owned());
                    }
                }
                Placeholder::Track => {
                    let parsed = parse_u32_capture(ph, val)?;
                    if overwrite_existing || current.track_number.is_none() {
                        patch.track_number = FieldPatch::Set(parsed);
                    }
                }
                Placeholder::TrackTotal => {
                    let parsed = parse_u32_capture(ph, val)?;
                    if overwrite_existing || current.track_total.is_none() {
                        patch.track_total = FieldPatch::Set(parsed);
                    }
                }
                Placeholder::Disc => {
                    let parsed = parse_u32_capture(ph, val)?;
                    if overwrite_existing || current.disc_number.is_none() {
                        patch.disc_number = FieldPatch::Set(parsed);
                    }
                }
                Placeholder::DiscTotal => {
                    let parsed = parse_u32_capture(ph, val)?;
                    if overwrite_existing || current.disc_total.is_none() {
                        patch.disc_total = FieldPatch::Set(parsed);
                    }
                }
                Placeholder::Year | Placeholder::Date => {
                    if overwrite_existing || current.date.is_none() {
                        patch.date = FieldPatch::Set(val.to_owned());
                    }
                }
                Placeholder::Genre => {
                    if overwrite_existing || current.genre.is_none() {
                        patch.genre = FieldPatch::Set(val.to_owned());
                    }
                }
                Placeholder::Composer => {
                    if overwrite_existing || current.composer.is_none() {
                        patch.composer = FieldPatch::Set(val.to_owned());
                    }
                }
                Placeholder::Comment => {
                    if overwrite_existing || current.comment.is_none() {
                        patch.comment = FieldPatch::Set(val.to_owned());
                    }
                }
                Placeholder::Lyrics => {
                    if overwrite_existing || current.lyrics.is_none() {
                        patch.lyrics = FieldPatch::Set(val.to_owned());
                    }
                }
                Placeholder::Bpm => {
                    let parsed = parse_u32_capture(ph, val)?;
                    if overwrite_existing || current.bpm.is_none() {
                        patch.bpm = FieldPatch::Set(parsed);
                    }
                }
                Placeholder::Key => {
                    if overwrite_existing || current.initial_key.is_none() {
                        patch.initial_key = FieldPatch::Set(val.to_owned());
                    }
                }
                Placeholder::Copyright => {
                    if overwrite_existing || current.copyright.is_none() {
                        patch.copyright = FieldPatch::Set(val.to_owned());
                    }
                }
                Placeholder::Publisher => {
                    if overwrite_existing || current.publisher.is_none() {
                        patch.publisher = FieldPatch::Set(val.to_owned());
                    }
                }
                Placeholder::Isrc => {
                    if overwrite_existing || current.isrc.is_none() {
                        patch.isrc = FieldPatch::Set(val.to_owned());
                    }
                }
                Placeholder::Encoder => {
                    if overwrite_existing || current.encoder.is_none() {
                        patch.encoder = FieldPatch::Set(val.to_owned());
                    }
                }
                Placeholder::Custom(key) => {
                    if overwrite_existing || !current.custom.contains_key(key) {
                        patch
                            .custom
                            .insert(key.clone(), FieldPatch::Set(vec![val.to_owned()]));
                    }
                }
                Placeholder::Filename
                | Placeholder::FilenameExt
                | Placeholder::Directory
                | Placeholder::ParentDirectory
                | Placeholder::Ext
                | Placeholder::Dummy => {}
            }
        }
        Ok(patch)
    }
}

fn parse_u32_capture(ph: &Placeholder, raw: &str) -> Result<u32, Mismatch> {
    raw.parse::<u32>().map_err(|_| {
        Mismatch::new(
            MismatchKind::NotANumber,
            format!(
                "captured value `{raw}` for {} is not a valid unsigned integer",
                ph.display_token()
            ),
        )
    })
}

impl CapturePattern {
    /// Compiles a capture pattern (e.g. `"%track% - %artist% - %title%"` or
    /// `"%_directory%\\%track% - %title%"`).
    pub fn parse(source: &str) -> AppResult<Self> {
        if source.trim().is_empty() {
            return Err(AppError::InvalidTemplate(
                "capture pattern must not be empty".into(),
            ));
        }
        if source.len() > MAX_TEMPLATE_LEN {
            return Err(AppError::InvalidTemplate(format!(
                "capture pattern length {} exceeds maximum {} bytes",
                source.len(),
                MAX_TEMPLATE_LEN
            )));
        }

        // Reuse the template parser so quoting and placeholder validation stay 100% consistent.
        let template = Template::parse(source)?;

        // Split AST nodes into path segments on unquoted `/` or `\`.
        let mut raw_segments: Vec<Vec<SegmentToken>> = vec![Vec::new()];
        let mut total_placeholders = 0_usize;

        for node in template.nodes {
            match node {
                Expr::Call { kind, .. } => {
                    return Err(AppError::InvalidTemplate(format!(
                        "function `${}` is not allowed in a capture pattern",
                        kind.as_str()
                    )));
                }
                Expr::Placeholder(ph) => {
                    total_placeholders += 1;
                    raw_segments
                        .last_mut()
                        .expect("at least one segment")
                        .push(SegmentToken::Placeholder(ph));
                }
                Expr::Literal(lit) => {
                    let mut current_lit = String::new();
                    for ch in lit.chars() {
                        if ch == '\\' || ch == '/' {
                            if !current_lit.is_empty() {
                                raw_segments
                                    .last_mut()
                                    .expect("at least one segment")
                                    .push(SegmentToken::Literal(std::mem::take(&mut current_lit)));
                            }
                            raw_segments.push(Vec::new());
                        } else {
                            current_lit.push(ch);
                        }
                    }
                    if !current_lit.is_empty() {
                        raw_segments
                            .last_mut()
                            .expect("at least one segment")
                            .push(SegmentToken::Literal(current_lit));
                    }
                }
            }
        }

        if total_placeholders == 0 {
            return Err(AppError::InvalidTemplate(
                "capture pattern must contain at least one placeholder such as `%title%`".into(),
            ));
        }

        let mut segments = Vec::with_capacity(raw_segments.len());
        for tokens in raw_segments {
            if tokens.is_empty() {
                return Err(AppError::InvalidTemplate(
                    "capture pattern contains an empty path segment".into(),
                ));
            }
            segments.push(compile_segment(tokens)?);
        }

        Ok(Self {
            source: source.to_owned(),
            segments,
        })
    }

    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    #[must_use]
    pub fn segment_count(&self) -> usize {
        self.segments.len()
    }

    /// Matches a single text line (requires a single-segment pattern without path separators).
    pub fn match_line(&self, line: &str) -> Result<CapturedValues, Mismatch> {
        if self.segments.len() != 1 {
            return Err(Mismatch::new(
                MismatchKind::Line,
                format!(
                    "pattern `{}` expects {} path segments and cannot match a single line",
                    self.source,
                    self.segments.len()
                ),
            ));
        }
        let mut pairs = Vec::new();
        match_segment(&self.segments[0], line, &mut pairs).map_err(|_| {
            Mismatch::new(
                MismatchKind::Line,
                format!("line `{line}` did not match pattern `{}`", self.source),
            )
        })?;
        Ok(CapturedValues { pairs })
    }

    /// Matches a file path's stem (and parent directory names when the pattern contains
    /// path separators such as `%_directory%\\%track% - %title%`).
    pub fn match_path(&self, path: &Path) -> Result<CapturedValues, Mismatch> {
        let stem = path
            .file_stem()
            .and_then(OsStr::to_str)
            .ok_or_else(|| Mismatch::new(MismatchKind::Encoding, "file name is not valid UTF-8"))?;

        // Collect components from right (file stem) to left (parent dirs).
        let mut parts = Vec::with_capacity(self.segments.len());
        parts.push(stem);
        let mut current = path.parent();
        for _ in 1..self.segments.len() {
            let Some(dir) = current else {
                return Err(Mismatch::new(
                    MismatchKind::MissingDirectory,
                    format!(
                        "path `{}` has fewer directory levels than pattern `{}` requires",
                        path.display(),
                        self.source
                    ),
                ));
            };
            let Some(dir_name) = dir.file_name().and_then(OsStr::to_str) else {
                return Err(Mismatch::new(
                    MismatchKind::MissingDirectory,
                    format!(
                        "parent directory of `{}` has no valid UTF-8 name for pattern `{}`",
                        path.display(),
                        self.source
                    ),
                ));
            };
            parts.push(dir_name);
            current = dir.parent();
        }
        parts.reverse();

        let mut pairs = Vec::new();
        let last = self.segments.len() - 1;
        for (idx, (segment, value)) in self.segments.iter().zip(parts.iter()).enumerate() {
            match_segment(segment, value, &mut pairs).map_err(|_| {
                if self.segments.len() == 1 {
                    Mismatch::new(
                        MismatchKind::FileName,
                        format!("filename `{value}` did not match pattern `{}`", self.source),
                    )
                } else {
                    let kind = if idx == last {
                        MismatchKind::FileName
                    } else {
                        MismatchKind::Directory
                    };
                    Mismatch::new(
                        kind,
                        format!(
                            "path segment #{} (`{value}`) did not match pattern `{}`",
                            idx + 1,
                            self.source
                        ),
                    )
                }
            })?;
        }
        Ok(CapturedValues { pairs })
    }
}

enum SegmentToken {
    Literal(String),
    Placeholder(Placeholder),
}

fn compile_segment(tokens: Vec<SegmentToken>) -> AppResult<CompiledSegment> {
    let mut prev_was_placeholder = false;
    let placeholder_count = tokens
        .iter()
        .filter(|t| matches!(t, SegmentToken::Placeholder(_)))
        .count();

    let mut pattern = String::from("^");
    let mut placeholders = Vec::with_capacity(placeholder_count);
    let mut seen_placeholders = 0_usize;

    for token in tokens {
        match token {
            SegmentToken::Literal(lit) => {
                pattern.push_str(&regex::escape(&lit));
                prev_was_placeholder = false;
            }
            SegmentToken::Placeholder(ph) => {
                if prev_was_placeholder {
                    return Err(AppError::InvalidTemplate(
                        "adjacent placeholders in a capture pattern require a literal separator"
                            .into(),
                    ));
                }
                seen_placeholders += 1;
                let is_last = seen_placeholders == placeholder_count;
                if is_last {
                    pattern.push_str("(.+)");
                } else {
                    pattern.push_str("(.+?)");
                }
                placeholders.push(ph);
                prev_was_placeholder = true;
            }
        }
    }
    pattern.push('$');

    let regex = RegexBuilder::new(&pattern)
        .size_limit(MAX_REGEX_SIZE)
        .dfa_size_limit(MAX_REGEX_SIZE)
        .build()
        .map_err(|e| {
            AppError::InvalidTemplate(format!("failed to compile capture pattern: {e}"))
        })?;

    Ok(CompiledSegment {
        regex,
        placeholders,
    })
}

fn match_segment(
    segment: &CompiledSegment,
    input: &str,
    out: &mut Vec<(Placeholder, String)>,
) -> Result<(), ()> {
    let captures = segment.regex.captures(input).ok_or(())?;
    for (idx, ph) in segment.placeholders.iter().enumerate() {
        let value = captures
            .get(idx + 1)
            .map(|m| m.as_str().to_owned())
            .unwrap_or_default();
        out.push((ph.clone(), value));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::BTreeMap;

    fn sample_meta() -> TrackMetadata {
        TrackMetadata {
            title: Some("  winter   storm  ".into()),
            artist: Some("Nayu".into()),
            album: Some("Winter EP".into()),
            album_artist: Some("Nayu Project".into()),
            track_number: Some(3),
            track_total: Some(12),
            disc_number: Some(1),
            disc_total: Some(2),
            date: Some("2026-11-29".into()),
            genre: Some("Electronic".into()),
            composer: Some("Nayu".into()),
            comment: Some("Master".into()),
            lyrics: Some("La la".into()),
            bpm: Some(128),
            initial_key: Some("Am".into()),
            copyright: Some("2026 Nayu".into()),
            publisher: Some("Nayu Label".into()),
            isrc: Some("JP1232600001".into()),
            encoder: Some("NomaYeah".into()),
            custom: BTreeMap::from([("MOOD".into(), vec!["Calm".into(), "Night".into()])]),
            pictures: Vec::new(),
        }
    }

    #[test]
    fn renders_all_placeholders_and_path_pseudo_fields() {
        let meta = sample_meta();
        #[cfg(windows)]
        let path = Path::new(r"D:\Audio\Masters\WinterEP\03_storm.wav");
        #[cfg(not(windows))]
        let path = Path::new("/Audio/Masters/WinterEP/03_storm.wav");
        let ctx = TemplateContext::new(&meta, Some(path));

        assert_eq!(
            render_template("$num(%track%,2) - %artist% - $caps($trim(%title%))", &ctx).unwrap(),
            "03 - Nayu - Winter   Storm"
        );
        assert_eq!(
            render_template("%year% / %date%", &ctx).unwrap(),
            "2026 / 2026-11-29"
        );
        assert_eq!(
            render_template("%_parent_directory%/%_directory%/%_filename%.%_ext%", &ctx).unwrap(),
            "Masters/WinterEP/03_storm.wav"
        );
        assert_eq!(
            render_template("%MOOD% / %custom:mood%", &ctx).unwrap(),
            "Calm; Night / Calm; Night"
        );
        assert_eq!(render_template("%dummy%", &ctx).unwrap(), "");
    }

    #[test]
    fn evaluates_all_builtin_functions_including_unicode_and_quoting() {
        let meta = sample_meta();
        let ctx = TemplateContext::new(&meta, None);

        assert_eq!(render_template("$num(3,2)", &ctx).unwrap(), "03");
        assert_eq!(render_template("$num(003,2)", &ctx).unwrap(), "03");
        assert_eq!(render_template("$num(123,2)", &ctx).unwrap(), "123");
        assert_eq!(render_template("$num(0,3)", &ctx).unwrap(), "000");
        assert_eq!(render_template("$num(,2)", &ctx).unwrap(), "");
        assert_eq!(render_template("$trim(  hello  )", &ctx).unwrap(), "hello");
        assert_eq!(
            render_template("$trim(__hello__,_)", &ctx).unwrap(),
            "hello"
        );
        assert_eq!(render_template("$lower(HeLLo)", &ctx).unwrap(), "hello");
        assert_eq!(render_template("$upper(HeLLo)", &ctx).unwrap(), "HELLO");
        assert_eq!(
            render_template("$caps(hello world-mix)", &ctx).unwrap(),
            "Hello World-Mix"
        );
        assert_eq!(render_template("$caps2(DJ mix)", &ctx).unwrap(), "DJ Mix");
        assert_eq!(
            render_template("$replace(a_b_c,_, )", &ctx).unwrap(),
            "a b c"
        );
        assert_eq!(
            render_template("$replace(foo_bar,foo,baz,_, )", &ctx).unwrap(),
            "baz bar"
        );
        assert_eq!(
            render_template("$left(あいうえお,3)", &ctx).unwrap(),
            "あいう"
        );
        assert_eq!(
            render_template("$right(あいうえお,2)", &ctx).unwrap(),
            "えお"
        );
        assert_eq!(
            render_template("$if(%album%,%artist% (%album%),%artist%)", &ctx).unwrap(),
            "Nayu (Winter EP)"
        );
        assert_eq!(
            render_template("$if(%nonexistent%,yes,no)", &ctx).unwrap(),
            "no"
        );
        assert_eq!(
            render_template("$if2(%nonexistent%,Fallback)", &ctx).unwrap(),
            "Fallback"
        );
        assert_eq!(
            render_template("$if2(%artist%,Fallback)", &ctx).unwrap(),
            "Nayu"
        );
        // Single quotes escape `%`, `$`, `,`, `(` and `''` emits `'`.
        assert_eq!(
            render_template("100'%' '$' Don''t", &ctx).unwrap(),
            "100% $ Don't"
        );
    }

    #[test]
    fn enforces_syntax_unknown_function_arity_and_max_depth() {
        assert_eq!(
            Template::parse("%unclosed").unwrap_err().code(),
            "invalid_template"
        );
        assert_eq!(
            Template::parse("%%").unwrap_err().code(),
            "invalid_template"
        );
        assert_eq!(
            Template::parse("%_unknown_sys%").unwrap_err().code(),
            "invalid_template"
        );
        assert_eq!(
            Template::parse("$bogus(a)").unwrap_err().code(),
            "invalid_template"
        );
        assert_eq!(
            Template::parse("$num(1)").unwrap_err().code(),
            "invalid_template"
        );
        assert_eq!(
            Template::parse("$num(1,2,3)").unwrap_err().code(),
            "invalid_template"
        );
        assert_eq!(
            Template::parse("$trim(a").unwrap_err().code(),
            "invalid_template"
        );
        assert_eq!(
            Template::parse("'unclosed").unwrap_err().code(),
            "invalid_template"
        );
        assert_eq!(
            Template::parse("$bare").unwrap_err().code(),
            "invalid_template"
        );

        // Depth 8 succeeds; depth 9 fails.
        let depth8 = "$trim(".repeat(8) + "ok" + &")".repeat(8);
        let depth9 = "$trim(".repeat(9) + "ok" + &")".repeat(9);
        assert_eq!(
            render_template(
                &depth8,
                &TemplateContext::new(&TrackMetadata::default(), None)
            )
            .unwrap(),
            "ok"
        );
        assert_eq!(
            Template::parse(&depth9).unwrap_err().code(),
            "invalid_template"
        );

        // Guard against huge `$num` width OOM.
        let huge = Template::parse("$num(1,999999999)").unwrap();
        assert_eq!(
            huge.render(&TemplateContext::new(&TrackMetadata::default(), None))
                .unwrap_err()
                .code(),
            "invalid_template"
        );
    }

    #[test]
    fn capture_pattern_parses_filename_and_directory_segments() {
        #[cfg(windows)]
        let (p_music, p_dir, p_album) = (
            Path::new(r"D:\Music\03 - Nayu - Winter - Remix.wav"),
            Path::new(r"D:\Audio\WinterEP\01 - Opening.flac"),
            Path::new(r"D:\Audio\Winter EP\02 - Ending.mp3"),
        );
        #[cfg(not(windows))]
        let (p_music, p_dir, p_album) = (
            Path::new("/Music/03 - Nayu - Winter - Remix.wav"),
            Path::new("/Audio/WinterEP/01 - Opening.flac"),
            Path::new("/Audio/Winter EP/02 - Ending.mp3"),
        );

        let pat = CapturePattern::parse("%track% - %artist% - %title%").unwrap();
        let captured = pat.match_path(p_music).unwrap();
        let patch = captured
            .into_tag_patch(&TrackMetadata::default(), true)
            .unwrap();
        assert_eq!(patch.track_number, FieldPatch::Set(3));
        assert_eq!(patch.artist, FieldPatch::Set("Nayu".into()));
        assert_eq!(patch.title, FieldPatch::Set("Winter - Remix".into()));

        // Parent directory matching with `\` separator (design doc §4.3.3).
        let dir_pat = CapturePattern::parse(r"%_directory%\%track% - %title%").unwrap();
        let captured_dir = dir_pat.match_path(p_dir).unwrap();
        let patch_dir = captured_dir
            .into_tag_patch(&TrackMetadata::default(), true)
            .unwrap();
        assert_eq!(patch_dir.track_number, FieldPatch::Set(1));
        assert_eq!(patch_dir.title, FieldPatch::Set("Opening".into()));

        // Extracting album from directory name!
        let album_dir_pat = CapturePattern::parse(r"%album%\%track% - %title%").unwrap();
        let patch_album = album_dir_pat
            .match_path(p_album)
            .unwrap()
            .into_tag_patch(&TrackMetadata::default(), true)
            .unwrap();
        assert_eq!(patch_album.album, FieldPatch::Set("Winter EP".into()));
        assert_eq!(patch_album.track_number, FieldPatch::Set(2));
        assert_eq!(patch_album.title, FieldPatch::Set("Ending".into()));
    }

    #[test]
    fn capture_pattern_reports_non_matching_filename_and_invalid_number() {
        #[cfg(windows)]
        let (p_no_sep, p_intro, p_ep) = (
            Path::new(r"D:\Audio\NoSeparator.wav"),
            Path::new(r"D:\Audio\Intro - Opening.wav"),
            Path::new(r"D:\Audio\EP\Opening.wav"),
        );
        #[cfg(not(windows))]
        let (p_no_sep, p_intro, p_ep) = (
            Path::new("/Audio/NoSeparator.wav"),
            Path::new("/Audio/Intro - Opening.wav"),
            Path::new("/Audio/EP/Opening.wav"),
        );

        let pat = CapturePattern::parse("%track% - %title%").unwrap();
        let err = pat.match_path(p_no_sep).unwrap_err();
        assert!(err.message.contains("did not match"));
        assert_eq!(err.kind, MismatchKind::FileName);

        let captured = pat.match_path(p_intro).unwrap();
        let num_err = captured
            .into_tag_patch(&TrackMetadata::default(), true)
            .unwrap_err();
        assert!(num_err.message.contains("%track%"));
        assert_eq!(num_err.kind, MismatchKind::NotANumber);

        let dir_pat = CapturePattern::parse(r"%album%\%track% - %title%").unwrap();
        let dir_err = dir_pat.match_path(p_ep).unwrap_err();
        assert_eq!(dir_err.kind, MismatchKind::FileName);
    }

    #[test]
    fn capture_pattern_rejects_functions_empty_and_adjacent_placeholders() {
        assert_eq!(
            CapturePattern::parse("$num(%track%,2) - %title%")
                .unwrap_err()
                .code(),
            "invalid_template"
        );
        assert_eq!(
            CapturePattern::parse("%track%%title%").unwrap_err().code(),
            "invalid_template"
        );
        assert_eq!(
            CapturePattern::parse("literal only").unwrap_err().code(),
            "invalid_template"
        );
    }

    proptest! {
        /// Design doc §7.3.5: template parser and evaluator must never panic on
        /// arbitrary UTF-8 input and must always bound nesting and output size.
        #[test]
        fn template_parse_and_render_never_panic_on_arbitrary_utf8(input in ".*") {
            let meta = sample_meta();
            let path = Path::new(r"D:\Audio\Album\01 - Song.wav");
            let ctx = TemplateContext::new(&meta, Some(path));
            if let Ok(tpl) = Template::parse(&input) {
                let _ = tpl.render(&ctx);
            }
        }

        /// Design doc §7.3.5: capture pattern parser and matcher must never panic
        /// on arbitrary UTF-8 pattern and filename inputs.
        #[test]
        fn capture_pattern_never_panics_on_arbitrary_utf8(
            pattern in ".*",
            filename in "[^\\\\/\\x00]{1,64}",
        ) {
            if let Ok(cp) = CapturePattern::parse(&pattern) {
                let fake_path = Path::new(r"D:\Root\Dir").join(format!("{filename}.wav"));
                let _ = cp.match_path(&fake_path);
                let _ = cp.match_line(&filename);
            }
        }
    }
}
