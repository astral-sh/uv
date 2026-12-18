//! Output and process primitives shared by uv command implementations.

use std::borrow::Cow;
use std::fs::Metadata;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use either::Either;

use uv_client::ClientBuildError;

pub mod child;
mod printer;
pub mod progress;
pub mod update_shell;

pub use printer::{Printer, Stderr, Stdout};

/// The process status for a command that completed without a final error to render.
#[derive(Copy, Clone)]
pub enum ExitStatus {
    /// The command succeeded.
    Success,

    /// The command reported a failure caused by user input.
    Failure,

    /// The command reported an unexpected failure.
    Error,

    /// The command's exit status is propagated from an external command.
    External(u8),
}

/// A command error propagated to the entrypoint for exit-status selection.
#[derive(Debug, thiserror::Error)]
pub enum UvError {
    /// An error caused by invalid or unsatisfiable user input.
    #[error(transparent)]
    User(anyhow::Error),

    /// An error caused by invalid command-line arguments.
    #[error(transparent)]
    Argument(anyhow::Error),

    /// An unexpected internal or environmental error.
    #[error(transparent)]
    Unexpected(anyhow::Error),

    /// Independent failures in the order the CLI should report them.
    #[error("Multiple operations failed")]
    Batch(Vec<Self>),
}

impl UvError {
    /// Combine errors from independent operations into a single result.
    ///
    /// Returns `Ok(())` if there are no errors and `Err(error)` for a single error.
    /// Multiple errors are grouped in [`Self::Batch`] and reported by the CLI in
    /// the order supplied.
    ///
    /// Use `UvError::batch(errors)?` after trying all operations to propagate any
    /// failures and continue only if every operation succeeded.
    pub fn batch(mut errors: Vec<Self>) -> Result<(), Self> {
        if errors.len() > 1 {
            return Err(Self::Batch(errors));
        }
        match errors.pop() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Whether this error is a [`Self::User`] error or contains one in a batch.
    ///
    /// A user error determines the exit status even if other operations failed
    /// unexpectedly. Retrying those operations cannot resolve the user error.
    pub fn has_user_error(&self) -> bool {
        match self {
            Self::User(_) => true,
            Self::Argument(_) | Self::Unexpected(_) => false,
            Self::Batch(errors) => errors.iter().any(Self::has_user_error),
        }
    }

    /// Create a user-facing error.
    pub fn user(error: impl Into<anyhow::Error>) -> Self {
        Self::User(error.into())
    }

    /// Create an argument error.
    pub fn argument(error: anyhow::Error) -> Self {
        Self::Argument(error)
    }

    /// Create an unexpected error.
    pub fn unexpected(error: anyhow::Error) -> Self {
        Self::Unexpected(error)
    }

    /// Attach diagnostic context to a classified command error.
    #[must_use]
    pub fn context(self, context: String) -> Self {
        match self {
            Self::User(error) => Self::User(error.context(context)),
            Self::Argument(error) => Self::Argument(error.context(context)),
            Self::Unexpected(error) => Self::Unexpected(error.context(context)),
            Self::Batch(errors) => Self::Batch(
                errors
                    .into_iter()
                    .map(|error| error.context(context.clone()))
                    .collect(),
            ),
        }
    }

    /// Add command-specific context to a single user error.
    #[must_use]
    pub fn map_user(self, context: impl FnOnce(anyhow::Error) -> anyhow::Error) -> Self {
        match self {
            Self::User(error) => Self::User(context(error)),
            Self::Argument(error) => Self::Argument(error),
            Self::Unexpected(error) => Self::Unexpected(error),
            Self::Batch(errors) => Self::Batch(errors),
        }
    }
}

impl From<ClientBuildError> for UvError {
    fn from(error: ClientBuildError) -> Self {
        if error.is_user_failure() {
            Self::user(error)
        } else {
            Self::unexpected(error.into())
        }
    }
}

impl From<ExitStatus> for ExitCode {
    fn from(status: ExitStatus) -> Self {
        match status {
            ExitStatus::Success => Self::from(0),
            ExitStatus::Failure => Self::from(1),
            ExitStatus::Error => Self::from(2),
            ExitStatus::External(code) => Self::from(code),
        }
    }
}

/// Format a duration as a human-readable string, Cargo-style.
pub fn elapsed(duration: Duration) -> String {
    let secs = duration.as_secs();
    let ms = duration.subsec_millis();

    if secs >= 60 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else if secs > 0 {
        format!("{}.{:02}s", secs, duration.subsec_nanos() / 10_000_000)
    } else if ms > 0 {
        format!("{ms}ms")
    } else {
        format!("0.{:02}ms", duration.subsec_nanos() / 10_000)
    }
}

/// Whether the output contains terminal styling or already serialized data.
#[derive(Clone, Copy)]
pub enum OutputStyle {
    Styled,
    Raw,
}

/// A multicasting writer that writes to both the standard output and an output file, if present.
pub struct OutputWriter<'a> {
    stdout: Option<Either<anstream::Stdout, BufWriter<anstream::Stdout>>>,
    output_file: Option<&'a Path>,
    buffer: Vec<u8>,
    style: OutputStyle,
}

