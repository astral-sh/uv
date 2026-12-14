use uv_normalize::PackageName;
pub use uv_pypi_types::BuildKind;

use crate::{PackageNameSpecifier, PackageNameSpecifiers};

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum BuildOutput {
    /// Send the build backend output to `stderr`.
    Stderr,
    /// Send the build backend output to `tracing`.
    Debug,
    /// Do not display the build backend output.
    Quiet,
}

/// A rule that names a package takes precedence over a global default.
/// If both rules name the same package, neither wheels nor source builds are allowed.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct BuildOptions {
    no_binary: NoBinary,
    no_build: NoBuild,
}

impl BuildOptions {
    pub fn new(no_binary: NoBinary, no_build: NoBuild) -> Self {
        Self {
            no_binary,
            no_build,
        }
    }

    /// Apply a higher-priority set of pip build options to the current defaults.
    #[must_use]
    pub fn with_pip_overrides(
        mut self,
        no_binary: Vec<PackageNameSpecifier>,
        only_binary: Vec<PackageNameSpecifier>,
        no_build: Option<bool>,
    ) -> Self {
        // Check for resets before parsing, since `:none:,foo` and `foo` produce the same list.
        let reset_binary = resets_build_policy(&no_binary);
        let reset_build = no_build.is_some() || resets_build_policy(&only_binary);
        let overrides = Self::new(
            NoBinary::from_pip_args(no_binary),
            NoBuild::from_pip_args(only_binary, no_build.unwrap_or_default()),
        );

        // Named packages are exceptions to the opposite `:all:` policy. Only keep
        // inherited names that don't conflict with the higher-priority selection.
        if reset_binary || overrides.no_build.all {
            self.no_binary = NoBinary::default();
        } else {
            self.no_binary
                .packages
                .retain(|name| !overrides.no_build_package(name));
        }
        if reset_build || overrides.no_binary.all {
            self.no_build = NoBuild::default();
        } else {
            self.no_build
                .packages
                .retain(|name| !overrides.no_binary_package(name));
        }
        overrides.combine(self.no_binary, self.no_build)
    }

    #[must_use]
    pub fn combine(self, no_binary: NoBinary, no_build: NoBuild) -> Self {
        Self {
            no_binary: self.no_binary.combine(no_binary),
            no_build: self.no_build.combine(no_build),
        }
    }

    pub fn no_binary_package(&self, package_name: &PackageName) -> bool {
        if self.no_binary.packages.contains(package_name) {
            return true;
        }
        self.no_binary.all && !self.no_build.packages.contains(package_name)
    }

    pub fn no_build_package(&self, package_name: &PackageName) -> bool {
        if self.no_build.packages.contains(package_name) {
            return true;
        }
        self.no_build.all && !self.no_binary.packages.contains(package_name)
    }

    pub fn no_build_requirement(&self, package_name: Option<&PackageName>) -> bool {
        match package_name {
            Some(name) => self.no_build_package(name),
            None => self.no_build.all,
        }
    }

    /// Return the [`NoBuild`] strategy to use.
    pub fn no_build(&self) -> &NoBuild {
        &self.no_build
    }

    /// Return the [`NoBinary`] strategy to use.
    pub fn no_binary(&self) -> &NoBinary {
        &self.no_binary
    }
}

/// Whether the pip specifiers replace the inherited package selection.
fn resets_build_policy(specifiers: &[PackageNameSpecifier]) -> bool {
    specifiers.iter().any(|specifier| match specifier {
        PackageNameSpecifier::None | PackageNameSpecifier::All => true,
        PackageNameSpecifier::Package(_) => false,
    })
}

#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct NoBinary {
    /// Disallow pre-built wheels by default.
    pub all: bool,
    /// Packages that must be built from source.
    pub packages: Vec<PackageName>,
}

impl NoBinary {
    fn all() -> Self {
        Self {
            all: true,
            packages: Vec::new(),
        }
    }

    pub fn from_args(no_binary: Option<bool>, no_binary_package: Vec<PackageName>) -> Self {
        match no_binary {
            Some(true) => Self::all(),
            Some(false) => Self::default(),
            None => Self {
                all: false,
                packages: no_binary_package,
            },
        }
    }

    /// Determine the binary installation strategy to use for the given arguments from the pip CLI.
    pub fn from_pip_args(no_binary: Vec<PackageNameSpecifier>) -> Self {
        match PackageNameSpecifiers::from_iter(no_binary.into_iter()) {
            PackageNameSpecifiers::All => Self::all(),
            PackageNameSpecifiers::None => Self::default(),
            PackageNameSpecifiers::Packages(packages) => Self {
                all: false,
                packages,
            },
        }
    }

    /// Determine the binary installation strategy to use for the given argument from the pip CLI.
    pub fn from_pip_arg(no_binary: PackageNameSpecifier) -> Self {
        Self::from_pip_args(vec![no_binary])
    }

    #[must_use]
    pub fn combine(mut self, other: Self) -> Self {
        self.extend(other);
        self
    }

    pub fn extend(&mut self, other: Self) {
        if self.all || other.all {
            *self = Self::all();
        } else {
            self.packages.extend(other.packages);
        }
    }

