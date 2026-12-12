use std::borrow::Cow;
use std::iter::repeat_n;
use std::ops::Range;

use crate::{has_non_scheme_colon, is_file_transport, is_generic_git_username};

/// Mask URL credentials in text while retaining UTF-8 byte offsets.
pub fn redact_source_urls(text: &str) -> Cow<'_, str> {
    let ranges = url_redaction_ranges(text);
    if ranges.is_empty() {
        return Cow::Borrowed(text);
    }

    let mut masked = String::with_capacity(text.len());
    let mut cursor = 0;
    for range in ranges {
        masked.push_str(&text[cursor..range.start]);
        masked.extend(repeat_n('*', range.len()));
        cursor = range.end;
    }
    masked.push_str(&text[cursor..]);
    Cow::Owned(masked)
}

/// Find sensitive components of authority-bearing URLs in source text.
///
/// The returned ranges are nonempty, sorted, non-overlapping UTF-8 byte ranges into `text`.
/// Userinfo follows [`crate::SafeUrl`]'s display policy. Queries and fragments can contain
/// application-specific credentials, so mask their contents through the end of the URL.
/// Retaining original offsets lets callers render source locations and suggested edits.
///
/// This recognizes authority-bearing URLs, including abbreviated HTTP and other special network
/// schemes, delimited by whitespace or source quotes. Within `#`
/// comments, only whitespace ends a URL, since quotes may belong to its credentials.
/// Ambiguous credentials are checked in the original path, including segments URL
/// normalization would remove. A second scan recognizes URL syntax hidden by source escapes
/// and line breaks and projects its ranges back to the original byte offsets.
fn url_redaction_ranges(text: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    collect_literal_ranges(text, &mut ranges);
    collect_normalized_ranges(text, &mut ranges);
    merge_ranges(ranges)
}

/// Recognize URL syntax such as `\u003a` and `\u0040` in source strings. Each substitution
/// records the difference between its source and decoded end offsets. The URL scanner
/// selects complete characters, so only boundaries between substitutions need mapping.
fn collect_normalized_ranges(text: &str, ranges: &mut Vec<Range<usize>>) {
    let mut decoded = String::new();
    let mut shifts = Vec::new();
    let mut cursor = 0;
    let mut scanned = 0;
    let mut context = SourceContext::Unquoted;
    for (start, raw) in text.match_indices(['\\', '\r', '\n', '\t']) {
        if start < scanned {
            continue;
        }
        context = source_context(text, scanned..start, context);
        scanned = start;
        let (length, character) = match raw {
            // The URL parser strips ASCII tabs and newlines from its input.
            "\r" | "\n" if context.quote().is_some_and(|quote| quote.width == 3) => (1, None),
            "\t" if context.quote().is_some() => (1, None),
            "\\" if context.quote().is_some_and(SourceQuote::uses_escapes)
                || matches!(context, SourceContext::Comment) =>
            {
                if text[start..].starts_with(r"\\") {
                    scanned += 2;
                    continue;
                }
                let Some((length, character)) = url_escape(&text[start + 1..], context) else {
                    continue;
                };
                (length + 1, character)
            }
            _ => continue,
        };
        decoded.push_str(&text[cursor..start]);
        if let Some(character) = character {
            decoded.push(character);
        }
        cursor = start + length;
        scanned = cursor;
        shifts.push((decoded.len(), cursor - decoded.len()));
    }
    if shifts.is_empty() {
        return;
    }
    decoded.push_str(&text[cursor..]);

    let original = |offset| {
        let end = shifts.partition_point(|(boundary, _)| *boundary <= offset);
        offset + shifts[..end].last().map_or(0, |(_, shift)| *shift)
    };
    let mut decoded_ranges = Vec::new();
    collect_literal_ranges(&decoded, &mut decoded_ranges);
    for range in merge_ranges(decoded_ranges) {
        let mut start = original(range.start);
        let end = original(range.end);
        // A password may span a multiline string continuation. Preserve physical line breaks.
        for part in text[start..end].split(['\n', '\r']) {
            if !part.is_empty() {
                ranges.push(start..start + part.len());
            }
            start += part.len() + 1;
        }
    }
}

