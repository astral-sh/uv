use std::{fmt, iter};

use rustc_hash::FxHashSet;

use uv_normalize::PackageName;
pub use uv_pypi_types::BuildKind;

use crate::{PackageNameSpecifier, split_package_specifiers};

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

    /// Resolve the build options for commands outside the pip interface.
    /// A global ban makes its own package list redundant, except where both
    /// lists name a package. Dropping that name would turn the opposing ban
    /// into an exception and allow a format the user explicitly disabled.
    pub fn from_args(
        no_binary: Option<bool>,
        no_binary_package: Vec<PackageName>,
        no_build: Option<bool>,
        no_build_package: Vec<PackageName>,
    ) -> Self {
        let mut no_binary = NoBinary::from_args(no_binary, no_binary_package);
        let mut no_build = NoBuild::from_args(no_build, no_build_package);
        if no_binary.all {
            no_binary
                .packages
                .retain(|name| no_build.packages.contains(name));
        }
        if no_build.all {
            no_build
                .packages
                .retain(|name| no_binary.packages.contains(name));
        }
        Self::new(no_binary, no_build)
    }

    #[must_use]
    fn combine(self, no_binary: NoBinary, no_build: NoBuild) -> Self {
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

    /// Does this policy permit every distribution allowed by `other`?
    pub fn allows_all(&self, other: &Self) -> bool {
        // Packages named by neither policy follow the global defaults.
        if (self.no_build.all && !other.no_build.all)
            || (self.no_binary.all && !other.no_binary.all)
        {
            return false;
        }

        // A named rule can also be an exception to the opposite default.
        self.no_build
            .packages
            .iter()
            .chain(&self.no_binary.packages)
            .chain(&other.no_build.packages)
            .chain(&other.no_binary.packages)
            .all(|name| {
                (!self.no_build_package(name) || other.no_build_package(name))
                    && (!self.no_binary_package(name) || other.no_binary_package(name))
            })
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

/// Keep the sources separate until we know whether the requirements files ban
/// all builds. That determines which inherited wheel requirements can take effect.
#[derive(Clone, Default)]
pub struct PipBuildOptions {
    pub cli: BuildOptions,
    pub environment: BuildOptions,
    /// Files in descending priority within each section.
    pub pip: Vec<BuildOptions>,
    pub top_level: Vec<BuildOptions>,
}

impl PipBuildOptions {
    /// Resolve the settings from highest to lowest priority, then apply the file's rules.
    pub fn resolve(mut self, no_binary: NoBinary, no_build: NoBuild) -> BuildOptions {
        // A named CLI rule overrides the opposite restriction in the environment or config.
        // Collect wheel requirements from all other sources, including requirements files,
        // so a global build ban can't hide a conflicting wheel ban for the same package.
        let mut wheel_only = FxHashSet::from_iter(no_build.packages.iter().cloned());
        let mut builds_disabled = self.cli.no_build.all || no_build.all;
        for layer in iter::once(&mut self.environment)
            .chain(&mut self.pip)
            .chain(&mut self.top_level)
        {
            layer
                .no_binary
                .packages
                .retain(|name| !self.cli.no_build.packages.contains(name));
            layer
                .no_build
                .packages
                .retain(|name| !self.cli.no_binary.packages.contains(name));
            wheel_only.extend(layer.no_build.packages.iter().cloned());
            builds_disabled |= layer.no_build.all;
        }

        let mut options = self.cli;
        for mut layer in iter::once(self.environment)
            .chain(self.pip)
            .chain(self.top_level)
        {
            // A higher-priority build ban overrides a request to build from source,
            // unless the package is explicitly denied both formats.
            if options.no_build.all {
                layer
                    .no_binary
                    .packages
                    .retain(|name| wheel_only.contains(name));
            }
            // When both defaults apply, a lower-priority wheel requirement cannot lift
            // the wheel ban. Keep both restrictions explicit for that package so a later
            // `--no-binary` in a requirements file cannot enable a source build.
            if options.no_binary.all && builds_disabled {
                for name in &layer.no_build.packages {
                    if !options.no_build.packages.contains(name)
                        && !options.no_binary.packages.contains(name)
                        && !layer.no_binary.packages.contains(name)
                    {
                        layer.no_binary.packages.push(name.clone());
                    }
                }
            }
            options = options.combine(layer.no_binary, layer.no_build);
        }
        options.combine(no_binary, no_build)
    }
}

impl fmt::Debug for PipBuildOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `--show-settings` reports the effective defaults before reading requirements.
        self.clone()
            .resolve(NoBinary::default(), NoBuild::default())
            .fmt(f)
    }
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
    /// An explicit `false` clears both the default and any package restrictions.
    pub fn from_args(all: Option<bool>, packages: Vec<PackageName>) -> Self {
        match all {
            Some(false) => Self::default(),
            all => Self {
                all: all.unwrap_or_default(),
                packages,
            },
        }
    }

    pub fn from_pip_args(no_binary: Vec<PackageNameSpecifier>) -> Self {
        let (all, packages) = split_package_specifiers(no_binary);
        Self { all, packages }
    }

    #[must_use]
    fn combine(mut self, other: Self) -> Self {
        self.all |= other.all;
        self.packages.extend(other.packages);
        self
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

    /// An explicit `false` clears both the default and any package restrictions.
    pub fn from_args(all: Option<bool>, packages: Vec<PackageName>) -> Self {
        match all {
            Some(false) => Self::default(),
            all => Self {
                all: all.unwrap_or_default(),
                packages,
            },
        }
    }

    pub fn from_pip_args(only_binary: Vec<PackageNameSpecifier>, no_build: bool) -> Self {
        let (all, packages) = split_package_specifiers(only_binary);
        Self {
            all: no_build || all,
            packages,
        }
    }

    #[must_use]
    fn combine(mut self, other: Self) -> Self {
        self.all |= other.all;
        self.packages.extend(other.packages);
        self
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
    fn compare_build_policies() -> Result<(), Error> {
        let a = PackageName::from_str("a")?;
        let no_build = BuildOptions::new(NoBinary::default(), NoBuild::all());
        let exception = BuildOptions::from_args(None, vec![a.clone()], Some(true), vec![]);
        let conflict = BuildOptions::from_args(None, vec![a.clone()], Some(true), vec![a]);

        // An exception permits building `a` but also forbids its wheels.
        assert!(!no_build.allows_all(&exception));
        assert!(!exception.allows_all(&no_build));
        assert!(no_build.allows_all(&conflict));
        assert!(exception.allows_all(&conflict));
        assert!(!conflict.allows_all(&no_build));
        assert!(!conflict.allows_all(&exception));
        assert!(BuildOptions::default().allows_all(&exception));
        assert!(!no_build.allows_all(&BuildOptions::default()));
        Ok(())
    }

    #[test]
    fn conflicting_global_defaults() -> Result<(), Error> {
        let wheel = PackageName::from_str("wheel-only")?;
        let source = PackageName::from_str("source-only")?;
        let both = PackageName::from_str("both")?;
        let other = PackageName::from_str("other")?;
        let options = BuildOptions::new(
            NoBinary::from_args(Some(true), vec![source.clone(), both.clone()]),
            NoBuild::from_args(Some(true), vec![wheel.clone(), both.clone()]),
        );

        // Each named rule overrides the opposite default.
        assert!(options.no_build_package(&wheel));
        assert!(!options.no_binary_package(&wheel));
        assert!(!options.no_build_package(&source));
        assert!(options.no_binary_package(&source));

        // Equally specific rules apply together.
        assert!(options.no_build_package(&both));
        assert!(options.no_binary_package(&both));
        assert!(options.no_build_package(&other));
        assert!(options.no_binary_package(&other));
        Ok(())
    }

    /// A requirements file can name a source-only exception to a global build ban,
    /// but it cannot override a wheel requirement for the same package.
    #[test]
    fn inherited_wheel_requirement_with_wheel_ban() -> Result<(), Error> {
        let inherited = PackageName::from_str("inherited")?;
        let explicit = PackageName::from_str("explicit")?;
        let cli = BuildOptions::new(
            NoBinary::from_args(Some(true), Vec::new()),
            NoBuild::from_args(None, vec![explicit.clone()]),
        );
        let environment = BuildOptions::new(
            NoBinary::default(),
            NoBuild::from_args(Some(true), vec![inherited.clone(), explicit.clone()]),
        );
        let settings = PipBuildOptions {
            cli,
            environment,
            ..PipBuildOptions::default()
        };
        let options = settings.resolve(
            NoBinary::from_args(None, vec![inherited.clone()]),
            NoBuild::default(),
        );
        assert!(options.no_build_package(&explicit));
        assert!(!options.no_binary_package(&explicit));
        assert!(options.no_binary_package(&inherited));
        assert!(options.no_build_package(&inherited));
        Ok(())
    }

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
            NoBuild {
                all: true,
                packages: vec![PackageName::from_str("test")?],
            },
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
