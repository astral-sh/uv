use crate::{Shell, Simplified};
use std::borrow::Cow;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Quote a path, if necessary, for safe use in a POSIX-compatible shell command.
pub fn shlex_posix(executable: impl AsRef<Path>) -> String {
    quote_posix(executable.as_ref().portable_display().to_string())
}

/// Quote a path for a suggested command, returning the required shell for
/// arguments that need shell-specific escaping.
pub fn quote_path_argument(path: &Path) -> (String, Option<Shell>) {
    // Escape raw bytes before terminal filtering or lossy Unicode conversion can
    // change which file the suggested command selects.
    #[cfg(unix)]
    if path
        .to_str()
        .is_none_or(|arg| arg.chars().any(char::is_control))
    {
        let escaped = path.as_os_str().as_bytes().escape_ascii();
        return (format!("$'{escaped}'"), Some(Shell::Bash));
    }

    // Forward slashes work with ordinary Windows drives in both native and
    // Unix shells. UNC and verbatim paths retain their native separators.
    let value = path.to_string_lossy();
    let argument = match path.components().next() {
        Some(std::path::Component::Prefix(prefix))
            if matches!(prefix.kind(), std::path::Prefix::Disk(_)) =>
        {
            value.replace('\\', "/")
        }
        _ => value.into_owned(),
    };

    // A small common syntax covers plain paths and simple double-quoted
    // literals. Name the shell whenever its quoting rules are needed.
    let plain = |c: char| c.is_alphanumeric() || matches!(c, ':' | '.' | '/' | '_' | '-');
    if !argument.is_empty() && argument.is_ascii() && argument.chars().all(plain) {
        return (argument, None);
    }
    if argument
        .chars()
        .all(|c| plain(c) || matches!(c, ' ' | '\'' | '&'))
    {
        return (format!("\"{argument}\""), None);
    }

    if cfg!(windows) {
        let escaped = crate::escape_powershell_string(&argument);
        (format!("\"{escaped}\""), Some(Shell::Powershell))
    } else {
        (quote_posix(argument), Some(Shell::Bash))
    }
}

fn quote_posix(executable: String) -> String {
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

/// Quote a path, if necessary, for safe use in `PowerShell` and `cmd`.
pub fn shlex_windows(executable: impl AsRef<Path>, shell: Shell) -> String {
    // Convert to a display path.
    let executable = executable.as_ref().user_display().to_string();

    // Wrap the executable in quotes (and a `&` invocation on PowerShell), if it contains spaces.
    if executable.contains(' ') {
        if shell == Shell::Powershell {
            // For PowerShell, wrap in a `&` invocation.
            format!("& \"{executable}\"")
        } else {
            // Otherwise, assume `cmd`, which doesn't need the `&`.
            format!("\"{executable}\"")
        }
    } else {
        executable
    }
}

#[cfg(test)]
mod tests {
    use super::shlex_posix;
    #[cfg(any(unix, windows))]
    use super::{Shell, quote_path_argument};
    #[cfg(unix)]
    use std::ffi::OsStr;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStrExt;
    #[cfg(any(unix, windows))]
    use std::path::Path;

    #[cfg(unix)]
    #[test]
    fn unix_suggested_argument() {
        let (argument, shell) = quote_path_argument(Path::new("it's.py"));
        assert_eq!(argument, r#""it's.py""#);
        assert_eq!(shell, None);

        let (argument, shell) = quote_path_argument(Path::new(r"two\\slashes"));
        assert_eq!(argument, r"'two\\slashes'");
        assert_eq!(shell, Some(Shell::Bash));

        let (argument, shell) = quote_path_argument(Path::new("it’s.py"));
        assert_eq!(argument, "'it’s.py'");
        assert_eq!(shell, Some(Shell::Bash));

        let path = Path::new(OsStr::from_bytes(b"hello\xff.py"));
        let (argument, shell) = quote_path_argument(path);
        assert_eq!(argument, r"$'hello\xff.py'");
        assert_eq!(shell, Some(Shell::Bash));

        let (argument, shell) = quote_path_argument(Path::new("control'\\\x1b[2m.py"));
        assert_eq!(argument, r"$'control\'\\\x1b[2m.py'");
        assert_eq!(shell, Some(Shell::Bash));
    }

    #[cfg(windows)]
    #[test]
    fn windows_suggested_argument() {
        let (argument, shell) = quote_path_argument(Path::new(r"C:\work\project"));
        assert_eq!(argument, "C:/work/project");
        assert_eq!(shell, None);

        let (argument, shell) = quote_path_argument(Path::new(r"\\?\C:\work\project."));
        assert_eq!(argument, r#""\\?\C:\work\project.""#);
        assert_eq!(shell, Some(Shell::Powershell));

        let (argument, shell) = quote_path_argument(Path::new(r"C:\with space\a&b.py"));
        assert_eq!(argument, r#""C:/with space/a&b.py""#);
        assert_eq!(shell, None);

        let (argument, shell) = quote_path_argument(Path::new(r"C:\%PATH%\$task.py"));
        assert_eq!(argument, r#""C:/%PATH%/`$task.py""#);
        assert_eq!(shell, Some(Shell::Powershell));

        let (argument, shell) = quote_path_argument(Path::new("C:\\$task\\erase\x7f.py"));
        assert_eq!(argument, r#""C:/`$task/erase$([char]127).py""#);
        assert_eq!(shell, Some(Shell::Powershell));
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