/// Decode one source escape after the backslash for URL recognition. Literal source quotes
/// must keep their role as token boundaries, so leave escape spellings for quotes intact.
fn url_escape(text: &str, context: SourceContext) -> Option<(usize, Option<char>)> {
    let digits = match text.as_bytes().first()? {
        b'x' => 2,
        b'u' => 4,
        b'U' => 8,
        b'n' | b't' | b'r' => return Some((1, None)),
        // A physical newline ends a comment even when preceded by a backslash.
        b' ' | b'\t' | b'\r' | b'\n' if context.quote().is_some() => {
            let length = text.len() - text.trim_start_matches([' ', '\t', '\r', '\n']).len();
            return text[..length].contains('\n').then_some((length, None));
        }
        _ => return None,
    };
    let hex = text.get(1..=digits)?;
    if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let character = char::from_u32(u32::from_str_radix(hex, 16).ok()?)?;
    match character {
        '\'' | '"' | '`' | '\\' => None,
        // The URL parser strips ASCII tab and newline characters.
        '\n' | '\r' | '\t' => Some((digits + 1, None)),
        _ => Some((digits + 1, Some(character))),
    }
}

fn collect_literal_ranges(text: &str, ranges: &mut Vec<Range<usize>>) {
    let mut cursor = 0;
    let mut search = 0;
    let mut context = SourceContext::Unquoted;
    while let Some(colon) = text[search..].find(':').map(|index| search + index) {
        search = colon + 1;
        let Some(start) = scheme_start(text, colon) else {
            continue;
        };
        if !text[colon..].starts_with("://") && !is_special_network_scheme(&text[start..colon]) {
            continue;
        }
        context = source_context(text, cursor..start, context);
        let quote = context.quote();
        let end = url_end(text, colon + 1, context);
        redact_url_token(&text[start..end], start, quote, ranges);
        cursor = end;
        search = end;
    }
}

fn merge_ranges(mut ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    // A URL can contain another URL in its path or query. Merge overlapping discoveries so each
    // original byte is masked at most once.
    ranges.sort_unstable_by_key(|range| (range.start, range.end));
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        if let Some(previous) = merged.last_mut()
            && range.start <= previous.end
        {
            previous.end = previous.end.max(range.end);
        } else {
            merged.push(range);
        }
    }
    merged
}

fn scheme_start(text: &str, colon: usize) -> Option<usize> {
    let start = text[..colon]
        .char_indices()
        .rev()
        .take_while(|(_, character)| {
            character.is_ascii_alphanumeric() || matches!(*character, '+' | '-' | '.')
        })
        .last()
        .map_or(colon, |(index, _)| index);
    text.as_bytes()
        .get(start)
        .is_some_and(u8::is_ascii_alphabetic)
        .then_some(start)
}

/// The enclosing source quote, which can precede a named requirement or other URL prefix.
#[derive(Clone, Copy)]
struct SourceQuote {
    byte: u8,
    width: usize,
}

impl SourceQuote {
    fn at(text: &str) -> Option<Self> {
        let byte = *text.as_bytes().first()?;
        if !matches!(byte, b'\'' | b'"' | b'`') {
            return None;
        }
        let width = if text.as_bytes().starts_with(&[byte; 3]) {
            3
        } else {
            1
        };
        Some(Self { byte, width })
    }

    fn matches(self, text: &str) -> bool {
        text.as_bytes()
            .get(..self.width)
            .is_some_and(|bytes| bytes.iter().all(|byte| *byte == self.byte))
    }

    fn uses_escapes(self) -> bool {
        self.byte == b'"'
    }
}

#[derive(Clone, Copy)]
enum SourceContext {
    Unquoted,
    Quoted(SourceQuote),
    Comment,
}

impl SourceContext {
    fn quote(self) -> Option<SourceQuote> {
        match self {
            Self::Quoted(quote) => Some(quote),
            Self::Unquoted | Self::Comment => None,
        }
    }
}

