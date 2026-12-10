use std::borrow::Cow;
use std::iter::{Flatten, once};
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result};
use fs_err as fs;
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};
use same_file::is_same_file;
use tracing::debug;

use uv_configuration::{
    DependencyMode, DependencyModifierScope, DependencyModifiers, ExcludeDependency, Excludes,
    Override, Overrides,
};
use uv_distribution_filename::EggInfoFilename;
use uv_distribution_types::{
    ConfigSettings, DependencyMetadata, Diagnostic, ExtraBuildRequires, ExtraBuildVariables,
    InstalledDist, InstalledDistKind, Name, NameRequirementSpecification, PackageConfigSettings,
    Requirement, RequiresPython, UnresolvedRequirement, UnresolvedRequirementSpecification,
};
use uv_fs::Simplified;
use uv_normalize::PackageName;
use uv_pep440::{Version, VersionSpecifiers};
use uv_pep508::VersionOrUrl;
use uv_platform_tags::Tags;
use uv_pypi_types::{ResolverMarkerEnvironment, VerbatimParsedUrl};
use uv_python_interpreter::{Interpreter, PythonEnvironment};
use uv_redacted::SafeUrl;
use uv_types::InstalledPackagesProvider;
use uv_warnings::warn_user;

use crate::satisfies::{BuildSettings, RequirementSatisfaction};

/// An index over the packages installed in an environment.
///
/// Packages are indexed by both name and (for editable installs) URL.
#[derive(Debug, Clone)]
pub struct SitePackages {
    interpreter: Interpreter,
    /// The vector of all installed distributions. The `by_name` and `by_url` indices index into
    /// this vector. The vector may contain `None` values, which represent distributions that were
    /// removed from the virtual environment.
    distributions: Vec<Option<InstalledDist>>,
    /// The installed distributions, keyed by name. Although the Python runtime does not support it,
    /// it is possible to have multiple distributions with the same name to be present in the
    /// virtual environment, which we handle gracefully.
    by_name: FxHashMap<PackageName, Vec<usize>>,
    /// The installed editable distributions, keyed by URL.
    by_url: FxHashMap<SafeUrl, Vec<usize>>,
    /// Distributions outside the environment's `site-packages`, which uv never uninstalls.
    read_only: FxHashSet<usize>,
    /// Packages with a read-only copy ahead of the environment on `sys.path`, which a copy
    /// installed into the environment would not shadow.
    unshadowable: FxHashMap<PackageName, PathBuf>,
    /// Environment copies behind a read-only copy, which Python never imports but uv may remove.
    shadowed: Vec<InstalledDist>,
}

/// Where [`SitePackages`] looks for installed distributions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SitePackagesDiscovery {
    /// The environment's `site-packages` directories.
    Scheme,
    /// Every directory on the interpreter's runtime `sys.path`, where directories outside the
    /// environment's `site-packages` are read-only.
    SysPath,
}

impl SitePackages {
    /// Build an index of installed packages from the given Python environment.
    pub fn from_environment(environment: &PythonEnvironment) -> Result<Self> {
        Self::from_interpreter(environment.interpreter())
    }

    /// Build an index of installed packages from the given Python environment and discovery mode.
    pub fn from_environment_with_discovery(
        environment: &PythonEnvironment,
        discovery: SitePackagesDiscovery,
    ) -> Result<Self> {
        Self::from_interpreter_with_filter(environment.interpreter(), None, discovery)
    }

