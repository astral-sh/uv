use uv_normalize::PackageName;

#[derive(Debug, Default, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub enum NoSources {
    /// Use `tool.uv.sources` when resolving dependencies.
    #[default]
    None,

    /// Ignore `tool.uv.sources` when resolving dependencies for all packages.
    All,

    /// Ignore `tool.uv.sources` for all packages except the specified ones.
    AllExcept(Vec<PackageName>),

    /// Ignore `tool.uv.sources` when resolving dependencies for specific packages.
    Packages(Vec<PackageName>),
}

impl NoSources {
    /// A package named by `--sources-package` takes precedence over both global and
    /// package-specific exclusions.
    pub fn from_args(
        no_sources: Option<bool>,
        mut no_sources_package: Vec<PackageName>,
        sources_package: Vec<PackageName>,
    ) -> Self {
        match no_sources {
            Some(true) => Self::all_except(sources_package),
            Some(false) => Self::None,
            None => {
                no_sources_package.retain(|name| !sources_package.contains(name));
                if no_sources_package.is_empty() {
                    Self::None
                } else {
                    Self::Packages(no_sources_package)
                }
            }
        }
    }

    fn all_except(packages: Vec<PackageName>) -> Self {
        if packages.is_empty() {
            Self::All
        } else {
            Self::AllExcept(packages)
        }
    }

    /// Returns `true` if all sources should be ignored.
    pub fn all(&self) -> bool {
        matches!(self, Self::All)
    }

    /// Returns `true` if sources should be ignored for the given package.
    pub fn for_package(&self, package_name: &PackageName) -> bool {
        match self {
            Self::None => false,
            Self::All => true,
            Self::AllExcept(packages) => !packages.contains(package_name),
            Self::Packages(packages) => packages.contains(package_name),
        }
    }

    /// Combine a set of [`NoSources`] values.
    #[must_use]
    pub fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::None, other) | (other, Self::None) => other,
            (Self::All, _) | (_, Self::All) => Self::All,
            (Self::AllExcept(mut packages), other) | (other, Self::AllExcept(mut packages)) => {
                packages.retain(|name| !other.for_package(name));
                Self::all_except(packages)
            }
            (Self::Packages(mut a), Self::Packages(b)) => {
                a.extend(b);
                Self::Packages(a)
            }
        }
    }

    /// Returns `true` if all sources are allowed.
    pub fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }
}