fn source_context(text: &str, range: Range<usize>, mut context: SourceContext) -> SourceContext {
    let mut cursor = range.start;
    while cursor < range.end {
        let remaining = &text[cursor..range.end];
        let Some(character) = remaining.chars().next() else {
            break;
        };
        if let SourceContext::Comment = context {
            if matches!(character, '\r' | '\n') {
                context = SourceContext::Unquoted;
            }
        } else if let SourceContext::Quoted(current) = context {
            if current.uses_escapes() && character == '\\' {
                cursor += 1;
                if let Some(next) = text[cursor..range.end].chars().next() {
                    if current.width == 1 && matches!(next, '\r' | '\n') {
                        context = SourceContext::Unquoted;
                    }
                    cursor += next.len_utf8();
                }
                continue;
            }
            if current.matches(remaining) {
                // A multiline TOML terminator can follow one or two literal quote characters.
                cursor += if current.width == 3 {
                    remaining
                        .bytes()
                        .take(5)
                        .take_while(|byte| *byte == current.byte)
                        .count()
                } else {
                    current.width
                };
                context = SourceContext::Unquoted;
                continue;
            }
            if current.width == 1 && matches!(character, '\r' | '\n') {
                context = SourceContext::Unquoted;
            }
        } else if character == '#' {
            // TOML and requirements comments cannot open an enclosing source string.
            context = SourceContext::Comment;
        } else if let Some(current) = SourceQuote::at(remaining)
            && (current.uses_escapes()
                || current.width == 3
                || text[..cursor]
                    .chars()
                    .next_back()
                    .is_none_or(|previous| !previous.is_alphanumeric() && previous != '_'))
        {
            context = SourceContext::Quoted(current);
            cursor += current.width;
            continue;
        }
        cursor += character.len_utf8();
    }
    context
}

fn url_end(text: &str, authority_start: usize, context: SourceContext) -> usize {
    let quote = context.quote();
    let mut escaped = false;
    for (index, character) in text[authority_start..].char_indices() {
        if matches!(character, '\r' | '\n')
            || (character.is_whitespace() && quote.is_none())
            || (matches!(context, SourceContext::Unquoted) && matches!(character, '<' | '>' | '`'))
        {
            return authority_start + index;
        }
        if matches!(context, SourceContext::Comment) {
            continue;
        }
        if escaped {
            escaped = false;
            continue;
        }
        if character == '\\' && quote.is_some_and(SourceQuote::uses_escapes) {
            escaped = true;
            continue;
        }
        // An apostrophe is a legal URL sub-delimiter, including in bare requirements. Only a
        // matching source quote ends a quoted URL.
        if quote.map_or_else(
            || character == '"',
            |quote| quote.matches(&text[authority_start + index..]),
        ) {
            return authority_start + index;
        }
    }
    text.len()
}

fn is_special_network_scheme(scheme: &str) -> bool {
    ["http", "https", "ws", "wss", "ftp"]
        .iter()
        .any(|special| scheme.eq_ignore_ascii_case(special))
}

