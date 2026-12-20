//! Host system information (OS type, kernel release, distro metadata).

use std::convert::Infallible;
use std::fmt;
use std::str::FromStr;

/// The operating system type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OsType {
    /// Linux, with the kernel type from `uname` (typically `"Linux"`).
    Linux(String),
    /// macOS / Darwin.
    Darwin,
    /// Windows.
    Windows,
}

impl OsType {
    /// Returns the operating system type for the current host.
    ///
    /// Returns `None` on unsupported platforms.
    pub fn from_env() -> Option<Self> {
        cfg_select! {
            target_os = "linux" => {
                let uname = rustix::system::uname();
                let os_type = uname.sysname().to_str().ok()?;
                Some(Self::Linux(os_type.to_string()))
            },
            target_os = "macos" => Some(Self::Darwin),
            target_os = "windows" => Some(Self::Windows),
            _ => None,
        }
    }
}

impl fmt::Display for OsType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Linux(os_type) => f.write_str(os_type),
            Self::Darwin => f.write_str("Darwin"),
            Self::Windows => f.write_str("Windows"),
        }
    }
}

/// The OS kernel release version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OsRelease {
    /// Unix kernel release from `uname -r` (e.g., `"6.8.0-90-generic"`).
    Unix(String),
    /// Windows version major.minor.build.revision (e.g., `"10.0.26100.6901"`).
    Windows {
        major: u32,
        minor: u32,
        build: u32,
        revision: u32,
    },
}

impl OsRelease {
    /// Returns the OS kernel release for the current host.
    ///
    /// Returns `None` on unsupported platforms or if the release cannot be read.
    pub fn from_env() -> Option<Self> {
        cfg_select! {
            unix => {
                let uname = rustix::system::uname();
                let release = uname.release().to_str().ok()?;
                Some(Self::Unix(release.to_string()))
            },
            windows => {
                let os_version = windows_version::OsVersion::current();
                Some(Self::Windows {
                    major: os_version.major,
                    minor: os_version.minor,
                    build: os_version.build,
                    revision: windows_version::revision(),
                })
            },
            _ => None,
        }
    }
}

impl fmt::Display for OsRelease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unix(release) => f.write_str(release),
            Self::Windows {
                major,
                minor,
                build,
                revision,
            } => write!(f, "{major}.{minor}.{build}.{revision}"),
        }
    }
}

/// Returns whether the current process is running under WSL1.
///
/// WSL1 reports a kernel release like `4.4.0-20348-Microsoft`, while WSL2 reports
/// a release like `6.18.58.1-microsoft-standard-WSL2`.
pub fn is_wsl1() -> bool {
    cfg_select! {
        target_os = "linux" => rustix::system::uname().release().to_bytes().ends_with(b"-Microsoft"),
        _ => false,
    }
}

/// A distribution identifier from the `ID` field in `os-release`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinuxDistributionId {
    Alpine,
    Debian,
    Ubuntu,
    Fedora,
    Rocky,
    AlmaLinux,
    /// An unrecognized distribution identifier, preserved as written.
    Other(String),
}

impl From<&str> for LinuxDistributionId {
    fn from(id: &str) -> Self {
        match id {
            "alpine" => Self::Alpine,
            "debian" => Self::Debian,
            "ubuntu" => Self::Ubuntu,
            "fedora" => Self::Fedora,
            "rocky" => Self::Rocky,
            "almalinux" => Self::AlmaLinux,
            id => Self::Other(id.to_string()),
        }
    }
}

/// Parsed fields from `/etc/os-release`.
#[derive(Debug, Clone, Default)]
pub struct LinuxOsRelease {
    /// Distribution identifier (e.g., [`LinuxDistributionId::Ubuntu`]).
    pub id: Option<LinuxDistributionId>,
    /// Distribution name (e.g., `"Ubuntu"`).
    pub name: Option<String>,
    /// Version identifier (e.g., `"22.04"`).
    pub version_id: Option<String>,
    /// Version codename (e.g., `"jammy"`).
    pub version_codename: Option<String>,
}