    /// Build an index of the requested installed packages from the given Python environment.
    pub fn from_environment_for_packages<'a>(
        environment: &PythonEnvironment,
        package_names: impl IntoIterator<Item = &'a PackageName>,
        discovery: SitePackagesDiscovery,
    ) -> Result<Self> {
        let package_names = package_names.into_iter().collect::<FxHashSet<_>>();
        Self::from_interpreter_with_filter(
            environment.interpreter(),
            Some(&package_names),
            discovery,
        )
    }

    /// Build an index of installed packages from the given Python executable.
    pub fn from_interpreter(interpreter: &Interpreter) -> Result<Self> {
        Self::from_interpreter_with_filter(interpreter, None, SitePackagesDiscovery::Scheme)
    }

    /// Build an index of installed packages from the given Python executable.
    fn from_interpreter_with_filter(
        interpreter: &Interpreter,
        package_names: Option<&FxHashSet<&PackageName>>,
        discovery: SitePackagesDiscovery,
    ) -> Result<Self> {
        let mut distributions: Vec<Option<InstalledDist>> = Vec::new();
        let mut by_name: FxHashMap<PackageName, Vec<usize>> = FxHashMap::default();
        let mut by_url: FxHashMap<SafeUrl, Vec<usize>> = FxHashMap::default();
        let mut read_only = FxHashSet::default();
        let mut unshadowable = FxHashMap::default();
        let mut shadowed = Vec::new();
        // The first directory that provides each package, and whether it is read-only.
        let mut providers: FxHashMap<PackageName, (usize, bool)> = FxHashMap::default();

        for (root_index, root) in site_packages_roots(interpreter, discovery)
            .into_iter()
            .enumerate()
        {
            // Read the site-packages directory.
            let site_packages = match fs::read_dir(root.path.as_ref()) {
                Ok(read_dir) => sorted_dist_like_paths(read_dir).with_context(|| {
                    format!(
                        "Failed to read site-packages directory contents: {}",
                        root.path.user_display()
                    )
                }),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    continue;
                }
                Err(err) => Err(err).context("Failed to read site-packages directory"),
            };
            let site_packages = match site_packages {
                Ok(site_packages) => site_packages,
                // `sys.path` can include zip files and directories that uv cannot read.
                Err(err) if !root.mutable => {
                    debug!("Skipping `{}`: {err}", root.path.user_display());
                    continue;
                }
                Err(err) => return Err(err),
            };

            // Index all installed packages by name.
            for path in site_packages {
                if let Some(package_names) = package_names
                    && let Some(package_name) = installed_dist_name(&path)
                    && !package_names.contains(&package_name)
                {
                    continue;
                }

                let dist_info = match InstalledDist::try_from_path(&path) {
                    Ok(Some(dist_info)) => dist_info,
                    Ok(None) => continue,
                    Err(_)
                        if path.file_name().is_some_and(|name| {
                            name.to_str().is_some_and(|name| name.starts_with('~'))
                        }) =>
                    {
                        warn_user!(
                            "Ignoring dangling temporary directory: {}",
                            path.simplified_display().cyan()
                        );
                        continue;
                    }
                    Err(_) if !root.mutable => {
                        warn_user!(
                            "Ignoring invalid distribution: {}",
                            path.simplified_display().cyan()
                        );
                        continue;
                    }
                    Err(err) => {
                        return Err(err).context(format!(
                            "Failed to read metadata from: {}",
                            path.simplified_display()
                        ));
                    }
                };

                if let Some(package_names) = package_names
                    && !package_names.contains(dist_info.name())
                {
                    continue;
                }

                // Python imports the first copy on `sys.path`, so skip read-only copies behind an
                // earlier directory and environment copies behind a read-only one. Copies across the
                // environment's own directories stay visible as duplicates.
                if let Some(&(provider, provider_read_only)) = providers.get(dist_info.name())
                    && provider != root_index
                    && (provider_read_only || !root.mutable)
                {
                    if root.mutable {
                        shadowed.push(dist_info);
                    }
                    continue;
                }
                providers
                    .entry(dist_info.name().clone())
                    .or_insert((root_index, !root.mutable));

                // Only the copy that Python imports can block an install; a read-only copy behind an
                // earlier environment copy never loads.
                if root.precedes_environment {
                    unshadowable
                        .entry(dist_info.name().clone())
                        .or_insert_with(|| path.clone());
                }

                let idx = distributions.len();
                if !root.mutable {
                    read_only.insert(idx);
                }

                // Index the distribution by name.
                by_name
                    .entry(dist_info.name().clone())
                    .or_default()
                    .push(idx);

                // Index the distribution by URL.
                if let InstalledDistKind::Url(dist) = &dist_info.kind {
                    by_url.entry(dist.url.clone()).or_default().push(idx);
                }

                // Add the distribution to the database.
                distributions.push(Some(dist_info));
            }
        }

        Ok(Self {
            interpreter: interpreter.clone(),
            distributions,
            by_name,
            by_url,
            read_only,
            unshadowable,
            shadowed,
        })
    }

    /// Returns the [`Interpreter`] used to install the packages.
    pub fn interpreter(&self) -> &Interpreter {
        &self.interpreter
    }

    /// Returns an iterator over the installed distributions.
    pub fn iter(&self) -> impl Iterator<Item = &InstalledDist> {
        self.distributions.iter().flatten()
    }

    /// Returns the installed distributions for a given package.
    pub fn get_packages(&self, name: &PackageName) -> Vec<&InstalledDist> {
        let Some(indexes) = self.by_name.get(name) else {
            return Vec::new();
        };
        indexes
            .iter()
            .flat_map(|&index| &self.distributions[index])
            .collect()
    }

    /// Remove the given packages from the index, returning all installed versions, if any.
    ///
    /// Read-only distributions stay in the index, since uv never uninstalls them.
    pub(crate) fn remove_packages(&mut self, name: &PackageName) -> Vec<InstalledDist> {
        let Some(indexes) = self.by_name.get(name) else {
            return Vec::new();
        };
        indexes
            .iter()
            .filter(|index| !self.read_only.contains(index))
            .filter_map(|index| std::mem::take(&mut self.distributions[*index]))
            .collect()
    }

    /// Returns a read-only copy of the package that precedes the environment on `sys.path`.
    pub(crate) fn unshadowable(&self, name: &PackageName) -> Option<&Path> {
        self.unshadowable.get(name).map(PathBuf::as_path)
    }

    /// Returns the remaining distributions that uv may uninstall.
    pub(crate) fn into_mutable(self) -> impl Iterator<Item = InstalledDist> {
        let Self {
            distributions,
            read_only,
            shadowed,
            ..
        } = self;
        distributions
            .into_iter()
            .enumerate()
            .filter(move |(index, _)| !read_only.contains(index))
            .filter_map(|(_, dist)| dist)
            .chain(shadowed)
    }

    /// Returns the distributions installed from the given URL, if any.
    pub fn get_urls(&self, url: &SafeUrl) -> Vec<&InstalledDist> {
        let Some(indexes) = self.by_url.get(url) else {
            return Vec::new();
        };
        indexes
            .iter()
            .flat_map(|&index| &self.distributions[index])
            .collect()
    }

    /// Returns `true` if there are any installed packages.
    pub(crate) fn any(&self) -> bool {
        self.distributions.iter().any(Option::is_some)
    }

    /// Validate the installed packages in the virtual environment.
    pub fn diagnostics(
        &self,
        markers: &ResolverMarkerEnvironment,
        tags: &Tags,
        dependency_metadata: &DependencyMetadata,
    ) -> Result<Vec<SitePackagesDiagnostic>> {
        let mut diagnostics = Vec::new();
        let python_requirement =
            RequiresPython::greater_than_equal_version(markers.python_full_version());

        for (package, indexes) in &self.by_name {
            let mut distributions = indexes.iter().flat_map(|index| &self.distributions[*index]);

            // Find the installed distribution for the given package.
            let Some(distribution) = distributions.next() else {
                continue;
            };

            if let Some(conflict) = distributions.next() {
                // There are multiple installed distributions for the same package.
                diagnostics.push(SitePackagesDiagnostic::DuplicatePackage {
                    package: package.clone(),
                    paths: std::iter::once(distribution.install_path().to_owned())
                        .chain(std::iter::once(conflict.install_path().to_owned()))
                        .chain(distributions.map(|dist| dist.install_path().to_owned()))
                        .collect(),
                });
                continue;
            }

            for index in indexes {
                let Some(distribution) = &self.distributions[*index] else {
                    continue;
                };

                // Determine the dependencies for the given package.
                let metadata = if let Some(metadata) =
                    dependency_metadata.get(package, Some(distribution.version()))
                {
                    Cow::Owned(metadata)
                } else {
                    let Ok(metadata) = distribution.read_metadata() else {
                        diagnostics.push(SitePackagesDiagnostic::MetadataUnavailable {
                            package: package.clone(),
                            path: distribution.install_path().to_owned(),
                        });
                        continue;
                    };
                    Cow::Borrowed(metadata)
                };

                // Ignore Python upper bounds, as we do during resolution.
                if let Some(requires_python) = metadata.requires_python.as_ref()
                    && !python_requirement.is_contained_by(requires_python)
                {
                    diagnostics.push(SitePackagesDiagnostic::IncompatiblePythonVersion {
                        package: package.clone(),
                        version: self.interpreter.python_version().clone(),
                        requires_python: requires_python.clone(),
                    });
                }

                // Verify that the package is compatible with the current tags.
                match distribution.read_tags() {
                    Ok(Some(wheel_tags)) => {
                        if !wheel_tags.is_compatible(tags) {
                            // TODO(charlie): Show the expanded tag hint, that explains _why_ it doesn't match.
                            diagnostics.push(SitePackagesDiagnostic::IncompatiblePlatform {
                                package: package.clone(),
                            });
                        }
                    }
                    Ok(None) => {}
                    Err(_) => {
                        diagnostics.push(SitePackagesDiagnostic::TagsUnavailable {
                            package: package.clone(),
                            path: distribution.install_path().to_owned(),
                        });
                    }
                }

                // Verify that the dependencies are installed.
                for dependency in &metadata.requires_dist {
                    if !dependency.evaluate_markers(markers, &[]) {
                        continue;
                    }

                    let installed = self.get_packages(&dependency.name);
                    match installed.as_slice() {
                        [] => {
                            // No version installed.
                            diagnostics.push(SitePackagesDiagnostic::MissingDependency {
                                package: package.clone(),
                                requirement: dependency.clone(),
                            });
                        }
                        [installed] => {
                            match &dependency.version_or_url {
                                None | Some(VersionOrUrl::Url(_)) => {
                                    // Nothing to do (accept any installed version).
                                }
                                Some(VersionOrUrl::VersionSpecifier(version_specifier)) => {
                                    // The installed version doesn't satisfy the requirement.
                                    if !version_specifier.contains(installed.version()) {
                                        diagnostics.push(
                                            SitePackagesDiagnostic::IncompatibleDependency {
                                                package: package.clone(),
                                                version: installed.version().clone(),
                                                requirement: dependency.clone(),
                                            },
                                        );
                                    }
                                }
                            }
                        }
                        _ => {
                            // There are multiple installed distributions for the same package.
                        }
                    }
                }
            }
        }

        Ok(diagnostics)
    }

    /// Returns if the installed packages satisfy the given requirements, including transitive
    /// dependencies when requested by [`DependencyMode`].
    pub fn satisfies_spec(
        &self,
        requirements: &[UnresolvedRequirementSpecification],
        constraints: &[NameRequirementSpecification],
        overrides: &[UnresolvedRequirementSpecification],
        override_dependencies: &[Override<Requirement>],
        exclude_dependencies: &[ExcludeDependency],
        dependency_metadata: &DependencyMetadata,
        dependency_mode: DependencyMode,
        installation: InstallationStrategy,
        markers: &ResolverMarkerEnvironment,
        tags: &Tags,
        config_settings: &ConfigSettings,
        config_settings_package: &PackageConfigSettings,
        extra_build_requires: &ExtraBuildRequires,
        extra_build_variables: &ExtraBuildVariables,
    ) -> Result<SatisfiesResult<UnresolvedRequirement>> {
        // First, map all unnamed requirements to named requirements.
        let requirements = {
            let mut named = Vec::with_capacity(requirements.len());
            for requirement in requirements {
                match &requirement.requirement {
                    UnresolvedRequirement::Named(requirement) => {
                        named.push(Cow::Borrowed(requirement));
                    }
                    UnresolvedRequirement::Unnamed(requirement) => {
                        match self.get_urls(requirement.url.verbatim.raw()).as_slice() {
                            [] => {
                                return Ok(SatisfiesResult::Unsatisfied(
                                    UnresolvedRequirement::Unnamed(requirement.clone()),
                                ));
                            }
                            [distribution] => {
                                let requirement = uv_pep508::Requirement {
                                    name: distribution.name().clone(),
                                    version_or_url: Some(VersionOrUrl::Url(
                                        requirement.url.clone(),
                                    )),
                                    marker: requirement.marker,
                                    extras: requirement.extras.clone(),
                                    origin: requirement.origin.clone(),
                                };
                                named.push(Cow::Owned(Requirement::from(requirement)));
                            }
                            _ => {
                                return Ok(SatisfiesResult::Unsatisfied(
                                    UnresolvedRequirement::Unnamed(requirement.clone()),
                                ));
                            }
                        }
                    }
                }
            }
            named
        };

        // Second, map all overrides to named requirements. We assume that all overrides are
        // relevant.
        let overrides = {
            let mut named = Vec::with_capacity(overrides.len());
            for requirement in overrides {
                match &requirement.requirement {
                    UnresolvedRequirement::Named(requirement) => {
                        named.push(Cow::Borrowed(requirement));
                    }
                    UnresolvedRequirement::Unnamed(requirement) => {
                        match self.get_urls(requirement.url.verbatim.raw()).as_slice() {
                            [] => {
                                return Ok(SatisfiesResult::Unsatisfied(
                                    UnresolvedRequirement::Unnamed(requirement.clone()),
                                ));
                            }
                            [distribution] => {
                                let requirement = uv_pep508::Requirement {
                                    name: distribution.name().clone(),
                                    version_or_url: Some(VersionOrUrl::Url(
                                        requirement.url.clone(),
                                    )),
                                    marker: requirement.marker,
                                    extras: requirement.extras.clone(),
                                    origin: requirement.origin.clone(),
                                };
                                named.push(Cow::Owned(Requirement::from(requirement)));
                            }
                            _ => {
                                return Ok(SatisfiesResult::Unsatisfied(
                                    UnresolvedRequirement::Unnamed(requirement.clone()),
                                ));
                            }
                        }
                    }
                }
            }
            named
        };

        let overrides = Overrides::from_entries(
            override_dependencies
                .iter()
                .cloned()
                .chain(
                    overrides
                        .iter()
                        .map(Cow::as_ref)
                        .cloned()
                        .map(Override::Requirement),
                )
                .collect(),
        )?;
        let excludes = Excludes::from_entries(exclude_dependencies.iter().cloned());

        let modifiers = DependencyModifiers::new(overrides, excludes);

        match self.satisfies_requirements(
            requirements.iter().map(Cow::as_ref),
            constraints.iter().map(|constraint| &constraint.requirement),
            &modifiers,
            dependency_metadata,
            dependency_mode,
            installation,
            markers,
            tags,
            Some(BuildSettings {
                config_settings,
                config_settings_package,
                extra_build_requires,
                extra_build_variables,
            }),
        )? {
            SatisfiesResult::Fresh {
                recursive_requirements,
            } => Ok(SatisfiesResult::Fresh {
                recursive_requirements,
            }),
            SatisfiesResult::Unsatisfied(requirement) => Ok(SatisfiesResult::Unsatisfied(
                UnresolvedRequirement::Named(requirement),
            )),
        }
    }

    /// Like [`SitePackages::satisfies_spec`], but with resolved names for all requirements.
    ///
    /// If `build_settings` is `None`, accept installed distributions regardless of their build settings.
    pub fn satisfies_requirements<'a, 'b>(
        &self,
        requirements: impl Iterator<Item = &'a Requirement>,
        constraints: impl Iterator<Item = &'b Requirement>,
        modifiers: &DependencyModifiers,
        dependency_metadata: &DependencyMetadata,
        dependency_mode: DependencyMode,
        installation: InstallationStrategy,
        markers: &ResolverMarkerEnvironment,
        tags: &Tags,
        build_settings: Option<BuildSettings<'_>>,
    ) -> Result<SatisfiesResult<Requirement>> {
        // Collect the constraints by package name.
        let constraints: FxHashMap<&PackageName, Vec<&Requirement>> =
            constraints.fold(FxHashMap::default(), |mut constraints, constraint| {
                constraints
                    .entry(&constraint.name)
                    .or_default()
                    .push(constraint);
                constraints
            });
        let mut stack = Vec::with_capacity(requirements.size_hint().0);
        let mut seen =
            FxHashSet::with_capacity_and_hasher(requirements.size_hint().0, FxBuildHasher);

        // Add the direct requirements to the queue.
        for requirement in requirements.flat_map(|requirement| {
            modifiers.apply(DependencyModifierScope::Global, once(requirement))
        }) {
            if requirement.evaluate_markers(Some(markers), &[]) {
                let requirement = requirement.into_owned();
                if seen.insert(requirement.clone()) {
                    stack.push(requirement);
                }
            }
        }

        // Verify that all non-editable requirements are met.
        while let Some(requirement) = stack.pop() {
            let name = &requirement.name;
            let installed = self.get_packages(name);
            match installed.as_slice() {
                [] => {
                    // The package isn't installed.
                    return Ok(SatisfiesResult::Unsatisfied(requirement));
                }
                [distribution] => {
                    // Requirements were filtered with the parent extras before entering the stack.
                    match RequirementSatisfaction::check(
                        name,
                        distribution,
                        &requirement.source,
                        None,
                        installation,
                        tags,
                        build_settings,
                    ) {
                        RequirementSatisfaction::Mismatch
                        | RequirementSatisfaction::OutOfDate
                        | RequirementSatisfaction::CacheInvalid => {
                            return Ok(SatisfiesResult::Unsatisfied(requirement));
                        }
                        RequirementSatisfaction::Satisfied => {}
                    }

                    // Validate that the installed version satisfies the constraints.
                    for constraint in constraints.get(name).into_iter().flatten() {
                        if constraint.evaluate_markers(Some(markers), &[]) {
                            match RequirementSatisfaction::check(
                                name,
                                distribution,
                                &constraint.source,
                                None,
                                installation,
                                tags,
                                build_settings,
                            ) {
                                RequirementSatisfaction::Mismatch
                                | RequirementSatisfaction::OutOfDate
                                | RequirementSatisfaction::CacheInvalid => {
                                    return Ok(SatisfiesResult::Unsatisfied((*constraint).clone()));
                                }
                                RequirementSatisfaction::Satisfied => {}
                            }
                        }
                    }

                    // With `--no-deps`, only the requested requirements and their constraints
                    // need to be satisfied. Avoid reading metadata for dependencies that the
                    // resolver would not include either.
                    if dependency_mode.is_direct() {
                        continue;
                    }

                    // Recurse into the dependencies.
                    let metadata = if let Some(metadata) =
                        dependency_metadata.get(name, Some(distribution.version()))
                    {
                        Cow::Owned(metadata)
                    } else {
                        Cow::Borrowed(distribution.read_metadata().with_context(|| {
                            format!("Failed to read metadata for: {distribution}")
                        })?)
                    };

                    // Add the dependencies to the queue.
                    let dependencies = metadata
                        .requires_dist
                        .iter()
                        .cloned()
                        .map(Requirement::from)
                        .collect::<Vec<_>>();
                    for dependency in modifiers.apply(
                        DependencyModifierScope::Package(name, distribution.version()),
                        &dependencies,
                    ) {
                        if dependency.evaluate_markers(Some(markers), &requirement.extras) {
                            let dependency = dependency.into_owned();
                            if seen.insert(dependency.clone()) {
                                stack.push(dependency);
                            }
                        }
                    }
                }
                _ => {
                    // There are multiple installed distributions for the same package.
                    return Ok(SatisfiesResult::Unsatisfied(requirement));
                }
            }
        }

        Ok(SatisfiesResult::Fresh {
            recursive_requirements: seen,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallationStrategy {
    /// A permissive installation strategy, which accepts existing installations even if the source
    /// type differs, as in the `pip` and `uv pip` CLIs.
    ///
    /// In this strategy, packages that are already installed in the environment may be reused if
    /// they implicitly match the requirements. For example, if the user installs `./path/to/idna`,
    /// then runs `uv pip install anyio` (which depends on `idna`), the existing `idna` installation
    /// will be reused if its version matches the requirement, even though it was installed from a
    /// path and is being implicitly requested from a registry.
    Permissive,

    /// A strict installation strategy, which requires that existing installations match the source
    /// type, as in the `uv sync` CLI.
    ///
    /// This strategy enforces that the installation source must match the requirement source.
    /// It prevents reusing packages that were installed from different sources, ensuring
    /// declarative and reproducible environments.
    Strict,
}

/// Whether all requirements are already satisfied for the requested [`DependencyMode`].
#[derive(Debug)]
pub enum SatisfiesResult<T> {
    /// All requirements are satisfied, including transitive dependencies when requested.
    Fresh {
        /// The set of all requirements checked, including the transitive closure when requested.
        recursive_requirements: FxHashSet<Requirement>,
    },
    /// We found an unsatisfied requirement. Since we exit early, we only know about the first
    /// unsatisfied requirement.
    Unsatisfied(T),
}

/// Infer the package name from an installed distribution path without reading its metadata.
///
/// Returns `None` when the name cannot safely be derived from the filename alone.
fn installed_dist_name(path: &Path) -> Option<PackageName> {
    let extension = path.extension()?.to_str()?;
    let file_stem = path.file_stem()?.to_str()?;

    match extension {
        "dist-info" => {
            let (name, version) = file_stem.split_once('-')?;
            Version::from_str(version).ok()?;
            PackageName::from_str(name).ok()
        }
        "egg-info" => {
            let filename = EggInfoFilename::parse(file_stem).ok()?;
            filename.version?;
            Some(filename.name)
        }
        // Legacy editables require reading metadata to determine their package name.
        _ => None,
    }
}

impl IntoIterator for SitePackages {
    type Item = InstalledDist;
    type IntoIter = Flatten<std::vec::IntoIter<Option<InstalledDist>>>;

    fn into_iter(self) -> Self::IntoIter {
        self.distributions.into_iter().flatten()
    }
}

/// A directory to scan for installed distributions.
struct Root<'a> {
    path: Cow<'a, Path>,
    /// Whether the directory is one of the environment's `site-packages`, which uv may modify.
    mutable: bool,
    /// Whether a read-only directory comes before the environment on `sys.path`, so its packages
    /// take precedence over copies installed into the environment.
    precedes_environment: bool,
}

/// Returns the directories to scan, in import order.
fn site_packages_roots(
    interpreter: &Interpreter,
    discovery: SitePackagesDiscovery,
) -> Vec<Root<'_>> {
    let environment = interpreter.site_packages().collect::<Vec<_>>();
    let sys_path = match discovery {
        SitePackagesDiscovery::Scheme => None,
        // A broken `sitecustomize` or `.pth` file must not fail every `uv pip` command; fall back
        // to the environment's own directories, as without the preview.
        SitePackagesDiscovery::SysPath => match interpreter.runtime_sys_path() {
            Ok(sys_path) => sys_path,
            Err(err) => {
                warn_user!(
                    "Failed to query `sys.path`; only the environment's own packages are visible: {err}"
                );
                None
            }
        },
    };
    let Some(sys_path) = sys_path else {
        return environment
            .into_iter()
            .map(|path| Root {
                path,
                mutable: true,
                precedes_environment: false,
            })
            .collect();
    };

    let same = |a: &Path, b: &Path| a == b || is_same_file(a, b).unwrap_or(false);
    let mut roots: Vec<Root> = Vec::new();
    for path in sys_path {
        if roots.iter().any(|root| same(&root.path, &path)) {
            continue;
        }
        let environment_dir = environment.iter().find(|root| same(root, &path)).cloned();
        roots.push(Root {
            mutable: environment_dir.is_some(),
            path: environment_dir.unwrap_or(Cow::Owned(path)),
            precedes_environment: false,
        });
    }
    if let Some(last) = roots.iter().rposition(|root| root.mutable) {
        for root in &mut roots[..last] {
            root.precedes_environment = !root.mutable;
        }
    }
    // Scan environment directories missing from `sys.path` too, so uv still sees what it owns.
    for path in environment {
        if !roots.iter().any(|root| same(&root.path, &path)) {
            roots.push(Root {
                path,
                mutable: true,
                precedes_environment: false,
            });
        }
    }
    roots
}

fn sorted_dist_like_paths(read_dir: fs::ReadDir) -> Result<Vec<PathBuf>, std::io::Error> {
    let mut paths = read_dir
        .filter_map(|read_dir| match read_dir {
            Ok(entry) => match entry.file_type() {
                Ok(file_type) => (file_type.is_dir()
                    || entry
                        .path()
                        .extension()
                        .is_some_and(|ext| ext == "egg-link" || ext == "egg-info"))
                .then_some(Ok(entry.path())),
                Err(err) => Some(Err(err)),
            },
            Err(err) => Some(Err(err)),
        })
        .collect::<Result<Vec<_>, std::io::Error>>()?;
    paths.sort_unstable();
    Ok(paths)
}

#[derive(Debug)]
pub enum SitePackagesDiagnostic {
    MetadataUnavailable {
        /// The package that is missing metadata.
        package: PackageName,
        /// The path to the package.
        path: PathBuf,
    },
    TagsUnavailable {
        /// The package that is missing tags.
        package: PackageName,
        /// The path to the package.
        path: PathBuf,
    },
    IncompatiblePythonVersion {
        /// The package that requires a different version of Python.
        package: PackageName,
        /// The version of Python that is installed.
        version: Version,
        /// The version of Python that is required.
        requires_python: VersionSpecifiers,
    },
    IncompatiblePlatform {
        /// The package that was built for a different platform.
        package: PackageName,
    },
    MissingDependency {
        /// The package that is missing a dependency.
        package: PackageName,
        /// The dependency that is missing.
        requirement: uv_pep508::Requirement<VerbatimParsedUrl>,
    },
    IncompatibleDependency {
        /// The package that has an incompatible dependency.
        package: PackageName,
        /// The version of the package that is installed.
        version: Version,
        /// The dependency that is incompatible.
        requirement: uv_pep508::Requirement<VerbatimParsedUrl>,
    },
    DuplicatePackage {
        /// The package that has multiple installed distributions.
        package: PackageName,
        /// The installed versions of the package.
        paths: Vec<PathBuf>,
    },
}

impl Diagnostic for SitePackagesDiagnostic {
    /// Convert the diagnostic into a user-facing message.
    fn message(&self) -> String {
        match self {
            Self::MetadataUnavailable { package, path } => format!(
                "The package `{package}` is broken or incomplete (unable to read `METADATA`). Consider recreating the virtualenv, or removing the package directory at: {}.",
                path.display(),
            ),
            Self::TagsUnavailable { package, path } => format!(
                "The package `{package}` is broken or incomplete (unable to read `WHEEL` file). Consider recreating the virtualenv, or removing the package directory at: {}.",
                path.display(),
            ),
            Self::IncompatiblePythonVersion {
                package,
                version,
                requires_python,
            } => format!(
                "The package `{package}` requires Python {requires_python}, but `{version}` is installed"
            ),
            Self::IncompatiblePlatform { package } => {
                format!("The package `{package}` was built for a different platform")
            }
            Self::MissingDependency {
                package,
                requirement,
            } => {
                format!("The package `{package}` requires `{requirement}`, but it's not installed")
            }
            Self::IncompatibleDependency {
                package,
                version,
                requirement,
            } => format!(
                "The package `{package}` requires `{requirement}`, but `{version}` is installed"
            ),
            Self::DuplicatePackage { package, paths } => {
                let mut paths = paths.clone();
                paths.sort();
                format!(
                    "The package `{package}` has multiple installed distributions: {}",
                    paths.iter().fold(String::new(), |acc, path| acc
                        + &format!("\n  - {}", path.display()))
                )
            }
        }
    }

    /// Returns `true` if the [`PackageName`] is involved in this diagnostic.
    fn includes(&self, name: &PackageName) -> bool {
        match self {
            Self::MetadataUnavailable { package, .. } => name == package,
            Self::TagsUnavailable { package, .. } => name == package,
            Self::IncompatiblePythonVersion { package, .. } => name == package,
            Self::IncompatiblePlatform { package } => name == package,
            Self::MissingDependency { package, .. } => name == package,
            Self::IncompatibleDependency {
                package,
                requirement,
                ..
            } => name == package || &requirement.name == name,
            Self::DuplicatePackage { package, .. } => name == package,
        }
    }
}

impl InstalledPackagesProvider for SitePackages {
    fn iter(&self) -> impl Iterator<Item = &InstalledDist> {
        self.iter()
    }

    fn get_packages(&self, name: &PackageName) -> Vec<&InstalledDist> {
        self.get_packages(name)
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use anyhow::Result;
    #[cfg(unix)]
    use indoc::{formatdoc, indoc};
    #[cfg(unix)]
    use uv_cache::Cache;
    #[cfg(unix)]
    use uv_distribution_types::Name;
    #[cfg(unix)]
    use uv_python_interpreter::Interpreter;

    #[cfg(unix)]
    use super::SitePackages;
    use super::sorted_dist_like_paths;

    #[test]
    fn sorted_dist_like_paths_filters_and_sorts() -> Result<()> {
        let site_packages = tempfile::tempdir()?;
        fs_err::create_dir(site_packages.path().join("z_package-1.0.0.dist-info"))?;
        fs_err::create_dir(site_packages.path().join("a_package"))?;
        fs_err::write(site_packages.path().join("editable.egg-link"), "")?;
        fs_err::write(site_packages.path().join("module.py"), "")?;
        fs_err::write(site_packages.path().join("metadata.egg-info"), "")?;

        let paths = sorted_dist_like_paths(fs_err::read_dir(site_packages.path())?)?;
        let names = paths
            .iter()
            .filter_map(|path| path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert_eq!(
            names,
            vec![
                "a_package".to_string(),
                "editable.egg-link".to_string(),
                "metadata.egg-info".to_string(),
                "z_package-1.0.0.dist-info".to_string(),
            ]
        );

        Ok(())
    }

    /// A missing `purelib` directory must not prevent indexing an existing, distinct `platlib`.
    #[cfg(unix)]
    #[tokio::test]
    async fn site_packages_scans_platlib_when_purelib_is_missing() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let purelib = temp_dir.path().join("purelib");
        let platlib = temp_dir.path().join("platlib");
        let dist_info = platlib.join("demo-1.0.dist-info");
        fs_err::create_dir_all(&dist_info)?;
        fs_err::write(
            dist_info.join("METADATA"),
            indoc! {"
                Metadata-Version: 2.1
                Name: demo
                Version: 1.0
            "},
        )?;

        let executable = temp_dir.path().join("python");
        let json = r#"{
            "result": "success",
            "file_inputs": [],
            "os": {"name": "manylinux", "major": 2, "minor": 38},
            "arch": "x86_64",
            "cpu_info": {"unavailable": "Mock interpreter has no CPU data"},
            "manylinux_compatible": true,
            "standalone": false,
            "markers": {
                "implementation_name": "cpython",
                "implementation_version": "3.12.0",
                "os_name": "posix",
                "platform_machine": "x86_64",
                "platform_python_implementation": "CPython",
                "platform_release": "6.5.0",
                "platform_system": "Linux",
                "platform_version": "test",
                "python_full_version": "3.12.0",
                "python_version": "3.12",
                "sys_platform": "linux"
            },
            "sys_base_exec_prefix": "/python",
            "sys_base_prefix": "/python",
            "sys_prefix": "/python",
            "sys_executable": "{EXECUTABLE}",
            "sys_path": [],
            "site_packages": [],
            "stdlib": "/python/lib/python3.12",
            "extension_suffixes": [".cpython-312-x86_64-linux-gnu.so", ".abi3.so", ".so"],
            "scheme": {
                "data": "/python",
                "include": "/python/include",
                "platlib": "{PLATLIB}",
                "purelib": "{PURELIB}",
                "scripts": "/python/bin"
            },
            "virtualenv": {
                "data": "",
                "include": "include",
                "platlib": "lib64/python3.12/site-packages",
                "purelib": "lib/python3.12/site-packages",
                "scripts": "bin"
            },
            "pointer_size": "64",
            "gil_disabled": false,
            "debug_enabled": false
        }"#
        .replace("{EXECUTABLE}", &executable.to_string_lossy())
        .replace("{PLATLIB}", &platlib.to_string_lossy())
        .replace("{PURELIB}", &purelib.to_string_lossy());
        fs_err::write(
            &executable,
            formatdoc! {"
                #!/bin/sh
                echo '{json}'
            "},
        )?;
        fs_err::set_permissions(&executable, PermissionsExt::from_mode(0o770))?;

        let cache = Cache::temp()?.init().await?;
        let interpreter = Interpreter::query(&executable, &cache)?;
        let site_packages = SitePackages::from_interpreter(&interpreter)?;

        assert_eq!(
            site_packages
                .iter()
                .map(|distribution| distribution.name().as_ref())
                .collect::<Vec<_>>(),
            ["demo"]
        );

        Ok(())
    }
}
