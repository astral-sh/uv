use std::error::Error;
use std::fmt;
use std::sync::atomic::AtomicBool;
use std::sync::{LazyLock, Mutex};

// macro hygiene: The user might not have direct dependencies on those crates
#[doc(hidden)]
pub use anstream;
#[doc(hidden)]
pub use owo_colors;
use rustc_hash::FxHashSet;
#[doc(hidden)]
pub use uv_errors::Hints;
use uv_errors::{ErrorOptions, Stderr, write_error_chain_with_options};

/// Whether user-facing warnings are enabled.
pub static ENABLED: AtomicBool = AtomicBool::new(false);

/// Return whether user-facing warnings are enabled.
pub fn is_enabled() -> bool {
    ENABLED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Enable user-facing warnings.
pub fn enable() {
    ENABLED.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Disable user-facing warnings.
pub fn disable() {
    ENABLED.store(false, std::sync::atomic::Ordering::Relaxed);
}

/// Format a warning chain to standard error.
pub fn write_warning_chain(err: &dyn Error, hints: &Hints<'_>) -> fmt::Result {
    write_warning_chain_with_options(err, hints, ErrorOptions::default())
}

/// Format a warning chain to standard error once, deduplicating the complete rendered chain and hints.
pub fn write_warning_chain_once(err: &dyn Error, hints: &Hints<'_>) -> fmt::Result {
    write_warning_chain_once_with_writer(err, hints, &WARNINGS, Stderr)
}

fn write_warning_chain_once_with_writer(
    err: &dyn Error,
    hints: &Hints<'_>,
    warnings: &Mutex<FxHashSet<String>>,
    mut writer: impl fmt::Write,
) -> fmt::Result {
    let mut message = String::new();
    write_warning_chain_with_options(
        err,
        hints,
        ErrorOptions::default().with_stream(&mut message),
    )?;
    if let Ok(mut warnings) = warnings.lock()
        && warnings.insert(message.clone())
    {
        writer.write_str(&message)?;
    }
    Ok(())
}

fn write_warning_chain_with_options<C, W: fmt::Write>(
    err: &dyn Error,
    hints: &Hints<'_>,
    options: ErrorOptions<'_, C, W>,
) -> fmt::Result {
    write_error_chain_with_options(
        err,
        hints,
        options
            .with_level("warning")
            .with_nested_hints()
            .with_color(owo_colors::AnsiColors::Yellow),
    )
}

/// A formatted warning with no underlying cause.
#[doc(hidden)]
#[derive(Debug)]
pub struct Warning<'a>(fmt::Arguments<'a>);

impl<'a> From<fmt::Arguments<'a>> for Warning<'a> {
    fn from(args: fmt::Arguments<'a>) -> Self {
        Self(args)
    }
}

impl fmt::Display for Warning<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_fmt(self.0)
    }
}

impl Error for Warning<'_> {}

// Split off the hint without parsing the format arguments as Rust expressions.
// `format_args!` accepts named arguments like `type = "wheel"` that aren't expressions.
#[doc(hidden)]
#[macro_export]
macro_rules! __warn_user {
    ($plain:ident, $chain:ident, [$($args:tt)*]) => {
        $crate::$plain!(@plain $($args)*)
    };
    ($plain:ident, $chain:ident, [$($args:tt)*] ; hint: $hint:expr $(,)?) => {{
        use $crate::owo_colors::OwoColorize as _;

        $crate::$chain!(
            &$crate::Warning::from(format_args!($($args)*)),
            $crate::Hints::from($hint),
        )
    }};
    ($plain:ident, $chain:ident, [$($args:tt)*] $next:tt $($rest:tt)*) => {
        $crate::__warn_user!($plain, $chain, [$($args)* $next] $($rest)*)
    };
}

/// Warn a user, if warnings are enabled.
///
/// Use `; hint:` to attach a suggestion to the warning. The hint can be a string or [`Hints`].
///
/// ```
/// # let path = "requirements.txt";
/// uv_warnings::warn_user!("Ignoring an option in `{path}`"; hint: "Pass it on the command line.");
/// ```
#[macro_export]
macro_rules! warn_user {
    (@plain $($arg:tt)*) => {{
        use $crate::anstream::eprintln;
        use $crate::owo_colors::OwoColorize;

        if $crate::ENABLED.load(std::sync::atomic::Ordering::Relaxed) {
            let message = format!("{}", format_args!($($arg)*));
            let formatted = message.bold();
            eprintln!("{}{} {formatted}", "warning".yellow().bold(), ":".bold());
        }
    }};
    ($($arg:tt)*) => {
        $crate::__warn_user!(warn_user, warn_user_with_chain, [] $($arg)*)
    };
}