impl<'a> OutputWriter<'a> {
    /// Create a new output writer.
    pub fn new(include_stdout: bool, output_file: Option<&'a Path>, style: OutputStyle) -> Self {
        let stdout = include_stdout.then(|| {
            let stdout = match style {
                OutputStyle::Styled => anstream::stdout(),
                // Pass serialized bytes through without interpreting control characters.
                OutputStyle::Raw => anstream::AutoStream::always_ansi(std::io::stdout()),
            };
            if stdout.is_terminal() {
                Either::Left(stdout)
            } else {
                Either::Right(BufWriter::new(stdout))
            }
        });
        Self {
            stdout,
            output_file,
            buffer: Vec::new(),
            style,
        }
    }

    /// Flush standard output and commit the buffer to the output file.
    pub async fn commit(mut self) -> std::io::Result<()> {
        self.flush()?;

        if let Some(output_file) = self.output_file {
            let stream = match self.style {
                OutputStyle::Styled => anstream::adapter::strip_bytes(&self.buffer).into_vec(),
                OutputStyle::Raw => self.buffer,
            };

            // Devices and pipes must be opened directly: an atomic rename would replace them
            // with a regular file. Follow symlinks when checking the destination's file type.
            let metadata = fs_err::symlink_metadata(output_file);
            let is_symlink = metadata.as_ref().is_ok_and(Metadata::is_symlink);
            let metadata = if is_symlink {
                fs_err::metadata(output_file)
            } else {
                metadata
            };
            match metadata {
                Ok(metadata) if !metadata.is_file() => {
                    return fs_err::tokio::write(output_file, &stream).await;
                }
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }

            if let Some(parent_dir) = output_file.parent() {
                fs_err::create_dir_all(parent_dir)?;
            }

            // If the output file is an existing symlink, write to the destination instead.
            let output_file = if is_symlink {
                Cow::Owned(output_file.with_file_name(fs_err::read_link(output_file)?))
            } else {
                Cow::Borrowed(output_file)
            };
            uv_fs::write_atomic(output_file, &stream).await?;
        }
        Ok(())
    }
}

impl Write for OutputWriter<'_> {
    /// Write to both standard output and the output buffer, if present.
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        // Write to the buffer.
        if self.output_file.is_some() {
            self.buffer.write_all(buf)?;
        }

        // Write to standard output.
        if let Some(stdout) = &mut self.stdout {
            stdout.write_all(buf)?;
        }

        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Some(stdout) = &mut self.stdout {
            stdout.flush()?;
        }
        Ok(())
    }
}

/// Given a list of names, return a conjunction of the names (e.g., "Alice, Bob, and Charlie").
pub fn conjunction(names: Vec<String>) -> String {
    let mut names = names.into_iter();
    let first = names.next();
    let last = names.next_back();
    match (first, last) {
        (Some(first), Some(last)) => {
            let mut result = first;
            let mut comma = false;
            for name in names {
                result.push_str(", ");
                result.push_str(&name);
                comma = true;
            }
            if comma {
                result.push_str(", and ");
            } else {
                result.push_str(" and ");
            }
            result.push_str(&last);
            result
        }
        (Some(first), None) => first,
        _ => String::new(),
    }
}
