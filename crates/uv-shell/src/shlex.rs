use crate::{Shell, Simplified};
use std::borrow::Cow;
use std::path::Path;

/// Quote a path, if necessary, for safe use in a POSIX-compatible shell command.
pub fn shlex_posix(executable: impl AsRef<Path>) -> String {
    // Convert to a display path.
    let executable = executable.as_ref().portable_display().to_string();

    // Match Python's `shlex.quote` and leave only shell-safe ASCII characters unquoted.
    if !executable.is_empty()
        && executable
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"@%+=:,./-_".contains(&byte))
    {
        executable
    } else {
        format!("'{}'", escape_posix_for_single_quotes(&executable))
    }
}

/// Escape a string for being used in single quotes in a POSIX-compatible shell command.
///
/// We want our scripts to support any POSIX shell. There are two kinds of quotes in POSIX:
/// Single and double quotes. In bash, single quotes must not contain another single
/// quote, you can't even escape it (<https://linux.die.net/man/1/bash> under "QUOTING").
/// Double quotes have escaping rules that differ from shell to shell, which we can't handle.
/// Bash has `$'\''`, but that's not universal enough.
///
/// As a solution, use implicit string concatenations, by putting the single quote into double
/// quotes.
pub fn escape_posix_for_single_quotes(string: &str) -> Cow<'_, str> {
    if string.contains('\'') {
        Cow::Owned(string.replace('\'', r#"'"'"'"#))
    } else {
        Cow::Borrowed(string)
    }
}

/// Nushell does not concatenate adjacent quoted strings. Only strings prefixed
/// with a dollar sign interpolate expressions.
pub fn quote_nushell(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Quote a path, if necessary, for safe use in `PowerShell` and `cmd`.
pub fn shlex_windows(executable: impl AsRef<Path>, shell: Shell) -> String {
    let executable = executable.as_ref().user_display().to_string();

    // PowerShell also recognizes typographic apostrophes as string delimiters.
    let quotes = ['\'', '‘', '’', '‚', '‛'];
    if shell == Shell::Powershell && (executable.contains(' ') || executable.contains(quotes)) {
        let mut command = String::from("& '");
        for character in executable.chars() {
            if quotes.contains(&character) {
                command.push(character);
            }
            command.push(character);
        }
        command.push('\'');
        command
    } else if executable.contains(' ') {
        format!("\"{executable}\"")
    } else {
        executable
    }
}

#[cfg(test)]
mod tests {
    use super::{shlex_posix, shlex_windows};
    use crate::Shell;

    #[test]
    fn powershell_apostrophe() {
        assert_eq!(shlex_windows("O'Brien", Shell::Powershell), "& 'O''Brien'");
    }

    #[test]
    fn posix_safe_path() {
        assert_eq!(shlex_posix("/usr/bin/python3.12"), "/usr/bin/python3.12");
    }

    #[test]
    fn posix_empty_path() {
        assert_eq!(shlex_posix(""), "''");
    }

    #[test]
    fn posix_path_with_metacharacters() {
        assert_eq!(
            shlex_posix("Testing's/$venv;activate"),
            r#"'Testing'"'"'s/$venv;activate'"#
        );
    }
}