impl LinuxOsRelease {
    /// Reads and parses `/etc/os-release` on Linux, falling back to `/usr/lib/os-release`.
    ///
    /// See <https://www.freedesktop.org/software/systemd/man/latest/os-release.html>.
    ///
    /// Returns `None` on non-Linux platforms or if the file cannot be read.
    pub fn from_env() -> Option<Self> {
        cfg_select! {
            target_os = "linux" => {
                let content = fs_err::read_to_string("/etc/os-release")
                    .or_else(|_| fs_err::read_to_string("/usr/lib/os-release"))
                    .ok()?;
                Some(content.parse().unwrap())
            },
            _ => None,
        }
    }
}

impl FromStr for LinuxOsRelease {
    type Err = Infallible;

    /// Parse the contents of an os-release file (KEY=VALUE format, optionally quoted).
    fn from_str(contents: &str) -> Result<Self, Self::Err> {
        let mut release = Self::default();
        for line in contents.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = unquote(value);
            match key {
                "ID" => release.id = Some(LinuxDistributionId::from(value)),
                "NAME" => release.name = Some(value.to_string()),
                "VERSION_ID" => release.version_id = Some(value.to_string()),
                "VERSION_CODENAME" => release.version_codename = Some(value.to_string()),
                _ => {}
            }
        }
        Ok(release)
    }
}

/// Strip matching single or double quotes from a value.
fn unquote(s: &str) -> &str {
    for quote in ['"', '\''] {
        if let Some(inner) = s.strip_circumfix(quote, quote) {
            return inner;
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use insta::assert_debug_snapshot;

    use super::*;

    #[test]
    fn test_parse_os_release_ubuntu() {
        let contents = "\
NAME=\"Ubuntu\"
VERSION_ID=\"22.04\"
VERSION_CODENAME=jammy
ID=ubuntu
";
        let release: LinuxOsRelease = contents.parse().unwrap();
        assert_debug_snapshot!(release, @r#"
        LinuxOsRelease {
            id: Some(
                Ubuntu,
            ),
            name: Some(
                "Ubuntu",
            ),
            version_id: Some(
                "22.04",
            ),
            version_codename: Some(
                "jammy",
            ),
        }
        "#);
    }

    #[test]
    fn test_parse_os_release_empty() {
        let release: LinuxOsRelease = "".parse().unwrap();
        assert_eq!(release.id, None);
        assert_eq!(release.name, None);
        assert_eq!(release.version_id, None);
        assert_eq!(release.version_codename, None);
    }

    #[test]
    fn test_parse_os_release_unknown_id() {
        let release: LinuxOsRelease = "ID='example'".parse().unwrap();
        assert_eq!(
            release.id,
            Some(LinuxDistributionId::Other("example".to_string()))
        );
    }

    #[test]
    fn test_parse_os_release_comments_and_blanks() {
        let contents = "\
# This is a comment

NAME='Fedora Linux'
VERSION_ID=40
";
        let release: LinuxOsRelease = contents.parse().unwrap();
        assert_eq!(release.name.as_deref(), Some("Fedora Linux"));
        assert_eq!(release.version_id.as_deref(), Some("40"));
        assert_eq!(release.version_codename, None);
    }

    #[test]
    fn test_unquote() {
        assert_eq!(unquote("\"hello\""), "hello");
        assert_eq!(unquote("'hello'"), "hello");
        assert_eq!(unquote("hello"), "hello");
        assert_eq!(unquote("\"\""), "");
        assert_eq!(unquote(""), "");
    }

    #[test]
    fn test_os_type_returns_value() {
        let os_type =
            OsType::from_env().expect("OsType should be available on supported platforms");
        cfg_select! {
            target_os = "linux" => { assert_matches!(os_type, OsType::Linux(_)); },
            target_os = "macos" => { assert_eq!(os_type, OsType::Darwin); },
            target_os = "windows" => { assert_eq!(os_type, OsType::Windows); },
            _ => {},
        }
    }

    #[test]
    fn test_os_release_returns_value() {
        let os_release =
            OsRelease::from_env().expect("OsRelease should be available on supported platforms");
        cfg_select! {
            unix => { assert_matches!(os_release, OsRelease::Unix(_)); },
            windows => { assert_matches!(os_release, OsRelease::Windows { .. }); },
            _ => {},
        }
    }
}