/// Warn a user with an error and its cause chain, if warnings are enabled.
///
/// The error must be passed as a reference to a type implementing [`Error`], or as a
/// `&dyn Error`. Optional [`Hints`] are rendered after the cause chain. Arguments are
/// only evaluated when warnings are enabled.
///
/// Attach context to the error to include a warning-specific message without losing its causes:
///
/// ```
/// # let source = std::io::Error::other("invalid script metadata");
/// uv_warnings::warn_user_with_chain!(
///     anyhow::Error::from(source)
///         .context("Skipping invalid PEP 723 script `script.py`")
///         .as_ref()
/// );
/// ```
#[macro_export]
macro_rules! warn_user_with_chain {
    ($err:expr $(,)?) => {
        $crate::warn_user_with_chain!($err, $crate::Hints::none())
    };
    ($err:expr, $hints:expr $(,)?) => {{
        if $crate::ENABLED.load(std::sync::atomic::Ordering::Relaxed) {
            $crate::write_warning_chain($err, &$hints).expect("writing to stderr should not fail");
        }
    }};
}

pub static WARNINGS: LazyLock<Mutex<FxHashSet<String>>> = LazyLock::new(Mutex::default);

/// Warn a user once, if warnings are enabled, with uniqueness determined by the content of the
/// message and any hints. Accepts the same arguments as [`warn_user!`].
#[macro_export]
macro_rules! warn_user_once {
    (@plain $($arg:tt)*) => {{
        use $crate::anstream::eprintln;
        use $crate::owo_colors::OwoColorize;

        if $crate::ENABLED.load(std::sync::atomic::Ordering::Relaxed) {
            if let Ok(mut states) = $crate::WARNINGS.lock() {
                let message = format!("{}", format_args!($($arg)*));
                if states.insert(message.clone()) {
                    eprintln!("{}{} {}", "warning".yellow().bold(), ":".bold(), message.bold());
                }
            }
        }
    }};
    ($($arg:tt)*) => {
        $crate::__warn_user!(warn_user_once, warn_user_once_with_chain, [] $($arg)*)
    };
}

/// Warn a user once with an error and its cause chain, if warnings are enabled.
///
/// Accepts the same arguments as [`warn_user_with_chain!`]. Uniqueness is determined
/// by the complete rendered chain and hints, so distinct causes are not suppressed.
#[macro_export]
macro_rules! warn_user_once_with_chain {
    ($err:expr $(,)?) => {
        $crate::warn_user_once_with_chain!($err, $crate::Hints::none())
    };
    ($err:expr, $hints:expr $(,)?) => {{
        if $crate::ENABLED.load(std::sync::atomic::Ordering::Relaxed) {
            $crate::write_warning_chain_once($err, &$hints)
                .expect("writing to stderr should not fail");
        }
    }};
}

#[cfg(test)]
mod tests {
    use std::fmt;
    use std::sync::Mutex;

    use anyhow::anyhow;
    use insta::assert_snapshot;
    use uv_errors::{ErrorOptions, Hints};

    use super::{disable, write_warning_chain_once_with_writer, write_warning_chain_with_options};

