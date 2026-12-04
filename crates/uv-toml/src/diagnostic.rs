use std::borrow::Cow;
use std::error::Error;
use std::fmt;
use std::ops::Range;

use uv_errors::{Diagnostic, SourceFile, SourceSnippet};
use uv_redacted::redact_source_urls;

/// A transparently displayed parser error and the input to which its spans refer.
#[derive(Debug)]
pub struct ParseError<E> {
    error: E,
    document: SourceFile,
}

impl<E> ParseError<E> {
    /// Retain the exact decoded document passed to the parser.
    pub fn new(error: E, document: SourceFile) -> Self {
        Self { error, document }
    }

    /// The original parser error.
    pub fn original(&self) -> &E {
        &self.error
    }

    /// The exact input passed to the parser.
    pub fn document(&self) -> &SourceFile {
        &self.document
    }
}

impl<E: fmt::Display> fmt::Display for ParseError<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(formatter)
    }
}

impl<E: Error + 'static> Error for ParseError<E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.error.source()
    }
}

/// Describe a TOML parser message using its typed span and retained input.
///
/// An unavailable or invalid span leaves the original parser display in use, including any
/// deserialization key path. Only the first physical line touched by the span is displayed.
pub fn diagnostic_for_span<'a>(
    message: &'a str,
    span: Option<Range<usize>>,
    document: &SourceFile,
) -> Option<Diagnostic<'a>> {
    let snippet = SourceSnippet::new(document.clone(), span?)?;
    Some(Diagnostic::new(redact_message(message, document.text())).with_snippet(snippet))
}

/// Mask a parser message that can repeat decoded strings from the TOML input.
fn redact_message<'a>(message: &'a str, input: &str) -> Cow<'a, str> {
    // Serde and custom deserializers can interpolate a value verbatim. Its
    // delimiters can occur in the value itself, and the error span can point to
    // an enclosing table. Recover the exact strings from the parser input.
    if !message.contains(':') {
        return redact_source_urls(message);
    }
    let Cow::Owned(masked) = redact_source_urls(input) else {
        return redact_source_urls(message);
    };
    let source = toml_parser::Source::new(input);
    let masked = toml_parser::Source::new(&masked);
    let mut replacements = Vec::new();
    for token in source
        .lex()
        .filter(|token| token.kind().encoding().is_some())
    {
        // Masking preserves byte offsets, so the token identifies both spellings.
        let (Some(raw), Some(safe)) = (source.get(token), masked.get(token)) else {
            continue;
        };
        if raw.as_str() == safe.as_str() {
            continue;
        }
        let mut original: Cow<'_, str> = Cow::Borrowed("");
        let _ = raw.decode_scalar(&mut original, &mut ());
        if !original.is_empty() && message.contains(original.as_ref()) {
            let mut replacement = String::new();
            let _ = safe.decode_scalar(&mut replacement, &mut ());
            replacements.push((original, replacement));
        }
    }
    if replacements.is_empty() {
        return redact_source_urls(message);
    }
    replacements.sort_unstable_by_key(|(value, _)| std::cmp::Reverse(value.len()));
    let mut safe = message.to_owned();
    for (value, masked) in replacements {
        safe = safe.replace(value.as_ref(), &masked);
    }
    Cow::Owned(redact_source_urls(&safe).into_owned())
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use insta::assert_snapshot;
    use serde::Deserialize;
    use uv_errors::SourceFile;

    use super::{ParseError, diagnostic_for_span};

    #[test]
    fn retains_the_original_parser_error() {
        #[derive(Deserialize)]
        struct Settings {
            #[serde(rename = "count")]
            _count: usize,
        }

        let input = "count = 'invalid'";
        let original = toml::from_str::<Settings>(input)
            .err()
            .expect("invalid integer in test input");
        let error = ParseError::new(original, SourceFile::new("uv.toml", input));
        assert!(error.source().is_none());
        assert!(
            diagnostic_for_span(
                error.original().message(),
                error.original().span(),
                error.document(),
            )
            .is_some()
        );
        assert_snapshot!(error, @r#"
        TOML parse error at line 1, column 9
          |
        1 | count = 'invalid'
          |         ^^^^^^^^^
        invalid type: string "invalid", expected usize
        "#);
    }

    #[test]
    fn spanless_deserialization_retains_the_key_path() {
        #[derive(Deserialize)]
        struct Settings {
            #[serde(rename = "outer")]
            _outer: Nested,
        }

        #[derive(Deserialize)]
        struct Nested {
            #[serde(rename = "count")]
            _count: usize,
        }

        let input = "[outer]\ncount = 'invalid'";
        let value = toml::from_str::<toml::Value>(input).expect("valid TOML in test input");
        let original = value
            .try_into::<Settings>()
            .err()
            .expect("invalid integer in test input");
        assert!(original.span().is_none());
        let error = ParseError::new(original, SourceFile::new("uv.toml", input));
        assert!(
            diagnostic_for_span(
                error.original().message(),
                error.original().span(),
                error.document(),
            )
            .is_none()
        );
        assert_snapshot!(error, @r#"
        invalid type: string "invalid", expected usize
        in `outer.count`
        "#);
    }
}