/// Inspect all nested URLs in one lexical token without reparsing their overlapping suffixes.
fn redact_url_token(
    text: &str,
    offset: usize,
    quote: Option<SourceQuote>,
    ranges: &mut Vec<Range<usize>>,
) {
    let mut last_at = text.rfind('@');
    // The token begins at a recognized scheme. Its first query or fragment
    // delimiter starts an opaque suffix, including any nested URLs.
    let text = if let Some(delimiter) = text.find(['?', '#']) {
        let start = delimiter + 1;
        if start < text.len() {
            ranges.push(offset + start..offset + text.len());
        }
        &text[..delimiter]
    } else {
        text
    };

    for (colon, _) in text.match_indices(':') {
        let Some(start) = scheme_start(text, colon) else {
            continue;
        };
        let scheme = &text[start..colon];
        let file_transport = is_file_transport(scheme);
        let special = is_special_network_scheme(scheme);
        // In a basic string the backslash can belong to an escaped password.
        let backslash_separator =
            file_transport || (special && !quote.is_some_and(SourceQuote::uses_escapes));
        let mut authority_start = if text[colon..].starts_with("://") {
            colon + 3
        } else if special && start == 0 {
            // A special scheme can introduce an authority without two slashes.
            // Nested URLs have explicit separators between authorities.
            colon + 1
        } else {
            continue;
        };
        if special {
            authority_start += text[authority_start..]
                .bytes()
                .take_while(|byte| *byte == b'/' || (backslash_separator && *byte == b'\\'))
                .count();
        }
        let authority_end = text[authority_start..]
            .find(|character| character == '/' || (backslash_separator && character == '\\'))
            .map_or(text.len(), |index| authority_start + index);
        let authority = &text[authority_start..authority_end];
        let mut has_password = false;
        if let Some(at) = authority.rfind('@') {
            let userinfo = &authority[..at];
            let (username, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
            // URL parsing removes an empty password delimiter, so its username follows the
            // passwordless policy even though the original source spelling retains the colon.
            has_password = !password.is_empty();
            if has_password {
                let start = authority_start + username.len() + 1;
                let end = authority_start + at;
                ranges.push(offset + start..offset + end);
            } else if !username.is_empty() && !is_generic_git_username(scheme, username) {
                ranges.push(offset + authority_start..offset + authority_start + username.len());
            }
        }

        if !has_password
            && let Some(at) = last_at
            && colon < at
        {
            // A separator before the closing @ can split a password. With a forward
            // slash, valid ports and IPv6 hosts also precede ordinary paths such as
            // Git revisions. A file URL can begin with a Windows drive letter.
            let drive = file_transport
                && matches!(authority.as_bytes(), [letter, b':'] if letter.is_ascii_alphabetic());
            let split_password = !drive
                && at > authority_end
                && authority.contains(':')
                && (at > text.len()
                    || text.as_bytes().get(authority_end) == Some(&b'\\')
                    || authority.ends_with(':')
                    || crate::SafeUrl::parse_relaxed(&text[start..authority_end]).is_err());

            // Each nested path is a suffix of the first, so check it only once.
            // A file path can contain both ':' and '@' as ordinary characters.
            let path_password = !file_transport
                && text
                    .get(authority_end..at.min(text.len()))
                    .is_some_and(has_non_scheme_colon);
            if !file_transport {
                last_at = None;
            }
            if split_password || path_password {
                ranges.push(offset + colon + 1..offset + at);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::SafeUrl;

    use super::url_redaction_ranges;

    fn components(text: &str) -> Vec<&str> {
        url_redaction_ranges(text)
            .into_iter()
            .map(|range| &text[range])
            .collect()
    }

    #[test]
    fn source_url_userinfo() {
        assert_eq!(
            components(
                r#"index = "https://user:secret@example.com/simple"; dependency = 'demo @ https://token@example.com/demo.whl'"#,
            ),
            ["secret", "token"],
        );
        assert_eq!(
            components(
                "ssh://git@example.com/repo git+ssh://git@example.com/repo git+https://git@example.com/repo https://git@example.com/repo ssh://git:secret@example.com/repo"
            ),
            ["git", "secret"],
        );
    }

    #[test]
    fn source_url_empty_password_uses_username_policy() {
        let token = "https://token:@example.invalid/";
        assert_eq!(components(token), ["token"]);
        assert_eq!(
            SafeUrl::parse(token)
                .expect("a URL with an empty password is valid")
                .to_string(),
            "https://****@example.invalid/",
        );
        assert!(components("https://:@example.invalid/").is_empty());
        assert!(components("https://@example.invalid/").is_empty());
        assert_eq!(
            components("https://token@part:@example.invalid/"),
            ["token@part"],
        );
        assert_eq!(components("https://:secret@example.invalid/"), ["secret"]);
        assert_eq!(
            components("https://user:secret@example.invalid/"),
            ["secret"],
        );

        let git = "ssh://git:@example.invalid/repo";
        assert!(components(git).is_empty());
        assert_eq!(
            SafeUrl::parse(git)
                .expect("a Git URL with an empty password is valid")
                .to_string(),
            "ssh://git@example.invalid/repo",
        );
        assert!(components("git+ssh://git:@example.invalid/repo").is_empty());
        assert!(components("git+https://git:@example.invalid/repo").is_empty());
        assert_eq!(components("https://git:@example.invalid/repo"), ["git"]);
        assert_eq!(
            components("ssh://git:secret@example.invalid/repo"),
            ["secret"],
        );
        assert_eq!(components("ssh://git::@example.invalid/repo"), [":"]);
    }

    #[test]
    fn source_url_special_scheme_authorities() {
        assert_eq!(
            components(
                r"http:///user:first@example.invalid HTTPS:////second@example.invalid ws:///user:third@example.invalid wss://\\user:fourth@example.invalid ftp:////user:fifth@example.invalid",
            ),
            ["first", "second", "third", "fourth", "fifth"],
        );
        assert_eq!(
            components(r#"url = "https:///user:secret@example.invalid/simple""#),
            ["secret"],
        );
    }

    #[test]
    fn source_url_named_requirements_keep_enclosing_quotes() {
        assert_eq!(
            components(
                r#"dependencies = ["demo @ https://user:pa'ss@example.invalid/demo.whl ; python_version >= '3.12'"]"#,
            ),
            ["pa'ss"],
        );
        assert_eq!(
            components(r#"dependencies = ['demo @ https://user:pa"ss@example.invalid/demo.whl']"#,),
            ["pa\"ss"],
        );
        assert_eq!(
            components(r#"dependencies = ["demo @ https://user:pa\"ss@example.invalid/demo.whl"]"#,),
            [r#"pa\"ss"#],
        );
        assert_eq!(
            components(
                r#"dependencies = ["""demo @ https://user:pa"ss@example.invalid/demo.whl"""]"#,
            ),
            ["pa\"ss"],
        );
        assert_eq!(
            components(
                r"dependencies = ['''demo @ https://user:pa'ss@example.invalid/demo.whl''']",
            ),
            ["pa'ss"],
        );
        assert_eq!(
            components("demo @ https://user:pa'ss@example.invalid/demo.whl?sig=si'gned"),
            ["pa'ss", "sig=si'gned"],
        );
        assert_eq!(
            components("# don't echo https://user:pa'ss@example.invalid/demo.whl"),
            ["pa'ss"],
        );
        assert!(
            components(r#"url = "https://example.invalid/safe", note = "user:secret@host""#)
                .is_empty(),
        );
    }

    #[test]
    fn source_url_comments_do_not_open_quotes() {
        assert_eq!(
            components(
                "# \"\"\"\nindex = [{ url = 'https://user:pa\"\"\"ss@example.invalid/?sig=si\"\"\"gned', explicit = \"yes\" }]\n",
            ),
            ["pa\"\"\"ss", "sig=si\"\"\"gned"],
        );
        assert_eq!(
            components(
                "# \"\"\" https://example.invalid/ \"\"\"\nurl = 'https://user:pa\"\"\"ss@example.invalid/?sig=si\"\"\"gned'\n",
            ),
            ["pa\"\"\"ss", "sig=si\"\"\"gned"],
        );
        assert_eq!(
            components("no-build = ! # 'https://user:pa\"ss@example.invalid/?sig=si\"gned'\n",),
            ["pa\"ss", "sig=si\"gned'"],
        );
    }

    #[test]
    fn source_url_quoted_markup_delimiters() {
        assert_eq!(
            components(r#"url = "https://user:pa<ss>`word@example.invalid/simple?sig=si<gn>`ed""#,),
            ["pa<ss>`word", "sig=si<gn>`ed"],
        );
        assert_eq!(
            components("<https://user:secret@example.invalid/?sig=signed>"),
            ["secret", "sig=signed"],
        );
    }

    #[test]
    fn source_url_invalid_authority_before_slash() {
        assert_eq!(
            components("https://user:secret/more@host/repo"),
            ["//user:secret/more"],
        );
        assert_eq!(components("https://user:/secret@host"), ["//user:/secret"]);
        assert_eq!(
            components("file://user:secret/more@host/pkg"),
            ["//user:secret/more"],
        );
        assert_eq!(
            components("file://user:secret#more@host/pkg"),
            ["//user:secret#more@host/pkg"],
        );
        assert!(components("https://[::1]/repo@revision").is_empty());
        assert!(components("git+ssh://git@host:8123/repo@revision").is_empty());
    }

    #[test]
    fn source_url_backslash_authority_boundary() {
        assert_eq!(
            components(r"https://user:secret\more@host"),
            [r"//user:secret\more"],
        );
        assert_eq!(
            components(r"url = 'https://user:secret\more@host'"),
            [r"//user:secret\more"],
        );
        // A port and a numeric password cannot be distinguished in this raw spelling.
        assert_eq!(
            components(r"https://example.invalid:443\repo@revision"),
            [r"//example.invalid:443\repo"],
        );
        assert!(components(r"https://example.invalid\repo@revision").is_empty());
        assert!(components(r"url = 'https://example.invalid\repo@revision'").is_empty());
        assert!(components(r"file://C:\Users\ferris\project@home").is_empty());
        assert!(components(r"git+file://C:\Users\ferris\repo.git@v1.0").is_empty());
    }

    #[test]
    fn source_url_opaque_query_and_fragment() {
        assert_eq!(
            components("https://example.com/dist.whl?private=secret&sig=value#fragment"),
            ["private=secret&sig=value#fragment"],
        );
        assert_eq!(components("https://example.com/?secret"), ["secret"]);
        assert_eq!(
            components("ssh://git@example.org/repo#private"),
            ["private"],
        );
        assert_eq!(
            components(r#"url = "https\u003a//example.org/\u003fprivate=value""#),
            ["private=value"],
        );
        assert_eq!(components("https://user:pa#ss@host"), ["//user:pa#ss@host"],);
        assert!(components("https://example.com/?").is_empty());
    }

    #[test]
    fn source_url_ambiguous_credentials_use_display_policy() {
        assert_eq!(
            components("https://user/name:password@domain/a/b/c"),
            ["//user/name:password"],
        );
        assert!(components("file://C:/Users/ferris/project@home/workspace").is_empty());
        assert!(components("git+file://C:/Users/ferris/repo.git@v1.0").is_empty());
        assert!(
            components("git+https://proxy.com/https://github.com/user/repo.git@branch").is_empty(),
        );
    }

    #[test]
    fn source_url_ambiguity_uses_original_path() {
        let text = "https://example.invalid/name:password@host/../safe";
        assert_eq!(components(text), ["//example.invalid/name:password"]);
        assert_eq!(
            SafeUrl::parse(text)
                .expect("the URL normalizes away the credential-like path segment")
                .to_string(),
            "https://example.invalid/safe",
        );
        assert!(components("git+file://C:/name:password@host/../safe").is_empty());
    }

    #[test]
    fn source_url_requirements_physical_lines() {
        assert_eq!(
            components(
                "invalid = !\r--index-url https://user:first@example.com/simple\r\n-r https://second@example.com/requirements.txt\n"
            ),
            ["first", "second"],
        );
    }

    #[test]
    fn source_url_ranges_use_original_utf8() {
        let text = r#"url = "https://user:pāss\u0077ord🦀@example.com/?sig=秘密""#;
        let ranges = url_redaction_ranges(text);
        assert!(ranges.iter().all(|range| text.get(range.clone()).is_some()));
        assert_eq!(components(text), [r"pāss\u0077ord🦀", "sig=秘密"]);
        assert_eq!(
            components(r#"url = "https://user:pass'word@example.com/""#),
            ["pass'word"],
        );
    }

    #[test]
    fn source_url_nested_ranges_are_disjoint() {
        let text = "https://example.com/?sig=https://user:secret@example.com/a&safe=value";
        assert_eq!(
            components(text),
            ["sig=https://user:secret@example.com/a&safe=value"]
        );
        assert!(components("not a URL: user:secret@example.com").is_empty());
        assert!(components(r"https\u003a//user:secret@example.com").is_empty());
    }

    #[test]
    fn source_url_long_nested_tokens() {
        let query = format!(
            "{}https://user:secret@inner.invalid/pkg?sig=signed",
            "next=https://outer.invalid/?".repeat(4096),
        );
        let text = format!("https://outer.invalid/?{query}");
        assert_eq!(components(&text), [query]);

        let text = format!("{}repo.git@branch", "https://proxy.invalid/".repeat(4096));
        assert!(components(&text).is_empty());
    }
    #[test]
    fn source_url_spaces_within_quoted_credentials() {
        assert_eq!(
            components(r#"no-build = "https://user:pa ss@example.invalid/""#),
            ["pa ss"]
        );
        assert_eq!(
            components("'https://user:pa ss@example.invalid/?sig=two words'"),
            ["pa ss", "sig=two words"]
        );
    }

    #[test]
    fn credentials_in_messages_and_comments() {
        for input in [
            r#"unexpected value `https://user:pa"ss@example.invalid/`"#,
            r#"no-build = """false"""" # "https://user:pa"ss@example.invalid/""#,
            r#"no-build = """false""""" # "https://user:pa"ss@example.invalid/""#,
        ] {
            assert_eq!(components(input), [r#"pa"ss"#]);
        }
    }

    #[test]
    fn comment_backslash_does_not_continue_the_line() {
        let text = concat!(
            "# https\\u003a//user:pass@example.invalid/ \\\n",
            r#"no-build = "https\u003a//user:pa ss@example.invalid/""#
        );
        assert_eq!(components(text), ["pass", "pa ss"]);
    }

    #[test]
    fn escaped_source_urls_keep_original_ranges() {
        assert_eq!(
            components(r#"url = "https\u003a//user:sentinel-secret@example.com/simple""#),
            ["sentinel-secret"],
        );
        assert_eq!(
            components(
                r#"name = "démo @ https\x3a\u002f/user:p\u00e4ss\U00000040example.com?\u0073ig\u003dabc""#
            ),
            [r"p\u00e4ss", r"\u0073ig\u003dabc"],
        );
        assert_eq!(
            components(r#"url = "https\u003a\t//user:pa\u0022ss@example.com""#),
            [r"pa\u0022ss"],
        );
        assert!(components(r#"path = "lib\u002fexample.com""#).is_empty());
    }

    #[test]
    fn url_credentials_across_line_continuations() {
        let input = "url = \"\"\"https:\\\n  //user:sec\\ \r\n  ret@example.com\"\"\"";
        assert_eq!(components(input), ["sec\\ ", "  ret"]);
        let query =
            "url = \"\"\"ssh://git@example.org/repo\\u003faccess=first\\\n second#opaque\"\"\"";
        assert_eq!(components(query), ["access=first\\", " second#opaque"]);
    }

    #[test]
    fn abbreviated_network_urls() {
        for text in [
            "https:user:password@example.com/path",
            r#"url = "HTTP:/user:password@example.com/path""#,
            r#"url = "https\u003auser:password@example.com/path""#,
        ] {
            assert_eq!(components(text), ["password"]);
        }
        assert_eq!(
            components("ftp:user@example.com?sig=value"),
            ["user", "sig=value"]
        );
        assert!(components("text:user:password@host").is_empty());
    }

    #[test]
    fn literal_tabs_in_quoted_urls() {
        for quotes in ["\"", "'"] {
            let query = format!("url = {quotes}https://example.invalid/?s\tig=token{quotes}");
            assert_eq!(components(&query), ["s\tig=token"]);
            let user = format!("url = {quotes}https://token:\t@example.invalid/{quotes}");
            assert!(components(&user).contains(&"token"));
        }
    }

    #[test]
    fn url_credentials_across_multiline_string_lines() {
        for quotes in ["\"\"\"", "'''"] {
            let input = format!("url = {quotes}https://user:séc\r\nret@example.com{quotes}");
            assert_eq!(components(&input), ["séc", "ret"]);
        }
        assert!(components("url = \"https://host\"\nother = \"@user\"").is_empty());
    }
}