    #[test]
    fn format_warning_chain() {
        let error = anyhow!("Failed to create registry entry");
        let mut output = String::new();
        write_warning_chain_with_options(
            error.as_ref(),
            &Hints::none(),
            ErrorOptions::default().with_stream(&mut output),
        )
        .unwrap();
        assert_snapshot!(format!("{output:?}"), @r#""\u{1b}[1m\u{1b}[33mwarning\u{1b}[39m\u{1b}[0m\u{1b}[1m:\u{1b}[0m Failed to create registry entry\n""#);
        let output = anstream::adapter::strip_str(&output);

        assert_snapshot!(output, @"warning: Failed to create registry entry
");
    }

    #[test]
    fn format_warning_with_causes_and_hints() {
        let error = anyhow!("Permission denied")
            .context("Failed to write registry entry")
            .context("Failed to install Python");
        let mut hints = Hints::from("Check the registry permissions.");
        hints.push("Retry the installation.");
        let mut output = String::new();
        write_warning_chain_with_options(
            error.as_ref(),
            &hints,
            ErrorOptions::default().with_stream(&mut output),
        )
        .unwrap();
        assert_snapshot!(format!("{output:?}"), @r#""\u{1b}[1m\u{1b}[33mwarning\u{1b}[39m\u{1b}[0m\u{1b}[1m:\u{1b}[0m Failed to install Python\n  \u{1b}[1m\u{1b}[33mcause\u{1b}[39m\u{1b}[0m\u{1b}[1m:\u{1b}[0m Failed to write registry entry\n  \u{1b}[1m\u{1b}[33mcause\u{1b}[39m\u{1b}[0m\u{1b}[1m:\u{1b}[0m Permission denied\n  \u{1b}[36m\u{1b}[1mhint\u{1b}[0m\u{1b}[39m\u{1b}[1m:\u{1b}[0m Check the registry permissions.\n  \u{1b}[36m\u{1b}[1mhint\u{1b}[0m\u{1b}[39m\u{1b}[1m:\u{1b}[0m Retry the installation.\n""#);
        let output = anstream::adapter::strip_str(&output);

        assert_snapshot!(output, @"
        warning: Failed to install Python
          cause: Failed to write registry entry
          cause: Permission denied
          hint: Check the registry permissions.
          hint: Retry the installation.
        ");
    }

    #[test]
    fn format_warning_chain_once_preserves_distinct_causes_and_hints() -> fmt::Result {
        let warnings = Mutex::default();
        let mut output = String::new();
        for (cause, hint) in [
            ("Permission denied", "Unlock the keyring."),
            ("Permission denied", "Unlock the keyring."),
            ("Storage unavailable", "Unlock the keyring."),
            ("Permission denied", "Try another backend."),
        ] {
            let error = anyhow!(cause).context("Failed to read credentials");
            write_warning_chain_once_with_writer(
                error.as_ref(),
                &Hints::from(hint),
                &warnings,
                &mut output,
            )?;
        }
        let output = anstream::adapter::strip_str(&output);
        assert_snapshot!(output, @"
        warning: Failed to read credentials
          cause: Permission denied
          hint: Unlock the keyring.
        warning: Failed to read credentials
          cause: Storage unavailable
          hint: Unlock the keyring.
        warning: Failed to read credentials
          cause: Permission denied
          hint: Try another backend.
        ");
        Ok(())
    }

    #[test]
    fn warn_user_with_keyword_arguments() {
        warn_user!("Ignoring `{type}`", type = "wheel");
        warn_user_once!("Ignoring `{}` of type `{type}`", "demo", type = "wheel");
    }

    #[test]
    fn warn_user_with_named_arguments_and_hint() {
        warn_user!(
            "Ignoring `{path}`", path = "requirements.txt".cyan();
            hint: "Pass the option on the command line.",
        );
        warn_user_once!(
            "Ignoring `{}` in `{path}`", "--pre".green(), path = "requirements.txt";
            hint: "Pass the option on the command line.",
        );
    }

    #[test]
    fn warn_user_skips_disabled_arguments() {
        disable();
        let mut evaluations = 0;
        let mut evaluate = || {
            evaluations += 1;
            "unused"
        };

        warn_user!("{}", evaluate().cyan(); hint: evaluate());
        warn_user_once!("{}", evaluate().green(); hint: evaluate());

        assert_eq!(evaluations, 0);
    }

    #[test]
    fn warn_user_with_chain_skips_disabled_arguments() {
        disable();
        let error = anyhow!("should not be displayed");
        let mut evaluations = 0;

        warn_user_with_chain!({
            evaluations += 1;
            error.as_ref()
        });
        warn_user_with_chain!(
            {
                evaluations += 1;
                error.as_ref()
            },
            {
                evaluations += 1;
                Hints::none()
            },
        );
        warn_user_once_with_chain!({
            evaluations += 1;
            error.as_ref()
        });
        warn_user_once_with_chain!(
            {
                evaluations += 1;
                error.as_ref()
            },
            {
                evaluations += 1;
                Hints::none()
            },
        );

        assert_eq!(evaluations, 0);
    }
}