    pub fn is_none(&self) -> bool {
        !self.all && self.packages.is_empty()
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct NoBuild {
    /// Disable source builds by default.
    pub all: bool,
    /// Packages that must use a pre-built wheel.
    pub packages: Vec<PackageName>,
}

impl NoBuild {
    pub fn all() -> Self {
        Self {
            all: true,
            packages: Vec::new(),
        }
    }

    pub fn from_args(no_build: Option<bool>, no_build_package: Vec<PackageName>) -> Self {
        match no_build {
            Some(true) => Self::all(),
            Some(false) => Self::default(),
            None => Self {
                all: false,
                packages: no_build_package,
            },
        }
    }

    /// Determine the build strategy to use for the given arguments from the pip CLI.
    pub fn from_pip_args(only_binary: Vec<PackageNameSpecifier>, no_build: bool) -> Self {
        if no_build {
            return Self::all();
        }
        match PackageNameSpecifiers::from_iter(only_binary.into_iter()) {
            PackageNameSpecifiers::All => Self::all(),
            PackageNameSpecifiers::None => Self::default(),
            PackageNameSpecifiers::Packages(packages) => Self {
                all: false,
                packages,
            },
        }
    }

    /// Determine the build strategy to use for the given argument from the pip CLI.
    pub fn from_pip_arg(no_build: PackageNameSpecifier) -> Self {
        Self::from_pip_args(vec![no_build], false)
    }

    #[must_use]
    pub fn combine(mut self, other: Self) -> Self {
        self.extend(other);
        self
    }

    pub fn extend(&mut self, other: Self) {
        if self.all || other.all {
            *self = Self::all();
        } else {
            self.packages.extend(other.packages);
        }
    }

    pub fn is_none(&self) -> bool {
        !self.all && self.packages.is_empty()
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum IndexStrategy {
    /// Only use results from the first index that returns a match for a given package name.
    ///
    /// While this differs from pip's behavior, it's the default index strategy as it's the most
    /// secure.
    #[default]
    #[cfg_attr(feature = "clap", clap(alias = "first-match"))]
    FirstIndex,
    /// Search for every package name across all indexes, exhausting the versions from the first
    /// index before moving on to the next.
    ///
    /// In this strategy, we look for every package across all indexes. When resolving, we attempt
    /// to use versions from the indexes in order, such that we exhaust all available versions from
    /// the first index before moving on to the next. Further, if a version is found to be
    /// incompatible in the first index, we do not reconsider that version in subsequent indexes,
    /// even if the secondary index might contain compatible versions (e.g., variants of the same
    /// versions with different ABI tags or Python version constraints).
    ///
    /// See: <https://peps.python.org/pep-0708/>
    #[cfg_attr(feature = "clap", clap(alias = "unsafe-any-match"))]
    #[serde(alias = "unsafe-any-match")]
    UnsafeFirstMatch,
    /// Search for every package name across all indexes, preferring the "best" version found. If a
    /// package version is in multiple indexes, only look at the entry for the first index.
    ///
    /// In this strategy, we look for every package across all indexes. When resolving, we consider
    /// all versions from all indexes, choosing the "best" version found (typically, the highest
    /// compatible version).
    ///
    /// This most closely matches pip's behavior, but exposes the resolver to "dependency confusion"
    /// attacks whereby malicious actors can publish packages to public indexes with the same name
    /// as internal packages, causing the resolver to install the malicious package in lieu of
    /// the intended internal package.
    ///
    /// See: <https://peps.python.org/pep-0708/>
    UnsafeBestMatch,
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use anyhow::Error;

    use super::*;

    #[test]
    fn no_build_from_args() -> Result<(), Error> {
        assert_eq!(
            NoBuild::from_pip_args(vec![PackageNameSpecifier::from_str(":all:")?], false),
            NoBuild::all(),
        );
        assert_eq!(
            NoBuild::from_pip_args(vec![PackageNameSpecifier::from_str(":all:")?], true),
            NoBuild::all(),
        );
        assert_eq!(
            NoBuild::from_pip_args(vec![PackageNameSpecifier::from_str(":none:")?], true),
            NoBuild::all(),
        );
        assert_eq!(
            NoBuild::from_pip_args(vec![PackageNameSpecifier::from_str(":none:")?], false),
            NoBuild::default(),
        );
        assert_eq!(
            NoBuild::from_pip_args(
                vec![
                    PackageNameSpecifier::from_str("foo")?,
                    PackageNameSpecifier::from_str("bar")?
                ],
                false
            ),
            NoBuild {
                all: false,
                packages: vec![PackageName::from_str("foo")?, PackageName::from_str("bar")?],
            },
        );
        assert_eq!(
            NoBuild::from_pip_args(
                vec![
                    PackageNameSpecifier::from_str("test")?,
                    PackageNameSpecifier::All
                ],
                false
            ),
            NoBuild::all(),
        );
        assert_eq!(
            NoBuild::from_pip_args(
                vec![
                    PackageNameSpecifier::from_str("foo")?,
                    PackageNameSpecifier::from_str(":none:")?,
                    PackageNameSpecifier::from_str("bar")?
                ],
                false
            ),
            NoBuild {
                all: false,
                packages: vec![PackageName::from_str("bar")?],
            },
        );

        Ok(())
    }
}
