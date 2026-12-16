use textwrap::WordSeparator;
use textwrap::core::Word;

use uv_static::EnvVars;

/// Checks if line wrapping should be enabled.
///
/// Returns `false` if `UV_NO_WRAP` is set.
fn should_wrap_lines() -> bool {
    std::env::var_os(EnvVars::UV_NO_WRAP).is_none()
}

/// Gets the terminal width for wrapping.
///
/// Uses `width_override`, then the `COLUMNS` environment variable, and finally attempts to detect
/// the width from the terminal. Returns `None` if no width is available.
pub(crate) fn get_wrap_width(width_override: Option<usize>) -> Option<usize> {
    if !should_wrap_lines() {
        return None;
    }

    if let Some(width) = width_override {
        return Some(width);
    }

    if let Ok(cols) = std::env::var(EnvVars::COLUMNS) {
        if let Ok(width) = cols.parse::<usize>() {
            return Some(width);
        }
    }

    if let Some((terminal_size::Width(width), _)) = terminal_size::terminal_size() {
        return Some(width as usize);
    }

    None
}

/// Keep commands in backticks intact. A line break inside a quoted shell argument
/// changes its value when the command is copied from the terminal.
fn hint_words(mut line: &str) -> Box<dyn Iterator<Item = Word<'_>> + '_> {
    Box::new(std::iter::from_fn(move || {
        if line.is_empty() {
            return None;
        }
        let mut in_code = false;
        let end = line
            .find(|ch| {
                if ch == '`' {
                    in_code = !in_code;
                }
                ch == ' ' && !in_code
            })
            .unwrap_or(line.len());
        let rest = line[end..].trim_start_matches(' ');
        let word = Word::from(&line[..line.len() - rest.len()]);
        line = rest;
        Some(word)
    }))
}

pub(crate) fn wrap_hint(hint: &str, width: Option<usize>, indent: usize) -> String {
    wrap(hint, width, indent, WordSeparator::Custom(hint_words))
}

pub(crate) fn wrap_text(text: &str, width: Option<usize>, indent: usize) -> String {
    wrap(text, width, indent, WordSeparator::AsciiSpace)
}

/// Indent each non-empty line, including continuations wrapped at word boundaries.
///
/// Based on miette's `wrap()` implementation from:
/// <https://github.com/zkat/miette/blob/v7.2.0/src/handlers/graphical.rs#L876-L909>
fn wrap(text: &str, width: Option<usize>, indent: usize, separator: WordSeparator) -> String {
    let indent = " ".repeat(indent);
    let options = width.map(|width| {
        textwrap::Options::new(width)
            .initial_indent(&indent)
            .subsequent_indent(&indent)
            .break_words(false)
            .word_separator(separator)
            .word_splitter(textwrap::WordSplitter::NoHyphenation)
    });

    let mut wrapped = String::with_capacity(text.len());

    for (index, line) in text.split_terminator('\n').enumerate() {
        if index > 0 {
            wrapped.push('\n');
        }

        if line.is_empty() {
            continue;
        }

        if let Some(options) = &options {
            wrapped.push_str(&textwrap::fill(line, options));
        } else {
            wrapped.push_str(&indent);
            wrapped.push_str(line);
        }
    }

    wrapped
}
