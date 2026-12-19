use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::error::Error;
use std::fmt::{Debug, Display, Write as _};
use std::io;
use std::iter;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, LazyLock};

use itertools::Itertools;
use jiff::Timestamp;
use owo_colors::OwoColorize;
use petgraph::graph::NodeIndex;
use petgraph::visit::EdgeRef;
use rustc_hash::{FxHashMap, FxHashSet};
use tracing::{debug, instrument, trace};

use uv_cache_key::GitUpstreamUrl;
use uv_configuration::{
    BuildOptions, Constraints, DependencyGroupsWithDefaults, DependencyModifierScope,
    DependencyModifiers, ExcludeDependency, ExcludeNewer, ExcludeNewerPackage, Excludes,
    ExtrasSpecificationWithDefaults, ForkStrategy, IndexStrategy, InstallTarget, NoSources,
    NormalizedConstraints, NormalizedExcludes, NormalizedOverrideEntries, NormalizedRequirements,
    Override, Overrides, PackageOverride, Prerelease, PrereleaseMode, PrereleasePackage,
    ResolutionMode, ScopedOverrideSourceError, Upgrade,
};
use uv_distribution::{
    DistributionDatabase, FlatRequiresDist, Metadata as DistributionMetadata, RequiresDist,
};
use uv_distribution_filename::{
    BuildTag, DistExtension, ExtensionError, SourceDistExtension, WheelFilename,
};
use uv_distribution_types::{
    ArchiveHashOptions, BuiltDist, CanonicalFileLocation, DependencyMetadata, DirectUrlBuiltDist,
    DirectUrlSourceDist, DirectorySourceDist, Dist, ExcludeNewerOverride, ExcludeNewerSpan,
    ExcludeNewerValue, ExpectedHashes, FileLocation, FirstParty, GitDirectorySourceDist,
    GitPathBuiltDist, GitPathSourceDist, Identifier, IndexFormat, IndexLocations, IndexMetadata,
    IndexUrl, MinimumLibcVersion, Name, NameRequirementSpecification, PYPI_URL, PathBuiltDist,
    PathSourceDist, RegistryBuiltDist, RegistryBuiltWheel, RegistrySourceDist, RemoteSource,
    Requirement, RequirementSource, RequiresPython, ResolvedDist, SimplifiedMarkerTree,
    StaticMetadata, ToUrlError, UrlString, VersionId,
};
use uv_errors::{Hinted, Hints};
use uv_fs::{PortablePath, PortablePathBuf, Simplified, normalize_path, try_relative_to_if};
use uv_git::{RepositoryReference, ResolvedRepositoryReference};
use uv_git_types::{GitLfs, GitOid, GitReference, GitUrl, GitUrlParseError};
use uv_macros::DebugNoInline;
use uv_normalize::{DEV_DEPENDENCIES, DefaultGroups, ExtraName, GroupName, PackageName};
use uv_pep440::{Version, VersionSpecifiers};
use uv_pep508::{
    MarkerEnvironment, MarkerTree, Scheme, VerbatimUrl, VerbatimUrlError, split_scheme,
};
use uv_platform_tags::{
    AbiTag, IncompatibleTag, LanguageTag, PlatformTag, TagCompatibility, TagPriority, Tags,
};
use uv_preview::PreviewFeature;
use uv_pypi_types::{
    ConflictItem, ConflictKindRef, ConflictSet, Conflicts, HashAlgorithm, HashDigest, HashDigests,
    ParsedArchiveUrl, ParsedGitDirectoryUrl, ParsedGitPathUrl, PyProjectToml,
};
use uv_redacted::{SafeUrl, SafeUrlError};
use uv_resolver_types::{
    AnnotatedDist, ConflictMarker, DistributionMetadataIndex, MetadataResponse, PackageRole,
    ResolutionGraphNode, ResolverOutput, UniversalMarker,
};
use uv_small_str::SmallString;
use uv_types::{BuildContext, HashStrategy};
use uv_warnings::{warn_user_once, warn_user_once_with_chain};
use uv_workspace::dependency_groups::{DependencyGroupError, FlatDependencyGroups};
use uv_workspace::{Editability, WorkspaceMember};

pub use crate::lock::deserialize::Error as CanonicalLockError;
pub use crate::lock::export::RequirementsTxtExport;
pub use crate::lock::export::{
    Metadata, PylockToml, PylockTomlError, PylockTomlErrorKind, PythonReport, cyclonedx_json,
};
pub use crate::lock::hash_error::LockHashError;
use crate::lock::inputs::ManifestFilter;
pub use crate::lock::installable::{Installable, InstallableRootKind};
pub use crate::lock::map::PackageMap;
pub use crate::lock::tree::{TreeDisplay, TreeJsonTarget};

use self::requirements::{RequirementNormalizer, normalize_collection, normalize_requirement};
use self::versions::VersionChecker;

mod deserialize;
pub(crate) mod export;
mod hash_error;
mod inputs;
mod installable;
mod map;
mod requirements;
mod serialize;
mod tree;
mod versions;
#[cfg(test)]
mod windows_emulation_tests;

/// The current version of the lockfile format.
const VERSION: u32 = 1;

/// A lockfile requires a preview that is unavailable in the current configuration.
#[derive(Debug, thiserror::Error)]
#[error("{reason}")]
pub struct LockPreviewError {
    reason: PreviewRequirement,
    /// The preview header was readable, but the full lockfile failed to deserialize.
    unreadable: bool,
}

#[derive(Debug, thiserror::Error)]
enum PreviewRequirement {
    #[error(
        "The lockfile requires {}: `{}`",
        if .0.len() == 1 { "an unknown preview feature" } else { "unknown preview features" },
        .0.join("`, `")
    )]
    Unknown(Vec<String>),
    #[error("The lockfile requires preview features that are not enabled: `{}`", .0.join("`, `"))]
    Disabled(Vec<String>),
}

impl uv_errors::Hinted for LockPreviewError {
    fn hints(&self) -> uv_errors::Hints<'_> {
        let regenerate = if self.unreadable {
            "run `uv sync --refresh --upgrade` to regenerate the lockfile without the locked hashes"
        } else {
            "run `uv sync --refresh` to regenerate the lockfile"
        };
        uv_errors::Hints::from(match &self.reason {
            PreviewRequirement::Unknown(_) => format!(
                "Upgrade to a version of uv that supports the required preview features, or {regenerate}."
            ),
            PreviewRequirement::Disabled(features) => format!(
                "Pass `--preview-features {}` to use this lockfile, or {regenerate}.",
                features.join(",")
            ),
        })
    }
}

/// An error returned when parsing a lockfile.
#[derive(Debug, thiserror::Error)]
pub enum LockParseError {
    #[error(transparent)]
    Preview(#[from] LockPreviewError),

    /// The lockfile uses an unsupported schema version.
    #[error("unsupported lockfile schema version (v{version}, but only v{supported} is supported)")]
    UnsupportedVersion { supported: u32, version: u32 },

    /// The lockfile cannot be parsed and uses an unsupported schema version.
    #[error(
        "failed to parse lockfile using an unsupported schema version (v{version}, but only v{supported} is supported)"
    )]
    UnparsableVersion {
        supported: u32,
        version: u32,
        #[source]
        source: toml::de::Error,
    },

    /// The lockfile is not valid TOML or cannot be deserialized.
    #[error(transparent)]
    Toml(#[from] toml::de::Error),
}

/// The current revision of the lockfile format.
///
/// Version 1 revisions:
/// - 0: The original format; a missing `revision` is read as 0.
/// - 1: Record `provides-extras` and empty dependency group metadata.
/// - 2: Record distribution upload times.
/// - 3: Record package-specific `exclude-newer` values.
/// - 4: Support omitting package declaration metadata and record empty extras and groups.
/// - 5: Record default groups and dependency group metadata for workspace members and roots.
const REVISION: u32 = 5;

/// The first lockfile revision that records default groups for workspace members and roots.
const DEFAULT_GROUPS_REVISION: u32 = 5;

/// The first lockfile revision that records workspace member dependency group metadata.
const MEMBER_GROUP_METADATA_REVISION: u32 = 5;

static LINUX_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let pep508 = MarkerTree::from_str("os_name == 'posix' and sys_platform == 'linux'").unwrap();
    UniversalMarker::new(pep508, ConflictMarker::TRUE)
});
static WINDOWS_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let pep508 = MarkerTree::from_str("os_name == 'nt' and sys_platform == 'win32'").unwrap();
    UniversalMarker::new(pep508, ConflictMarker::TRUE)
});
static MAC_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let pep508 = MarkerTree::from_str("os_name == 'posix' and sys_platform == 'darwin'").unwrap();
    UniversalMarker::new(pep508, ConflictMarker::TRUE)
});
static ANDROID_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let pep508 = MarkerTree::from_str("sys_platform == 'android'").unwrap();
    UniversalMarker::new(pep508, ConflictMarker::TRUE)
});
static ARM_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let pep508 =
        MarkerTree::from_str("platform_machine == 'aarch64' or platform_machine == 'arm64' or platform_machine == 'ARM64'")
            .unwrap();
    UniversalMarker::new(pep508, ConflictMarker::TRUE)
});
static X86_64_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let pep508 =
        MarkerTree::from_str("platform_machine == 'x86_64' or platform_machine == 'amd64' or platform_machine == 'AMD64'")
            .unwrap();
    UniversalMarker::new(pep508, ConflictMarker::TRUE)
});
static X86_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let pep508 = MarkerTree::from_str(
        "platform_machine == 'i686' or platform_machine == 'i386' or platform_machine == 'win32' or platform_machine == 'x86'",
    )
    .unwrap();
    UniversalMarker::new(pep508, ConflictMarker::TRUE)
});
static PPC64LE_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let pep508 = MarkerTree::from_str("platform_machine == 'ppc64le'").unwrap();
    UniversalMarker::new(pep508, ConflictMarker::TRUE)
});
static PPC64_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let pep508 = MarkerTree::from_str("platform_machine == 'ppc64'").unwrap();
    UniversalMarker::new(pep508, ConflictMarker::TRUE)
});
static S390X_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let pep508 = MarkerTree::from_str("platform_machine == 's390x'").unwrap();
    UniversalMarker::new(pep508, ConflictMarker::TRUE)
});
static RISCV64_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let pep508 = MarkerTree::from_str("platform_machine == 'riscv64'").unwrap();
    UniversalMarker::new(pep508, ConflictMarker::TRUE)
});
static LOONGARCH64_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let pep508 = MarkerTree::from_str("platform_machine == 'loongarch64'").unwrap();
    UniversalMarker::new(pep508, ConflictMarker::TRUE)
});
static ARMV7L_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let pep508 =
        MarkerTree::from_str("platform_machine == 'armv7l' or platform_machine == 'armv8l'")
            .unwrap();
    UniversalMarker::new(pep508, ConflictMarker::TRUE)
});
static ARMV6L_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let pep508 = MarkerTree::from_str("platform_machine == 'armv6l'").unwrap();
    UniversalMarker::new(pep508, ConflictMarker::TRUE)
});
static LINUX_ARM_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let mut marker = *LINUX_MARKERS;
    marker.and(*ARM_MARKERS);
    marker
});
static LINUX_X86_64_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let mut marker = *LINUX_MARKERS;
    marker.and(*X86_64_MARKERS);
    marker
});
static LINUX_X86_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let mut marker = *LINUX_MARKERS;
    marker.and(*X86_MARKERS);
    marker
});
static LINUX_PPC64LE_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let mut marker = *LINUX_MARKERS;
    marker.and(*PPC64LE_MARKERS);
    marker
});
static LINUX_PPC64_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let mut marker = *LINUX_MARKERS;
    marker.and(*PPC64_MARKERS);
    marker
});
static LINUX_S390X_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let mut marker = *LINUX_MARKERS;
    marker.and(*S390X_MARKERS);
    marker
});
static LINUX_RISCV64_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let mut marker = *LINUX_MARKERS;
    marker.and(*RISCV64_MARKERS);
    marker
});
static LINUX_LOONGARCH64_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let mut marker = *LINUX_MARKERS;
    marker.and(*LOONGARCH64_MARKERS);
    marker
});
static LINUX_ARMV7L_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let mut marker = *LINUX_MARKERS;
    marker.and(*ARMV7L_MARKERS);
    marker
});
static LINUX_ARMV6L_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let mut marker = *LINUX_MARKERS;
    marker.and(*ARMV6L_MARKERS);
    marker
});
static WINDOWS_ARM_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let mut marker = *WINDOWS_MARKERS;
    marker.and(*ARM_MARKERS);
    marker
});
static WINDOWS_X86_64_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let mut marker = *WINDOWS_MARKERS;
    marker.and(*X86_64_MARKERS);
    marker
});
static WINDOWS_X86_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let mut marker = *WINDOWS_MARKERS;
    marker.and(*X86_MARKERS);
    marker
});
static MAC_ARM_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let mut marker = *MAC_MARKERS;
    marker.and(*ARM_MARKERS);
    marker
});
static MAC_X86_64_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let mut marker = *MAC_MARKERS;
    marker.and(*X86_64_MARKERS);
    marker
});
static MAC_X86_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let mut marker = *MAC_MARKERS;
    marker.and(*X86_MARKERS);
    marker
});
static ANDROID_ARM_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let mut marker = *ANDROID_MARKERS;
    marker.and(*ARM_MARKERS);
    marker
});
static ANDROID_X86_64_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let mut marker = *ANDROID_MARKERS;
    marker.and(*X86_64_MARKERS);
    marker
});
static ANDROID_X86_MARKERS: LazyLock<UniversalMarker> = LazyLock::new(|| {
    let mut marker = *ANDROID_MARKERS;
    marker.and(*X86_MARKERS);
    marker
});

/// A distribution with its associated hash.
///
/// This pairs a [`Dist`] with the [`HashDigests`] for the specific wheel or
/// sdist that would be installed.
pub(crate) struct HashedDist {
    dist: Dist,
    hashes: HashDigests,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(try_from = "LockWire")]
pub struct Lock {
    /// The (major) version of the lockfile format.
    ///
    /// Changes to the major version indicate backwards- and forwards-incompatible changes to the
    /// lockfile format. A given uv version only supports a single major version of the lockfile
    /// format.
    ///
    /// In other words, a version of uv that supports version 2 of the lockfile format will not be
    /// able to read lockfiles generated under version 1 or 3.
    version: u32,
    /// The revision of the lockfile format.
    ///
    /// Changes to the revision indicate backwards-compatible changes to the lockfile format.
    /// In other words, versions of uv that only support revision 1 _will_ be able to read lockfiles
    /// with a revision greater than 1 (though they may ignore newer fields).
    revision: u32,
    /// Names, rather than enum values, so an unknown feature also prevents reuse.
    requires_preview_features: BTreeSet<String>,
    /// If this lockfile was built from a forking resolution with non-identical forks, store the
    /// forks in the lockfile so we can recreate them in subsequent resolutions.
    fork_markers: Vec<UniversalMarker>,
    /// The conflicting groups/extras specified by the user.
    conflicts: Conflicts,
    /// The list of supported environments specified by the user.
    supported_environments: Vec<MarkerTree>,
    /// The list of required platforms specified by the user.
    required_environments: Vec<MarkerTree>,
    /// The range of supported Python versions.
    requires_python: RequiresPython,
    /// We discard the lockfile if these options don't match.
    options: ResolverOptions,
    /// The actual locked version and their metadata.
    packages: Vec<Package>,
    /// A map from package ID to index in `packages`.
    ///
    /// This can be used to quickly lookup the full package for any ID
    /// in this lock. For example, the dependencies for each package are
    /// listed as package IDs. This map can be used to find the full
    /// package for each such dependency.
    ///
    /// It is guaranteed that every package in this lock has an entry in
    /// this map, and that every dependency for every package has an ID
    /// that exists in this map. That is, there are no dependencies that don't
    /// have a corresponding locked package entry in the same lockfile.
    by_id: FxHashMap<PackageId, PackageIndex>,
    /// Workspace members indexed by name, including the implicit single-project root.
    workspace_members: BTreeMap<PackageName, PackageIndex>,
    /// The input requirements to the resolution.
    manifest: ResolverManifest,
}

/// Return the marker domain covered by the supported environments and `requires-python`.
pub fn implicit_constraints_marker(
    requires_python: MarkerTree,
    supported_environments: &[MarkerTree],
) -> MarkerTree {
    let mut environments_union = if supported_environments.is_empty() {
        MarkerTree::TRUE
    } else {
        let mut environments_union = MarkerTree::FALSE;
        for environment in supported_environments {
            environments_union = environments_union.or(*environment);
        }
        environments_union
    };
    environments_union = environments_union.and(requires_python);
    environments_union
}

/// A direct dependency selected from a [`Lock`].
#[derive(Clone, Debug)]
pub struct SelectedDependency<'lock> {
    package: &'lock Package,
    extras: BTreeSet<&'lock ExtraName>,
    context: DependencySelectionContext<'lock>,
}

impl<'lock> SelectedDependency<'lock> {
    fn from_dependency(
        package: &'lock Package,
        dependency: &'lock Dependency,
        context: DependencySelectionContext<'lock>,
    ) -> Self {
        Self {
            package,
            extras: dependency.extra.iter().collect(),
            context,
        }
    }

    fn from_requirement(package: &'lock Package, requirement: &'lock Requirement) -> Self {
        Self {
            package,
            extras: requirement.extras.iter().collect(),
            context: DependencySelectionContext::None,
        }
    }

    fn extend_dependency(&mut self, dependency: &'lock Dependency) {
        self.extras.extend(&dependency.extra);
    }

    fn extend_requirement(&mut self, requirement: &'lock Requirement) {
        self.extras.extend(&requirement.extras);
    }

    /// Returns the selected package.
    fn package(&self) -> &'lock Package {
        self.package
    }

    /// Returns the extras activated by the direct dependency edge.
    fn extras(&self) -> impl Iterator<Item = &'lock ExtraName> + '_ {
        self.extras.iter().copied()
    }

    fn context(&self) -> DependencySelectionContext<'lock> {
        self.context
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum DependencySelectionContext<'lock> {
    None,
    Production(&'lock PackageName),
    Group(&'lock PackageName, &'lock GroupName),
}

impl<'lock> DependencySelectionContext<'lock> {
    fn package(self) -> Option<&'lock PackageName> {
        match self {
            Self::None => None,
            Self::Production(package) | Self::Group(package, _) => Some(package),
        }
    }
}

/// The dependency section in which a locked edge is stored.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum DependencyContext<'a> {
    Production,
    Extra(&'a ExtraName),
    Group(&'a GroupName),
}

impl DependencyContext<'_> {
    /// Groups use global overrides and package-scoped exclusions. Without a parent version,
    /// only global modifiers apply in any section.
    fn modifier_scope<'a>(
        self,
        package: &'a PackageName,
        version: Option<&'a Version>,
    ) -> DependencyModifierScope<'a> {
        version.map_or(DependencyModifierScope::Global, |version| match self {
            Self::Production | Self::Extra(_) => DependencyModifierScope::Package(package, version),
            Self::Group(_) => DependencyModifierScope::DependencyGroup(package, version),
        })
    }

    /// Specialize a requirement to the dependency section that can activate it.
    fn requirement_marker(self, marker: MarkerTree) -> MarkerTree {
        let extra = match self {
            Self::Production | Self::Group(_) => None,
            Self::Extra(extra) => Some(extra),
        };
        marker.for_dependency_extra(extra)
    }

    /// Return the environments where this section requests the given package extra.
    fn requested_extra_marker(
        self,
        requirements: &BTreeSet<Requirement>,
        package: &PackageName,
        extra: &ExtraName,
    ) -> MarkerTree {
        requirements
            .iter()
            .filter(|requirement| {
                &requirement.name == package && requirement.extras.contains(extra)
            })
            .fold(MarkerTree::FALSE, |marker, requirement| {
                marker.or(self.requirement_marker(requirement.marker))
            })
    }

    /// Return the conflict item selected by this extra or dependency-group node, if any.
    fn selected_conflict(
        self,
        package: &PackageName,
        conflicts: &Conflicts,
    ) -> Option<ConflictItem> {
        match self {
            Self::Extra(extra) if conflicts.contains(package, extra) => {
                Some(ConflictItem::from((package.clone(), extra.clone())))
            }
            Self::Group(group) if conflicts.contains(package, group) => {
                Some(ConflictItem::from((package.clone(), group.clone())))
            }
            Self::Production | Self::Extra(_) | Self::Group(_) => None,
        }
    }

    /// Return the section's selected conflict, including conflicting workspace projects.
    fn conflict_item(self, package: &PackageName, conflicts: &Conflicts) -> Option<ConflictItem> {
        match self.selected_conflict(package, conflicts) {
            Some(conflict) => Some(conflict),
            None if matches!(self, Self::Production | Self::Extra(_))
                && conflicts.contains(package, ConflictKindRef::Project) =>
            {
                Some(ConflictItem::from(package.clone()))
            }
            None => None,
        }
    }

    /// Return the conflict environments that can activate this dependency section.
    fn conflict_marker(self, package: &PackageName, conflicts: &Conflicts) -> MarkerTree {
        let Some(conflict) = self.conflict_item(package, conflicts) else {
            return MarkerTree::TRUE;
        };
        let mut marker = UniversalMarker::new(
            MarkerTree::TRUE,
            ConflictMarker::from_conflict_item(&conflict),
        )
        .combined();
        if matches!(self, Self::Production) {
            for conflict_set in conflicts.iter() {
                if !conflict_set.contains(package, ConflictKindRef::Project) {
                    continue;
                }
                for item in conflict_set.iter() {
                    if item.package() == package && item.extra().is_some() {
                        marker = marker.or(UniversalMarker::new(
                            MarkerTree::TRUE,
                            ConflictMarker::from_conflict_item(item),
                        )
                        .combined());
                    }
                }
            }
        }
        marker
    }

    /// Returns the resolved dependencies recorded for this context.
    fn dependencies(self, package: &Package) -> &[Dependency] {
        match self {
            Self::Production => &package.dependencies,
            Self::Extra(extra) => package
                .optional_dependencies
                .get(extra)
                .map(Vec::as_slice)
                .unwrap_or_default(),
            Self::Group(group) => package
                .dependency_groups
                .get(group)
                .map(Vec::as_slice)
                .unwrap_or_default(),
        }
    }

    /// Returns the resolved dependencies for this context, creating its section if needed.
    fn dependencies_mut(self, package: &mut Package) -> &mut Vec<Dependency> {
        match self {
            Self::Production => &mut package.dependencies,
            Self::Extra(extra) => package
                .optional_dependencies
                .entry(extra.clone())
                .or_default(),
            Self::Group(group) => package.dependency_groups.entry(group.clone()).or_default(),
        }
    }
}

/// Builds lockfile dependency edges with consistent marker simplification and merging.
struct LockedDependencyBuilder<'a> {
    requires_python: &'a RequiresPython,
    environment: SimplifiedMarkerTree,
    activation_marker: UniversalMarker,
    parent_marker: UniversalMarker,
    simplification_parent_marker: UniversalMarker,
}

impl<'a> LockedDependencyBuilder<'a> {
    fn new(
        requires_python: &'a RequiresPython,
        environment: SimplifiedMarkerTree,
        activation_marker: UniversalMarker,
        parent_marker: UniversalMarker,
        simplification_parent_marker: UniversalMarker,
    ) -> Self {
        Self {
            requires_python,
            environment,
            activation_marker,
            parent_marker,
            simplification_parent_marker,
        }
    }

    /// Add the registry and direct requirements active in this dependency section.
    ///
    /// Returns whether all applicable requirements are satisfied by the locked packages.
    fn add_requirements(
        &self,
        dependencies: &mut Vec<Dependency>,
        expected: &ExpectedPackageDependencies<'_>,
        context: DependencyContext<'_>,
        activated_extras: &mut FxHashMap<PackageId, BTreeMap<ExtraName, UniversalMarker>>,
    ) -> Result<bool, LockError> {
        let empty_requirements = BTreeSet::new();
        let requirements = match context {
            DependencyContext::Production | DependencyContext::Extra(_) => &expected.declarations,
            DependencyContext::Group(group) => expected
                .dependency_groups
                .get(group)
                .unwrap_or(&empty_requirements),
        };
        let mut edges: BTreeMap<(PackageId, BTreeSet<ExtraName>), UniversalMarker> =
            BTreeMap::new();
        let mut complete = true;

        // Plain group requirements only need a coverage check when their package has an extra edge.
        let extra_edge_packages = match context {
            DependencyContext::Group(_) => context
                .dependencies(expected.package)
                .iter()
                .filter(|dependency| !dependency.extra.is_empty())
                .map(|dependency| &dependency.package_id)
                .collect::<FxHashSet<_>>(),
            DependencyContext::Production | DependencyContext::Extra(_) => FxHashSet::default(),
        };

        for requirement in requirements {
            let mut requirement_marker = context.requirement_marker(requirement.marker);
            // Keep conflicting extras of the same dependency in separate marker branches. A
            // declaration that explicitly requests the selected extra owns its marker range.
            if let DependencyContext::Extra(selected) = context
                && !requirement.extras.contains(selected)
                && requirement.extras.iter().any(|extra| {
                    expected.lock.conflicts.iter().any(|conflicts| {
                        conflicts.contains(&requirement.name, selected)
                            && conflicts.contains(&requirement.name, extra)
                    })
                })
            {
                let selected_marker =
                    context.requested_extra_marker(requirements, &requirement.name, selected);
                requirement_marker = requirement_marker.and(selected_marker.negate());
            }

            let mut base_marker = UniversalMarker::from_combined(requirement_marker);
            base_marker.and(self.parent_marker);
            if let Some(conflict_marker) =
                expected.requirement_conflict_marker(context, requirement, false)
            {
                base_marker.and(conflict_marker);
            }

            // A project's production selection can conflict with its own extras. Keep the base
            // distribution available in either branch while retaining compatible extra selections.
            let project_conflicts_with_extra = |extra: &ExtraName| {
                expected.lock.conflicts.iter().any(|conflicts| {
                    conflicts.contains(&requirement.name, ConflictKindRef::Project)
                        && conflicts.contains(&requirement.name, extra)
                })
            };
            let root_extra_project_conflict = matches!(context, DependencyContext::Extra(_))
                && expected
                    .lock
                    .root()
                    .is_some_and(|root| root.id == expected.package.id)
                && expected.lock.members().contains(&requirement.name)
                && requirement.extras.iter().any(&project_conflicts_with_extra);
            let item_conflicts_with_project = |item: &ConflictItem| {
                expected.lock.conflicts.iter().any(|conflicts| {
                    conflicts.contains(&requirement.name, ConflictKindRef::Project)
                        && conflicts.iter().any(|conflict| conflict == item)
                })
            };
            let project_conflict_marker = requirement
                .extras
                .iter()
                .any(|extra| {
                    expected.lock.conflicts.iter().any(|conflicts| {
                        conflicts.contains(&requirement.name, extra)
                            && conflicts.iter().any(&item_conflicts_with_project)
                    })
                })
                .then(|| {
                    UniversalMarker::new(
                        MarkerTree::TRUE,
                        ConflictMarker::from_conflict_item(&ConflictItem::from(
                            requirement.name.clone(),
                        )),
                    )
                });
            let parent_has_selected_conflict = match context {
                DependencyContext::Production => false,
                DependencyContext::Extra(_) => context
                    .selected_conflict(&expected.package.id.name, &expected.lock.conflicts)
                    .is_some(),
                DependencyContext::Group(_) => true,
            };
            let selected_context_has_project_compatible_alternative = parent_has_selected_conflict
                && requirement.extras.iter().any(|extra| {
                    expected
                        .lock
                        .conflicts
                        .iter()
                        .filter(|conflicts| conflicts.contains(&requirement.name, extra))
                        .flat_map(ConflictSet::iter)
                        .any(|alternative| {
                            let ConflictKindRef::Extra(alternative_extra) =
                                alternative.kind().as_ref()
                            else {
                                return false;
                            };
                            alternative.package() == &requirement.name
                                && alternative_extra != extra
                                && !project_conflicts_with_extra(alternative_extra)
                                && expected
                                    .lock
                                    .packages_for_name(&requirement.name)
                                    .iter()
                                    .any(|package| package.has_extra_payload(alternative_extra))
                        })
                });
            let project_conflict_marker = project_conflict_marker.filter(|_| {
                !parent_has_selected_conflict
                    || requirement.extras.iter().any(&project_conflicts_with_extra)
                        && !selected_context_has_project_compatible_alternative
            });
            let project_implies_extra = |extra: &ExtraName| {
                let selected = ConflictItem::from((requirement.name.clone(), extra.clone()));
                let project = ConflictItem::from(requirement.name.clone());
                expected
                    .lock
                    .conflicts
                    .iter()
                    .filter(|conflicts| conflicts.contains(&requirement.name, extra))
                    .flat_map(ConflictSet::iter)
                    .filter(|alternative| *alternative != &selected)
                    .all(|alternative| {
                        alternative != &project
                            && expected.lock.conflicts.iter().any(|conflicts| {
                                conflicts.contains(&requirement.name, ConflictKindRef::Project)
                                    && conflicts.iter().any(|conflict| conflict == alternative)
                            })
                    })
            };

            // Empty conflicting alternatives disappear from graph edges but still constrain
            // explicit selections and package activation.
            let mut requested_base_marker = base_marker;
            if project_conflict_marker.is_some() {
                for alternative in expected
                    .lock
                    .conflicts
                    .iter()
                    .filter(|conflicts| {
                        conflicts.contains(&requirement.name, ConflictKindRef::Project)
                    })
                    .flat_map(ConflictSet::iter)
                {
                    let ConflictKindRef::Extra(extra) = alternative.kind().as_ref() else {
                        continue;
                    };
                    if alternative.package() != &requirement.name
                        || expected
                            .lock
                            .packages_for_name(&requirement.name)
                            .iter()
                            .any(|package| package.has_extra_payload(extra))
                        || context
                            .dependencies(expected.package)
                            .iter()
                            .any(|dependency| {
                                dependency.package_id.name == requirement.name
                                    && dependency.extra.contains(extra)
                            })
                        || activated_extras.iter().any(|(package_id, activated)| {
                            package_id.name == requirement.name && activated.contains_key(extra)
                        })
                    {
                        continue;
                    }
                    base_marker.and(UniversalMarker::new(
                        MarkerTree::TRUE,
                        ConflictMarker::from_conflict_item(alternative).negate(),
                    ));
                    if !requirement.extras.contains(extra) {
                        requested_base_marker.and(UniversalMarker::new(
                            MarkerTree::TRUE,
                            ConflictMarker::from_conflict_item(alternative).negate(),
                        ));
                    }
                }
            }
            if let Some(project_conflict_marker) = project_conflict_marker
                && !matches!(context, DependencyContext::Production)
            {
                let root_extra_has_external_conflict = root_extra_project_conflict
                    && requirement.extras.iter().any(|extra| {
                        expected
                            .lock
                            .conflicts
                            .iter()
                            .filter(|conflicts| conflicts.contains(&requirement.name, extra))
                            .flat_map(ConflictSet::iter)
                            .any(|alternative| alternative.package() != &requirement.name)
                    });
                let mut package_conflict_marker = if root_extra_has_external_conflict {
                    UniversalMarker::TRUE
                } else {
                    project_conflict_marker
                };
                if root_extra_has_external_conflict {
                    for extra in requirement
                        .extras
                        .iter()
                        .filter(|extra| project_conflicts_with_extra(extra))
                    {
                        package_conflict_marker.and(UniversalMarker::new(
                            MarkerTree::TRUE,
                            ConflictMarker::from_conflict_item(&ConflictItem::from((
                                requirement.name.clone(),
                                extra.clone(),
                            )))
                            .negate(),
                        ));
                    }
                } else if !root_extra_project_conflict {
                    for extra in requirement
                        .extras
                        .iter()
                        .filter(|extra| project_conflicts_with_extra(extra))
                    {
                        package_conflict_marker.or(UniversalMarker::new(
                            MarkerTree::TRUE,
                            ConflictMarker::from_conflict_item(&ConflictItem::from((
                                requirement.name.clone(),
                                extra.clone(),
                            ))),
                        ));
                    }
                }
                base_marker.and(package_conflict_marker);
                requested_base_marker.and(package_conflict_marker);
            }

            let mut required_marker = base_marker;
            if project_conflict_marker.is_none()
                && let Some(conflict_marker) =
                    expected.requirement_conflict_marker(context, requirement, true)
            {
                required_marker.and(conflict_marker);
            }
            if required_marker.is_false() {
                continue;
            }
            let requirement_environment =
                SimplifiedMarkerTree::new(self.requires_python, required_marker.pep508())
                    .as_simplified_marker_tree();

            if requirement.name == expected.package.id.name
                && !matches!(context, DependencyContext::Group(_))
            {
                // Self-requirements do not create graph edges, but their source and version
                // constraints must still be satisfied by the locked parent package.
                if expected
                    .package_requirement_marker(
                        expected.package,
                        requirement,
                        requirement_environment,
                    )?
                    .is_none()
                {
                    complete = false;
                }
                continue;
            }

            let required_marker = required_marker.combined();
            let selected_conflict =
                context.conflict_item(&expected.package.id.name, &expected.lock.conflicts);
            let candidates = expected.lock.packages_for_name(&requirement.name);
            let has_source_forks = Lock::has_source_forks(candidates);
            // `index: None` is required for correctness. A pin in another section must
            // not narrow an explicitly pinned requirement.
            let check_indexes = matches!(
                requirement.source,
                RequirementSource::Registry { index: None, .. }
            );
            let mut covered_marker = MarkerTree::FALSE;
            for dependency in candidates {
                let Some(mut source_marker) = expected.package_requirement_marker(
                    dependency,
                    requirement,
                    requirement_environment,
                )?
                else {
                    continue;
                };
                if !source_marker.is_true()
                    && let Some(selected) = selected_conflict.as_ref()
                {
                    // Source authorization may be narrowed by this context without
                    // removing conflict predicates from the generated dependency edge.
                    let mut source_context = UniversalMarker::from_combined(source_marker);
                    source_context.assume_conflict_item(selected);
                    expected.exclude_conflicting_items(&mut source_context, selected);
                    if source_context.is_false() {
                        continue;
                    }
                    source_marker = source_context.pep508();
                }

                if let Source::Registry(_) = dependency.id.source {
                    let sources = expected.source_requirements;
                    let inherited = if selected_conflict.is_none() {
                        sources.package_markers.get(&dependency.id)
                    } else {
                        None
                    };
                    if check_indexes {
                        let group = if let DependencyContext::Group(group) = context
                            && selected_conflict.is_none()
                            && !has_source_forks
                        {
                            Some((&expected.package.id.name, group))
                        } else {
                            None
                        };
                        // The lock can include a fallback index because lookahead requests
                        // all of this package's extras together. If the requirement can apply
                        // to that request, check the fallback when the selected extra conflicts
                        // or the joint request changes the requirement's marker.
                        let joint_marker = requirement
                            .marker
                            .simplify_extras(expected.provides_extra)
                            .simplify_not_extras_with(|_| true);
                        let check_fallback = if has_source_forks {
                            true
                        } else if joint_marker.is_false() {
                            false
                        } else {
                            let conflicting_extra =
                                selected_conflict.as_ref().and_then(ConflictItem::extra);
                            joint_marker != requirement_marker || conflicting_extra.is_some()
                        };
                        source_marker = source_marker.and(sources.indexes.marker(
                            &dependency.id,
                            requirement_marker,
                            inherited,
                            group,
                            &expected.lock.conflicts,
                            check_fallback,
                        ));
                    }
                    if let Some(package_marker) = inherited {
                        source_marker = source_marker.and(package_marker.only_extras());
                    }
                }

                let mut marker = UniversalMarker::from_combined(required_marker);
                let mut base_edge_marker = base_marker;
                let mut requested_edge_marker = requested_base_marker;
                marker.and(UniversalMarker::from_combined(source_marker));
                base_edge_marker.and(UniversalMarker::from_combined(source_marker));
                requested_edge_marker.and(UniversalMarker::from_combined(source_marker));
                if !dependency.fork_markers.is_empty() {
                    let dependency_marker = dependency.fork_marker();
                    marker.and(dependency_marker);
                    base_edge_marker.and(dependency_marker);
                    requested_edge_marker.and(dependency_marker);
                }
                if matches!(dependency.id.source, Source::Registry(_))
                    && candidates.iter().any(|candidate| {
                        candidate.id != dependency.id && candidate.id.source == dependency.id.source
                    })
                {
                    // Package forks project away impossible conflicts; locked edges preserve
                    // which same-registry version was selected within each conflict context.
                    let mut selected = context
                        .dependencies(expected.package)
                        .iter()
                        .filter(|existing| existing.package_id == dependency.id)
                        .fold(UniversalMarker::FALSE, |mut selected, existing| {
                            selected.or(existing.complexified_marker);
                            selected
                        });
                    for extra in requirement
                        .extras
                        .iter()
                        .filter(|extra| !dependency.has_extra_payload(extra))
                    {
                        selected.assume_not_conflict_item(&ConflictItem::from((
                            dependency.id.name.clone(),
                            extra.clone(),
                        )));
                    }
                    if selected.is_false() {
                        continue;
                    }
                    selected.and(UniversalMarker::new(
                        MarkerTree::TRUE,
                        ConflictMarker::from_relevant_conflicts(
                            &expected.lock.conflicts,
                            [selected],
                        ),
                    ));
                    marker.and(selected);
                    base_edge_marker.and(selected);
                    requested_edge_marker.and(selected);
                }
                if marker.is_false() {
                    continue;
                }
                if matches!(dependency.id.source, Source::Registry(_))
                    && requirement
                        .extras
                        .iter()
                        .any(|extra| !dependency.optional_dependencies.contains_key(extra))
                {
                    // Registry metadata is not retained. An extra that was never resolved may
                    // introduce dependencies, so its base package cannot satisfy this request.
                    continue;
                }
                covered_marker = covered_marker.or(marker.combined());

                let activated = activated_extras.entry(dependency.id.clone()).or_default();
                for extra in &requirement.extras {
                    let mut activation = if dependency.has_extra_payload(extra) {
                        base_edge_marker
                    } else {
                        requested_edge_marker
                    };
                    if expected.lock.conflicts.contains(&requirement.name, extra)
                        && project_conflict_marker.is_none_or(|_| !project_implies_extra(extra))
                    {
                        activation.and(UniversalMarker::new(
                            MarkerTree::TRUE,
                            ConflictMarker::from_conflict_item(&ConflictItem::from((
                                requirement.name.clone(),
                                extra.clone(),
                            ))),
                        ));
                    }
                    if let Some(project_conflict_marker) = project_conflict_marker
                        && !project_conflicts_with_extra(extra)
                    {
                        activation.and(project_conflict_marker);
                    }
                    activation.and(self.activation_marker);
                    activated
                        .entry(extra.clone())
                        .and_modify(|existing| existing.or(activation))
                        .or_insert(activation);
                }

                let extras = requirement
                    .extras
                    .iter()
                    .filter(|extra| {
                        if root_extra_project_conflict && project_conflicts_with_extra(extra) {
                            return false;
                        }
                        matches!(dependency.id.source, Source::Registry(_))
                            || dependency.has_extra_payload(extra)
                            || context
                                .dependencies(expected.package)
                                .iter()
                                .any(|existing| {
                                    existing.package_id == dependency.id
                                        && existing.extra.contains(*extra)
                                })
                    })
                    .cloned()
                    .collect::<BTreeSet<_>>();

                let mut standalone_base_edge_marker = base_edge_marker;
                if has_source_forks
                    && matches!(context, DependencyContext::Extra(_))
                    && !requirement.extras.is_empty()
                {
                    let mut competing_activations = activated.clone();
                    for (parent_extra, parent_activation) in &expected.activated_extras {
                        for candidate in requirements
                            .iter()
                            .filter(|candidate| candidate.name == dependency.id.name)
                        {
                            let mut activation = UniversalMarker::from_combined(
                                DependencyContext::Extra(parent_extra)
                                    .requirement_marker(candidate.marker),
                            );
                            activation.and(*parent_activation);
                            if marker_is_unreachable(self.requires_python, activation.combined()) {
                                continue;
                            }
                            for alternative in &candidate.extras {
                                competing_activations
                                    .entry(alternative.clone())
                                    .and_modify(|existing| existing.or(activation))
                                    .or_insert(activation);
                            }
                        }
                    }
                    for extra in &requirement.extras {
                        let selected =
                            ConflictItem::from((dependency.id.name.clone(), extra.clone()));
                        for (alternative, activation) in &competing_activations {
                            let externally_selected_alternative = expected
                                .activated_extras
                                .iter()
                                .any(|(parent_extra, parent_activation)| {
                                    requirements.iter().any(|candidate| {
                                        if candidate.name != dependency.id.name
                                            || !candidate.extras.contains(alternative)
                                        {
                                            return false;
                                        }
                                        let mut activation = UniversalMarker::from_combined(
                                            DependencyContext::Extra(parent_extra)
                                                .requirement_marker(candidate.marker),
                                        );
                                        activation.and(*parent_activation);
                                        !marker_is_unreachable(
                                            self.requires_python,
                                            activation.combined(),
                                        )
                                    })
                                });
                            let selected_by_current_parent = matches!(
                                context,
                                DependencyContext::Extra(parent_extra)
                                    if expected.activated_extras.contains_key(parent_extra)
                                        && !externally_selected_alternative
                            );
                            let empty_unselected_alternative =
                                !dependency.optional_dependencies.contains_key(alternative)
                                    && !externally_selected_alternative;
                            let extras_conflict = expected.lock.conflicts.iter().any(|conflicts| {
                                conflicts.contains(&dependency.id.name, extra)
                                    && conflicts.contains(&dependency.id.name, alternative)
                            });
                            if alternative == extra
                                || selected_by_current_parent
                                || empty_unselected_alternative
                                || !extras_conflict
                            {
                                continue;
                            }
                            let mut competing = expected.project_activation_marker(*activation);
                            competing.and(self.activation_marker);
                            if !expected.lock.conflicts.is_empty() {
                                competing.and(UniversalMarker::new(
                                    MarkerTree::TRUE,
                                    ConflictMarker::from_relevant_conflicts(
                                        &expected.lock.conflicts,
                                        [competing],
                                    ),
                                ));
                            }
                            if marker_is_unreachable(self.requires_python, competing.combined()) {
                                continue;
                            }
                            let mut compatible = UniversalMarker::from_combined(
                                competing.combined().without_extras().negate(),
                            );
                            compatible.or(UniversalMarker::new(
                                MarkerTree::TRUE,
                                ConflictMarker::from_conflict_item(&selected),
                            ));
                            standalone_base_edge_marker.and(compatible);
                        }
                    }
                }

                if has_source_forks
                    && !self.source_is_covered(
                        expected,
                        context,
                        requirement,
                        requirements,
                        &dependency.id,
                        standalone_base_edge_marker,
                    )
                {
                    complete = false;
                }

                // Requesting an extra selects its base too, but a separate base edge is needed
                // only when the locked extra edges do not already cover its environment.
                if !extras.is_empty()
                    && !self.base_covered_by_extra_edges(
                        expected,
                        context,
                        &dependency.id,
                        &extras,
                        standalone_base_edge_marker,
                    )
                {
                    edges
                        .entry((dependency.id.clone(), BTreeSet::new()))
                        .and_modify(|existing| existing.or(standalone_base_edge_marker))
                        .or_insert(standalone_base_edge_marker);
                }
                if extras.is_empty() {
                    if !requirement.extras.is_empty()
                        && (has_source_forks
                            || self.has_unselected_base_edge(
                                expected,
                                context,
                                &dependency.id,
                                requirement,
                                base_edge_marker,
                            ))
                    {
                        marker.or(standalone_base_edge_marker);
                    }
                    // A separate declaration without extras can also be satisfied by an extra
                    // edge, even when its version specifier prevents merging the declarations.
                    if !extra_edge_packages.contains(&dependency.id)
                        || !self.base_covered_by_extra_edges(
                            expected,
                            context,
                            &dependency.id,
                            &extras,
                            marker,
                        )
                    {
                        edges
                            .entry((dependency.id.clone(), extras))
                            .and_modify(|existing| existing.or(marker))
                            .or_insert(marker);
                    }
                } else {
                    for extra in extras {
                        let mut extra_marker = base_edge_marker;
                        if expected.lock.conflicts.contains(&requirement.name, &extra)
                            && project_conflict_marker
                                .is_none_or(|_| !project_implies_extra(&extra))
                        {
                            extra_marker.and(UniversalMarker::new(
                                MarkerTree::TRUE,
                                ConflictMarker::from_conflict_item(&ConflictItem::from((
                                    requirement.name.clone(),
                                    extra.clone(),
                                ))),
                            ));
                        }
                        if let Some(project_conflict_marker) = project_conflict_marker
                            && !project_conflicts_with_extra(&extra)
                        {
                            extra_marker.and(project_conflict_marker);
                        }
                        edges
                            .entry((dependency.id.clone(), BTreeSet::from([extra])))
                            .and_modify(|existing| existing.or(extra_marker))
                            .or_insert(extra_marker);
                    }
                }
            }

            // Every reachable declaration environment needs a compatible locked candidate;
            // selected project conflicts can exclude otherwise incompatible group branches.
            let mut coverage_marker = UniversalMarker::from_combined(required_marker);
            coverage_marker.and(self.activation_marker);
            if matches!(context, DependencyContext::Group(_))
                && requirement
                    .extras
                    .iter()
                    .all(|extra| !project_conflicts_with_extra(extra))
            {
                let mut selected_marker = MarkerTree::FALSE;
                let mut selected_world = UniversalMarker::FALSE;
                for candidate in requirements
                    .iter()
                    .filter(|candidate| candidate.name == requirement.name)
                {
                    for extra in candidate
                        .extras
                        .iter()
                        .filter(|extra| project_conflicts_with_extra(extra))
                    {
                        let marker = context.requirement_marker(candidate.marker);
                        selected_marker = selected_marker.or(marker);
                        let mut world = UniversalMarker::new(
                            MarkerTree::TRUE,
                            ConflictMarker::from_conflict_item(&ConflictItem::from(
                                requirement.name.clone(),
                            )),
                        );
                        world.or(UniversalMarker::new(
                            MarkerTree::TRUE,
                            ConflictMarker::from_conflict_item(&ConflictItem::from((
                                requirement.name.clone(),
                                extra.clone(),
                            ))),
                        ));
                        world.and(UniversalMarker::from_combined(marker));
                        selected_world.or(world);
                    }
                }
                if !selected_world.is_false() {
                    selected_world.or(UniversalMarker::from_combined(selected_marker.negate()));
                    coverage_marker.and(selected_world);
                }
            }
            if !expected.lock.conflicts.is_empty()
                && (coverage_marker.has_conflict_marker()
                    || UniversalMarker::from_combined(covered_marker).has_conflict_marker())
            {
                coverage_marker.and(UniversalMarker::new(
                    MarkerTree::TRUE,
                    ConflictMarker::from_relevant_conflicts(
                        &expected.lock.conflicts,
                        [
                            coverage_marker,
                            UniversalMarker::from_combined(covered_marker),
                        ],
                    ),
                ));
            }
            let covered_marker = SimplifiedMarkerTree::new(self.requires_python, covered_marker)
                .as_simplified_marker_tree()
                .restrict(self.requires_python.to_marker_tree());
            let coverage_marker =
                SimplifiedMarkerTree::new(self.requires_python, coverage_marker.combined())
                    .as_simplified_marker_tree()
                    .restrict(self.requires_python.to_marker_tree());
            if !marker_is_unreachable(
                self.requires_python,
                coverage_marker.and(covered_marker.negate()),
            ) {
                complete = false;
            }
        }

        for ((package_id, extras), marker) in edges {
            self.add(dependencies, package_id, extras, marker);
        }
        Ok(complete)
    }

    /// Return whether locked edges cover every source-specific declaration environment.
    fn source_is_covered(
        &self,
        expected: &ExpectedPackageDependencies<'_>,
        context: DependencyContext<'_>,
        requirement: &Requirement,
        requirements: &BTreeSet<Requirement>,
        package_id: &PackageId,
        base_marker: UniversalMarker,
    ) -> bool {
        let actual_marker = context
            .dependencies(expected.package)
            .iter()
            .filter(|dependency| dependency.package_id == *package_id)
            .fold(UniversalMarker::FALSE, |mut marker, dependency| {
                marker.or(dependency.complexified_marker);
                marker
            });
        let mut required_marker = base_marker;
        for extra in &requirement.extras {
            let selected = ConflictItem::from((package_id.name.clone(), extra.clone()));
            let mut competing_marker = MarkerTree::FALSE;
            for conflicts in expected
                .lock
                .conflicts
                .iter()
                .filter(|conflicts| conflicts.iter().any(|conflict| conflict == &selected))
            {
                for alternative in conflicts.iter().filter(|item| *item != &selected) {
                    if alternative.package() == &expected.package.id.name {
                        competing_marker = MarkerTree::TRUE;
                        continue;
                    }
                    let ConflictKindRef::Extra(alternative_extra) = alternative.kind().as_ref()
                    else {
                        continue;
                    };
                    if alternative.package() != &package_id.name {
                        continue;
                    }
                    for parent_extra in expected.provides_extra {
                        for candidate in requirements.iter().filter(|candidate| {
                            candidate.name == package_id.name
                                && candidate.extras.contains(alternative_extra)
                        }) {
                            competing_marker = competing_marker
                                .or(DependencyContext::Extra(parent_extra)
                                    .requirement_marker(candidate.marker));
                        }
                    }
                }
            }
            if !competing_marker.is_false() {
                let mut compatible = UniversalMarker::from_combined(competing_marker.negate());
                compatible.or(UniversalMarker::new(
                    MarkerTree::TRUE,
                    ConflictMarker::from_conflict_item(&selected),
                ));
                required_marker.and(compatible);
            }
        }
        required_marker.and(self.activation_marker);
        required_marker.and(UniversalMarker::from_combined(
            actual_marker.combined().negate(),
        ));
        if !expected.lock.conflicts.is_empty() {
            required_marker.and(UniversalMarker::new(
                MarkerTree::TRUE,
                ConflictMarker::from_relevant_conflicts(
                    &expected.lock.conflicts,
                    [required_marker],
                ),
            ));
        }
        marker_is_unreachable(self.requires_python, required_marker.combined())
    }

    /// Return whether locked extra edges already select their dependency's full base environment.
    fn base_covered_by_extra_edges(
        &self,
        expected: &ExpectedPackageDependencies<'_>,
        context: DependencyContext<'_>,
        package_id: &PackageId,
        extras: &BTreeSet<ExtraName>,
        base_marker: UniversalMarker,
    ) -> bool {
        let is_group = match context {
            DependencyContext::Production => return false,
            DependencyContext::Extra(_) => false,
            DependencyContext::Group(_) => true,
        };
        let is_root_package = expected
            .lock
            .root()
            .is_some_and(|root| root.id == expected.package.id);
        let has_conflicting_selection = expected
            .lock
            .conflicts
            .contains(&package_id.name, ConflictKindRef::Project)
            || expected.has_local_conflicting_extra(&package_id.name, extras);
        if !is_group && is_root_package && has_conflicting_selection {
            return false;
        }

        let existing = context.dependencies(expected.package);
        if existing
            .iter()
            .any(|dependency| dependency.package_id == *package_id && dependency.extra.is_empty())
        {
            return false;
        }

        let mut covered = UniversalMarker::FALSE;
        for dependency in existing.iter().filter(|dependency| {
            dependency.package_id == *package_id
                && if is_group {
                    !dependency.extra.is_empty()
                } else {
                    dependency.extra.iter().any(|extra| extras.contains(extra))
                }
        }) {
            let mut marker = dependency.complexified_marker;
            // A group can select its base through any extra, including one from an included
            // group. Retain the extra predicates when proving that those edges cover the base.
            if !is_group {
                for extra in &dependency.extra {
                    if expected.lock.conflicts.contains(&package_id.name, extra) {
                        marker.assume_conflict_item(&ConflictItem::from((
                            package_id.name.clone(),
                            extra.clone(),
                        )));
                    }
                }
            }
            covered.or(marker);
        }
        if covered.is_false() {
            return false;
        }

        let mut uncovered = base_marker;
        uncovered.and(self.activation_marker);
        uncovered.and(UniversalMarker::from_combined(covered.combined().negate()));
        if !expected.lock.conflicts.is_empty() {
            uncovered.and(UniversalMarker::new(
                MarkerTree::TRUE,
                ConflictMarker::from_relevant_conflicts(&expected.lock.conflicts, [uncovered]),
            ));
        }
        marker_is_unreachable(self.requires_python, uncovered.combined())
    }

    /// Return whether a target retains a base edge outside its requested extras.
    fn has_unselected_base_edge(
        &self,
        expected: &ExpectedPackageDependencies<'_>,
        context: DependencyContext<'_>,
        package_id: &PackageId,
        requirement: &Requirement,
        base_marker: UniversalMarker,
    ) -> bool {
        context
            .dependencies(expected.package)
            .iter()
            .filter(|dependency| {
                dependency.package_id == *package_id && dependency.extra.is_empty()
            })
            .any(|dependency| {
                let mut marker = dependency.complexified_marker;
                marker.and(base_marker);
                marker.and(self.activation_marker);
                for extra in &requirement.extras {
                    if expected.lock.conflicts.contains(&package_id.name, extra) {
                        marker.assume_not_conflict_item(&ConflictItem::from((
                            package_id.name.clone(),
                            extra.clone(),
                        )));
                    }
                }
                if !expected.lock.conflicts.is_empty() {
                    marker.and(UniversalMarker::new(
                        MarkerTree::TRUE,
                        ConflictMarker::from_relevant_conflicts(&expected.lock.conflicts, [marker]),
                    ));
                }
                !marker_is_unreachable(self.requires_python, marker.combined())
            })
    }

    fn add(
        &self,
        dependencies: &mut Vec<Dependency>,
        package_id: PackageId,
        extras: BTreeSet<ExtraName>,
        marker: UniversalMarker,
    ) {
        let simplified_marker = simplify_dependency_marker(
            self.requires_python,
            self.environment,
            self.simplification_parent_marker,
            marker,
        );
        let dependency =
            Dependency::new(self.requires_python, package_id, extras, simplified_marker);

        // It's important that we do a comparison on
        // *simplified* markers here. In particular, when
        // we write markers out to the lock file, we use
        // "simplified" markers, or markers that are simplified
        // *given* that `requires-python` is satisfied. So if
        // we don't do equality based on what the simplified
        // marker is, we might wind up not merging dependencies
        // that ought to be merged and thus writing out extra
        // entries.
        //
        // For example, if `requires-python = '>=3.8'` and we
        // have `foo==1` and
        // `foo==1 ; python_version >= '3.8'` dependencies,
        // then they don't have equivalent complexified
        // markers, but their simplified markers are identical.
        //
        // NOTE: It does seem like perhaps this should
        // be implemented semantically/algebraically on
        // `MarkerTree` itself, but it wasn't totally clear
        // how to do that. I think `pep508` would need to
        // grow a concept of "requires python" and provide an
        // operation specifically for that.
        let existing = dependencies.iter_mut().find(|existing| {
            existing.package_id == dependency.package_id
                && existing.simplified_marker == dependency.simplified_marker
        });
        if let Some(existing) = existing {
            existing.extra.extend(dependency.extra);
        } else {
            dependencies.push(dependency);
        }
    }
}

/// Reachability markers for locked packages and their activated extras.
#[derive(Default)]
struct PackageMarkers<'lock> {
    markers: FxHashMap<(&'lock PackageId, Option<&'lock ExtraName>), MarkerTree>,
}

impl<'lock> PackageMarkers<'lock> {
    fn get(&self, package: &PackageId) -> Option<MarkerTree> {
        self.markers.get(&(package, None)).copied()
    }

    fn get_extra(&self, package: &PackageId, extra: &ExtraName) -> Option<MarkerTree> {
        self.markers.get(&(package, Some(extra))).copied()
    }

    /// Return the conditions under which this package's source requirement applies.
    /// An extra can activate a requirement in `Requires-Dist`, but dependency groups
    /// are evaluated without extras.
    fn source_requirement_marker(
        &self,
        package: &Package,
        package_marker: MarkerTree,
        context: DependencyContext<'_>,
        marker: MarkerTree,
        conflicts: &Conflicts,
    ) -> MarkerTree {
        let mut requirement_marker = package_marker
            .and(context.conflict_marker(&package.id.name, conflicts))
            .and(context.requirement_marker(marker));
        if let DependencyContext::Production = context {
            for extra in package.optional_dependencies.keys() {
                let Some(extra_marker) = self.get_extra(&package.id, extra) else {
                    continue;
                };
                let extra_requirement = DependencyContext::Extra(extra).requirement_marker(marker);
                requirement_marker =
                    requirement_marker.or(extra_marker.only_extras().and(extra_requirement));
            }
        }
        requirement_marker
    }

    /// Merge a reachable environment, returning the combined marker only when it grows.
    fn merge(
        &mut self,
        package: &'lock PackageId,
        extra: Option<&'lock ExtraName>,
        marker: MarkerTree,
    ) -> Option<MarkerTree> {
        let existing = self
            .markers
            .entry((package, extra))
            .or_insert(MarkerTree::FALSE);
        let marker = existing.or(marker);
        if marker == *existing {
            return None;
        }
        *existing = marker;
        Some(marker)
    }
}

/// Package and extra contexts reached while authorizing dependency sources.
#[derive(Default)]
struct DependencySourceReachability<'lock> {
    package_markers: PackageMarkers<'lock>,
    /// Contexts waiting for a current declaration to authorize their exact direct source.
    deferred_package_markers: PackageMarkers<'lock>,
    package_queue: VecDeque<(&'lock Package, Option<&'lock ExtraName>, MarkerTree)>,
}

impl<'lock> DependencySourceReachability<'lock> {
    /// Retain current requests without inspecting their unauthorized direct source.
    /// Returns whether any package or extra context grew.
    fn defer_requirement(
        &mut self,
        package: &'lock Package,
        requirement: &Requirement,
        marker: MarkerTree,
        conflicts: &Conflicts,
    ) -> bool {
        let mut changed = self
            .deferred_package_markers
            .merge(&package.id, None, marker)
            .is_some();
        for extra in &requirement.extras {
            let Some((extra, _)) = package.optional_dependencies.get_key_value(extra) else {
                continue;
            };
            let marker = marker
                .and(DependencyContext::Extra(extra).conflict_marker(&package.id.name, conflicts));
            changed |= self
                .deferred_package_markers
                .merge(&package.id, Some(extra), marker)
                .is_some();
        }
        changed
    }
}

/// Contexts that grew during a guarded reachability traversal.
#[derive(Default)]
struct DependencySourceChanges<'lock> {
    reachable: FxHashSet<&'lock PackageId>,
    deferred: FxHashSet<&'lock PackageId>,
}

/// Refreshed direct sources and the environments where locked selections remain reachable.
#[derive(Default)]
struct DependencySources<'lock> {
    requirements: Constraints,
    indexes: DependencyIndexes,
    can_match_workspace_members: bool,
    package_markers: PackageMarkers<'lock>,
    later_indexes: FxHashSet<Source>,
}

/// Index declarations shared across dependency sections.
#[derive(Default)]
struct DependencyIndexes {
    implicit: Option<FxHashSet<Source>>,
    /// The first registry when a hit there rules out all later indexes.
    first_index: Option<Source>,
    no_sources: NoSources,
    /// An empty entry means a pin may apply but there are no conflict
    /// markers to check for this package.
    pins: FxHashMap<PackageName, Vec<ScopedIndexPin>>,
    /// When a marker excludes a dependency or requested extra from the lock,
    /// we can't tell which index pins lookahead collected through it.
    // TODO(konsti): Propagate parent markers in the lookahead resolver so
    // unreachable dependencies can't supply index pins.
    missing_provider: bool,
}

struct ScopedIndexPin {
    /// The matching locked registry, if the lock still contains it.
    source: Option<Source>,
    marker: MarkerTree,
    in_conflict: bool,
    selector: Option<ConflictItem>,
}

impl DependencyIndexes {
    /// Does this request span both sides of the condition?
    fn splits(request: MarkerTree, condition: MarkerTree) -> bool {
        !request.is_disjoint(condition) && !request.is_disjoint(condition.negate())
    }

    /// Return where an unpinned requirement can use this package's registry.
    fn marker(
        &self,
        package: &PackageId,
        request: MarkerTree,
        inherited: Option<MarkerTree>,
        group: Option<(&PackageName, &GroupName)>,
        conflicts: &Conflicts,
        check_fallback: bool,
    ) -> MarkerTree {
        let pins = self.pins.get(&package.name);

        // `selected` combines the markers for pins to this registry, including
        // the environments where the dependency inherits a group's pin.
        // `competing` is the union of markers for pins to other registries,
        // including registries absent from the lock.
        let mut selected = MarkerTree::FALSE;
        let mut competing = MarkerTree::FALSE;
        let mut check_pins = false;
        let mut group_fallback = false;
        for pin in pins.into_iter().flatten() {
            let selector = pin.selector.as_ref();
            let pin_group = selector.filter(|item| item.group().is_some());
            check_pins |= check_fallback
                || (pin_group.is_some() && !conflicts.is_empty())
                || (selector.and_then(ConflictItem::extra).is_some()
                    && Self::splits(request, pin.marker));
            if pin.source.as_ref() == Some(&package.source) {
                if let Some(pin_group) = pin_group {
                    group_fallback |= group.is_some_and(|group| pin_group.as_ref() == group.into());

                    // Overlapping conflicts can select a group's index before the
                    // resolver forks on that group. Only inherit the selection when
                    // the lock distinguishes which conflict branches use this index.
                    if let Some(inherited) = inherited
                        && !inherited.only_extras().is_true()
                    {
                        selected = selected.or(pin.marker.without_extras().and(inherited));
                    }
                }
                selected = selected.or(pin.marker);
            } else {
                competing = competing.or(pin.marker);
            }
        }
        if !check_pins && !group_fallback && pins.is_some() {
            return MarkerTree::TRUE;
        }
        // A group pin can narrow to one platform. Its old registry may lose to an earlier
        // one elsewhere, or be declared only by the member. An omitted provider cannot
        // establish which registry serves this group's fallback.
        let implicit = self.implicit.as_ref().map_or(!group_fallback, |indexes| {
            indexes.contains(&package.source)
                && (!group_fallback
                    || indexes.len() == 1
                    || self.first_index.as_ref() == Some(&package.source))
        });
        if implicit
            || (!group_fallback
                && self.missing_provider
                && !self.no_sources.for_package(&package.name))
        {
            competing.negate()
        } else {
            selected.and(competing.negate())
        }
    }
}

/// Marker environments compared for each locked dependency identity.
struct DependencyMarkers {
    marker: MarkerTree,
    forbidden_conflict: MarkerTree,
    raw_conflict: MarkerTree,
}

/// Reconstruct the dependency sections implied by refreshed package declarations.
struct ExpectedPackageDependencies<'lock> {
    lock: &'lock Lock,
    package: &'lock Package,
    declarations: BTreeSet<Requirement>,
    provides_extra: &'lock [ExtraName],
    dependency_groups: BTreeMap<GroupName, BTreeSet<Requirement>>,
    source_requirements: &'lock DependencySources<'lock>,
    /// Marker environments and conflict contexts in which each requested extra is active.
    activated_extras: BTreeMap<ExtraName, UniversalMarker>,
    /// Environments where the package itself can be selected.
    package_marker: UniversalMarker,
    /// The package environment before package-specific resolution forks are applied.
    unforked_package_marker: UniversalMarker,
    /// The lockfile-wide environment used to simplify dependency markers.
    lock_marker: SimplifiedMarkerTree,
    /// Workspace root used to normalize and compare locked source identities.
    workspace_root: &'lock Path,
}

impl<'lock> ExpectedPackageDependencies<'lock> {
    fn new(
        lock: &'lock Lock,
        declarations: &BTreeSet<Requirement>,
        provides_extra: &'lock [ExtraName],
        dependency_groups: &BTreeMap<GroupName, BTreeSet<Requirement>>,
        source_requirements: &'lock DependencySources<'lock>,
        modifiers: &DependencyModifiers,
        package_requires_python: Option<&VersionSpecifiers>,
        package_version: Option<&Version>,
        package: &'lock Package,
        activated_extras: BTreeMap<ExtraName, UniversalMarker>,
        workspace_root: &'lock Path,
        declarations_preprocessed: bool,
    ) -> Self {
        let package_context = package_version.map(|version| (&package.id.name, version));
        let package_scope = package_context
            .map_or(DependencyModifierScope::Global, |(name, version)| {
                DependencyModifierScope::Package(name, version)
            });
        let dependency_group_scope = package_context
            .map_or(DependencyModifierScope::Global, |(name, version)| {
                DependencyModifierScope::DependencyGroup(name, version)
            });
        let declarations = if declarations_preprocessed {
            declarations.clone()
        } else {
            modifiers
                .apply(package_scope, declarations)
                .map(Cow::into_owned)
                .collect::<BTreeSet<_>>()
        };
        let dependency_groups = dependency_groups
            .iter()
            .map(|(group, requirements)| {
                // Groups inherit global overrides but are not distribution dependencies, so
                // overrides scoped to the owning package must not rewrite their requirements.
                let requirements = modifiers
                    .apply(dependency_group_scope, requirements)
                    .map(Cow::into_owned)
                    .collect::<BTreeSet<_>>();
                (group.clone(), requirements)
            })
            .collect::<BTreeMap<_, _>>();

        // The locked edges already encode conflicts. Expanding independent conflict sets here
        // would create an exponential marker product for ordinary production requirements.
        let mut unforked_package_marker = UniversalMarker::from_combined(lock.fork_markers_union());
        if let Some(requires_python) = package_requires_python {
            unforked_package_marker.and(UniversalMarker::from_combined(
                RequiresPython::from_specifiers(requires_python.clone()).to_marker_tree(),
            ));
        }
        let mut package_marker = unforked_package_marker;
        if let Some(marker) = source_requirements.package_markers.get(&package.id) {
            package_marker.and(UniversalMarker::from_combined(marker));
        }
        package_marker.and(package.fork_marker());
        Self {
            lock,
            package,
            declarations,
            provides_extra,
            dependency_groups,
            source_requirements,
            activated_extras,
            package_marker,
            unforked_package_marker,
            lock_marker: SimplifiedMarkerTree::new(
                &lock.requires_python,
                lock.fork_markers_union(),
            ),
            workspace_root,
        }
    }

    /// Return the source environment if a locked package matches this exact declaration.
    fn package_requirement_marker(
        &self,
        package: &Package,
        requirement: &Requirement,
        requirement_environment: MarkerTree,
    ) -> Result<Option<MarkerTree>, LockError> {
        let mut source_marker = if package
            .id
            .source
            .satisfies_requirement_source(&requirement.source, self.workspace_root)?
        {
            MarkerTree::TRUE
        } else {
            MarkerTree::FALSE
        };

        // An authorized declaration selects its direct source throughout the resolution.
        // Preserve its full environment when the consumer overlaps only part of the source
        // marker; disjoint consumers may share the source but retain conflict predicates.
        if source_marker.is_false()
            && matches!(
                requirement.source,
                RequirementSource::Registry { index: None, .. }
            )
            && let Some(source_requirements) =
                self.source_requirements.requirements.get(&requirement.name)
        {
            for source_requirement in source_requirements {
                if package
                    .id
                    .source
                    .satisfies_requirement_source(&source_requirement.source, self.workspace_root)?
                {
                    let source_environment = source_requirement.marker.without_extras();
                    let marker = if !requirement_environment.is_disjoint(source_environment)
                        && !requirement_environment
                            .implies(source_environment)
                            .is_true()
                    {
                        source_requirement.marker
                    } else {
                        source_requirement.marker.only_extras()
                    };
                    source_marker = source_marker.or(marker);
                }
            }
        }

        // Workspace packages may reference themselves using ordinary registry syntax.
        if package.id == self.package.id
            && matches!(
                requirement.source,
                RequirementSource::Registry { index: None, .. }
            )
        {
            source_marker = MarkerTree::TRUE;
        }

        // The resolver includes workspace members as local requirements even when
        // `--no-sources` leaves dependencies between them in registry form.
        if source_marker.is_false()
            && let RequirementSource::Registry {
                index: None,
                specifier,
                ..
            } = &requirement.source
            && self.lock.is_workspace_member(self.package)
            && self.lock.is_workspace_member(package)
            && self.source_requirements.can_match_workspace_members
        {
            // The lock omits dynamic versions, so leave version bounds and constraints
            // on these members to the resolver.
            let constraints = &self.source_requirements.requirements;
            if package.is_dynamic()
                && (!specifier.is_empty() || constraints.get(&requirement.name).is_some())
            {
                return Ok(None);
            }
            source_marker = MarkerTree::TRUE;
        }
        let version_matches = requirement
            .source
            .version_specifiers()
            .zip(package.id.version.as_ref())
            // Projects with dynamic version omit this check.
            .is_none_or(|(specifiers, version)| specifiers.contains(version));

        if source_marker.is_false() || !version_matches {
            return Ok(None);
        }
        Ok(Some(source_marker))
    }

    /// A workspace package can retain its bound on a member even in a metadata-free
    /// lock. Matching that declaration alone can hide a changed source or an
    /// unsatisfied version bound elsewhere. If we can't match dependencies by
    /// workspace membership, recheck the package's dependency edges too.
    fn needs_member_edge_check(&self) -> bool {
        !self.source_requirements.can_match_workspace_members
            && self.lock.members().contains(self.package.name())
            && self
                .lock
                .requires_preview_features
                .contains(&PreviewFeature::LockWithoutMetadata.to_string())
    }

    /// Include recorded sections so removing their dependency edges invalidates the lock.
    fn contexts(&self) -> impl Iterator<Item = DependencyContext<'_>> + '_ {
        let is_workspace_package = self.lock.is_workspace_package(self.package);
        let extras = self
            .provides_extra
            .iter()
            .filter(|extra| is_workspace_package || self.activated_extras.contains_key(*extra))
            .chain(self.package.optional_dependencies.keys())
            .collect::<BTreeSet<_>>();
        let groups = self
            .dependency_groups
            .keys()
            .filter(|_| is_workspace_package)
            .chain(self.package.dependency_groups.keys())
            .collect::<BTreeSet<_>>();

        iter::once(DependencyContext::Production)
            .chain(extras.into_iter().map(DependencyContext::Extra))
            .chain(groups.into_iter().map(DependencyContext::Group))
    }

    /// Preserve source, requested-extra, and workspace-project conflicts on resolved edges.
    fn requirement_conflict_marker(
        &self,
        context: DependencyContext<'_>,
        requirement: &Requirement,
        include_requested_extras: bool,
    ) -> Option<UniversalMarker> {
        if self.lock.conflicts.is_empty() {
            return None;
        }

        let source_conflict = requirement.source.index_selector();
        let requested_conflicts = requirement
            .extras
            .iter()
            .filter(|extra| {
                include_requested_extras && self.lock.conflicts.contains(&requirement.name, *extra)
            })
            .map(|extra| ConflictItem::from((requirement.name.clone(), extra.clone())));
        let requested_project = (requirement.extras.is_empty()
            && self
                .lock
                .conflicts
                .contains(&requirement.name, ConflictKindRef::Project))
        .then(|| ConflictItem::from(requirement.name.clone()));
        let mut conflicts = source_conflict
            .cloned()
            .into_iter()
            .chain(requested_conflicts)
            .chain(requested_project)
            .peekable();
        let selected = context.selected_conflict(&self.package.id.name, &self.lock.conflicts);
        let has_source_forks =
            Lock::has_source_forks(self.lock.packages_for_name(&requirement.name));
        let selected_conflict_is_relevant =
            selected.is_some() && (!requirement.extras.is_empty() || has_source_forks);
        if conflicts.peek().is_none() && !selected_conflict_is_relevant {
            return None;
        }
        let mut marker = UniversalMarker::TRUE;
        for conflict in conflicts.chain(selected) {
            marker.and(UniversalMarker::new(
                MarkerTree::TRUE,
                ConflictMarker::from_conflict_item(&conflict),
            ));
        }
        Some(marker)
    }

    /// Restore only this package's reachable project-conflict context.
    fn context_parent_marker(&self, context: DependencyContext<'_>) -> UniversalMarker {
        let mut package_marker = self.package_marker;
        if let DependencyContext::Extra(extra) = context
            && !self.lock.is_workspace_package(self.package)
            && let Some(activation) = self.activated_extras.get(extra)
        {
            package_marker.and(self.extra_activation_marker(*activation));
        }
        if let DependencyContext::Extra(extra) = context
            && !self.lock.is_workspace_package(self.package)
            && let Some(marker) = self
                .source_requirements
                .package_markers
                .get_extra(&self.package.id, extra)
        {
            package_marker.and(UniversalMarker::from_combined(marker.without_extras()));
        }
        if !self
            .lock
            .conflicts
            .contains(&self.package.id.name, ConflictKindRef::Project)
        {
            return package_marker;
        }

        let activation = match context {
            DependencyContext::Production => UniversalMarker::from_combined(
                context.conflict_marker(&self.package.id.name, &self.lock.conflicts),
            ),
            DependencyContext::Extra(extra) if !self.project_conflicts_with_extra(extra) => {
                UniversalMarker::new(
                    MarkerTree::TRUE,
                    ConflictMarker::from_conflict_item(&ConflictItem::from(
                        self.package.id.name.clone(),
                    )),
                )
            }
            DependencyContext::Extra(_) | DependencyContext::Group(_) => return package_marker,
        };
        package_marker.and(activation);
        package_marker
    }

    /// Reconstruct the complete extra, group, and conflict reachability of this dependency node.
    fn context_activation_marker(
        &self,
        context: DependencyContext<'_>,
        parent_marker: UniversalMarker,
    ) -> UniversalMarker {
        let mut activation = parent_marker;
        if let DependencyContext::Extra(extra) = context
            && !self.lock.is_workspace_package(self.package)
            && let Some(extra_activation) = self.activated_extras.get(extra)
        {
            activation.and(*extra_activation);
        }
        // A group edge only needs coverage when the group is selected. Its index can
        // introduce a group marker even if the group has no declared conflicts.
        let selected = if let DependencyContext::Group(group) = context
            && uv_preview::is_enabled(PreviewFeature::LockWithoutMetadata)
            && !self.lock.conflicts.is_empty()
        {
            Some(ConflictItem::from((
                self.package.id.name.clone(),
                group.clone(),
            )))
        } else {
            context.selected_conflict(&self.package.id.name, &self.lock.conflicts)
        };
        if let Some(selected) = selected {
            activation.and(UniversalMarker::new(
                MarkerTree::TRUE,
                ConflictMarker::from_conflict_item(&selected),
            ));
        }
        activation
    }

    /// Preserve project selections while removing extra and group selections from activation.
    fn extra_activation_marker(&self, activation: UniversalMarker) -> UniversalMarker {
        let mut marker = UniversalMarker::from_combined(activation.pep508());
        for project in self
            .lock
            .conflicts
            .iter()
            .flat_map(ConflictSet::iter)
            .filter(|item| matches!(item.kind().as_ref(), ConflictKindRef::Project))
        {
            let mut without_project = activation;
            without_project.assume_not_conflict_item(project);
            if without_project.is_false() {
                marker.and(UniversalMarker::new(
                    MarkerTree::TRUE,
                    ConflictMarker::from_conflict_item(project),
                ));
            }
        }
        marker
    }

    /// Remove extra selections while retaining required and excluded project branches.
    fn project_activation_marker(&self, activation: UniversalMarker) -> UniversalMarker {
        let mut marker = self.extra_activation_marker(activation);
        for project in self
            .lock
            .conflicts
            .iter()
            .flat_map(ConflictSet::iter)
            .filter(|item| matches!(item.kind().as_ref(), ConflictKindRef::Project))
        {
            let mut included = activation;
            let project_marker = UniversalMarker::new(
                MarkerTree::TRUE,
                ConflictMarker::from_conflict_item(project),
            );
            included.and(project_marker);
            included.and(UniversalMarker::new(
                MarkerTree::TRUE,
                ConflictMarker::from_relevant_conflicts(
                    &self.lock.conflicts,
                    [activation, project_marker],
                ),
            ));
            if marker_is_unreachable(&self.lock.requires_python, included.combined()) {
                marker.and(UniversalMarker::new(
                    MarkerTree::TRUE,
                    ConflictMarker::from_conflict_item(project).negate(),
                ));
            }
        }
        marker
    }

    /// Choose the parent context that preserves package and resolution forks on child edges.
    fn simplification_parent_marker(
        &self,
        context: DependencyContext<'_>,
        parent_marker: UniversalMarker,
    ) -> UniversalMarker {
        if self.lock.conflicts.is_empty() {
            return parent_marker;
        }

        let DependencyContext::Extra(extra) = context else {
            return self.unforked_package_marker;
        };
        let Some(activation) = self.activated_extras.get(extra) else {
            return self.unforked_package_marker;
        };
        if !activation.has_conflict_marker() || !self.package.fork_markers.is_empty() {
            return self.unforked_package_marker;
        }

        let activation_marker =
            SimplifiedMarkerTree::new(&self.lock.requires_python, activation.pep508())
                .as_simplified_marker_tree();
        let selects_resolution_fork = self.lock.fork_markers.iter().any(|fork_marker| {
            let fork_marker =
                SimplifiedMarkerTree::new(&self.lock.requires_python, fork_marker.pep508())
                    .as_simplified_marker_tree();
            !fork_marker.is_true() && activation_marker.is_disjoint(fork_marker.negate())
        });
        if selects_resolution_fork {
            self.unforked_package_marker
        } else {
            parent_marker
        }
    }

    /// Return whether an extra and its project belong to the same conflict set.
    fn project_conflicts_with_extra(&self, extra: &ExtraName) -> bool {
        self.lock.conflicts.iter().any(|conflict_set| {
            conflict_set.contains(&self.package.id.name, ConflictKindRef::Project)
                && conflict_set.contains(&self.package.id.name, extra)
        })
    }

    /// Exclude conflict selections that cannot coexist with the selected item.
    fn exclude_conflicting_items(&self, marker: &mut UniversalMarker, selected: &ConflictItem) {
        for conflict_set in self.lock.conflicts.iter() {
            if conflict_set.iter().any(|conflict| conflict == selected) {
                for conflict in conflict_set.iter() {
                    if conflict != selected {
                        marker.assume_not_conflict_item(conflict);
                    }
                }
            }
        }
    }

    /// Return selections that cannot coexist with a required conflict item.
    fn conflicting_alternatives(&self, required: &ConflictItem) -> UniversalMarker {
        let mut alternatives = UniversalMarker::FALSE;
        for conflicts in self.lock.conflicts.iter() {
            if !conflicts.iter().any(|conflict| conflict == required) {
                continue;
            }
            for conflict in conflicts.iter().filter(|conflict| *conflict != required) {
                alternatives.or(UniversalMarker::new(
                    MarkerTree::TRUE,
                    ConflictMarker::from_conflict_item(conflict),
                ));
            }
        }
        alternatives
    }

    /// Return whether a selected extra conflicts with another selection on its own package.
    fn has_local_conflicting_extra(
        &self,
        package: &PackageName,
        extras: &BTreeSet<ExtraName>,
    ) -> bool {
        extras.iter().any(|extra| {
            let selected = ConflictItem::from((package.clone(), extra.clone()));
            self.lock.conflicts.iter().any(|conflicts| {
                conflicts.contains(package, extra)
                    && conflicts.iter().any(|alternative| {
                        alternative.package() == package && alternative != &selected
                    })
            })
        })
    }

    /// Return the worlds in which an incoming extra edge has an observable selection.
    fn selected_extra_payload_marker(
        &self,
        package_id: &PackageId,
        extras: &BTreeSet<ExtraName>,
        activation: UniversalMarker,
        environment: MarkerTree,
    ) -> MarkerTree {
        if extras.is_empty() {
            return MarkerTree::TRUE;
        }

        let package = self.lock.package(self.lock.by_id[package_id]);
        if Lock::has_source_forks(self.lock.packages_for_name(&package.id.name)) {
            // Source forks can carry different extra payloads, so conservatively compare the
            // incoming edge in every environment.
            return MarkerTree::TRUE;
        }

        if extras.iter().any(|extra| {
            !self.lock.conflicts.contains(&package.id.name, extra)
                || !package.has_extra_payload(extra)
        }) {
            // Only conflicting extras with dependency payloads can be narrowed to the
            // environments of those payloads; otherwise compare the full incoming edge.
            return MarkerTree::TRUE;
        }

        let mut payload_marker = MarkerTree::FALSE;
        for extra in extras {
            let Some(dependencies) = package.optional_dependencies.get(extra) else {
                return MarkerTree::TRUE;
            };

            let selected = ConflictItem::from((package.id.name.clone(), extra.clone()));
            for fork_marker in &self.lock.fork_markers {
                let mut fork = *fork_marker;
                fork.and(activation);
                fork.and(UniversalMarker::from_combined(environment));
                fork.and(UniversalMarker::new(
                    MarkerTree::TRUE,
                    ConflictMarker::from_relevant_conflicts(&self.lock.conflicts, [fork]),
                ));
                if marker_is_unreachable(&self.lock.requires_python, fork.combined()) {
                    continue;
                }

                fork.assume_not_conflict_item(&selected);
                if marker_is_unreachable(&self.lock.requires_python, fork.combined()) {
                    return MarkerTree::TRUE;
                }
            }

            for dependency in dependencies {
                payload_marker = payload_marker.or(dependency.complexified_marker.combined());
            }
        }
        payload_marker
    }

    /// Normalize reachable dependency edges for semantic comparison.
    ///
    /// Returns edges keyed by package and requested extras, combining their markers, forbidden
    /// conflict alternatives, and original conflict markers.
    fn normalize_dependency_edges(
        &self,
        dependencies: &[Dependency],
        context: DependencyContext<'_>,
        activation: UniversalMarker,
    ) -> BTreeMap<(PackageId, BTreeSet<ExtraName>), DependencyMarkers> {
        let mut comparable: BTreeMap<_, DependencyMarkers> = BTreeMap::new();
        for dependency in dependencies {
            let mut forbidden_conflict = UniversalMarker::FALSE;
            if matches!(context, DependencyContext::Production)
                && self
                    .lock
                    .conflicts
                    .contains(&self.package.id.name, ConflictKindRef::Project)
            {
                forbidden_conflict.or(self
                    .conflicting_alternatives(&ConflictItem::from(self.package.id.name.clone())));
            }
            let has_source_forks =
                Lock::has_source_forks(self.lock.packages_for_name(&dependency.package_id.name));
            if let Some(selected) =
                context.selected_conflict(&self.package.id.name, &self.lock.conflicts)
                && (!dependency.extra.is_empty() || has_source_forks)
            {
                forbidden_conflict.or(self.conflicting_alternatives(&selected));
            }
            let mut marker = dependency.complexified_marker;
            marker.and(activation);

            let package = &dependency.package_id.name;
            for extra in dependency
                .extra
                .iter()
                .filter(|extra| self.lock.conflicts.contains(package, *extra))
            {
                let selected = ConflictItem::from((package.clone(), extra.clone()));
                forbidden_conflict.or(self.conflicting_alternatives(&selected));

                // A group requesting `foo[a,b]` can have separate edges for `foo[a]`
                // and `foo[b]`. Where the group requests `foo[a]`, it activates `a`,
                // so the generated and locked markers need only agree when `a` is
                // active. Elsewhere, keep the original marker so we can detect a
                // stale `foo[a]` edge that applies only when `a` is inactive.
                if let DependencyContext::Group(group) = context
                    && let Some(requirements) = self.dependency_groups.get(group)
                {
                    let requested = context.requested_extra_marker(requirements, package, extra);
                    let mut unexpected = marker;
                    unexpected.and(UniversalMarker::from_combined(requested.negate()));
                    marker.assume_conflict_item(&selected);
                    marker.and(UniversalMarker::from_combined(requested));
                    marker.or(unexpected);
                }
            }

            let target = self.lock.package(self.lock.by_id[&dependency.package_id]);
            for alternative in self
                .lock
                .conflicts
                .iter()
                .filter(|conflicts| {
                    conflicts.contains(&dependency.package_id.name, ConflictKindRef::Project)
                })
                .flat_map(ConflictSet::iter)
            {
                let ConflictKindRef::Extra(extra) = alternative.kind().as_ref() else {
                    continue;
                };
                if alternative.package() != &dependency.package_id.name
                    || target.has_extra_payload(extra)
                    || dependencies.iter().any(|existing| {
                        existing.package_id.name == dependency.package_id.name
                            && existing.extra.contains(extra)
                    })
                {
                    continue;
                }
                marker.and(UniversalMarker::new(
                    MarkerTree::TRUE,
                    ConflictMarker::from_conflict_item(alternative).negate(),
                ));
            }
            marker.and(UniversalMarker::from_combined(
                self.lock.requires_python.to_marker_tree(),
            ));
            if matches!(context, DependencyContext::Extra(_))
                && (self
                    .lock
                    .root()
                    .is_none_or(|root| root.id != self.package.id)
                    || !self.has_local_conflicting_extra(
                        &dependency.package_id.name,
                        &dependency.extra,
                    ))
            {
                for extra in &dependency.extra {
                    if self
                        .lock
                        .conflicts
                        .contains(&dependency.package_id.name, extra)
                    {
                        marker.assume_conflict_item(&ConflictItem::from((
                            dependency.package_id.name.clone(),
                            extra.clone(),
                        )));
                    }
                }
            }
            if marker_is_unreachable(&self.lock.requires_python, marker.combined()) {
                continue;
            }

            let key = (dependency.package_id.clone(), dependency.extra.clone());
            let marker = marker.combined();
            let forbidden_conflict = forbidden_conflict.combined();
            let raw_conflict =
                UniversalMarker::new(MarkerTree::TRUE, dependency.complexified_marker.conflict())
                    .combined();
            comparable
                .entry(key)
                .and_modify(|existing| {
                    existing.marker = existing.marker.or(marker);
                    existing.forbidden_conflict =
                        existing.forbidden_conflict.or(forbidden_conflict);
                    existing.raw_conflict = existing.raw_conflict.or(raw_conflict);
                })
                .or_insert(DependencyMarkers {
                    marker,
                    forbidden_conflict,
                    raw_conflict,
                });
        }
        comparable
    }

    /// Compare dependency identities and logically equivalent marker environments.
    fn dependencies_match(
        &self,
        generated: &[Dependency],
        actual: &[Dependency],
        activation: UniversalMarker,
        context: DependencyContext<'_>,
    ) -> bool {
        if generated.is_empty() && actual.is_empty() {
            return true;
        }

        let conflicts = ConflictMarker::from_relevant_conflicts(
            &self.lock.conflicts,
            std::iter::once(activation).chain(
                generated
                    .iter()
                    .chain(actual)
                    .map(|dependency| dependency.complexified_marker),
            ),
        );
        // Exclude invalid selections before normalization assumes an extra is active.
        // Otherwise, assuming `a` turns `a and b` into `b` even when `a` and `b` conflict.
        let mut restricted_activation = activation;
        if !conflicts.is_true() {
            restricted_activation.and(UniversalMarker::new(MarkerTree::TRUE, conflicts));
        }

        let generated_comparable =
            self.normalize_dependency_edges(generated, context, restricted_activation);
        let actual_comparable =
            self.normalize_dependency_edges(actual, context, restricted_activation);
        if generated_comparable.len() != actual_comparable.len() {
            return false;
        }

        let forbidden_environment = if matches!(context, DependencyContext::Production) {
            activation.pep508()
        } else {
            activation.combined()
        };
        for (generated_entry, actual_entry) in generated_comparable.iter().zip(&actual_comparable) {
            let ((generated_id, generated_extras), generated_markers) = generated_entry;
            let ((actual_id, actual_extras), actual_markers) = actual_entry;
            let generated_marker = &generated_markers.marker;
            let forbidden_conflict = &generated_markers.forbidden_conflict;
            let actual_marker = &actual_markers.marker;
            let actual_conflict = &actual_markers.raw_conflict;

            if generated_id != actual_id || generated_extras != actual_extras {
                return false;
            }

            let has_source_forks =
                Lock::has_source_forks(self.lock.packages_for_name(&generated_id.name));
            let payload_marker = self.selected_extra_payload_marker(
                generated_id,
                generated_extras,
                activation,
                generated_marker.or(*actual_marker).without_extras(),
            );
            let base_markers_match = marker_is_unreachable(
                &self.lock.requires_python,
                generated_marker
                    .without_extras()
                    .and(actual_marker.without_extras().negate()),
            ) && marker_is_unreachable(
                &self.lock.requires_python,
                actual_marker
                    .without_extras()
                    .and(generated_marker.without_extras().negate()),
            );
            if !base_markers_match {
                return false;
            }
            let payload_markers_match = has_source_forks
                || marker_is_unreachable(
                    &self.lock.requires_python,
                    generated_marker
                        .and(actual_marker.negate())
                        .and(payload_marker),
                ) && marker_is_unreachable(
                    &self.lock.requires_python,
                    actual_marker
                        .and(generated_marker.negate())
                        .and(payload_marker),
                );
            if !payload_markers_match {
                return false;
            }

            if forbidden_conflict.is_false() {
                continue;
            }

            let mut forbidden = UniversalMarker::from_combined(
                actual_conflict
                    .and(*forbidden_conflict)
                    .and(forbidden_environment),
            );
            if matches!(context, DependencyContext::Production) && actual_conflict.is_true() {
                let actual_raw_marker = actual
                    .iter()
                    .filter(|dependency| {
                        &dependency.package_id == actual_id && &dependency.extra == actual_extras
                    })
                    .fold(MarkerTree::FALSE, |marker, dependency| {
                        marker.or(dependency.complexified_marker.combined())
                    });
                forbidden.and(UniversalMarker::from_combined(actual_raw_marker));
                forbidden.and(UniversalMarker::from_combined(generated_marker.negate()));
                forbidden.and(UniversalMarker::new(
                    MarkerTree::TRUE,
                    ConflictMarker::from_relevant_conflicts(&self.lock.conflicts, [forbidden]),
                ));
            } else {
                forbidden.and(UniversalMarker::from_combined(
                    actual_marker.and(generated_marker.negate()),
                ));
                forbidden.and(UniversalMarker::new(
                    MarkerTree::TRUE,
                    ConflictMarker::from_relevant_conflicts(
                        &self.lock.conflicts,
                        [
                            forbidden,
                            activation,
                            UniversalMarker::from_combined(*generated_marker),
                            UniversalMarker::from_combined(*actual_marker),
                        ],
                    ),
                ));
            }
            if !marker_is_unreachable(&self.lock.requires_python, forbidden.combined()) {
                return false;
            }
        }

        true
    }
}

/// Direct dependency selections from a [`Lock`] for a named package.
///
/// The dependency can come from the lock manifest, a dependency group, the production packages,
/// or a combination thereof.
#[derive(Debug)]
pub struct DependencySelection<'lock> {
    root: Option<SelectedDependency<'lock>>,
    production: Option<SelectedDependency<'lock>>,
    groups: BTreeMap<&'lock GroupName, SelectedDependency<'lock>>,
}

impl<'lock> DependencySelection<'lock> {
    /// Returns the direct requirement selection from the lock manifest.
    pub fn root(&self) -> Option<&SelectedDependency<'lock>> {
        self.root.as_ref()
    }

    /// Returns the production dependency selection.
    pub fn production(&self) -> Option<&SelectedDependency<'lock>> {
        self.production.as_ref()
    }

    /// Returns the dependency selection for the given dependency group.
    pub fn group(&self, group: &GroupName) -> Option<&SelectedDependency<'lock>> {
        self.groups.get(group)
    }
}

impl Lock {
    /// Initialize a [`Lock`] from a [`ResolverOutput`] and [`ResolverManifest`], applying any
    /// index-specific hash requirements to registry artifacts.
    ///
    /// Set `metadata_free` to return the metadata-free lock format. Selected registry extras
    /// retain their incoming edges even if they resolve to no dependencies, and Git packages
    /// retain their declaration metadata for offline source discovery.
    ///
    /// Returns an error if a proxied artifact has no hash or an artifact does not
    /// advertise its index's required algorithm.
    pub fn from_resolution(
        resolution: &ResolverOutput,
        manifest: ResolverManifest,
        root: &Path,
        supported_environments: Vec<MarkerTree>,
        index_locations: &IndexLocations,
        metadata_free: bool,
    ) -> Result<Self, LockError> {
        let mut packages = BTreeMap::new();
        let requires_python = resolution.requires_python.clone();
        let supported_environments = supported_environments
            .into_iter()
            .map(|marker| requires_python.complexify_markers(marker))
            .collect::<Vec<_>>();
        let supported_environments_marker = if supported_environments.is_empty() {
            None
        } else {
            let mut combined = MarkerTree::FALSE;
            for marker in &supported_environments {
                combined = combined.or(*marker);
            }
            Some(UniversalMarker::new(combined, ConflictMarker::TRUE))
        };
        let environment = SimplifiedMarkerTree::new(
            &requires_python,
            fork_markers_union(&resolution.fork_markers, &requires_python),
        );

        // Determine the set of packages included at multiple versions.
        let mut seen = FxHashSet::default();
        let mut duplicates = FxHashSet::default();
        for (_, dist) in resolution.base_dists() {
            if !seen.insert(dist.name()) {
                duplicates.insert(dist.name());
            }
        }

        // Lock all base packages.
        for (node_index, dist) in resolution.base_dists() {
            // If there are multiple distributions for the same package, include the markers of all
            // forks that included the current distribution.
            //
            // Canonicalize the subset of fork markers that selected this distribution to
            // match the form persisted in `uv.lock`.
            let fork_markers = if duplicates.contains(dist.name()) {
                let fork_markers = resolution
                    .fork_markers
                    .iter()
                    .filter(|fork_markers| !fork_markers.is_disjoint(dist.marker))
                    .copied()
                    .collect::<Vec<_>>();
                // A non-project root records group requirements by name, without a
                // versioned edge. Keep the conflict conditions that distinguish two
                // versions selected in the same Python and platform environment.
                let policy = if dist.marker.has_conflict_marker()
                    && manifest
                        .dependency_groups
                        .values()
                        .flatten()
                        .any(|requirement| &requirement.name == dist.name())
                {
                    ForkMarkerPolicy::PreserveConflicts
                } else {
                    ForkMarkerPolicy::PreferPep508
                };
                canonicalize_universal_markers(&fork_markers, &requires_python, policy)
            } else {
                vec![]
            };

            let mut wheel_marker = dist.marker;
            if let Some(supported_environments_marker) = supported_environments_marker {
                wheel_marker.and(supported_environments_marker);
            }
            let mut package = Package::from_annotated_dist(
                dist,
                fork_markers,
                root,
                index_locations,
                &requires_python,
                &wheel_marker,
            )?;
            // Git declarations can introduce direct sources needed by offline freshness checks.
            if metadata_free
                && matches!(package.id.source, Source::Git(..))
                && let Some(metadata) = dist.metadata()
            {
                package.metadata = PackageMetadata::from_distribution(metadata, root, dist.role)?;
            }

            if let Some(index) = dist.index()
                && let Some(route) = index_locations.proxy_route_for(index)
                && let Some(filename) = package
                    .wheels
                    .iter()
                    .find_map(|wheel| wheel.hash.is_none().then(|| wheel.filename.to_string()))
                    .or_else(|| {
                        package
                            .sdist
                            .as_ref()
                            .filter(|sdist| sdist.hash().is_none())
                            .and_then(SourceDist::filename)
                            .map(Cow::into_owned)
                    })
            {
                return Err(LockHashError::missing_proxy_hash(
                    package.id.name.clone(),
                    filename,
                    route.effective_url().without_credentials().into_owned(),
                )
                .into());
            }

            package.add_dependencies(
                DependencyContext::Production,
                &requires_python,
                resolution,
                node_index,
                environment,
                root,
            )?;

            let id = package.id.clone();
            if let Some(locked_dist) = packages.insert(id, package) {
                return Err(LockErrorKind::DuplicatePackage {
                    id: locked_dist.id.clone(),
                }
                .into());
            }
        }

        // Lock all extras and development dependencies.
        for node_index in resolution.graph.node_indices() {
            let ResolutionGraphNode::Dist(dist) = &resolution.graph[node_index] else {
                continue;
            };
            if let Some(extra) = dist.kind.extra() {
                let id = PackageId::from_annotated_dist(dist, root)?;
                let Some(package) = packages.get_mut(&id) else {
                    return Err(LockErrorKind::MissingExtraBase {
                        id,
                        extra: extra.clone(),
                    }
                    .into());
                };
                if metadata_free && matches!(package.id.source, Source::Registry(_)) {
                    // A metadata-free lock must distinguish an extra that resolved to no
                    // dependencies (including nonexistent extras) from one never requested.
                    // Keeping the section also preserves its incoming, marker-bearing edge.
                    package
                        .optional_dependencies
                        .entry(extra.clone())
                        .or_default();
                }
                package.add_dependencies(
                    DependencyContext::Extra(extra),
                    &requires_python,
                    resolution,
                    node_index,
                    environment,
                    root,
                )?;
            }
            if let Some(group) = dist.kind.group() {
                let id = PackageId::from_annotated_dist(dist, root)?;
                let Some(package) = packages.get_mut(&id) else {
                    return Err(LockErrorKind::MissingDevBase {
                        id,
                        group: group.clone(),
                    }
                    .into());
                };
                package.add_dependencies(
                    DependencyContext::Group(group),
                    &requires_python,
                    resolution,
                    node_index,
                    environment,
                    root,
                )?;
            }
        }

        let packages = packages.into_values().collect();

        let options = ResolverOptions {
            resolution_mode: resolution.options.resolution_mode,
            prerelease: resolution.options.prerelease.clone(),
            fork_strategy: resolution.options.fork_strategy,
            minimum_libc_version: resolution.options.minimum_libc_version,
            exclude_newer: resolution.options.exclude_newer.clone(),
        };
        // Canonicalize the top-level fork markers to match what is persisted in
        // `uv.lock`. In particular, conflict-only fork markers can serialize to
        // nothing at the top level, and `uv lock --check` should compare against
        // that canonical form rather than the raw resolver output.
        let fork_markers = canonicalize_universal_markers(
            &resolution.fork_markers,
            &requires_python,
            ForkMarkerPolicy::PreferPep508,
        );
        let lock = Self::new(
            VERSION,
            REVISION,
            BTreeSet::new(),
            packages,
            requires_python,
            options,
            manifest,
            Conflicts::empty(),
            supported_environments,
            vec![],
            fork_markers,
        )?;
        lock.validate_dynamic_version_scopes(uv_preview::is_enabled(
            PreviewFeature::RejectDynamicVersionExact,
        ))?;
        let lock = if uv_preview::is_enabled(PreviewFeature::ResolutionInputs) {
            lock.prune_constraints()
        } else {
            lock
        };
        Ok(if metadata_free {
            lock.without_package_metadata(&Source::later_indexes(index_locations, root))
        } else {
            lock
        })
    }

    /// Initialize a [`Lock`] from a list of [`Package`] entries.
    fn new(
        version: u32,
        revision: u32,
        mut requires_preview_features: BTreeSet<String>,
        mut packages: Vec<Package>,
        requires_python: RequiresPython,
        options: ResolverOptions,
        manifest: ResolverManifest,
        conflicts: Conflicts,
        supported_environments: Vec<MarkerTree>,
        required_environments: Vec<MarkerTree>,
        fork_markers: Vec<UniversalMarker>,
    ) -> Result<Self, LockError> {
        // Put all dependencies for each package in a canonical order and
        // check for duplicates.
        for package in &mut packages {
            package.dependencies.sort();
            for [dep1, dep2] in package.dependencies.array_windows() {
                if dep1 == dep2 {
                    return Err(LockErrorKind::DuplicateDependency {
                        id: package.id.clone(),
                        dependency: dep1.clone(),
                    }
                    .into());
                }
            }

            // Perform the same validation for optional dependencies.
            for (extra, dependencies) in &mut package.optional_dependencies {
                dependencies.sort();
                for [dep1, dep2] in dependencies.array_windows() {
                    if dep1 == dep2 {
                        return Err(LockErrorKind::DuplicateOptionalDependency {
                            id: package.id.clone(),
                            extra: extra.clone(),
                            dependency: dep1.clone(),
                        }
                        .into());
                    }
                }
            }

            // Perform the same validation for dev dependencies.
            for (group, dependencies) in &mut package.dependency_groups {
                dependencies.sort();
                for [dep1, dep2] in dependencies.array_windows() {
                    if dep1 == dep2 {
                        return Err(LockErrorKind::DuplicateDevDependency {
                            id: package.id.clone(),
                            group: group.clone(),
                            dependency: dep1.clone(),
                        }
                        .into());
                    }
                }
            }
        }
        packages.sort_by(|dist1, dist2| dist1.id.cmp(&dist2.id));

        // Check for duplicate package IDs and index packages by ID and workspace member name.
        let mut by_id = FxHashMap::default();
        let mut workspace_members = BTreeMap::new();
        for (index, dist) in packages.iter().enumerate() {
            if by_id.insert(dist.id.clone(), PackageIndex(index)).is_some() {
                return Err(LockErrorKind::DuplicatePackage {
                    id: dist.id.clone(),
                }
                .into());
            }

            // A single-project lockfile can omit its root from the manifest's member list.
            let is_member = manifest.members.contains(&dist.id.name)
                || (manifest.members.is_empty()
                    && workspace_members.is_empty()
                    && dist.id.source.is_implicit_root());
            if is_member {
                workspace_members.insert(dist.id.name.clone(), PackageIndex(index));
            }
        }

        // Build up a map from ID to extras.
        let mut extras_by_id = FxHashMap::default();
        for dist in &packages {
            for extra in dist.optional_dependencies.keys() {
                extras_by_id
                    .entry(dist.id.clone())
                    .or_insert_with(FxHashSet::default)
                    .insert(extra.clone());
            }
        }

        // Remove any non-existent extras (e.g., extras that were requested but don't exist).
        for dist in &mut packages {
            for dep in dist
                .dependencies
                .iter_mut()
                .chain(dist.optional_dependencies.values_mut().flatten())
                .chain(dist.dependency_groups.values_mut().flatten())
            {
                dep.extra.retain(|extra| {
                    extras_by_id
                        .get(&dep.package_id)
                        .is_some_and(|extras| extras.contains(extra))
                });
            }
        }

        // Check that every dependency has an entry in `by_id`. If any don't,
        // it implies we somehow have a dependency with no corresponding locked
        // package.
        for dist in &mut packages {
            for dependency in dist
                .dependencies
                .iter_mut()
                .chain(dist.optional_dependencies.values_mut().flatten())
                .chain(dist.dependency_groups.values_mut().flatten())
            {
                let Some(&index) = by_id.get(&dependency.package_id) else {
                    return Err(LockErrorKind::UnrecognizedDependency {
                        id: dist.id.clone(),
                        dependency: dependency.clone(),
                    }
                    .into());
                };
                dependency.index = index;
            }

            // Also check that our sources are consistent with whether we have
            // hashes or not.
            if let Some(requires_hash) = dist.id.source.requires_hash() {
                for wheel in &dist.wheels {
                    if requires_hash != wheel.hash.is_some() {
                        return Err(LockHashError::source_requirement(
                            dist.id.clone(),
                            "wheel",
                            requires_hash,
                        )
                        .into());
                    }
                }
            }
        }

        if packages
            .iter()
            .flat_map(|package| &package.wheels)
            .any(|wheel| wheel.filename.variant().is_some())
        {
            requires_preview_features.insert(PreviewFeature::WheelVariants.to_string());
        }

        let lock = Self {
            version,
            revision,
            requires_preview_features,
            fork_markers,
            conflicts,
            supported_environments,
            required_environments,
            requires_python,
            options,
            packages,
            by_id,
            workspace_members,
            manifest,
        };
        Ok(lock)
    }

    /// Record the conflicting groups that were used to generate this lock.
    #[must_use]
    pub fn with_conflicts(mut self, conflicts: Conflicts) -> Self {
        self.conflicts = conflicts;
        self
    }

    /// Record the required platforms that were used to generate this lock.
    #[must_use]
    pub fn with_required_environments(mut self, required_environments: Vec<MarkerTree>) -> Self {
        self.required_environments = required_environments
            .into_iter()
            .map(|marker| self.requires_python.complexify_markers(marker))
            .collect();
        self
    }

    /// Record the default groups for workspace members in a revision 5 or newer lockfile.
    ///
    /// The implicit `["dev"]` default is omitted.
    #[must_use]
    pub fn with_member_default_groups(
        mut self,
        groups: BTreeMap<PackageName, DefaultGroups>,
    ) -> Self {
        let mut groups = nonstandard_member_default_groups(groups);
        for (name, index) in &self.workspace_members {
            self.packages[index.0].default_groups = groups.remove(name);
        }
        self
    }

    /// Record the default groups for a workspace root without a `[project]` table.
    #[must_use]
    pub fn with_workspace_default_groups(mut self, groups: Option<DefaultGroups>) -> Self {
        self.manifest.default_groups = groups.filter(|groups| match groups {
            DefaultGroups::All => true,
            DefaultGroups::List(groups) => groups.as_slice() != [DEV_DEPENDENCIES.clone()],
        });
        self
    }

    /// Record member group metadata, including Python requirements inherited from included groups.
    pub fn with_member_group_metadata(
        mut self,
        packages: &BTreeMap<PackageName, WorkspaceMember>,
    ) -> Result<Self, LockError> {
        let mut metadata = collect_member_group_metadata(packages)?;
        for (name, index) in &self.workspace_members {
            self.packages[index.0].group_requires_python =
                metadata.remove(name).unwrap_or_default();
        }
        Ok(self)
    }

    /// Record dependency group metadata for a workspace root without a `[project]` table.
    #[must_use]
    pub fn with_workspace_group_metadata(
        mut self,
        groups: BTreeMap<GroupName, GroupMetadata>,
    ) -> Self {
        self.manifest.group_requires_python = groups;
        self
    }

    /// Omit package metadata when we can check the lock without it.
    ///
    /// Local declarations can be reread from disk. Remote URL and Git declarations remain in the
    /// lockfile so freshness checks can determine offline whether a source is requested or stale.
    #[must_use]
    fn without_package_metadata(mut self, later_indexes: &FxHashSet<Source>) -> Self {
        let workspace_root = self.root().map(|package| package.id.clone());
        let lock_marker = self.fork_markers_union();
        let dynamic_members = self
            .workspace_packages()
            .filter(|package| package.is_dynamic())
            .map(|package| package.name().clone())
            .collect::<FxHashSet<_>>();
        // Overrides, exclusions and extra-specific constraints apply before recursive
        // extras expand. Compare the resolved dependencies in that case, since
        // flattened declarations can hide changes to inherited dependencies.
        let can_compare_declarations = self.manifest.overrides.is_empty()
            && self.manifest.excludes.is_empty()
            && self
                .manifest
                .constraints
                .iter()
                .all(|constraint| constraint.marker == constraint.marker.without_extras());
        // A constraint on a dynamic member can add a bound absent from the declarations.
        let can_check_bounds = !dynamic_members.is_empty()
            && can_compare_declarations
            && !self
                .manifest
                .constraints
                .iter()
                .any(|constraint| dynamic_members.contains(&constraint.name));
        let mut omitted_metadata = false;
        for package in &mut self.packages {
            if matches!(package.id.source, Source::Direct(..) | Source::Git(..)) {
                continue;
            }
            for extra in &package.metadata.provides_extra {
                package
                    .optional_dependencies
                    .entry(extra.clone())
                    .or_default();
            }
            let is_member = self.manifest.members.contains(package.name());
            if is_member || workspace_root.as_ref().is_some_and(|id| id == &package.id) {
                for group in package.metadata.dependency_groups.keys() {
                    package.dependency_groups.entry(group.clone()).or_default();
                }
                // Lookahead requests all extras of a standalone project together. Checking
                // them individually can select a different index, so keep the declarations
                // to compare the pins directly.
                if self.manifest.members.is_empty()
                    && can_compare_declarations
                    && package.has_competing_extra_indexes()
                {
                    continue;
                }
            }
            // Keep the declarations for a genuine fallback. The locked
            // registry alone cannot distinguish it from a removed pin.
            if self.manifest.members.is_empty()
                && package
                    .needs_group_index_metadata(&package.metadata.dependency_groups, later_indexes)
            {
                continue;
            }
            // With `--no-sources`, a workspace dependency can retain a version bound.
            // The lock omits dynamic versions, so keep the consumer's declarations
            // to check for changed bounds without rebuilding the member.
            if can_check_bounds
                && is_member
                && package
                    .metadata
                    .requires_dist
                    .iter()
                    .chain(package.metadata.dependency_groups.values().flatten())
                    .any(|requirement| {
                        let RequirementSource::Registry {
                            index: None,
                            specifier,
                            ..
                        } = &requirement.source
                        else {
                            return false;
                        };
                        !specifier.is_empty()
                            && dynamic_members.contains(&requirement.name)
                            && !marker_is_unreachable(
                                &self.requires_python,
                                requirement.marker.and(lock_marker),
                            )
                            && package
                                .all_dependencies()
                                .any(|dependency| dependency.package_name() == &requirement.name)
                    })
            {
                continue;
            }
            omitted_metadata |= package.has_metadata();
            package.metadata = PackageMetadata::default();
        }
        if omitted_metadata {
            self.requires_preview_features
                .insert(PreviewFeature::LockWithoutMetadata.to_string());
        }

        self
    }

    /// Omit package-specific settings for packages outside the resolution.
    #[must_use]
    pub fn without_unused_exclude_newer_packages(mut self) -> Self {
        self.options.exclude_newer = self
            .options
            .exclude_newer
            .filter_packages(self.packages.iter().map(Package::name));
        self
    }

    /// Retain cutoffs for locked packages and names whose cutoffs are already stored in the lock.
    pub fn filter_exclude_newer(&self, exclude_newer: ExcludeNewer) -> ExcludeNewer {
        exclude_newer.filter_packages(
            self.packages
                .iter()
                .map(Package::name)
                .chain(self.options.exclude_newer.package.keys()),
        )
    }

    /// Returns `true` if this [`Lock`] includes `provides-extra` metadata.
    pub fn supports_provides_extra(&self) -> bool {
        // `provides-extra` was added in Version 1 Revision 1.
        (self.version(), self.revision()) >= (1, 1)
    }

    /// Returns `true` if this [`Lock`] includes entries for empty `dependency-group` metadata.
    fn includes_empty_groups(&self) -> bool {
        // Empty dependency groups are included as of https://github.com/astral-sh/uv/pull/8598,
        // but Version 1 Revision 1 is the first revision published after that change.
        (self.version(), self.revision()) >= (1, 1)
    }

    /// Returns the lockfile version.
    fn version(&self) -> u32 {
        self.version
    }

    /// Returns the lockfile revision.
    pub fn revision(&self) -> u32 {
        self.revision
    }

    /// Returns the number of packages in the lockfile.
    pub fn len(&self) -> usize {
        self.packages.len()
    }

    /// Returns `true` if the lockfile contains no packages.
    pub fn is_empty(&self) -> bool {
        self.packages.is_empty()
    }

    /// Returns the [`Package`] entries in this lock.
    pub fn packages(&self) -> &[Package] {
        &self.packages
    }

    /// Resolve package and dependency-group upgrade selections against this lockfile.
    pub fn upgrade_packages(&self, upgrade: &Upgrade) -> FxHashSet<PackageName> {
        if upgrade.is_all() {
            return self
                .packages
                .iter()
                .map(|package| package.name().clone())
                .collect();
        }

        // Resolve the full set of packages to upgrade, combining `--upgrade-package` and
        // `--upgrade-group`.
        let mut upgrade_packages = upgrade.packages().cloned().unwrap_or_default();
        if upgrade.packages().is_some()
            && let Some(groups) = upgrade.groups()
        {
            // Check package-level dependency groups (the standard case for projects with
            // a `[project]` table).
            for package in self.packages() {
                for (group_name, dependencies) in package.resolved_dependency_groups() {
                    if groups.contains(group_name) {
                        for dependency in dependencies {
                            upgrade_packages.insert(dependency.package_name().clone());
                        }
                    }
                }
            }

            // Check manifest-level dependency groups, which cover projects without a
            // `[project]` table (e.g., virtual workspace roots or PEP 723 scripts).
            for (group_name, requirements) in self.dependency_groups() {
                if groups.contains(group_name) {
                    for requirement in requirements {
                        upgrade_packages.insert(requirement.name.clone());
                    }
                }
            }
        }

        upgrade_packages
    }

    /// Return a [`HashStrategy`] that verifies artifacts recorded in this lockfile.
    ///
    /// Registry hashes apply to package names and versions; direct archive hashes apply to URLs
    /// or paths. Packages in `excluded_packages` are skipped. This strategy does not generate hashes.
    pub fn hash_strategy(
        &self,
        root: &Path,
        excluded_packages: &FxHashSet<PackageName>,
    ) -> Result<HashStrategy, LockError> {
        let mut hashes: FxHashMap<VersionId, Vec<HashDigest>> = FxHashMap::default();

        for package in &self.packages {
            if excluded_packages.contains(package.name()) {
                continue;
            }
            let (id, package_hashes) = match &package.id.source {
                Source::Registry(_) => {
                    let Some(version) = &package.id.version else {
                        continue;
                    };
                    (
                        VersionId::from_registry(package.id.name.clone(), version.clone()),
                        package.hashes(),
                    )
                }
                Source::Direct(url, source) => (
                    VersionId::from_archive(
                        url.to_url().map_err(LockErrorKind::InvalidUrl)?,
                        source.subdirectory.clone().map(Path::into_path_buf),
                    ),
                    package.hashes(),
                ),
                Source::Path(path) => (
                    VersionId::from_path(&absolute_path(root, path)?),
                    package.hashes(),
                ),
                Source::Git(..)
                | Source::Directory(_)
                | Source::Editable(_)
                | Source::Virtual(_) => continue,
            };
            if package_hashes.is_empty() {
                continue;
            }
            let digests = hashes.entry(id).or_default();
            for hash in package_hashes {
                if !digests.contains(&hash) {
                    digests.push(hash);
                }
            }
        }

        if hashes.is_empty() {
            Ok(HashStrategy::default())
        } else {
            Ok(HashStrategy::verify(Arc::new(hashes)))
        }
    }

    /// Return whether every registry artifact in the lockfile has a hash using its index's
    /// required algorithm, if any.
    pub fn satisfies_hash_algorithms(
        &self,
        root: &Path,
        index_locations: &IndexLocations,
    ) -> Result<bool, LockError> {
        for package in &self.packages {
            let Some(index) = package.index(root)? else {
                continue;
            };
            let Some(algorithm) = index_locations.hash_algorithm_for(&index) else {
                continue;
            };
            warn_index_hash_algorithm_preview();

            let mismatched =
                |hash: Option<&HashDigest>| hash.is_none_or(|hash| hash.algorithm() != algorithm);

            if package.sdist.iter().any(|sdist| mismatched(sdist.hash()))
                || package
                    .wheels
                    .iter()
                    .any(|wheel| mismatched(wheel.hash.as_ref()))
            {
                return Ok(false);
            }
        }

        Ok(true)
    }

    /// Returns the supported Python version range for the lockfile, if present.
    pub fn requires_python(&self) -> &RequiresPython {
        &self.requires_python
    }

    /// Returns the resolution mode used to generate this lock.
    pub fn resolution_mode(&self) -> ResolutionMode {
        self.options.resolution_mode
    }

    /// Returns the pre-release mode used to generate this lock.
    pub fn prerelease_mode(&self) -> PrereleaseMode {
        self.options.prerelease.global
    }

    /// Returns the pre-release policy used to generate this lock.
    pub fn prerelease(&self) -> &Prerelease {
        &self.options.prerelease
    }

    /// Returns the multi-version mode used to generate this lock.
    pub fn fork_strategy(&self) -> ForkStrategy {
        self.options.fork_strategy
    }

    /// Return the selected libc implementation and minimum version.
    pub fn minimum_libc_version(&self) -> Option<MinimumLibcVersion> {
        self.options.minimum_libc_version
    }

    /// Returns the exclude newer setting used to generate this lock.
    pub fn exclude_newer(&self) -> &ExcludeNewer {
        &self.options.exclude_newer
    }

    /// Returns the conflicting groups that were used to generate this lock.
    pub fn conflicts(&self) -> &Conflicts {
        &self.conflicts
    }

    /// Returns the supported environments that were used to generate this lock.
    pub fn supported_environments(&self) -> &[MarkerTree] {
        &self.supported_environments
    }

    /// Returns the required platforms that were used to generate this lock.
    fn required_environments(&self) -> &[MarkerTree] {
        &self.required_environments
    }

    /// Returns the workspace members that were used to generate this lock.
    pub fn members(&self) -> &BTreeSet<PackageName> {
        &self.manifest.members
    }

    /// Return the recorded default groups for workspace members, if supported by the lockfile.
    ///
    /// uv-generated lockfiles omit entries for the standard `dev` default.
    pub fn configured_member_default_groups(
        &self,
    ) -> Option<impl Iterator<Item = (&PackageName, &DefaultGroups)>> {
        ((self.version(), self.revision()) >= (VERSION, DEFAULT_GROUPS_REVISION)).then(|| {
            self.workspace_packages().filter_map(|package| {
                package
                    .default_groups
                    .as_ref()
                    .map(|groups| (&package.id.name, groups))
            })
        })
    }

    /// Return a non-project workspace root's default groups, assuming `dev` when not recorded.
    ///
    /// Returns `None` if the lockfile predates this metadata.
    pub fn workspace_default_groups(&self) -> Option<DefaultGroups> {
        ((self.version(), self.revision()) >= (VERSION, DEFAULT_GROUPS_REVISION)).then(|| {
            self.manifest
                .default_groups
                .clone()
                .unwrap_or_else(|| DefaultGroups::from_groups(vec![DEV_DEPENDENCIES.clone()]))
        })
    }

    /// Return the dependency group metadata recorded for workspace members.
    ///
    /// `None` means the lockfile predates this metadata; an absent group in a returned map has no
    /// group-specific metadata.
    pub fn member_group_metadata(
        &self,
    ) -> Option<impl Iterator<Item = (&PackageName, &BTreeMap<GroupName, GroupMetadata>)>> {
        ((self.version(), self.revision()) >= (VERSION, MEMBER_GROUP_METADATA_REVISION)).then(
            || {
                self.workspace_packages()
                    .filter(|package| !package.group_requires_python.is_empty())
                    .map(|package| (&package.id.name, &package.group_requires_python))
            },
        )
    }

    /// Return dependency group metadata for a workspace root without a `[project]` table.
    pub fn workspace_group_metadata(&self) -> &BTreeMap<GroupName, GroupMetadata> {
        &self.manifest.group_requires_python
    }

    /// Return a workspace member's default groups, assuming `dev` when not recorded.
    ///
    /// Returns `None` if the lockfile predates this metadata or the name is not a workspace member.
    /// A single-project lockfile's root counts as a member even when the workspace member list is
    /// omitted.
    pub fn member_default_groups(&self, name: &PackageName) -> Option<DefaultGroups> {
        if (self.version(), self.revision()) < (VERSION, DEFAULT_GROUPS_REVISION) {
            return None;
        }
        let index = *self.workspace_members.get(name)?;
        Some(
            self.package(index)
                .default_groups
                .clone()
                .unwrap_or_else(|| DefaultGroups::from_groups(vec![DEV_DEPENDENCIES.clone()])),
        )
    }

    /// Return local workspace member names and their paths relative to the workspace root.
    pub fn workspace_member_paths(&self) -> impl Iterator<Item = (&PackageName, &Path)> {
        self.workspace_packages().filter_map(|package| {
            let path = match &package.id.source {
                Source::Directory(path) | Source::Editable(path) | Source::Virtual(path) => {
                    path.as_ref()
                }
                Source::Registry(_) | Source::Git(..) | Source::Direct(..) | Source::Path(_) => {
                    return None;
                }
            };
            Some((package.name(), path))
        })
    }

    /// Returns `true` if the package is a workspace member.
    fn is_workspace_member(&self, package: &Package) -> bool {
        self.workspace_members
            .get(&package.id.name)
            .is_some_and(|&index| self.package(index).id == package.id)
    }

    /// Return the workspace packages, including the implicit single-project root.
    fn workspace_packages(&self) -> impl Iterator<Item = &Package> {
        self.workspace_members
            .values()
            .map(|&index| self.package(index))
    }

    /// Returns the root requirements that were used to generate this lock.
    fn requirements(&self) -> &BTreeSet<Requirement> {
        &self.manifest.requirements
    }

    /// Intersect a requirement marker with the forks that contain a package, then simplify it
    /// under the lockfile's Python requirement.
    fn root_requirement_marker(
        &self,
        requirement: &Requirement,
        package: &Package,
    ) -> Option<MarkerTree> {
        let marker = package.root_requirement_marker(requirement);
        (!marker.is_false()).then(|| self.simplify_environment(marker))
    }

    /// Returns the dependency groups that were used to generate this lock.
    pub fn dependency_groups(&self) -> &BTreeMap<GroupName, BTreeSet<Requirement>> {
        &self.manifest.dependency_groups
    }

    /// Returns the environment-specific direct dependency selections for a lock target.
    ///
    /// If `project_name` is provided, dependencies attached to that package are used. Otherwise,
    /// requirements and dependency groups attached directly to the lock manifest are used.
    pub fn dependency_selection<'lock>(
        &'lock self,
        project_name: Option<&PackageName>,
        dependency_name: &PackageName,
        marker_environment: &MarkerEnvironment,
    ) -> Result<DependencySelection<'lock>, String> {
        let (root, production, groups) = if let Some(project_name) = project_name {
            let Some(project) = self.find_by_name(project_name)? else {
                return Ok(DependencySelection {
                    root: None,
                    production: None,
                    groups: BTreeMap::new(),
                });
            };
            let production =
                self.find_project_dependency(project, dependency_name, marker_environment)?;
            let mut groups = BTreeMap::new();
            for group in project.resolved_dependency_groups().keys() {
                if let Some(dependency) = self.find_project_dependency_group(
                    project,
                    group,
                    dependency_name,
                    marker_environment,
                )? {
                    groups.insert(group, dependency);
                }
            }
            (None, production, groups)
        } else {
            let root_applies = self.manifest.requirements.iter().any(|requirement| {
                &requirement.name == dependency_name
                    && requirement.marker.evaluate(marker_environment, &[])
            });
            let group_applies =
                self.manifest
                    .dependency_groups
                    .values()
                    .flatten()
                    .any(|requirement| {
                        &requirement.name == dependency_name
                            && requirement.marker.evaluate(marker_environment, &[])
                    });

            // Lock-manifest requirements and dependency groups only record requirements, not
            // resolved package IDs. Select the environment-specific package once, then preserve
            // every applicable direct edge that selected it.
            let package = if root_applies || group_applies {
                self.find_by_markers(dependency_name, |marker| {
                    marker.evaluate_no_extras(marker_environment)
                })?
            } else {
                None
            };
            let root = package.and_then(|package| {
                let mut applicable = self.manifest.requirements.iter().filter(|requirement| {
                    &requirement.name == dependency_name
                        && requirement.marker.evaluate(marker_environment, &[])
                });
                let requirement = applicable.next()?;
                let mut selection = SelectedDependency::from_requirement(package, requirement);
                for requirement in applicable {
                    selection.extend_requirement(requirement);
                }
                Some(selection)
            });
            let mut groups = BTreeMap::new();
            if let Some(package) = package {
                for (group, requirements) in &self.manifest.dependency_groups {
                    let mut applicable = requirements.iter().filter(|requirement| {
                        &requirement.name == dependency_name
                            && requirement.marker.evaluate(marker_environment, &[])
                    });
                    let Some(requirement) = applicable.next() else {
                        continue;
                    };
                    let mut selection = SelectedDependency::from_requirement(package, requirement);
                    for requirement in applicable {
                        selection.extend_requirement(requirement);
                    }
                    groups.insert(group, selection);
                }
            }
            (root, None, groups)
        };
        Ok(DependencySelection {
            root,
            production,
            groups,
        })
    }

    /// Returns the direct dependency selected by a dependency group on a non-virtual project.
    fn find_project_dependency_group<'lock>(
        &'lock self,
        project: &'lock Package,
        group: &'lock GroupName,
        dependency_name: &PackageName,
        marker_environment: &MarkerEnvironment,
    ) -> Result<Option<SelectedDependency<'lock>>, String> {
        let Some(dependencies) = project.resolved_dependency_groups().get(group) else {
            return Ok(None);
        };
        let project_name = project.name();

        let mut selected: Option<SelectedDependency<'lock>> = None;
        for dependency in dependencies
            .iter()
            .filter(|dependency| &dependency.package_id.name == dependency_name)
        {
            // The complex marker combines the dependency's PEP 508 marker with uv's conflict
            // markers. Evaluate it with this dependency's extras and the selected group active.
            // For example, if this group declares `foo; sys_platform == 'linux'`, another
            // dependency can still keep `foo` in the universal lock on macOS; this group's edge
            // must not match there.
            if !dependency.complexified_marker.evaluate(
                marker_environment,
                std::iter::empty::<&PackageName>(),
                dependency
                    .extra
                    .iter()
                    .map(|extra| (&dependency.package_id.name, extra)),
                std::iter::once((project_name, group)),
            ) {
                continue;
            }

            let package = self.package(dependency.index);
            if selected
                .as_ref()
                .is_some_and(|selected| selected.package.id != package.id)
            {
                return Err(format!(
                    "found multiple packages matching `{dependency_name}` in dependency group `{group}` for `{project_name}`"
                ));
            }
            if let Some(selected) = selected.as_mut() {
                selected.extend_dependency(dependency);
            } else {
                selected = Some(SelectedDependency::from_dependency(
                    package,
                    dependency,
                    DependencySelectionContext::Group(project_name, group),
                ));
            }
        }
        Ok(selected)
    }

    /// Returns the direct production dependency selected on a non-virtual project.
    fn find_project_dependency<'lock>(
        &'lock self,
        project: &'lock Package,
        dependency_name: &PackageName,
        marker_environment: &MarkerEnvironment,
    ) -> Result<Option<SelectedDependency<'lock>>, String> {
        let project_name = project.name();

        let mut selected: Option<SelectedDependency<'lock>> = None;
        for dependency in project
            .dependencies()
            .iter()
            .filter(|dependency| &dependency.package_id.name == dependency_name)
        {
            if !dependency.complexified_marker.evaluate(
                marker_environment,
                std::iter::once(project_name),
                dependency
                    .extra
                    .iter()
                    .map(|extra| (&dependency.package_id.name, extra)),
                std::iter::empty::<(&PackageName, &GroupName)>(),
            ) {
                continue;
            }

            let package = self.package(dependency.index);
            if selected
                .as_ref()
                .is_some_and(|selected| selected.package.id != package.id)
            {
                return Err(format!(
                    "found multiple packages matching production dependency `{dependency_name}` for `{project_name}`"
                ));
            }
            if let Some(selected) = selected.as_mut() {
                selected.extend_dependency(dependency);
            } else {
                selected = Some(SelectedDependency::from_dependency(
                    package,
                    dependency,
                    DependencySelectionContext::Production(project_name),
                ));
            }
        }
        Ok(selected)
    }

    /// Returns the build constraints that were used to generate this lock.
    pub fn build_constraints(&self, root: &Path) -> Constraints {
        Constraints::from_specifications(
            self.manifest
                .build_constraints
                .iter()
                .cloned()
                .map(|requirement| requirement.into_absolute(root)),
        )
    }

    /// Return the set of packages that should be audited, respecting the
    /// given extras and dependency group filters.
    ///
    /// Workspace members and packages without version information are
    /// excluded unconditionally, since neither can be meaningfully looked up
    /// in an external audit source.
    pub fn auditable<'lock>(
        &'lock self,
        extras: &'lock ExtrasSpecificationWithDefaults,
        groups: &'lock DependencyGroupsWithDefaults,
        collect_filter: impl Fn(&Package) -> bool,
    ) -> Auditable<'lock> {
        // Dedupe and sort by `(name, version)` during the walk itself. Keep
        // the first `Package` reference we see for each key so that
        // downstream views (e.g. index lookup) have access to the lockfile
        // package.
        let mut by_name_version: BTreeMap<(&PackageName, &Version), &Package> = BTreeMap::default();
        self.walk_auditable(extras, groups, collect_filter, |package, version| {
            by_name_version
                .entry((package.name(), version))
                .or_insert(package);
        });
        let packages = by_name_version
            .into_iter()
            .map(|((_, version), package)| (package, version))
            .collect();
        Auditable { packages }
    }

    /// Walk the auditable dependency graph, invoking `visit` once per
    /// non-workspace package with version information.
    ///
    /// The traversal is seeded from workspace members, lock-level requirements
    /// (e.g. PEP 723 scripts), and lock-level dependency groups, then follows
    /// each reachable dependency exactly once per `(package, extra)` pair,
    /// respecting the provided extras and dependency-group filters. The same
    /// package may be visited more than once if it is reached through multiple
    /// extras — callers should deduplicate as appropriate.
    fn walk_auditable<'lock, F>(
        &'lock self,
        extras: &'lock ExtrasSpecificationWithDefaults,
        groups: &'lock DependencyGroupsWithDefaults,
        collect_filter: impl Fn(&Package) -> bool,
        mut visit: F,
    ) where
        F: FnMut(&'lock Package, &'lock Version),
    {
        // Enqueue a dependency for auditability checks: base package (no extra) first, then each activated extra.
        fn enqueue_dep<'lock>(
            seen: &mut FxHashSet<(PackageIndex, Option<&'lock ExtraName>)>,
            queue: &mut VecDeque<(PackageIndex, Option<&'lock ExtraName>)>,
            dep: &'lock Dependency,
        ) {
            for maybe_extra in std::iter::once(None).chain(dep.extra.iter().map(Some)) {
                if seen.insert((dep.index, maybe_extra)) {
                    queue.push_back((dep.index, maybe_extra));
                }
            }
        }

        // Lockfile traversal state: (package, optional extra to activate on that package).
        let mut queue: VecDeque<(PackageIndex, Option<&ExtraName>)> = VecDeque::new();
        let mut seen: FxHashSet<(PackageIndex, Option<&ExtraName>)> = FxHashSet::default();

        // Seed from workspace members. Always queue with `None` so that we can traverse
        // their dependency groups; only queue extras when prod mode is active.
        for &index in self.workspace_members.values() {
            let package = self.package(index);
            if seen.insert((index, None)) {
                queue.push_back((index, None));
            }
            if groups.prod() {
                for extra in extras.extra_names(package.optional_dependencies.keys()) {
                    if seen.insert((index, Some(extra))) {
                        queue.push_back((index, Some(extra)));
                    }
                }
            }
        }

        // Seed from requirements attached directly to the lock (e.g., PEP 723 scripts).
        for requirement in self.requirements() {
            for (index, _) in self
                .packages
                .iter()
                .enumerate()
                .filter(|(_, package)| package.id.name == requirement.name)
            {
                let index = PackageIndex(index);
                if seen.insert((index, None)) {
                    queue.push_back((index, None));
                }
                for extra in &*requirement.extras {
                    if seen.insert((index, Some(extra))) {
                        queue.push_back((index, Some(extra)));
                    }
                }
            }
        }

        // Seed from dependency groups attached directly to the lock (e.g., project-less
        // workspace roots).
        for (group, requirements) in self.dependency_groups() {
            if !groups.contains(group) {
                continue;
            }
            for requirement in requirements {
                for (index, _) in self
                    .packages
                    .iter()
                    .enumerate()
                    .filter(|(_, package)| package.id.name == requirement.name)
                {
                    let index = PackageIndex(index);
                    if seen.insert((index, None)) {
                        queue.push_back((index, None));
                    }
                    for extra in &*requirement.extras {
                        if seen.insert((index, Some(extra))) {
                            queue.push_back((index, Some(extra)));
                        }
                    }
                }
            }
        }

        while let Some((index, extra)) = queue.pop_front() {
            let package = self.package(index);
            let is_member = self.is_workspace_member(package);

            // Collect non-workspace packages that have version information
            // and pass the caller's filter.
            if !is_member && collect_filter(package) {
                if let Some(version) = package.version() {
                    visit(package, version);
                } else {
                    trace!(
                        "Skipping audit for `{}` because it has no version information",
                        package.name()
                    );
                }
            }

            // Follow allowed dependency groups.
            if is_member && extra.is_none() {
                for dep in package
                    .dependency_groups
                    .iter()
                    .filter(|(group, _)| groups.contains(group))
                    .flat_map(|(_, deps)| deps)
                {
                    enqueue_dep(&mut seen, &mut queue, dep);
                }
            }

            // Follow the regular/extra dependencies for this (package, extra) pair.
            // For workspace members in only-group mode, skip regular dependencies.
            let dependencies: &[Dependency] = match extra {
                Some(extra) => package
                    .optional_dependencies
                    .get(extra)
                    .map(Vec::as_slice)
                    .unwrap_or_default(),
                None if is_member && !groups.prod() => &[],
                None => &package.dependencies,
            };

            for dep in dependencies {
                enqueue_dep(&mut seen, &mut queue, dep);
            }
        }
    }

    /// Return the workspace root used to generate this lock.
    pub fn root(&self) -> Option<&Package> {
        self.packages.iter().find(|package| {
            if let Source::Directory(path) = &package.id.source {
                self.members().contains(package.name()) && path.as_ref() == Path::new("")
            } else {
                package.id.source.is_implicit_root()
            }
        })
    }

    /// Returns the supported environments that were used to generate this
    /// lock.
    ///
    /// The markers returned here are "simplified" with respect to the lock
    /// file's `requires-python` setting. This means these should only be used
    /// for direct comparison purposes with the supported environments written
    /// by a human in `pyproject.toml`. (Think of "supported environments" in
    /// `pyproject.toml` as having an implicit `and python_full_version >=
    /// '{requires-python-bound}'` attached to each one.)
    pub fn simplified_supported_environments(&self) -> Vec<MarkerTree> {
        self.supported_environments()
            .iter()
            .copied()
            .map(|marker| self.simplify_environment(marker))
            .collect()
    }

    /// Returns the required platforms that were used to generate this
    /// lock.
    pub fn simplified_required_environments(&self) -> Vec<MarkerTree> {
        self.required_environments()
            .iter()
            .copied()
            .map(|marker| self.simplify_environment(marker))
            .collect()
    }

    /// Simplify the given marker environment with respect to the lockfile's
    /// `requires-python` setting.
    pub fn simplify_environment(&self, marker: MarkerTree) -> MarkerTree {
        self.requires_python.simplify_markers(marker)
    }

    /// If this lockfile was built from a forking resolution with non-identical forks, return the
    /// markers of those forks, otherwise `None`.
    pub fn fork_markers(&self) -> &[UniversalMarker] {
        self.fork_markers.as_slice()
    }

    /// The marker describing the universe of this resolution.
    fn fork_markers_union(&self) -> MarkerTree {
        fork_markers_union(&self.fork_markers, &self.requires_python)
    }

    /// Checks whether the fork markers cover the entire supported marker space.
    ///
    /// Returns the actually covered and the expected marker space on validation error.
    pub fn check_marker_coverage(&self) -> Result<(), (MarkerTree, MarkerTree)> {
        let fork_markers_union = self.fork_markers_union();
        let environments_union = implicit_constraints_marker(
            self.requires_python.to_marker_tree(),
            &self.supported_environments,
        );
        if fork_markers_union.negate().is_disjoint(environments_union) {
            Ok(())
        } else {
            Err((fork_markers_union, environments_union))
        }
    }

    /// Checks whether the new requires-python specification is disjoint with
    /// the fork markers in this lock file.
    ///
    /// If they are disjoint, then the union of the fork markers along with the
    /// given requires-python specification (converted to a marker tree) are
    /// returned.
    ///
    /// When disjoint, the fork markers in the lock file should be dropped and
    /// not used.
    pub fn requires_python_coverage(
        &self,
        new_requires_python: &RequiresPython,
    ) -> Result<(), (MarkerTree, MarkerTree)> {
        let fork_markers_union = self.fork_markers_union();
        let new_requires_python = new_requires_python.to_marker_tree();
        if fork_markers_union.is_disjoint(new_requires_python) {
            Err((fork_markers_union, new_requires_python))
        } else {
            Ok(())
        }
    }

    /// Parses a canonical lockfile without falling back to the general TOML parser.
    ///
    /// Use [`Self::from_toml`] before using the resolution: it also checks schema
    /// compatibility and required previews, and accepts noncanonical TOML.
    pub fn from_canonical_toml(input: &str) -> Result<Self, CanonicalLockError> {
        deserialize::from_str(input)
    }

    /// Parse a lockfile, rejecting unsupported schema versions and inactive previews.
    pub fn from_toml(input: &str) -> Result<Self, LockParseError> {
        let lock = Self::from_toml_for_inspection(input)?;
        lock.check_preview_features()?;
        Ok(lock)
    }

    /// Inspect workspace membership or recorded hashes even if a required preview is disabled.
    /// Call [`Self::check_preview_features`] before using the locked resolution.
    pub fn from_toml_for_inspection(input: &str) -> Result<Self, LockParseError> {
        let lock = match Self::from_canonical_toml(input) {
            Ok(lock) => lock,
            Err(_) => deserialize::from_general_toml(input)?,
        };

        if lock.version() != VERSION {
            return Err(LockParseError::UnsupportedVersion {
                supported: VERSION,
                version: lock.version(),
            });
        }

        Ok(lock)
    }

    /// Check that the required previews are active before using the locked resolution.
    pub fn check_preview_features(&self) -> Result<(), LockPreviewError> {
        check_preview_features(&self.requires_preview_features).map_err(|reason| LockPreviewError {
            reason,
            unreadable: false,
        })
    }

    /// Returns the TOML representation of this lockfile.
    pub fn to_toml(&self) -> Result<String, toml_edit::ser::Error> {
        serialize::to_toml(self)
    }

    /// Warn about or reject version scopes that could select different dependencies between builds
    /// without a corresponding change to the locked parent version.
    pub fn validate_dynamic_version_scopes(&self, reject: bool) -> Result<(), LockError> {
        let overrides = self
            .manifest
            .overrides
            .iter()
            .filter_map(|entry| match entry {
                Override::Requirement(_) => None,
                Override::Package(entry) => Some((
                    "override-dependencies",
                    entry.package.name(),
                    entry.package.version()?,
                )),
            });
        let excludes = self
            .manifest
            .excludes
            .iter()
            .filter_map(|entry| match entry {
                ExcludeDependency::Dependency(_) => None,
                ExcludeDependency::Package(entry) => {
                    Some(("exclude-dependencies", entry.package(), entry.version()?))
                }
            });
        for (setting, name, version) in overrides.chain(excludes) {
            if self
                .packages_for_name(name)
                .iter()
                .any(|package| package.is_dynamic() && package.id.source.is_source_tree())
            {
                let error = LockError::from(LockErrorKind::DynamicVersionScope {
                    setting,
                    name: name.clone(),
                    version: version.clone(),
                });
                if reject {
                    return Err(error);
                }
                let mut hints = error.hints();
                hints.push("This warning will become an error in a future release.");
                warn_user_once_with_chain!(&error, hints);
            }
        }
        Ok(())
    }

    /// Locate every locked version without scanning unrelated sorted packages.
    fn packages_for_name(&self, name: &PackageName) -> &[Package] {
        let first = self
            .packages
            .partition_point(|package| &package.id.name < name);
        let candidates = &self.packages[first..];
        &candidates[..candidates.partition_point(|package| &package.id.name == name)]
    }

    /// Return whether packages with the same name resolve from different sources.
    fn has_source_forks(packages: &[Package]) -> bool {
        let Some((first, remaining)) = packages.split_first() else {
            return false;
        };
        remaining
            .iter()
            .any(|package| package.id.source != first.id.source)
    }

    /// Return whether a source tree belongs to the workspace or represents its root.
    fn is_workspace_package(&self, package: &Package) -> bool {
        self.members().contains(&package.id.name) || package.id.source.is_implicit_root()
    }

    /// Returns the package with the given name. If there are multiple
    /// matching packages, then an error is returned. If there are no
    /// matching packages, then `Ok(None)` is returned.
    pub fn find_by_name(&self, name: &PackageName) -> Result<Option<&Package>, String> {
        let mut found_dist = None;
        for dist in &self.packages {
            if &dist.id.name == name {
                if found_dist.is_some() {
                    return Err(format!("found multiple packages matching `{name}`"));
                }
                found_dist = Some(dist);
            }
        }
        Ok(found_dist)
    }

    /// Returns the package with the given name.
    ///
    /// If there are multiple matching packages, returns the package that
    /// corresponds to the given marker tree.
    ///
    /// If there are multiple packages that are relevant to the current
    /// markers, then an error is returned.
    ///
    /// If there are no matching packages, then `Ok(None)` is returned.
    fn find_by_markers(
        &self,
        name: &PackageName,
        evaluate: impl Fn(&UniversalMarker) -> bool,
    ) -> Result<Option<&Package>, String> {
        let mut found_dist = None;
        for dist in self.packages_for_name(name) {
            if dist.fork_markers.is_empty() || dist.fork_markers.iter().any(&evaluate) {
                if found_dist.is_some() {
                    return Err(format!("found multiple packages matching `{name}`"));
                }
                found_dist = Some(dist);
            }
        }
        Ok(found_dist)
    }

    /// Return the [`Package`] at an index in this lock's package ordering.
    fn package(&self, index: PackageIndex) -> &Package {
        &self.packages[index.0]
    }

    /// Return a [`LockSatisfactionError`] if the given
    /// extras do not match the [`Package`] metadata.
    fn satisfies_provides_extra(
        &self,
        provides_extra: &[ExtraName],
        package: &Package,
        allow_missing_package_metadata: bool,
    ) -> LockSatisfaction {
        if !self.supports_provides_extra()
            || allow_missing_package_metadata && !package.has_metadata()
        {
            return LockSatisfaction::Satisfied;
        }

        let expected: BTreeSet<_> = provides_extra.iter().collect();
        let actual: BTreeSet<_> = package.metadata.provides_extra.iter().collect();

        if expected != actual {
            let expected = provides_extra.iter().cloned().collect();
            return LockSatisfaction::Mismatch(
                LockSatisfactionError::MismatchedPackageProvidesExtra(
                    package.id.name.clone(),
                    package.id.version.clone(),
                    expected,
                    actual.into_iter().cloned().collect(),
                ),
            );
        }

        LockSatisfaction::Satisfied
    }

    /// Return a [`LockSatisfactionError`] if the given
    /// requirements do not match the [`Package`] metadata.
    fn satisfies_requires_dist(
        &self,
        requires_dist: Box<[Requirement]>,
        provides_extra: &[ExtraName],
        dependency_groups: BTreeMap<GroupName, Box<[Requirement]>>,
        source_requirements: &DependencySources<'_>,
        modifiers: &DependencyModifiers,
        package_requires_python: Option<&VersionSpecifiers>,
        package_version: Option<&Version>,
        package: &Package,
        activated_extras: &mut FxHashMap<PackageId, BTreeMap<ExtraName, UniversalMarker>>,
        remotes: &mut Option<BTreeSet<UrlString>>,
        locals: &mut Option<BTreeSet<Box<Path>>>,
        root: &Path,
        allow_missing_package_metadata: bool,
    ) -> Result<LockSatisfaction, LockError> {
        let missing_metadata = allow_missing_package_metadata && !package.has_metadata();
        let indexes = requires_dist
            .iter()
            .chain(dependency_groups.values().flatten())
            .filter_map(|requirement| match &requirement.source {
                RequirementSource::Registry {
                    index: Some(index), ..
                } => Some(index.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();

        let normalizer = RequirementNormalizer::new(root, &self.requires_python);

        // Without declarations, a removed pin looks like an unpinned fallback.
        // Treat the lock as stale even if an older lock recorded a genuine fallback.
        if missing_metadata
            && self.members().is_empty()
            && package
                .needs_group_index_metadata(&dependency_groups, &source_requirements.later_indexes)
        {
            return Ok(LockSatisfaction::Mismatch(
                LockSatisfactionError::MissingIndexMetadata(package.id.name.clone()),
            ));
        }

        // Dynamic metadata may contain flattened recursive extras.
        let flattened = if package.is_dynamic() || missing_metadata {
            let requirements = if missing_metadata {
                Self::preprocess_requirements(
                    &package.id.name,
                    package_version,
                    &requires_dist,
                    DependencyContext::Production,
                    modifiers,
                )
            } else {
                FlatRequiresDist::from_requirements(requires_dist.clone(), &package.id.name)
                    .into_iter()
                    .collect()
            };
            Some(normalizer.requirements(requirements)?)
        } else {
            None
        };

        let expected_requirements = normalizer.requirements(requires_dist)?;
        let actual = normalizer.requirements(package.metadata.requires_dist.iter().cloned())?;
        if !missing_metadata
            && expected_requirements != actual
            && flattened
                .as_ref()
                .is_none_or(|expected| expected != &actual)
        {
            return Ok(LockSatisfaction::Mismatch(
                LockSatisfactionError::MismatchedPackageRequirements(
                    package.id.name.clone(),
                    package.id.version.clone(),
                    expected_requirements.into_iter().collect(),
                    actual.into_iter().collect(),
                ),
            ));
        }

        let expected_groups = dependency_groups
            .into_iter()
            .filter(|(_, requirements)| self.includes_empty_groups() || !requirements.is_empty())
            .map(|(group, requirements)| Ok((group, normalizer.requirements(requirements)?)))
            .collect::<Result<BTreeMap<_, _>, LockError>>()?;
        let actual = package
            .metadata
            .dependency_groups
            .iter()
            .filter(|(_, requirements)| self.includes_empty_groups() || !requirements.is_empty())
            .map(|(group, requirements)| {
                Ok((
                    group.clone(),
                    normalizer.requirements(requirements.iter().cloned())?,
                ))
            })
            .collect::<Result<BTreeMap<_, _>, LockError>>()?;
        if !missing_metadata && expected_groups != actual {
            return Ok(LockSatisfaction::Mismatch(
                LockSatisfactionError::MismatchedPackageDependencyGroups(
                    package.id.name.clone(),
                    package.id.version.clone(),
                    expected_groups
                        .into_iter()
                        .map(|(group, requirements)| (group, requirements.into_iter().collect()))
                        .collect(),
                    actual
                        .into_iter()
                        .map(|(group, requirements)| (group, requirements.into_iter().collect()))
                        .collect(),
                ),
            ));
        }
        if allow_missing_package_metadata {
            let expected_requirements = expected_requirements.into_iter().collect();
            let flattened = flattened.map(|requirements| requirements.into_iter().collect());
            let expected_groups = expected_groups
                .into_iter()
                .map(|(group, requirements)| (group, requirements.into_iter().collect()))
                .collect();
            let declarations = flattened.as_ref().unwrap_or(&expected_requirements);
            let package_activated_extras = activated_extras
                .get(&package.id)
                .cloned()
                .unwrap_or_default();
            let expected = ExpectedPackageDependencies::new(
                self,
                declarations,
                provides_extra,
                &expected_groups,
                source_requirements,
                modifiers,
                package_requires_python,
                package_version,
                package,
                package_activated_extras,
                root,
                missing_metadata,
            );
            if let LockSatisfaction::Mismatch(mismatch) =
                self.satisfied_no_metadata(activated_extras, missing_metadata, &expected)?
            {
                return Ok(LockSatisfaction::Mismatch(mismatch));
            }
        }

        // Add any explicit indexes to the list of known locals or remotes. These indexes may
        // not be available as top-level configuration (i.e., if they're defined within a
        // workspace member), but we already validated that the dependencies are up-to-date, so
        // we can consider them "available". Recording indexes only after validating refreshed
        // requirements prevents stale static metadata from authorizing an unrelated locked source.
        for index in &indexes {
            Self::record_index(index, remotes, locals, root);
        }

        Ok(LockSatisfaction::Satisfied)
    }

    fn satisfied_no_metadata(
        &self,
        activated_extras: &mut FxHashMap<PackageId, BTreeMap<ExtraName, UniversalMarker>>,
        missing_metadata: bool,
        expected: &ExpectedPackageDependencies<'_>,
    ) -> Result<LockSatisfaction, LockError> {
        let package = expected.package;
        let check_edges = missing_metadata || expected.needs_member_edge_check();

        if missing_metadata && self.is_workspace_package(package) {
            let expected_extras = expected.provides_extra.iter().collect::<BTreeSet<_>>();
            if !expected_extras
                .iter()
                .copied()
                .eq(package.optional_dependencies.keys())
            {
                return Ok(LockSatisfaction::Mismatch(
                    LockSatisfactionError::MismatchedPackageProvidesExtra(
                        package.id.name.clone(),
                        package.id.version.clone(),
                        expected_extras.into_iter().cloned().collect(),
                        package.optional_dependencies.keys().cloned().collect(),
                    ),
                ));
            }

            if !expected
                .dependency_groups
                .keys()
                .eq(package.dependency_groups.keys())
            {
                let actual = package
                    .dependency_groups
                    .keys()
                    .map(|group| {
                        (
                            group.clone(),
                            expected
                                .dependency_groups
                                .get(group)
                                .cloned()
                                .unwrap_or_default(),
                        )
                    })
                    .collect();
                return Ok(LockSatisfaction::Mismatch(
                    LockSatisfactionError::MismatchedPackageDependencyGroups(
                        package.id.name.clone(),
                        package.id.version.clone(),
                        expected.dependency_groups.clone(),
                        actual,
                    ),
                ));
            }
        }

        for context in expected.contexts() {
            if let DependencyContext::Extra(extra) = context
                && !expected.provides_extra.contains(extra)
            {
                if missing_metadata {
                    return Ok(LockSatisfaction::Mismatch(
                        LockSatisfactionError::MismatchedPackageDependencies(
                            package.id.name.clone(),
                            package.id.version.clone(),
                            Vec::new(),
                            context.dependencies(package).to_vec(),
                        ),
                    ));
                }
                continue;
            }

            // Optional sections on dependencies matter only after an incoming edge requests the
            // extra. Empty declared sections are retained separately for frozen selection.
            if let DependencyContext::Extra(extra) = context
                && !self.is_workspace_package(package)
                && !expected.activated_extras.contains_key(extra)
            {
                continue;
            }

            let parent_marker = expected.context_parent_marker(context);
            let activation_marker = expected.context_activation_marker(context, parent_marker);
            let simplification_parent_marker =
                expected.simplification_parent_marker(context, parent_marker);
            let mut generated = Vec::new();
            let builder = LockedDependencyBuilder::new(
                &self.requires_python,
                expected.lock_marker,
                activation_marker,
                parent_marker,
                simplification_parent_marker,
            );
            let complete =
                builder.add_requirements(&mut generated, expected, context, activated_extras)?;
            generated.sort();
            if !check_edges {
                continue;
            }
            let actual = context.dependencies(package);
            if !complete
                || !expected.dependencies_match(&generated, actual, activation_marker, context)
            {
                return Ok(LockSatisfaction::Mismatch(
                    LockSatisfactionError::MismatchedPackageDependencies(
                        package.id.name.clone(),
                        package.id.version.clone(),
                        generated,
                        actual.to_vec(),
                    ),
                ));
            }
        }

        Ok(LockSatisfaction::Satisfied)
    }

    fn record_index(
        index: &IndexMetadata,
        remotes: &mut Option<BTreeSet<UrlString>>,
        locals: &mut Option<BTreeSet<Box<Path>>>,
        root: &Path,
    ) {
        match &index.url {
            IndexUrl::Pypi(_) | IndexUrl::Url(_) => {
                if let Some(remotes) = remotes.as_mut() {
                    remotes.insert(UrlString::from(index.url().without_credentials().as_ref()));
                }
            }
            IndexUrl::Path(url) => {
                if let Some(locals) = locals.as_mut()
                    && let Some(path) = url.to_file_path().ok().and_then(|path| {
                        try_relative_to_if(&path, root, url.prefers_relative()).ok()
                    })
                {
                    locals.insert(path.into_boxed_path());
                }
            }
        }
    }

    /// Check whether the lock matches the project structure, requirements and configuration.
    #[instrument(skip_all)]
    pub async fn satisfies<Context: BuildContext>(
        &self,
        root: &Path,
        packages: &BTreeMap<PackageName, WorkspaceMember>,
        members: &[PackageName],
        required_members: &BTreeMap<PackageName, Editability>,
        requirements: &[Requirement],
        constraints: &[Requirement],
        overrides: &[Override<Requirement>],
        excludes: &[ExcludeDependency],
        build_constraints: &Constraints,
        dependency_groups: &BTreeMap<GroupName, Vec<Requirement>>,
        workspace_group_metadata: &BTreeMap<GroupName, GroupMetadata>,
        workspace_default_groups: Option<&DefaultGroups>,
        dependency_metadata: &DependencyMetadata,
        indexes: Option<&IndexLocations>,
        index_strategy: IndexStrategy,
        tags: &Tags,
        markers: &MarkerEnvironment,
        build_options: &BuildOptions,
        hasher: &HashStrategy,
        index: &DistributionMetadataIndex,
        database: &DistributionDatabase<'_, Context>,
        allow_missing_package_metadata: bool,
    ) -> Result<LockSatisfaction, LockError> {
        let mut queue: VecDeque<PackageIndex> = VecDeque::new();
        let mut seen = FxHashSet::default();
        let mut activated_extras: FxHashMap<PackageId, BTreeMap<ExtraName, UniversalMarker>> =
            FxHashMap::default();
        let mut validated_extras: FxHashMap<PackageIndex, BTreeMap<ExtraName, UniversalMarker>> =
            FxHashMap::default();

        // Validate that the lockfile was generated with the same root members.
        {
            let expected = members.iter().cloned().collect::<BTreeSet<_>>();
            let actual = &self.manifest.members;
            if expected != *actual {
                return Ok(LockSatisfaction::Mismatch(
                    LockSatisfactionError::MismatchedMembers(expected, actual.clone()),
                ));
            }
        }

        // Older lockfiles did not record defaults, so they remain valid without this check.
        if let Some(actual) = self.configured_member_default_groups() {
            let expected = nonstandard_member_default_groups(
                packages
                    .iter()
                    .filter_map(|(name, member)| {
                        member
                            .pyproject_toml()
                            .configured_default_groups()
                            .cloned()
                            .map(|groups| (name.clone(), groups))
                    })
                    .collect(),
            );
            let actual = nonstandard_member_default_groups(
                actual
                    .map(|(name, groups)| (name.clone(), groups.clone()))
                    .collect(),
            );
            if expected != actual {
                return Ok(LockSatisfaction::Mismatch(
                    LockSatisfactionError::MismatchedMemberDefaultGroups(expected, actual),
                ));
            }
        }

        // Older lockfiles did not record root defaults, so they remain valid without this check.
        if let Some(expected) = workspace_default_groups
            && let Some(actual) = self.workspace_default_groups()
            && *expected != actual
        {
            return Ok(LockSatisfaction::Mismatch(
                LockSatisfactionError::MismatchedWorkspaceDefaultGroups(expected.clone(), actual),
            ));
        }

        if let Some(actual) = self.member_group_metadata() {
            let expected = collect_member_group_metadata(packages)?;
            let actual = actual
                .map(|(name, groups)| (name.clone(), groups.clone()))
                .collect();
            if expected != actual {
                return Ok(LockSatisfaction::Mismatch(
                    LockSatisfactionError::MismatchedMemberGroupMetadata(expected, actual),
                ));
            }
        }

        // Missing metadata is equivalent to having no group-specific Python requirements.
        // A lockfile must be updated when the workspace declares an unrecorded requirement.
        let actual = self.workspace_group_metadata();
        if workspace_group_metadata != actual {
            return Ok(LockSatisfaction::Mismatch(
                LockSatisfactionError::MismatchedWorkspaceGroupMetadata(
                    workspace_group_metadata.clone(),
                    actual.clone(),
                ),
            ));
        }

        // Validate that the member sources have not changed (e.g., that they've switched from
        // virtual to non-virtual or vice versa).
        for (name, member) in packages {
            let source = match self.find_by_name(name) {
                Ok(Some(package)) => Some(package),
                Ok(None) => {
                    return Ok(LockSatisfaction::Mismatch(
                        LockSatisfactionError::MissingRoot(name.clone()),
                    ));
                }
                Err(_) => None,
            };

            // Determine whether the member was required by any other member.
            let value = required_members.get(name);
            let is_required_member = value.is_some();
            let editability = value.copied().flatten();

            // Verify that the member is virtual (or not).
            let expected_virtual = !member.pyproject_toml().is_package(!is_required_member);
            let actual_virtual =
                source.map(|package| matches!(package.id.source, Source::Virtual(..)));
            if actual_virtual != Some(expected_virtual) {
                return Ok(LockSatisfaction::Mismatch(if expected_virtual {
                    LockSatisfactionError::ExpectedVirtual(name.clone())
                } else {
                    LockSatisfactionError::UnexpectedVirtual(name.clone())
                }));
            }

            // Verify that the member is editable (or not).
            let expected_editable = if expected_virtual {
                false
            } else {
                editability.unwrap_or(true)
            };
            let actual_editable =
                source.map(|package| matches!(package.id.source, Source::Editable(..)));
            if actual_editable != Some(expected_editable) {
                return Ok(LockSatisfaction::Mismatch(if expected_editable {
                    LockSatisfactionError::ExpectedEditable(name.clone())
                } else {
                    LockSatisfactionError::UnexpectedEditable(name.clone())
                }));
            }

            // Before matching dependencies by workspace membership, check the locked directories.
            // A member's old directory can still contain matching metadata after a move.
            if allow_missing_package_metadata
                && let Some(package) = source
                && package.id.source.as_source_tree().is_none_or(|path| {
                    normalize_path(root.join(path)) != normalize_path(member.root().as_path())
                })
            {
                return Ok(LockSatisfaction::Mismatch(
                    LockSatisfactionError::MismatchedMemberPath(name.clone()),
                ));
            }
        }

        let normalizer = RequirementNormalizer::new(root, &self.requires_python);

        // Validate that the lockfile was generated with equivalent requirements.
        {
            let expected = normalizer.requirements(requirements.iter().cloned())?;
            let actual = normalizer.requirements(self.manifest.requirements.iter().cloned())?;
            if expected != actual {
                return Ok(LockSatisfaction::Mismatch(
                    LockSatisfactionError::MismatchedRequirements(
                        expected.into_iter().collect(),
                        actual.into_iter().collect(),
                    ),
                ));
            }
        }

        let filter = ManifestFilter::from_lock(self);
        let omit_constraints = uv_preview::is_enabled(PreviewFeature::ResolutionInputs);

        let normalized_constraints: BTreeSet<_> = {
            let expected = normalizer.constraints(
                constraints
                    .iter()
                    .filter(|entry| {
                        filter.includes_constraint(entry)
                            && (!omit_constraints || !self.can_omit_constraint(entry))
                    })
                    .cloned(),
            )?;
            let actual = normalizer.constraints(
                self.manifest
                    .constraints
                    .iter()
                    .filter(|entry| !omit_constraints || !self.can_omit_constraint(entry))
                    .cloned(),
            )?;
            if expected != actual {
                return Ok(LockSatisfaction::Mismatch(
                    LockSatisfactionError::MismatchedConstraints(
                        expected.into_iter().collect(),
                        actual.into_iter().collect(),
                    ),
                ));
            }
            expected
                .into_iter()
                .map(|mut requirement| {
                    requirement.marker = requirement.marker.resolve_variants_off();
                    requirement
                })
                .collect()
        };

        let normalized_overrides = {
            let expected = normalizer.overrides(
                overrides
                    .iter()
                    .filter(|entry| filter.includes_override(entry))
                    .cloned(),
            )?;
            let actual = normalizer.overrides(self.manifest.overrides.iter().cloned())?;
            if expected != actual {
                return Ok(LockSatisfaction::Mismatch(
                    LockSatisfactionError::MismatchedOverrides(
                        expected.into_iter().collect(),
                        actual.into_iter().collect(),
                    ),
                ));
            }
            expected.into_inner()
        };

        {
            let expected = NormalizedExcludes::from(
                excludes
                    .iter()
                    .filter(|entry| filter.includes_exclusion(entry))
                    .cloned()
                    .collect::<Vec<_>>(),
            );
            let actual = NormalizedExcludes::from(
                self.manifest.excludes.iter().cloned().collect::<Vec<_>>(),
            );
            if expected != actual {
                return Ok(LockSatisfaction::Mismatch(
                    LockSatisfactionError::MismatchedExcludes(
                        expected.into_iter().collect(),
                        actual.into_iter().collect(),
                    ),
                ));
            }
        }

        let mut source_tree_metadata = FxHashMap::default();

        // Validate that the lockfile was generated with the same build constraints.
        {
            let normalize_build_constraint = |constraint: NameRequirementSpecification| {
                Ok::<_, LockError>(NameRequirementSpecification {
                    requirement: normalize_requirement(
                        constraint.requirement,
                        root,
                        &self.requires_python,
                    )?,
                    hashes: constraint.hashes,
                })
            };
            let expected: BTreeSet<_> = build_constraints
                .specifications()
                .cloned()
                .map(normalize_build_constraint)
                .collect::<Result<_, _>>()?;
            let actual: BTreeSet<_> = self
                .manifest
                .build_constraints
                .iter()
                .cloned()
                .map(normalize_build_constraint)
                .collect::<Result<_, _>>()?;
            if expected != actual {
                return Ok(LockSatisfaction::Mismatch(
                    LockSatisfactionError::MismatchedBuildConstraints(expected, actual),
                ));
            }
        }

        {
            let expected = dependency_groups
                .iter()
                .filter(|(_, requirements)| !requirements.is_empty())
                .map(|(group, requirements)| {
                    Ok((
                        group.clone(),
                        normalizer.requirements(requirements.iter().cloned())?,
                    ))
                })
                .collect::<Result<BTreeMap<_, _>, LockError>>()?;
            let actual = self
                .manifest
                .dependency_groups
                .iter()
                .filter(|(_, requirements)| !requirements.is_empty())
                .map(|(group, requirements)| {
                    Ok((
                        group.clone(),
                        normalizer.requirements(requirements.iter().cloned())?,
                    ))
                })
                .collect::<Result<BTreeMap<_, _>, LockError>>()?;
            if expected != actual {
                return Ok(LockSatisfaction::Mismatch(
                    LockSatisfactionError::MismatchedDependencyGroups(
                        expected
                            .into_iter()
                            .map(|(group, requirements)| {
                                (group, requirements.into_iter().collect())
                            })
                            .collect(),
                        actual
                            .into_iter()
                            .map(|(group, requirements)| {
                                (group, requirements.into_iter().collect())
                            })
                            .collect(),
                    ),
                ));
            }
        }

        // Validate that the lockfile was generated with the same static metadata.
        {
            let expected = dependency_metadata
                .values()
                .filter(|entry| filter.includes_metadata(entry))
                .cloned()
                .collect::<BTreeSet<_>>();
            let actual = &self.manifest.dependency_metadata;
            if expected != *actual {
                return Ok(LockSatisfaction::Mismatch(
                    LockSatisfactionError::MismatchedStaticMetadata(expected, actual.clone()),
                ));
            }
        }

        let modifiers = Overrides::from_entries(normalized_overrides).map(|overrides| {
            DependencyModifiers::new(overrides, Excludes::from_entries(excludes.iter().cloned()))
        });
        // Skip the version check if a package-scoped override uses an unsupported source, such as
        // a direct URL or a named index. Standard validation can still compare the package's
        // current requirements with those saved in the lockfile. The `lock-without-metadata`
        // preview needs the overrides to check the resolved dependencies, so return the error below.
        if let Ok(modifiers) = &modifiers
            && let Some(mismatch) = VersionChecker::check(
                self,
                packages,
                dependency_metadata,
                Constraints::from_requirements(normalized_constraints.iter().cloned()),
                modifiers,
            )
        {
            return Ok(LockSatisfaction::Mismatch(mismatch));
        }

        let dependency_modifiers = if allow_missing_package_metadata {
            modifiers.map_err(LockErrorKind::InvalidScopedOverride)?
        } else {
            DependencyModifiers::default()
        };
        // Projectless workspace groups and scripts are root declarations, so apply only
        // global overrides and exclusions before using them for sources or validation.
        let root_requirements = dependency_modifiers
            .apply(
                DependencyModifierScope::Global,
                requirements
                    .iter()
                    .chain(dependency_groups.values().flatten()),
            )
            .collect::<Vec<_>>();
        let dependency_sources = if allow_missing_package_metadata {
            Box::pin(self.collect_dependency_sources(
                normalized_constraints,
                constraints,
                &root_requirements,
                indexes,
                index_strategy,
                dependency_metadata,
                &dependency_modifiers,
                root,
                tags,
                markers,
                build_options,
                hasher,
                index,
                database,
                &mut source_tree_metadata,
            ))
            .await?
        } else {
            DependencySources::default()
        };

        // Collect the set of available indexes (both `--index-url` and `--find-links` entries).
        let mut remotes = indexes.map(|locations| {
            locations
                .allowed_indexes()
                .into_iter()
                .filter_map(|index| match index.url() {
                    IndexUrl::Pypi(_) | IndexUrl::Url(_) => {
                        Some(UrlString::from(index.url().without_credentials().as_ref()))
                    }
                    IndexUrl::Path(_) => None,
                })
                .collect::<BTreeSet<_>>()
        });

        let mut locals = indexes.map(|locations| {
            locations
                .allowed_indexes()
                .into_iter()
                .filter_map(|index| match index.url() {
                    IndexUrl::Pypi(_) | IndexUrl::Url(_) => None,
                    IndexUrl::Path(url) => {
                        let path = url.to_file_path().ok()?;
                        let path = try_relative_to_if(&path, root, url.prefers_relative())
                            .ok()?
                            .into_boxed_path();
                        Some(path)
                    }
                })
                .collect::<BTreeSet<_>>()
        });

        // Add the workspace packages to the queue.
        for root_name in packages.keys() {
            let root = self
                .find_by_name(root_name)
                .expect("found too many packages matching root");

            let Some(root) = root else {
                // The package is not in the lockfile, so it can't be satisfied.
                return Ok(LockSatisfaction::Mismatch(
                    LockSatisfactionError::MissingRoot(root_name.clone()),
                ));
            };

            let package_index = self.by_id[&root.id];
            if seen.insert(package_index) {
                queue.push_back(package_index);
            }
        }

        // Add requirements attached directly to the target root (e.g., PEP 723 requirements or
        // dependency groups in workspaces without a `[project]` table).
        for requirement in &root_requirements {
            if let RequirementSource::Registry {
                index: Some(index), ..
            } = &requirement.source
            {
                Self::record_index(index, &mut remotes, &mut locals, root);
            }
        }

        if !root_requirements.is_empty() {
            for requirement in root_requirements {
                for package in self.packages_for_name(&requirement.name) {
                    if !package.id.source.is_source_tree() {
                        continue;
                    }
                    if allow_missing_package_metadata {
                        if !Self::package_satisfies_requirement(package, &requirement, root)? {
                            continue;
                        }
                        let is_bare_registry_requirement = matches!(
                            requirement.source,
                            RequirementSource::Registry { index: None, .. }
                        );
                        let source_is_reachable = dependency_sources
                            .package_markers
                            .get(&package.id)
                            .is_some_and(|marker| !marker.and(requirement.marker).is_false());
                        if is_bare_registry_requirement && !source_is_reachable {
                            continue;
                        }
                    }

                    let marker = if package.fork_markers.is_empty() {
                        requirement.marker
                    } else {
                        let mut combined = MarkerTree::FALSE;
                        for fork_marker in &package.fork_markers {
                            combined = combined.or(fork_marker.pep508());
                        }
                        combined = combined.and(requirement.marker);
                        combined
                    };
                    if marker.is_false() {
                        continue;
                    }
                    if !marker.evaluate(markers, &[]) {
                        continue;
                    }

                    let activated = activated_extras.entry(package.id.clone()).or_default();
                    let activation = UniversalMarker::from_combined(marker);
                    for extra in &requirement.extras {
                        activated
                            .entry(extra.clone())
                            .and_modify(|existing| existing.or(activation))
                            .or_insert(activation);
                    }

                    let package_index = self.by_id[&package.id];
                    if seen.insert(package_index) {
                        queue.push_back(package_index);
                    }
                }
            }
        }

        while let Some(package_index) = queue.pop_front() {
            let package = self.package(package_index);
            // If the lockfile references an index that was not provided, we can't validate it.
            if let Source::Registry(index) = &package.id.source {
                match index {
                    RegistrySource::Url(url) => {
                        if remotes
                            .as_ref()
                            .is_some_and(|remotes| !remotes.contains(url))
                        {
                            let name = &package.id.name;
                            let version = &package
                                .id
                                .version
                                .as_ref()
                                .expect("version for registry source");
                            return Ok(LockSatisfaction::Mismatch(
                                LockSatisfactionError::MissingRemoteIndex(
                                    name.clone(),
                                    (*version).clone(),
                                    url.clone(),
                                ),
                            ));
                        }
                    }
                    RegistrySource::Path(path) => {
                        if locals.as_ref().is_some_and(|locals| !locals.contains(path)) {
                            let name = &package.id.name;
                            let version = &package
                                .id
                                .version
                                .as_ref()
                                .expect("version for registry source");
                            return Ok(LockSatisfaction::Mismatch(
                                LockSatisfactionError::MissingLocalIndex(
                                    name.clone(),
                                    (*version).clone(),
                                    path.to_path_buf(),
                                ),
                            ));
                        }
                    }
                }
            }

            // If the package is immutable, we don't need to validate it (or its dependencies).
            if package.id.source.is_immutable() {
                continue;
            }

            if allow_missing_package_metadata
                && !package.has_metadata()
                && matches!(package.id.source, Source::Direct(..))
            {
                if package.all_dependencies().next().is_some() {
                    return Ok(LockSatisfaction::Mismatch(
                        LockSatisfactionError::MismatchedPackageDependencies(
                            package.id.name.clone(),
                            package.id.version.clone(),
                            Vec::new(),
                            package.dependencies.clone(),
                        ),
                    ));
                }

                // Its parent already matched the exact refreshed URL. A metadata-free
                // leaf has no declarations to refresh, and other queued packages still do.
                continue;
            }

            // Validating a direct URL package requires retrieving metadata from the remote
            // artifact. In offline mode, preserve the metadata captured in the lockfile rather
            // than requiring that artifact to already be present in the cache.
            if matches!(&package.id.source, Source::Direct(..)) && database.client().is_offline() {
                trace!(
                    "Skipping metadata validation for `{}` because its direct URL cannot be refreshed while offline",
                    package.id
                );
            } else if let Some(version) = package.id.version.as_ref() {
                // If the distribution is a source tree, attempt to validate it from statically
                // available `pyproject.toml` metadata before converting it to an installable
                // distribution. This avoids requiring build permission for static local packages.
                let statically_satisfied = if let Some(source_tree) =
                    package.id.source.as_source_tree()
                    && let Some(SourceTreeRequiresDist {
                        version: static_version,
                        requires_python,
                        metadata,
                    }) = Self::source_tree_requires_dist_cached(
                        source_tree,
                        root,
                        package,
                        database,
                        &mut source_tree_metadata,
                    )
                    .await?
                {
                    // If this local package has become dynamic, the locked package should
                    // no longer contain a version.
                    if metadata.dynamic {
                        return Ok(LockSatisfaction::Mismatch(
                            LockSatisfactionError::ExpectedDynamicVersion(package.id.name.clone()),
                        ));
                    }

                    if let Some(static_version) = static_version {
                        // Validate the static `version` metadata.
                        if static_version != *version {
                            return Ok(LockSatisfaction::Mismatch(
                                LockSatisfactionError::MismatchedVersion(
                                    package.id.name.clone(),
                                    version.clone(),
                                    static_version,
                                ),
                            ));
                        }

                        // Validate the static `provides-extras` metadata.
                        if let LockSatisfaction::Mismatch(mismatch) = self.satisfies_provides_extra(
                            &metadata.provides_extra,
                            package,
                            allow_missing_package_metadata,
                        ) {
                            return Ok(LockSatisfaction::Mismatch(mismatch));
                        }

                        // Validate that the static requirements are unchanged.
                        if let LockSatisfaction::Mismatch(mismatch) = self.satisfies_requires_dist(
                            metadata.requires_dist,
                            &metadata.provides_extra,
                            metadata.dependency_groups,
                            &dependency_sources,
                            &dependency_modifiers,
                            requires_python.as_ref(),
                            Some(version),
                            package,
                            &mut activated_extras,
                            &mut remotes,
                            &mut locals,
                            root,
                            allow_missing_package_metadata,
                        )? {
                            return Ok(LockSatisfaction::Mismatch(mismatch));
                        }
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };

                if !statically_satisfied {
                    // For a non-dynamic package without usable static metadata, fetch the metadata
                    // from the distribution database.
                    let metadata = Self::package_metadata(
                        package,
                        root,
                        tags,
                        markers,
                        build_options,
                        hasher,
                        index,
                        database,
                    )
                    .await?;

                    // If this is a local package, validate that it hasn't become dynamic (in which
                    // case, we'd expect the version to be omitted).
                    if package.id.source.is_source_tree() && metadata.dynamic {
                        return Ok(LockSatisfaction::Mismatch(
                            LockSatisfactionError::ExpectedDynamicVersion(package.id.name.clone()),
                        ));
                    }

                    // Validate the `version` metadata.
                    if metadata.version != *version {
                        return Ok(LockSatisfaction::Mismatch(
                            LockSatisfactionError::MismatchedVersion(
                                package.id.name.clone(),
                                version.clone(),
                                metadata.version.clone(),
                            ),
                        ));
                    }

                    // Validate the `provides-extras` metadata.
                    if let LockSatisfaction::Mismatch(mismatch) = self.satisfies_provides_extra(
                        &metadata.provides_extra,
                        package,
                        allow_missing_package_metadata,
                    ) {
                        return Ok(LockSatisfaction::Mismatch(mismatch));
                    }

                    // Validate that the requirements are unchanged.
                    if let LockSatisfaction::Mismatch(mismatch) = self.satisfies_requires_dist(
                        metadata.requires_dist,
                        &metadata.provides_extra,
                        metadata.dependency_groups,
                        &dependency_sources,
                        &dependency_modifiers,
                        metadata.requires_python.as_ref(),
                        Some(&metadata.version),
                        package,
                        &mut activated_extras,
                        &mut remotes,
                        &mut locals,
                        root,
                        allow_missing_package_metadata,
                    )? {
                        return Ok(LockSatisfaction::Mismatch(mismatch));
                    }
                }
            } else if let Some(source_tree) = package.id.source.as_source_tree() {
                // For dynamic packages, we don't need the version. We only need to know that the
                // package is still dynamic, and that the requirements are unchanged.
                //
                // If the distribution is a source tree, attempt to extract the requirements from the
                // `pyproject.toml` directly. The distribution database will do this too, but we can be
                // even more aggressive here since we _only_ need the requirements. So, for example,
                // even if the version is dynamic, we can still extract the requirements without
                // performing a build, unlike in the database where we typically construct a "complete"
                // metadata object.
                let metadata = if dependency_modifiers.has_scoped_package(&package.id.name) {
                    // Package-scoped rules depend on the actual dynamic version, which is only
                    // available from the built distribution metadata.
                    None
                } else {
                    Self::source_tree_requires_dist_cached(
                        source_tree,
                        root,
                        package,
                        database,
                        &mut source_tree_metadata,
                    )
                    .await?
                };

                let satisfied = metadata.is_some_and(|SourceTreeRequiresDist {
                    requires_python,
                    metadata,
                    ..
                }| {
                    // Validate that the package is still dynamic.
                    if !metadata.dynamic {
                        debug!("Static `requires-dist` for `{}` is out-of-date; falling back to distribution database", package.id);
                        return false;
                    }

                    // Validate that the extras are unchanged.
                    if let LockSatisfaction::Satisfied = self.satisfies_provides_extra(
                        &metadata.provides_extra,
                        package,
                        allow_missing_package_metadata,
                    ) {
                        debug!("Static `provides-extra` for `{}` is up-to-date", package.id);
                    } else {
                        debug!("Static `provides-extra` for `{}` is out-of-date; falling back to distribution database", package.id);
                        return false;
                    }

                    // Validate that the requirements are unchanged.
                    match self.satisfies_requires_dist(
                        metadata.requires_dist,
                        &metadata.provides_extra,
                        metadata.dependency_groups,
                        &dependency_sources,
                        &dependency_modifiers,
                        requires_python.as_ref(),
                        None,
                        package,
                        &mut activated_extras,
                        &mut remotes,
                        &mut locals,
                        root,
                        allow_missing_package_metadata,
                    ) {
                        Ok(LockSatisfaction::Satisfied) => {
                            debug!("Static `requires-dist` for `{}` is up-to-date", package.id);
                        },
                        Ok(LockSatisfaction::Mismatch(_)) => {
                            debug!("Static `requires-dist` for `{}` is out-of-date; falling back to distribution database", package.id);
                            return false;
                        },
                        Err(..) => {
                            debug!("Static `requires-dist` for `{}` is invalid; falling back to distribution database", package.id);
                            return false;
                        },
                    }

                    true
                });

                // If the `requires-dist` metadata matches the requirements, we're done; otherwise,
                // fetch the "full" metadata, which may involve invoking the build system. In some
                // cases, build backends return metadata that does _not_ match the `pyproject.toml`
                // exactly. For example, `hatchling` will flatten any recursive (or self-referential)
                // extras, while `setuptools` will not.
                if !satisfied {
                    let metadata = Self::package_metadata(
                        package,
                        root,
                        tags,
                        markers,
                        build_options,
                        hasher,
                        index,
                        database,
                    )
                    .await?;

                    // Validate that the package is still dynamic.
                    if !metadata.dynamic {
                        return Ok(LockSatisfaction::Mismatch(
                            LockSatisfactionError::ExpectedStaticVersion(package.id.name.clone()),
                        ));
                    }

                    // Validate that the extras are unchanged.
                    if let LockSatisfaction::Mismatch(mismatch) = self.satisfies_provides_extra(
                        &metadata.provides_extra,
                        package,
                        allow_missing_package_metadata,
                    ) {
                        return Ok(LockSatisfaction::Mismatch(mismatch));
                    }

                    // Validate that the requirements are unchanged.
                    if let LockSatisfaction::Mismatch(mismatch) = self.satisfies_requires_dist(
                        metadata.requires_dist,
                        &metadata.provides_extra,
                        metadata.dependency_groups,
                        &dependency_sources,
                        &dependency_modifiers,
                        metadata.requires_python.as_ref(),
                        Some(&metadata.version),
                        package,
                        &mut activated_extras,
                        &mut remotes,
                        &mut locals,
                        root,
                        allow_missing_package_metadata,
                    )? {
                        return Ok(LockSatisfaction::Mismatch(mismatch));
                    }
                }
            } else {
                return Ok(LockSatisfaction::Mismatch(
                    LockSatisfactionError::MissingVersion(package.id.name.clone()),
                ));
            }

            // An empty extra has no edge of its own, so revisit packages when a later
            // parent activates additional extras after their first validation.
            validated_extras.insert(
                package_index,
                activated_extras
                    .get(&package.id)
                    .cloned()
                    .unwrap_or_default(),
            );
            for dependency in package.all_dependencies() {
                let needs_extra_validation = validated_extras
                    .get(&dependency.index)
                    .zip(activated_extras.get(&dependency.package_id))
                    .is_some_and(|(validated, activated)| validated != activated);
                if seen.insert(dependency.index) || needs_extra_validation {
                    queue.push_back(dependency.index);
                }
            }
        }

        Ok(LockSatisfaction::Satisfied)
    }

    /// Return whether an authorized direct source selects this package in the active context.
    fn constraint_selects_source(
        package: &Package,
        marker: MarkerTree,
        constraints: &BTreeSet<Requirement>,
        root: &Path,
    ) -> Result<bool, LockError> {
        for constraint in constraints {
            if constraint.name == package.id.name
                && !matches!(constraint.source, RequirementSource::Registry { .. })
                && !marker.and(constraint.marker).is_false()
                && package
                    .id
                    .source
                    .satisfies_requirement_source(&constraint.source, root)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Check whether a matching source is reachable in any environment covered
    /// by the declaration and each given extra is active somewhere on that package.
    fn source_is_reachable(
        &self,
        requirement: &Requirement,
        extras: &[ExtraName],
        package_markers: &PackageMarkers<'_>,
        root: &Path,
    ) -> Result<bool, LockError> {
        for package in self.packages_for_name(&requirement.name) {
            if package_markers
                .get(&package.id)
                .is_some_and(|marker| !marker.and(requirement.marker).is_false())
                && extras
                    .iter()
                    .all(|extra| package_markers.get_extra(&package.id, extra).is_some())
                && package
                    .id
                    .source
                    .satisfies_requirement_source(&requirement.source, root)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Match a requirement's version and any explicitly declared source.
    fn package_satisfies_requirement(
        package: &Package,
        requirement: &Requirement,
        root: &Path,
    ) -> Result<bool, LockError> {
        let source_matches = matches!(
            requirement.source,
            RequirementSource::Registry { index: None, .. }
        ) || package
            .id
            .source
            .satisfies_requirement_source(&requirement.source, root)?;
        let version_matches = requirement
            .source
            .version_specifiers()
            .zip(package.id.version.as_ref())
            .is_none_or(|(specifiers, version)| specifiers.contains(version));
        Ok(source_matches && version_matches)
    }

    /// Apply dependency policies before flattening recursive self-requirements.
    ///
    /// Dependency groups can depend on the parent package and keep those dependencies as edges.
    fn preprocess_requirements(
        package_name: &PackageName,
        package_version: Option<&Version>,
        requirements: &[Requirement],
        context: DependencyContext<'_>,
        modifiers: &DependencyModifiers,
    ) -> Vec<Requirement> {
        let scope = context.modifier_scope(package_name, package_version);
        let requirements = modifiers
            .apply(scope, requirements)
            .map(Cow::into_owned)
            .collect::<Box<[_]>>();

        match context {
            DependencyContext::Group(_) => requirements.into_vec(),
            DependencyContext::Production | DependencyContext::Extra(_) => {
                FlatRequiresDist::from_requirements(requirements, package_name)
                    .into_iter()
                    .collect()
            }
        }
    }

    /// Collect direct declarations from reachable source-bearing packages.
    fn add_source_requirements(
        &self,
        package: &Package,
        package_version: Option<&Version>,
        requirements: &[Requirement],
        group: Option<&GroupName>,
        package_markers: &PackageMarkers<'_>,
        dependency_modifiers: &DependencyModifiers,
        root: &Path,
        source_requirements: &mut BTreeSet<Requirement>,
        indexes: &mut DependencyIndexes,
        pending_sources: &mut Vec<Requirement>,
    ) -> Result<(), LockError> {
        let Some(package_marker) = package_markers.get(&package.id) else {
            return Ok(());
        };
        // A reachable provider shares its sources across environments. Only its conflict
        // selections constrain where those sources can apply.
        let package_marker = package_marker.only_extras();
        let context = if let Some(group) = group {
            DependencyContext::Group(group)
        } else {
            DependencyContext::Production
        };
        let requirements = Self::preprocess_requirements(
            &package.id.name,
            package_version,
            requirements,
            context,
            dependency_modifiers,
        );

        for requirement in requirements {
            let requirement_marker = package_markers.source_requirement_marker(
                package,
                package_marker,
                context,
                requirement.marker,
                &self.conflicts,
            );

            // An unpinned requirement can inherit an index from another dependency section.
            // Record the matching locked registry and the conditions under which the pin
            // applies so we can check where that requirement can use the registry.
            if let RequirementSource::Registry {
                index,
                conflict: selector,
                ..
            } = &requirement.source
            {
                // Git metadata retains the original index pin even if sources
                // are now disabled for the dependency.
                if index.is_none()
                    || (matches!(package.id.source, Source::Git(..))
                        && indexes.no_sources.for_package(&requirement.name))
                {
                    continue;
                }
                let requirement_marker = self.requires_python.simplify_markers(requirement_marker);
                let candidates = self.packages_for_name(&requirement.name);
                let pin_group = selector.as_ref().filter(|item| item.group().is_some());
                let in_conflict = selector.as_ref().is_some_and(|item| {
                    self.conflicts
                        .contains(item.package(), item.kind().as_ref())
                });
                let environment = requirement.marker.without_extras();
                // A workspace package's locked index can come from lookahead, which
                // requests all of that package's extras together. Keep pins that apply
                // to the joint request even if no individual extra selects them.
                // Group lookahead requests no extras.
                let check_joint_extras = match selector {
                    None => group.is_none(),
                    Some(item) => item.extra().is_some() && !in_conflict,
                };
                let joint_extra_pin = if check_joint_extras
                    && self.is_workspace_package(package)
                    && requirement.marker != environment
                {
                    let joint_marker = self
                        .requires_python
                        .simplify_markers(requirement.marker)
                        .simplify_extras_with(|extra| {
                            package.optional_dependencies.contains_key(extra)
                        })
                        .simplify_not_extras_with(|_| true);
                    !joint_marker.is_false()
                } else {
                    false
                };
                let keep_pin = if joint_extra_pin {
                    true
                } else if requirement_marker.is_false() {
                    false
                } else {
                    selector.is_none()
                        || pin_group.is_some()
                        || (in_conflict && !environment.is_true())
                        || Self::has_source_forks(candidates)
                };
                if keep_pin {
                    let mut source = None;
                    for candidate in candidates {
                        if candidate
                            .id
                            .source
                            .satisfies_requirement_source(&requirement.source, root)?
                        {
                            source = Some(candidate.id.source.clone());
                            break;
                        }
                    }
                    let pin = ScopedIndexPin {
                        source,
                        marker: if in_conflict {
                            requirement_marker
                        } else {
                            environment
                        },
                        in_conflict,
                        selector: selector.clone(),
                    };
                    indexes.pins.entry(requirement.name).or_default().push(pin);
                } else if !marker_is_unreachable(&self.requires_python, requirement.marker) {
                    indexes.pins.entry(requirement.name).or_default();
                }
                continue;
            }
            if requirement_marker.is_false() {
                // Lookahead evaluates the requested extras together, so it can reach
                // a provider that no individual extra in the lock activates.
                let marker = requirement.marker.simplify_not_extras_with(|extra| {
                    package_markers.get_extra(&package.id, extra).is_none()
                });
                if !marker.is_false()
                    && !self.source_is_reachable(
                        &requirement,
                        &requirement.extras,
                        package_markers,
                        root,
                    )?
                {
                    indexes.missing_provider = true;
                }
                continue;
            }

            let mut requirement = normalize_requirement(requirement, root, &self.requires_python)?;
            requirement.marker = requirement_marker.only_extras();
            pending_sources.push(requirement.clone());
            source_requirements.insert(requirement);
        }

        Ok(())
    }

    /// Extend package reachability through refreshed, source-authorized locked edges.
    async fn extend_dependency_source_reachability<'lock, Context: BuildContext>(
        &'lock self,
        reachability: &mut DependencySourceReachability<'lock>,
        source_requirements: &BTreeSet<Requirement>,
        dependency_metadata: &DependencyMetadata,
        dependency_modifiers: &DependencyModifiers,
        root: &Path,
        tags: &Tags,
        markers: &MarkerEnvironment,
        build_options: &BuildOptions,
        hasher: &HashStrategy,
        index: &DistributionMetadataIndex,
        database: &DistributionDatabase<'_, Context>,
        source_tree_metadata: &mut FxHashMap<PackageId, Option<SourceTreeRequiresDist>>,
    ) -> Result<DependencySourceChanges<'lock>, LockError> {
        let mut changes = DependencySourceChanges::default();
        while let Some((package, extra, marker)) = reachability.package_queue.pop_front() {
            let Some(marker) = reachability
                .package_markers
                .merge(&package.id, extra, marker)
            else {
                continue;
            };
            changes.reachable.insert(&package.id);
            if extra.is_some() {
                reachability
                    .package_queue
                    .push_back((package, None, marker));
            }

            let configured_metadata =
                dependency_metadata.get(&package.id.name, package.id.version.as_ref());
            // Refresh source trees only after their exact path becomes reachable. Scoped rules
            // may also require their built version. Other backend-only trees, archives, and remote
            // providers wait for a refreshed declaration to select their source in the second phase.
            let refreshed_source_tree = if let Some(source_tree) =
                package.id.source.as_source_tree()
            {
                let metadata = Self::source_tree_requires_dist_cached(
                    source_tree,
                    root,
                    package,
                    database,
                    source_tree_metadata,
                )
                .await?;
                if configured_metadata.is_none()
                    && package.id.version.is_none()
                    && metadata
                        .as_ref()
                        .is_none_or(|metadata| metadata.version.is_none())
                    && dependency_modifiers.has_scoped_package(&package.id.name)
                {
                    // Scoped rules need the resolved version before this authorized tree can
                    // expose any dependency sources.
                    let metadata = Self::package_metadata(
                        package,
                        root,
                        tags,
                        markers,
                        build_options,
                        hasher,
                        index,
                        database,
                    )
                    .await?;
                    let metadata = SourceTreeRequiresDist {
                        version: Some(metadata.version.clone()),
                        requires_python: metadata.requires_python.clone(),
                        metadata: metadata.into(),
                    };
                    source_tree_metadata.insert(package.id.clone(), Some(metadata.clone()));
                    Some(metadata)
                } else {
                    metadata
                }
            } else {
                let is_opaque_source = matches!(
                    package.id.source,
                    Source::Path(..) | Source::Direct(..) | Source::Git(..)
                );
                let registry_has_declarations = matches!(package.id.source, Source::Registry(..))
                    && (configured_metadata.is_some()
                        || source_requirements.iter().any(|constraint| {
                            !matches!(constraint.source, RequirementSource::Registry { .. })
                        }));
                if !is_opaque_source && !registry_has_declarations {
                    continue;
                }
                None
            };
            if refreshed_source_tree
                .as_ref()
                .and_then(|metadata| metadata.version.as_ref())
                .zip(package.id.version.as_ref())
                .is_some_and(|(version, locked_version)| version != locked_version)
            {
                continue;
            }

            let context = extra
                .map(DependencyContext::Extra)
                .unwrap_or(DependencyContext::Production);
            // Configured declarations supersede source-tree and immutable package metadata.
            let refreshed_declarations = if let Some(metadata) = configured_metadata {
                Some((
                    Some(metadata.version),
                    Box::into_iter(metadata.requires_dist)
                        .map(Requirement::from)
                        .collect::<Vec<_>>(),
                    BTreeMap::<GroupName, Box<[Requirement]>>::new(),
                ))
            } else if let Some(SourceTreeRequiresDist {
                version, metadata, ..
            }) = refreshed_source_tree
            {
                Some((
                    version.or_else(|| package.id.version.clone()),
                    metadata.requires_dist.into_vec(),
                    metadata.dependency_groups,
                ))
            } else {
                None
            };
            let refreshed_dependencies = if let Some((version, requirements, dependency_groups)) =
                refreshed_declarations
            {
                let mut refreshed_dependencies = FxHashMap::default();
                for (group, requirements) in iter::once((None, requirements)).chain(
                    dependency_groups
                        .into_iter()
                        .filter(|(group, _)| {
                            extra.is_none()
                                && (self.is_workspace_package(package)
                                    || package.dependency_groups.contains_key(group))
                        })
                        .map(|(group, requirements)| {
                            (Some(group), <[Requirement]>::into_vec(requirements))
                        }),
                ) {
                    let requirement_context = group
                        .as_ref()
                        .map(DependencyContext::Group)
                        .unwrap_or(context);
                    let requirements = Self::preprocess_requirements(
                        &package.id.name,
                        version.as_ref(),
                        &requirements,
                        requirement_context,
                        dependency_modifiers,
                    );
                    for requirement in requirements {
                        let requirement_marker =
                            requirement_context.requirement_marker(requirement.marker);
                        for dependency in self.packages_for_name(&requirement.name) {
                            if !Self::package_satisfies_requirement(dependency, &requirement, root)?
                            {
                                continue;
                            }
                            // A bare registry declaration cannot authorize a stale external tree
                            // or archive merely because an inherited edge points there.
                            let is_bare_registry_requirement = matches!(
                                requirement.source,
                                RequirementSource::Registry { index: None, .. }
                            );
                            let inherited_source_tree = dependency.id.source.is_source_tree()
                                && !self.is_workspace_package(dependency);
                            let local_archive = matches!(dependency.id.source, Source::Path(..));
                            let registry_external_source =
                                matches!(package.id.source, Source::Registry(..))
                                    && !matches!(dependency.id.source, Source::Registry(..));
                            let external_source_requires_constraint =
                                inherited_source_tree || local_archive || registry_external_source;
                            if is_bare_registry_requirement && external_source_requires_constraint {
                                let source_marker = marker
                                    .and(
                                        requirement_context
                                            .conflict_marker(&package.id.name, &self.conflicts),
                                    )
                                    .and(requirement_marker);
                                if !Self::constraint_selects_source(
                                    dependency,
                                    source_marker,
                                    source_requirements,
                                    root,
                                )? {
                                    if reachability.defer_requirement(
                                        dependency,
                                        &requirement,
                                        source_marker,
                                        &self.conflicts,
                                    ) {
                                        changes.deferred.insert(&dependency.id);
                                    }
                                    continue;
                                }
                            }
                            for requested_extra in
                                iter::once(None).chain(requirement.extras.iter().map(Some))
                            {
                                refreshed_dependencies
                                    .entry((
                                        &dependency.id,
                                        requested_extra.cloned(),
                                        group.clone(),
                                    ))
                                    .and_modify(|marker: &mut MarkerTree| {
                                        *marker = marker.or(requirement_marker);
                                    })
                                    .or_insert(requirement_marker);
                            }
                        }
                    }
                }
                Some(refreshed_dependencies)
            } else {
                None
            };

            for dependency_context in iter::once(context).chain(
                package
                    .dependency_groups
                    .keys()
                    .filter(|_| extra.is_none())
                    .map(DependencyContext::Group),
            ) {
                for dependency in dependency_context.dependencies(package) {
                    let marker = marker
                        .and(dependency_context.conflict_marker(&package.id.name, &self.conflicts))
                        .and(dependency.complexified_marker.combined());
                    let dependency_package = self.package(dependency.index);
                    for dependency_extra in
                        iter::once(None).chain(dependency.extra.iter().map(Some))
                    {
                        let marker = if let Some(refreshed_dependencies) =
                            refreshed_dependencies.as_ref()
                        {
                            let group = match dependency_context {
                                DependencyContext::Group(group) => Some(group.clone()),
                                DependencyContext::Production | DependencyContext::Extra(_) => None,
                            };
                            // A tree edge is traversable only when its refreshed declaration
                            // still selects the exact package, requested extra, and group.
                            let Some(requirement_marker) = refreshed_dependencies.get(&(
                                &dependency.package_id,
                                dependency_extra.cloned(),
                                group,
                            )) else {
                                continue;
                            };
                            marker.and(*requirement_marker)
                        } else {
                            marker
                        };
                        if marker.is_false() {
                            continue;
                        }
                        let dependency_extra = match dependency_extra {
                            Some(dependency_extra) => {
                                let Some((dependency_extra, _)) = dependency_package
                                    .optional_dependencies
                                    .get_key_value(dependency_extra)
                                else {
                                    continue;
                                };
                                Some(dependency_extra)
                            }
                            None => None,
                        };
                        let marker = if let Some(extra) = dependency_extra {
                            marker.and(
                                DependencyContext::Extra(extra)
                                    .conflict_marker(&dependency_package.id.name, &self.conflicts),
                            )
                        } else {
                            marker
                        };
                        if marker.is_false() {
                            continue;
                        }
                        let registry_external_source =
                            matches!(package.id.source, Source::Registry(..))
                                && !matches!(dependency_package.id.source, Source::Registry(..));
                        let constrained_source = registry_external_source
                            && Self::constraint_selects_source(
                                dependency_package,
                                marker,
                                source_requirements,
                                root,
                            )?;
                        if registry_external_source && !constrained_source {
                            continue;
                        }
                        if refreshed_dependencies.is_none()
                            && dependency_package.id.source.is_source_tree()
                            && !self.is_workspace_package(dependency_package)
                            && !constrained_source
                        {
                            // Opaque providers cannot authorize inspecting an inherited
                            // local edge. Preserve its candidate contexts so a refreshed,
                            // exact path may activate them in the second phase.
                            if reachability
                                .deferred_package_markers
                                .merge(&dependency_package.id, dependency_extra, marker)
                                .is_some()
                            {
                                changes.deferred.insert(&dependency_package.id);
                            }
                            continue;
                        }
                        reachability.package_queue.push_back((
                            dependency_package,
                            dependency_extra,
                            marker,
                        ));
                    }
                }
            }
        }

        Ok(changes)
    }

    /// Collect reachable direct sources without trusting stale locked edges.
    async fn collect_dependency_sources<Context: BuildContext>(
        &self,
        mut source_requirements: BTreeSet<Requirement>,
        constraints: &[Requirement],
        root_requirements: &[Cow<'_, Requirement>],
        locations: Option<&IndexLocations>,
        index_strategy: IndexStrategy,
        dependency_metadata: &DependencyMetadata,
        dependency_modifiers: &DependencyModifiers,
        root: &Path,
        tags: &Tags,
        markers: &MarkerEnvironment,
        build_options: &BuildOptions,
        hasher: &HashStrategy,
        index: &DistributionMetadataIndex,
        database: &DistributionDatabase<'_, Context>,
        source_tree_metadata: &mut FxHashMap<PackageId, Option<SourceTreeRequiresDist>>,
    ) -> Result<DependencySources<'_>, LockError> {
        let mut indexes = DependencyIndexes {
            no_sources: database.sources().clone(),
            implicit: locations.map(|locations| {
                locations
                    .indexes()
                    .chain(locations.flat_indexes())
                    .filter_map(|index| Source::from_index_url(index.url(), root).ok())
                    .collect()
            }),
            first_index: locations
                .filter(|locations| {
                    index_strategy == IndexStrategy::FirstIndex
                        && locations.flat_indexes().next().is_none()
                        && locations
                            .simple_indexes()
                            .all(|index| index.format == IndexFormat::Simple)
                })
                .and_then(|locations| locations.indexes().next())
                .and_then(|index| Source::from_index_url(index.url(), root).ok()),
            ..DependencyIndexes::default()
        };

        // Global URL overrides authorize sources and replace competing URL constraints.
        // Scoped overrides cannot grant this privilege, and excluded packages stay inactive.
        let global_source_overrides = dependency_modifiers
            .global_overrides()
            .filter(|requirement| !matches!(requirement.source, RequirementSource::Registry { .. }))
            .filter_map(|requirement| {
                let marker = requirement.marker.resolve_dependency_variants()?;
                Some(Requirement {
                    marker,
                    ..requirement.clone()
                })
            })
            .collect::<Vec<_>>();
        if !global_source_overrides.is_empty() {
            source_requirements.retain(|requirement| {
                matches!(requirement.source, RequirementSource::Registry { .. })
                    || global_source_overrides
                        .iter()
                        .all(|override_requirement| override_requirement.name != requirement.name)
            });
            source_requirements.extend(global_source_overrides);
        }

        // Keep inactive constraints as candidates: a newly authorized source tree may
        // expose a current dependency that selects one later in the traversal.
        let mut source_candidates = source_requirements.clone();

        // Locked edge markers are parent-relative. Compute standalone package and extra
        // reachability before deciding which declarations may authorize a direct source.
        let root_marker = self.fork_markers_union();
        let mut reachability = DependencySourceReachability::default();
        for package in &self.packages {
            if self.is_workspace_package(package) {
                reachability
                    .package_queue
                    .push_back((package, None, root_marker));
                for extra in package.optional_dependencies.keys() {
                    let marker = root_marker.and(
                        DependencyContext::Extra(extra)
                            .conflict_marker(&package.id.name, &self.conflicts),
                    );
                    reachability
                        .package_queue
                        .push_back((package, Some(extra), marker));
                }
            }
        }
        for requirement in root_requirements {
            for package in self.packages_for_name(&requirement.name) {
                if !Self::package_satisfies_requirement(package, requirement, root)? {
                    continue;
                }
                let Some(marker) = self.root_requirement_marker(requirement, package) else {
                    continue;
                };
                let marker = root_marker.and(marker);
                if matches!(
                    requirement.source,
                    RequirementSource::Registry { index: None, .. }
                ) && !matches!(package.id.source, Source::Registry(..))
                    && !Self::constraint_selects_source(
                        package,
                        marker,
                        &source_requirements,
                        root,
                    )?
                {
                    // A bare root name cannot revive an old direct source. Current workspace
                    // declarations, active constraints, and global overrides authorize it.
                    reachability.defer_requirement(package, requirement, marker, &self.conflicts);
                    continue;
                }
                reachability
                    .package_queue
                    .push_back((package, None, marker));
                for extra in &requirement.extras {
                    if let Some((extra, _)) = package.optional_dependencies.get_key_value(extra) {
                        let marker = marker.and(
                            DependencyContext::Extra(extra)
                                .conflict_marker(&package.id.name, &self.conflicts),
                        );
                        reachability
                            .package_queue
                            .push_back((package, Some(extra), marker));
                    }
                }
            }
        }

        self.extend_dependency_source_reachability(
            &mut reachability,
            &source_candidates,
            dependency_metadata,
            dependency_modifiers,
            root,
            tags,
            markers,
            build_options,
            hasher,
            index,
            database,
            source_tree_metadata,
        )
        .await?;

        // Constraints and global overrides may select reachable sources without adding packages.
        // Drop inactive sources before inspecting a deleted archive or stale local tree.
        let mut pending_sources = Vec::<Requirement>::new();
        let mut inactive_constraints = Vec::new();
        for constraint in source_requirements
            .iter()
            .filter(|constraint| !matches!(constraint.source, RequirementSource::Registry { .. }))
        {
            if self.source_is_reachable(constraint, &[], &reachability.package_markers, root)? {
                pending_sources.push(constraint.clone());
            } else {
                inactive_constraints.push(constraint.clone());
            }
        }
        for constraint in inactive_constraints {
            source_requirements.remove(&constraint);
        }

        // Root declarations can select a source only after its exact package is reachable;
        // retain its platform context for that check before sharing it across the graph.
        for requirement in root_requirements {
            if matches!(requirement.source, RequirementSource::Registry { .. }) {
                continue;
            }
            let mut requirement = normalize_requirement(
                requirement.clone().into_owned(),
                root,
                &self.requires_python,
            )?;
            if !self.source_is_reachable(&requirement, &[], &reachability.package_markers, root)? {
                continue;
            }
            requirement.marker = requirement.marker.only_extras();
            pending_sources.push(requirement.clone());
            source_requirements.insert(requirement);
        }

        source_candidates.extend(source_requirements.iter().cloned());

        // Inspect archives or invoke local backends only after an active declaration selects
        // their exact reachable path. URL and Git providers use only retained lock metadata.
        // Registry packages stay out of this phase: their metadata cannot introduce direct
        // sources or widen URLs authorized by first-party declarations, overrides, or constraints.
        let mut pending_packages = self
            .packages
            .iter()
            .filter(|package| self.is_workspace_package(package))
            .collect::<Vec<_>>();
        let mut git_provides_direct_source = false;
        let mut visited_packages = FxHashSet::default();

        loop {
            let Some(package) = pending_packages.pop() else {
                let Some(requirement) = pending_sources.pop() else {
                    break;
                };
                for package in self.packages_for_name(&requirement.name) {
                    if !package
                        .id
                        .source
                        .satisfies_requirement_source(&requirement.source, root)?
                    {
                        continue;
                    }

                    let deferred_marker = reachability
                        .deferred_package_markers
                        .get(&package.id)
                        .unwrap_or(MarkerTree::FALSE)
                        .and(requirement.marker);
                    let package_marker = reachability
                        .package_markers
                        .get(&package.id)
                        .unwrap_or(MarkerTree::FALSE)
                        .or(deferred_marker);
                    if package_marker.and(requirement.marker).is_false() {
                        continue;
                    }

                    // Let the guarded traversal merge the marker so it also visits the
                    // newly authorized package's current outgoing dependencies.
                    if !deferred_marker.is_false() {
                        reachability
                            .package_queue
                            .push_back((package, None, deferred_marker));
                    }
                    for extra in &requirement.extras {
                        let Some((extra, _)) = package.optional_dependencies.get_key_value(extra)
                        else {
                            continue;
                        };
                        let Some(marker) = reachability
                            .deferred_package_markers
                            .get_extra(&package.id, extra)
                            .map(|marker| marker.and(requirement.marker))
                            .filter(|marker| !marker.is_false())
                        else {
                            continue;
                        };
                        reachability
                            .package_queue
                            .push_back((package, Some(extra), marker));
                    }
                    pending_packages.push(package);
                }

                let changes = self
                    .extend_dependency_source_reachability(
                        &mut reachability,
                        &source_candidates,
                        dependency_metadata,
                        dependency_modifiers,
                        root,
                        tags,
                        markers,
                        build_options,
                        hasher,
                        index,
                        database,
                        source_tree_metadata,
                    )
                    .await?;
                if changes.reachable.is_empty() && changes.deferred.is_empty() {
                    continue;
                }
                for package_id in changes.reachable.iter().copied() {
                    if visited_packages.remove(package_id) {
                        // A newly active base or extra can expose more source declarations.
                        pending_packages.push(self.package(self.by_id[package_id]));
                    }
                }
                for candidate in &source_candidates {
                    if matches!(candidate.source, RequirementSource::Registry { .. }) {
                        continue;
                    }
                    if changes
                        .reachable
                        .iter()
                        .any(|package| package.name == candidate.name)
                        && self.source_is_reachable(
                            candidate,
                            &[],
                            &reachability.package_markers,
                            root,
                        )?
                        && source_requirements.insert(candidate.clone())
                    {
                        pending_sources.push(candidate.clone());
                    } else if source_requirements.contains(candidate)
                        && changes
                            .reachable
                            .union(&changes.deferred)
                            .any(|package| package.name == candidate.name)
                    {
                        // Retry exact declarations only when their candidate contexts grow.
                        // Inactive constraints cannot revive an opaque inherited local edge.
                        pending_sources.push(candidate.clone());
                    }
                }
                continue;
            };

            if !visited_packages.insert(&package.id) {
                continue;
            }
            let (package_version, direct_requirements, dependency_groups) = if let Some(metadata) =
                dependency_metadata.get(&package.id.name, package.id.version.as_ref())
            {
                (
                    Some(metadata.version),
                    Box::into_iter(metadata.requires_dist)
                        .map(Requirement::from)
                        .collect(),
                    BTreeMap::new(),
                )
            } else if matches!(package.id.source, Source::Direct(..) | Source::Git(..)) {
                // Remote artifacts and Git checkouts may be unavailable during an offline,
                // cache-free check. Their declaration metadata is retained in the lock.
                (
                    package.id.version.clone(),
                    package.metadata.requires_dist.iter().cloned().collect(),
                    package
                        .metadata
                        .dependency_groups
                        .iter()
                        .filter(|(group, _)| package.dependency_groups.contains_key(*group))
                        .map(|(group, requirements)| {
                            (group.clone(), requirements.iter().cloned().collect())
                        })
                        .collect(),
                )
            } else if let Some(source_tree) = package.id.source.as_source_tree()
                && let Some(SourceTreeRequiresDist {
                    version, metadata, ..
                }) = Self::source_tree_requires_dist_cached(
                    source_tree,
                    root,
                    package,
                    database,
                    source_tree_metadata,
                )
                .await?
            {
                (
                    version.or_else(|| package.id.version.clone()),
                    metadata.requires_dist,
                    metadata.dependency_groups,
                )
            } else if matches!(package.id.source, Source::Path(..))
                || package.id.source.is_source_tree()
            {
                // `pending_sources` established exact source identity and reachability
                // before an archive or backend-only local tree was queued.
                let metadata = Self::package_metadata(
                    package,
                    root,
                    tags,
                    markers,
                    build_options,
                    hasher,
                    index,
                    database,
                )
                .await?;
                (
                    Some(metadata.version),
                    metadata.requires_dist,
                    metadata.dependency_groups,
                )
            } else {
                continue;
            };

            let pending_sources_start = pending_sources.len();
            self.add_source_requirements(
                package,
                package_version.as_ref(),
                &direct_requirements,
                None,
                &reachability.package_markers,
                dependency_modifiers,
                root,
                &mut source_requirements,
                &mut indexes,
                &mut pending_sources,
            )?;
            for (group, requirements) in dependency_groups.into_iter().filter(|(group, _)| {
                self.is_workspace_package(package) || package.dependency_groups.contains_key(group)
            }) {
                self.add_source_requirements(
                    package,
                    package_version.as_ref(),
                    &requirements,
                    Some(&group),
                    &reachability.package_markers,
                    dependency_modifiers,
                    root,
                    &mut source_requirements,
                    &mut indexes,
                    &mut pending_sources,
                )?;
            }

            // A Git checkout's locked metadata can't tell a literal URL from a
            // source override disabled by `--no-sources`.
            let added = &pending_sources[pending_sources_start..];
            if !added.is_empty()
                && let Source::Git(_, git) = &package.id.source
                && git.path.is_none()
            {
                git_provides_direct_source = true;
            }
            source_candidates.extend(added.iter().cloned());
        }

        // Constraints, overrides and projectless groups can select indexes that the pins
        // from package metadata don't cover. For each reachable index declaration, look
        // for a package pin outside conflicts that selects the same index wherever
        // the declaration applies. If any declaration lacks a match, filtering by those
        // pins could exclude a valid index, so fall back to the package markers for that name.
        let markers = &reachability.package_markers;
        // Lookahead can follow a direct source constraint to an index pin even
        // when normalization drops the constraint, so check the originals too.
        for requirement in source_candidates
            .iter()
            .chain(root_requirements.iter().map(Cow::as_ref))
            .chain(dependency_modifiers.global_overrides())
            .chain(constraints.iter().filter(|requirement| {
                !matches!(requirement.source, RequirementSource::Registry { .. })
            }))
        {
            if let RequirementSource::Registry { index, .. } = &requirement.source {
                if index.is_none()
                    || marker_is_unreachable(
                        &self.requires_python,
                        requirement.marker.for_dependency_extra(None),
                    )
                {
                    continue;
                }
                let pins = indexes.pins.entry(requirement.name.clone()).or_default();
                if pins.is_empty() || !self.source_is_reachable(requirement, &[], markers, root)? {
                    continue;
                }
                let mut covered = false;
                for pin in pins.iter() {
                    if !pin.in_conflict
                        && requirement.marker.is_disjoint(pin.marker.negate())
                        && let Some(source) = &pin.source
                        && source.satisfies_requirement_source(&requirement.source, root)?
                    {
                        covered = true;
                        break;
                    }
                }
                if !covered {
                    // Keep the empty entry so the checker defers to package markers.
                    pins.clear();
                }
            } else if !self.source_is_reachable(requirement, &requirement.extras, markers, root)? {
                indexes.missing_provider = true;
            }
        }

        // Matching a workspace dependency can let uv reuse the whole lock. Require
        // `--no-sources` because selectively disabling sources leaves other pins active.
        // A direct file URL can still select a local directory. If its version is
        // dynamic, the lock omits it and uv cannot check the version bounds.
        //
        // Disabling a pin can change which index supplies a package. Allow at most
        // one searchable index and check that all registry packages come from it.
        let mut registries = self
            .packages
            .iter()
            .map(|package| &package.id.source)
            .filter(|source| matches!(source, Source::Registry(_)));
        let can_match_workspace_members = indexes.no_sources.all()
            && !git_provides_direct_source
            && !source_requirements.iter().any(|requirement| {
                matches!(requirement.source, RequirementSource::Directory { .. })
            })
            && match &indexes.implicit {
                Some(indexes) => {
                    indexes.len() <= 1 && registries.all(|source| indexes.contains(source))
                }
                None => registries.all(Source::is_pypi_registry),
            };

        Ok(DependencySources {
            indexes,
            can_match_workspace_members,
            requirements: Constraints::from_requirements(source_requirements.into_iter()),
            package_markers: reachability.package_markers,
            later_indexes: Source::later_indexes(database.client().index_locations(), root),
        })
    }

    /// Read the current metadata for a locked package, reusing the resolver's in-memory cache.
    async fn package_metadata<Context: BuildContext>(
        package: &Package,
        root: &Path,
        tags: &Tags,
        markers: &MarkerEnvironment,
        build_options: &BuildOptions,
        hasher: &HashStrategy,
        index: &DistributionMetadataIndex,
        database: &DistributionDatabase<'_, Context>,
    ) -> Result<DistributionMetadata, LockError> {
        let first_party = match &package.id.source {
            Source::Editable(path) | Source::Directory(path)
                if database.is_first_party(&package.id.name, &root.join(path)) =>
            {
                FirstParty::Yes
            }
            Source::Editable(_)
            | Source::Directory(_)
            | Source::Virtual(_)
            | Source::Path(_)
            | Source::Direct(..)
            | Source::Git(..)
            | Source::Registry(_) => FirstParty::No,
        };
        let HashedDist { dist, hashes } = package.to_dist(
            root,
            TagPolicy::Preferred(tags),
            build_options,
            markers,
            first_party,
        )?;
        let locked_hashes = match (&package.id.source, &dist) {
            (Source::Direct(..) | Source::Path(_), Dist::Source(_)) if !hashes.is_empty() => {
                Some(ExpectedHashes::all(hashes.as_slice()))
            }
            (Source::Registry(_), Dist::Source(_)) if !hashes.is_empty() => {
                Some(ExpectedHashes::any(hashes.as_slice()))
            }
            _ => None,
        };
        let id = dist.distribution_id();
        if let Some(archive) = index.get(&id).as_deref().and_then(|response| {
            if let MetadataResponse::Found(archive, ..) = response {
                Some(archive)
            } else {
                None
            }
        }) && locked_hashes
            .as_ref()
            .is_none_or(|expected| expected.matches(archive.hashes.as_slice()))
        {
            return Ok(archive.metadata.clone());
        }

        let metadata_hashes = if let Some(expected) = locked_hashes {
            ArchiveHashOptions {
                output: hasher.output(),
                expected,
            }
        } else {
            hasher.hash_options_for_metadata(&dist)
        };
        let archive = database
            .get_or_build_wheel_metadata(&dist, metadata_hashes)
            .await
            .map_err(|err| LockErrorKind::Resolution {
                id: package.id.clone(),
                err,
            })?;
        let metadata = archive.metadata.clone();
        index.done(id, Arc::new(MetadataResponse::Found(archive)));
        Ok(metadata)
    }

    async fn source_tree_requires_dist<Context: BuildContext>(
        source_tree: &Path,
        root: &Path,
        package: &Package,
        database: &DistributionDatabase<'_, Context>,
    ) -> Result<Option<SourceTreeRequiresDist>, LockError> {
        let parent = root.join(source_tree);
        let path = parent.join("pyproject.toml");
        match fs_err::tokio::read_to_string(&path).await {
            Ok(contents) => {
                let pyproject_toml = PyProjectToml::from_toml(&contents, path.user_display())
                    .map_err(|err| LockErrorKind::InvalidPyprojectToml {
                        path: path.clone(),
                        err,
                    })?;
                let version = pyproject_toml
                    .project
                    .as_ref()
                    .and_then(|project| project.version.clone());
                let requires_python = match pyproject_toml.requires_python() {
                    Ok(requires_python) => requires_python,
                    Err(
                        uv_pypi_types::MetadataError::FieldNotFound("project")
                        | uv_pypi_types::MetadataError::DynamicField("requires-python"),
                    ) => None,
                    Err(err) => {
                        return Err(LockErrorKind::InvalidPyprojectToml {
                            path: path.clone(),
                            err,
                        }
                        .into());
                    }
                };
                let metadata = database
                    .requires_dist(&parent, &pyproject_toml)
                    .await
                    .map_err(|err| LockErrorKind::Resolution {
                        id: package.id.clone(),
                        err,
                    })?;
                Ok(metadata.map(|metadata| SourceTreeRequiresDist {
                    version,
                    requires_python,
                    metadata,
                }))
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(LockErrorKind::UnreadablePyprojectToml { path, err }.into()),
        }
    }

    /// Read source-tree metadata once for each package during lock validation.
    async fn source_tree_requires_dist_cached<Context: BuildContext>(
        source_tree: &Path,
        root: &Path,
        package: &Package,
        database: &DistributionDatabase<'_, Context>,
        cache: &mut FxHashMap<PackageId, Option<SourceTreeRequiresDist>>,
    ) -> Result<Option<SourceTreeRequiresDist>, LockError> {
        if let Some(metadata) = cache.get(&package.id) {
            return Ok(metadata.clone());
        }

        let metadata =
            Self::source_tree_requires_dist(source_tree, root, package, database).await?;
        cache.insert(package.id.clone(), metadata.clone());
        Ok(metadata)
    }
}

/// The set of lockfile packages that should be audited, materialized from a
/// single traversal of the dependency graph.
///
/// Created via [`Lock::auditable`]. Exposes multiple views so that different
/// audit sources (e.g. per-version vulnerability databases and per-project
/// status markers) can share one walk rather than each re-traversing the
/// lockfile.
#[derive(Debug)]
pub struct Auditable<'lock> {
    /// Packages deduplicated by `(name, version)` and sorted by the same key.
    packages: Vec<(&'lock Package, &'lock Version)>,
}

#[derive(Clone)]
struct SourceTreeRequiresDist {
    version: Option<Version>,
    requires_python: Option<VersionSpecifiers>,
    metadata: RequiresDist,
}

impl<'lock> Auditable<'lock> {
    /// Return the number of distinct `(name, version)` pairs to audit.
    pub fn len(&self) -> usize {
        self.packages.len()
    }

    /// Return `true` if there are no packages to audit.
    pub fn is_empty(&self) -> bool {
        self.packages.is_empty()
    }

    /// Iterate over the distinct `(name, version)` pairs to audit, sorted by that key.
    pub fn packages(&self) -> impl Iterator<Item = (&'lock PackageName, &'lock Version)> + '_ {
        self.packages
            .iter()
            .map(|(package, version)| (package.name(), *version))
    }

    /// Return the distinct registry-hosted projects among the auditable
    /// packages, deduplicated by `(name, index URL)`. Non-registry sources
    /// (Git, direct URL, path, editable) are excluded.
    pub fn projects(&self, root: &Path) -> Result<Vec<(&'lock PackageName, IndexUrl)>, LockError> {
        let mut seen: FxHashSet<(&PackageName, IndexUrl)> = FxHashSet::default();
        let mut projects: Vec<(&PackageName, IndexUrl)> = Vec::with_capacity(self.packages.len());
        for (package, _version) in &self.packages {
            if let Some(index) = package.index(root)?
                && seen.insert((package.name(), index.clone()))
            {
                projects.push((package.name(), index));
            }
        }
        Ok(projects)
    }
}

#[derive(Debug, Copy, Clone)]
enum TagPolicy<'tags> {
    /// Exclusively consider wheels that match the specified platform tags.
    Required(&'tags Tags),
    /// Prefer wheels that match the specified platform tags, but fall back to incompatible wheels
    /// if necessary.
    Preferred(&'tags Tags),
}

impl<'tags> TagPolicy<'tags> {
    /// Returns the platform tags to consider.
    fn tags(&self) -> &'tags Tags {
        match self {
            Self::Required(tags) | Self::Preferred(tags) => tags,
        }
    }
}

/// Whether a lockfile satisfies the workspace requirements.
#[derive(Debug)]
pub enum LockSatisfaction {
    /// The lockfile satisfies the workspace requirements.
    Satisfied,
    /// The lockfile does not satisfy the workspace requirements.
    Mismatch(LockSatisfactionError),
}

/// A reason why the lockfile does not satisfy the workspace requirements.
#[derive(Debug, thiserror::Error)]
pub enum LockSatisfactionError {
    /// The lockfile uses a different set of workspace members.
    #[error("Workspace members {}", set_difference(.0, .1))]
    MismatchedMembers(BTreeSet<PackageName>, BTreeSet<PackageName>),
    /// The lockfile records different default groups for workspace members.
    #[error("Default groups differ for workspace members: {}", changed_keys(.0, .1))]
    MismatchedMemberDefaultGroups(
        BTreeMap<PackageName, DefaultGroups>,
        BTreeMap<PackageName, DefaultGroups>,
    ),
    /// The lockfile records different dependency group metadata for the workspace root.
    #[error("Workspace dependency group metadata differs for: {}", changed_keys(.0, .1))]
    MismatchedWorkspaceGroupMetadata(
        BTreeMap<GroupName, GroupMetadata>,
        BTreeMap<GroupName, GroupMetadata>,
    ),
    /// The lockfile records different default groups for a non-project workspace root.
    #[error(
        "Workspace default groups changed from {} to {}",
        default_groups(.1),
        default_groups(.0),
    )]
    MismatchedWorkspaceDefaultGroups(DefaultGroups, DefaultGroups),
    /// The lockfile records different dependency group metadata.
    #[error("Dependency group metadata differs for workspace members: {}", changed_keys(.0, .1))]
    MismatchedMemberGroupMetadata(
        BTreeMap<PackageName, BTreeMap<GroupName, GroupMetadata>>,
        BTreeMap<PackageName, BTreeMap<GroupName, GroupMetadata>>,
    ),
    /// A workspace member should be virtual.
    #[error("Workspace member `{name}` is expected to be virtual", name = .0.cyan())]
    ExpectedVirtual(PackageName),
    /// A workspace member should no longer be virtual.
    #[error("Workspace member `{name}` is no longer virtual", name = .0.cyan())]
    UnexpectedVirtual(PackageName),
    /// A workspace member should be editable.
    #[error("Workspace member `{name}` is expected to be editable", name = .0.cyan())]
    ExpectedEditable(PackageName),
    /// A workspace member should no longer be editable.
    #[error("Workspace member `{name}` is no longer editable", name = .0.cyan())]
    UnexpectedEditable(PackageName),
    /// The locked source does not match the workspace member's directory.
    #[error("Workspace member `{name}` has a different path in the lockfile", name = .0.cyan())]
    MismatchedMemberPath(PackageName),
    /// A source tree should have a static version.
    #[error("Package `{name}` is expected to have a static version", name = .0.cyan())]
    ExpectedStaticVersion(PackageName),
    /// A source tree should have a dynamic version.
    #[error("Package `{name}` is expected to have a dynamic version", name = .0.cyan())]
    ExpectedDynamicVersion(PackageName),
    /// A workspace member has a different version.
    #[error(
        "Package `{name}` has version `{current}`, but the lockfile records `{locked}`",
        name = .0.cyan(), current = .2.cyan(), locked = .1.cyan(),
    )]
    MismatchedVersion(PackageName, Version, Version),
    /// The lockfile uses a different set of requirements.
    #[error("Requirements {}", set_difference(.0, .1))]
    MismatchedRequirements(BTreeSet<Requirement>, BTreeSet<Requirement>),
    /// The lockfile uses a different set of constraints.
    #[error("Constraints {}", set_difference(.0, .1))]
    MismatchedConstraints(BTreeSet<Requirement>, BTreeSet<Requirement>),
    /// The lockfile uses a different set of overrides.
    #[error("Dependency overrides {}", override_difference(.0, .1))]
    MismatchedOverrides(
        BTreeSet<Override<Requirement>>,
        BTreeSet<Override<Requirement>>,
    ),
    /// The lockfile uses a different set of excludes.
    #[error("{}", exclusion_difference(.0, .1))]
    MismatchedExcludes(BTreeSet<ExcludeDependency>, BTreeSet<ExcludeDependency>),
    /// The lockfile uses a different set of build constraints.
    #[error("Build constraints {}", build_constraint_difference(.0, .1))]
    MismatchedBuildConstraints(
        BTreeSet<NameRequirementSpecification>,
        BTreeSet<NameRequirementSpecification>,
    ),
    /// The lockfile uses a different set of dependency groups.
    #[error("{}", dependency_group_changes(None, .0, .1))]
    MismatchedDependencyGroups(
        BTreeMap<GroupName, BTreeSet<Requirement>>,
        BTreeMap<GroupName, BTreeSet<Requirement>>,
    ),
    /// The lockfile uses different static metadata.
    #[error("Configured dependency metadata entries {}", metadata_difference(.0, .1))]
    MismatchedStaticMetadata(BTreeSet<StaticMetadata>, BTreeSet<StaticMetadata>),
    /// The lockfile is missing a workspace member.
    #[error("Workspace member `{name}` is missing from the lockfile", name = .0.cyan())]
    MissingRoot(PackageName),
    /// The lockfile referenced a remote index that was not provided
    #[error(
        "The index for locked package `{package}` is no longer configured: {index}",
        package = package_label(.0, Some(.1)).cyan(),
        index = remote_index_label(.2).cyan(),
    )]
    MissingRemoteIndex(PackageName, Version, UrlString),
    /// The lockfile referenced a local index that was not provided
    #[error(
        "The index for locked package `{package}` is no longer configured: {index}",
        package = package_label(.0, Some(.1)).cyan(),
        index = .2.simplified_display().cyan(),
    )]
    MissingLocalIndex(PackageName, Version, PathBuf),
    /// A package in the lockfile contains different `requires-dist` metadata than expected.
    #[error(
        "Requirements for `{}` {}",
        package_label(.0, .1.as_ref()).cyan(),
        set_difference(.2, .3),
    )]
    MismatchedPackageRequirements(
        PackageName,
        Option<Version>,
        BTreeSet<Requirement>,
        BTreeSet<Requirement>,
    ),
    /// A locked dependency version violates a declared specifier.
    #[error(
        "Locked `{}` does not satisfy `{}`.",
        package_label(.0, Some(.1)).cyan(),
        .2.cyan(),
    )]
    MismatchedDependencyVersion(PackageName, Version, VersionSpecifiers),
    /// Two locked packages with the same name can be selected together.
    #[error("{0}")]
    ConflictingDependencySelections(Box<DependencySelectionConflict>),
    /// Refreshed declarations regenerate different resolved dependency edges.
    #[error(
        "Resolved dependencies for `{}` {}",
        package_label(.0, .1.as_ref()).cyan(),
        dependency_difference(.2, .3),
    )]
    MismatchedPackageDependencies(
        PackageName,
        Option<Version>,
        Vec<Dependency>,
        Vec<Dependency>,
    ),
    /// A package in the lockfile contains different `provides-extra` metadata than expected.
    #[error(
        "Provided extras for `{}` {}",
        package_label(.0, .1.as_ref()).cyan(),
        set_difference(.2, .3),
    )]
    MismatchedPackageProvidesExtra(
        PackageName,
        Option<Version>,
        BTreeSet<ExtraName>,
        BTreeSet<ExtraName>,
    ),
    /// The lock cannot distinguish a group dependency's fallback from a removed index pin.
    #[error("Could not verify the index for a dependency group of `{0}`")]
    MissingIndexMetadata(PackageName),
    /// A package in the lockfile contains different `dependency-groups` metadata than expected.
    #[error("{}", dependency_group_changes(Some(&package_label(.0, .1.as_ref())), .2, .3))]
    MismatchedPackageDependencyGroups(
        PackageName,
        Option<Version>,
        BTreeMap<GroupName, BTreeSet<Requirement>>,
        BTreeMap<GroupName, BTreeSet<Requirement>>,
    ),
    /// The lockfile is missing a version.
    #[error("Package `{name}` is missing a locked version", name = .0.cyan())]
    MissingVersion(PackageName),
}

/// Two distinct locked packages with the same name that can be selected together.
pub struct DependencySelectionConflict {
    first: PackageId,
    second: PackageId,
}

impl Display for DependencySelectionConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Locked packages `{}` and `{}` can be selected together.",
            selection_label(&self.first).cyan(),
            selection_label(&self.second).cyan(),
        )
    }
}

impl Debug for DependencySelectionConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DependencySelectionConflict")
            .field("first", &selection_label(&self.first))
            .field("second", &selection_label(&self.second))
            .finish()
    }
}

fn override_difference(
    requested: &BTreeSet<Override<Requirement>>,
    locked: &BTreeSet<Override<Requirement>>,
) -> String {
    formatted_set_difference(requested, locked, |item| match item {
        Override::Requirement(requirement) => requirement.to_string(),
        Override::Package(package) if package.dependencies.is_empty() => {
            format!("{}: []", package.package.name())
        }
        Override::Package(package) => format!(
            "{}: {}",
            package.package.name(),
            package
                .dependencies
                .iter()
                .map(ToString::to_string)
                .join(", ")
        ),
    })
}

fn exclusion_difference(
    requested: &BTreeSet<ExcludeDependency>,
    locked: &BTreeSet<ExcludeDependency>,
) -> String {
    if let (Ok(ExcludeDependency::Package(new)), Ok(ExcludeDependency::Package(old))) = (
        requested.difference(locked).exactly_one(),
        locked.difference(requested).exactly_one(),
    ) && (new.package(), new.version()) == (old.package(), old.version())
    {
        let parent = package_label(new.package(), new.version());
        let new = new.dependencies().iter().collect::<BTreeSet<_>>();
        let old = old.dependencies().iter().collect::<BTreeSet<_>>();
        if let Ok(name) = new.symmetric_difference(&old).exactly_one() {
            let when = if new.contains(name) {
                "now"
            } else {
                "no longer"
            };
            return format!(
                "Dependency `{}` is {when} excluded from `{}`",
                name.cyan(),
                parent.cyan()
            );
        }
        return format!(
            "Dependency exclusions for `{}` {}",
            parent.cyan(),
            set_difference(&new, &old)
        );
    }

    let difference = formatted_set_difference(requested, locked, |item| match item {
        ExcludeDependency::Dependency(name) => name.to_string(),
        ExcludeDependency::Package(package) => format!(
            "{}: [{}]",
            package_label(package.package(), package.version()),
            package.dependencies().iter().join(", ")
        ),
    });
    format!("Dependency exclusions {difference}")
}

fn build_constraint_difference(
    requested: &BTreeSet<NameRequirementSpecification>,
    locked: &BTreeSet<NameRequirementSpecification>,
) -> String {
    formatted_set_difference(requested, locked, |item| {
        if item.hashes.is_empty() {
            item.requirement.to_string()
        } else {
            format!("{} ({})", item.requirement, item.hashes.join(", "))
        }
    })
}

fn metadata_difference(
    requested: &BTreeSet<StaticMetadata>,
    locked: &BTreeSet<StaticMetadata>,
) -> String {
    formatted_set_difference(requested, locked, |item| {
        package_label(&item.name, item.version.as_ref())
    })
}

fn dependency_difference(requested: &[Dependency], locked: &[Dependency]) -> String {
    set_difference(&requested.iter().collect(), &locked.iter().collect())
}

fn set_difference<T: Ord + Display>(requested: &BTreeSet<T>, locked: &BTreeSet<T>) -> String {
    formatted_set_difference(requested, locked, ToString::to_string)
}

fn formatted_set_difference<T: Ord>(
    requested: &BTreeSet<T>,
    locked: &BTreeSet<T>,
    format: impl Fn(&T) -> String,
) -> String {
    let added = requested
        .difference(locked)
        .map(&format)
        .collect::<BTreeSet<_>>();
    let removed = locked
        .difference(requested)
        .map(format)
        .collect::<BTreeSet<_>>();
    if let (Some(current), Some(previous)) = (
        added.iter().exactly_one().ok(),
        removed.iter().exactly_one().ok(),
    ) && current != previous
    {
        return format!("changed from `{}` to `{}`", previous.cyan(), current.cyan());
    }

    let changed = added.intersection(&removed).collect::<Vec<_>>();
    let mut message = String::from("differ");
    let differences = [
        ("added", added.difference(&removed).collect::<Vec<_>>()),
        ("removed", removed.difference(&added).collect()),
        ("changed", changed),
    ];
    let mut differences = differences
        .into_iter()
        .filter(|(_, items)| !items.is_empty())
        .peekable();
    while let Some((description, items)) = differences.next() {
        let _ = write!(
            message,
            "; {description}: {}",
            format_mismatch_values(
                items.into_iter().map(String::as_str),
                differences.peek().is_none()
            )
        );
    }
    message
}

/// Describe each group change relative to the lockfile, including groups added or removed
/// without any dependencies.
fn dependency_group_changes<V: PartialEq>(
    package: Option<&str>,
    requested: &BTreeMap<GroupName, V>,
    locked: &BTreeMap<GroupName, V>,
) -> String {
    requested
        .keys()
        .merge(locked.keys())
        .dedup()
        .filter_map(|group| {
            let (change, preposition) = match (requested.get(group), locked.get(group)) {
                (Some(_), None) => ("was added", "to"),
                (None, Some(_)) => ("was removed", "from"),
                (Some(new), Some(old)) if new != old => ("changed", "in"),
                (Some(_), Some(_)) | (None, None) => return None,
            };
            let mut message = format!("Dependency group `{}` {change}", group.cyan());
            if let Some(package) = package {
                let _ = write!(message, " {preposition} `{}`", package.cyan());
            }
            Some(message)
        })
        .join("\n")
}

fn changed_keys<K: Ord + Display, V: PartialEq>(
    requested: &BTreeMap<K, V>,
    locked: &BTreeMap<K, V>,
) -> String {
    let keys = requested
        .keys()
        .chain(locked.keys())
        .filter(|key| requested.get(*key) != locked.get(*key))
        .map(ToString::to_string)
        .collect::<BTreeSet<_>>();
    format_mismatch_values(keys.iter().map(String::as_str), true)
}

/// Format the literals following a colon in a lock mismatch diagnostic.
///
/// CLI style omits backticks for a single value at the end of a message. Keep
/// them when more text follows, for multiple values, or to expose trailing whitespace.
fn format_mismatch_values<'a>(values: impl Iterator<Item = &'a str>, ends_message: bool) -> String {
    let values = values.collect::<Vec<_>>();
    if ends_message
        && let [value] = values.as_slice()
        && value.trim_end() == *value
    {
        value.cyan().to_string()
    } else {
        values
            .into_iter()
            .map(|value| format!("`{}`", value.cyan()))
            .join(", ")
    }
}

fn default_groups(groups: &DefaultGroups) -> String {
    match groups {
        DefaultGroups::All => "all groups".to_string(),
        DefaultGroups::List(groups) => match groups.as_slice() {
            [] => "no groups".to_string(),
            [group] => format!("the `{}` group", group.cyan()),
            groups => format!(
                "the groups {}",
                groups
                    .iter()
                    .map(|group| format!("`{}`", group.cyan()))
                    .join(", ")
            ),
        },
    }
}

fn remote_index_label(index: &UrlString) -> String {
    index
        .to_url()
        .map_or_else(|_| "invalid URL".to_string(), |url| format!("<{url}>"))
}

fn package_label(name: &PackageName, version: Option<&Version>) -> String {
    version.map_or_else(|| name.to_string(), |version| format!("{name}=={version}"))
}

/// Use [`SafeUrl`]'s credential redaction and omit URL queries from conflict diagnostics.
fn selection_label(id: &PackageId) -> String {
    let url = match &id.source {
        Source::Registry(RegistrySource::Url(url))
        | Source::Direct(url, _)
        | Source::Git(url, _) => url,
        Source::Registry(RegistrySource::Path(_))
        | Source::Path(_)
        | Source::Directory(_)
        | Source::Editable(_)
        | Source::Virtual(_) => return id.to_string(),
    };
    let name = package_label(&id.name, id.version.as_ref());
    let kind = id.source.name();
    let Ok(mut url) = url.to_url() else {
        return format!("{name} @ {kind}");
    };
    url.set_query(None);
    format!("{name} @ {kind}+{url}")
}

/// We discard the lockfile if these options match.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ResolverOptions {
    /// The [`ResolutionMode`] used to generate this lock.
    resolution_mode: ResolutionMode,
    /// The [`Prerelease`] policy used to generate this lock.
    prerelease: Prerelease,
    /// The [`ForkStrategy`] used to generate this lock.
    fork_strategy: ForkStrategy,
    /// The selected libc implementation and minimum version.
    minimum_libc_version: Option<MinimumLibcVersion>,
    /// The [`ExcludeNewer`] setting used to generate this lock.
    exclude_newer: ExcludeNewer,
}

/// The serialized resolver options in the lockfile.
#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
struct ResolverOptionsWire {
    /// The [`ResolutionMode`] used to generate this lock.
    #[serde(default)]
    resolution_mode: ResolutionMode,
    /// The [`Prerelease`] policy used to generate this lock.
    #[serde(flatten)]
    prerelease: PrereleaseWire,
    /// The [`ForkStrategy`] used to generate this lock.
    #[serde(default)]
    fork_strategy: ForkStrategy,
    /// The selected libc implementation and minimum version.
    minimum_libc_version: Option<MinimumLibcVersion>,
    /// The [`ExcludeNewer`] setting used to generate this lock.
    #[serde(flatten)]
    exclude_newer: ExcludeNewerWire,
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
struct PrereleaseWire {
    #[serde(default)]
    prerelease_mode: PrereleaseMode,
    #[serde(default)]
    prerelease_package: PrereleasePackage,
}

impl From<PrereleaseWire> for Prerelease {
    fn from(wire: PrereleaseWire) -> Self {
        Self {
            global: wire.prerelease_mode,
            package: wire.prerelease_package,
        }
    }
}

#[expect(clippy::struct_field_names)]
#[derive(Clone, Debug, Default, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
struct ExcludeNewerWire {
    exclude_newer: Option<Timestamp>,
    exclude_newer_span: Option<ExcludeNewerSpan>,
    #[serde(default, skip_serializing_if = "ExcludeNewerPackage::is_empty")]
    exclude_newer_package: ExcludeNewerPackage,
}

impl From<ExcludeNewerWire> for ExcludeNewer {
    fn from(wire: ExcludeNewerWire) -> Self {
        let global = match (wire.exclude_newer, wire.exclude_newer_span) {
            (Some(timestamp), None) => Some(ExcludeNewerValue::absolute(timestamp)),
            // We're phasing out writing a timestamp when spans are used. uv writes a dummy
            // timestamp for backwards compatibility that we can ignore on deserialization.
            (Some(_), Some(span)) => Some(ExcludeNewerValue::relative(span)),
            // A future version of uv will remove the timestamp entirely, so for forwards
            // compatibility we ignore a missing value.
            (None, Some(span)) => Some(ExcludeNewerValue::relative(span)),
            (None, None) => None,
        };
        Self {
            global,
            package: wire.exclude_newer_package,
        }
    }
}

impl From<ExcludeNewer> for ExcludeNewerWire {
    fn from(exclude_newer: ExcludeNewer) -> Self {
        let (timestamp, span) = match exclude_newer.global {
            Some(value @ ExcludeNewerValue::Absolute(_)) => (Some(value.timestamp()), None),
            Some(ExcludeNewerValue::Relative(span)) => (None, Some(span)),
            None => (None, None),
        };
        Self {
            exclude_newer: timestamp,
            exclude_newer_span: span,
            exclude_newer_package: exclude_newer.package,
        }
    }
}

#[derive(Clone, Debug, Default, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub struct ResolverManifest {
    /// The workspace members included in the lockfile.
    #[serde(default)]
    members: BTreeSet<PackageName>,
    /// Default dependency groups for a workspace root without a `[project]` table.
    #[serde(default)]
    default_groups: Option<DefaultGroups>,
    /// The effective Python requirements of the root's dependency groups.
    #[serde(default)]
    group_requires_python: BTreeMap<GroupName, GroupMetadata>,
    /// The requirements provided to the resolver, exclusive of the workspace members.
    ///
    /// These are requirements that are attached to the project, but not to any of its
    /// workspace members. For example, the requirements in a PEP 723 script would be included here.
    #[serde(default)]
    requirements: BTreeSet<Requirement>,
    /// The dependency groups provided to the resolver, exclusive of the workspace members.
    ///
    /// These are dependency groups that are attached to the project, but not to any of its
    /// workspace members. For example, the dependency groups in a `pyproject.toml` without a
    /// `[project]` table would be included here.
    #[serde(default)]
    dependency_groups: BTreeMap<GroupName, BTreeSet<Requirement>>,
    /// The constraints provided to the resolver.
    #[serde(default)]
    constraints: BTreeSet<Requirement>,
    /// The overrides provided to the resolver.
    #[serde(default)]
    overrides: BTreeSet<Override<Requirement>>,
    /// The excludes provided to the resolver.
    #[serde(default)]
    excludes: BTreeSet<ExcludeDependency>,
    /// The build constraints provided to the resolver.
    #[serde(default)]
    build_constraints: BTreeSet<NameRequirementSpecification>,
    /// The static metadata provided to the resolver.
    #[serde(default)]
    dependency_metadata: BTreeSet<StaticMetadata>,
}

/// Omit entries equivalent to the implicit `dev` default.
fn nonstandard_member_default_groups(
    mut groups: BTreeMap<PackageName, DefaultGroups>,
) -> BTreeMap<PackageName, DefaultGroups> {
    groups.retain(|_, groups| {
        if let DefaultGroups::List(groups) = groups {
            groups.as_slice() != [DEV_DEPENDENCIES.clone()]
        } else {
            true
        }
    });
    groups
}

/// Metadata for a dependency group.
#[derive(Clone, Debug, Default, serde::Deserialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct GroupMetadata {
    /// The effective Python requirement, including requirements from included groups.
    pub requires_python: Option<VersionSpecifiers>,
}

/// Collect metadata for each member's dependency groups.
fn collect_member_group_metadata(
    packages: &BTreeMap<PackageName, WorkspaceMember>,
) -> Result<BTreeMap<PackageName, BTreeMap<GroupName, GroupMetadata>>, DependencyGroupError> {
    let mut members = BTreeMap::new();
    for (name, member) in packages {
        let groups =
            FlatDependencyGroups::from_pyproject_toml(member.root(), member.pyproject_toml())?
                .into_iter()
                .filter_map(|(group, flat)| {
                    flat.requires_python.map(|requires_python| {
                        (
                            group,
                            GroupMetadata {
                                requires_python: Some(requires_python),
                            },
                        )
                    })
                })
                .collect::<BTreeMap<_, _>>();
        if !groups.is_empty() {
            members.insert(name.clone(), groups);
        }
    }
    Ok(members)
}

impl ResolverManifest {
    /// Initialize a [`ResolverManifest`] with the given members, requirements, constraints, and
    /// overrides.
    pub fn new(
        members: impl IntoIterator<Item = PackageName>,
        requirements: impl IntoIterator<Item = Requirement>,
        constraints: impl IntoIterator<Item = Requirement>,
        overrides: impl IntoIterator<Item = Override<Requirement>>,
        excludes: impl IntoIterator<Item = ExcludeDependency>,
        build_constraints: impl IntoIterator<Item = NameRequirementSpecification>,
        dependency_groups: impl IntoIterator<Item = (GroupName, Vec<Requirement>)>,
        dependency_metadata: impl IntoIterator<Item = StaticMetadata>,
    ) -> Self {
        let normalize = uv_preview::is_enabled(PreviewFeature::LockfileNormalization);
        Self {
            members: members.into_iter().collect(),
            default_groups: None,
            group_requires_python: BTreeMap::new(),
            requirements: normalize_collection::<_, NormalizedRequirements>(
                requirements,
                normalize,
            ),
            // Prune individual constraints before combining their bounds in preview mode.
            constraints: normalize_collection::<_, NormalizedConstraints>(
                constraints,
                normalize && !uv_preview::is_enabled(PreviewFeature::ResolutionInputs),
            ),
            overrides: normalize_collection::<_, NormalizedOverrideEntries>(overrides, normalize),
            excludes: normalize_collection::<_, NormalizedExcludes>(excludes, normalize),
            build_constraints: build_constraints.into_iter().collect(),
            dependency_groups: dependency_groups
                .into_iter()
                .map(|(group, requirements)| {
                    (
                        group,
                        normalize_collection::<_, NormalizedRequirements>(requirements, normalize),
                    )
                })
                .collect(),
            dependency_metadata: dependency_metadata.into_iter().collect(),
        }
    }

    /// Convert the manifest to a relative form using the given workspace.
    pub fn relative_to(self, root: &Path) -> Result<Self, io::Error> {
        Ok(Self {
            members: self.members,
            default_groups: self.default_groups,
            group_requires_python: self.group_requires_python,
            requirements: self
                .requirements
                .into_iter()
                .map(|requirement| requirement.relative_to(root))
                .collect::<Result<BTreeSet<_>, _>>()?,
            constraints: self
                .constraints
                .into_iter()
                .map(|requirement| requirement.relative_to(root))
                .collect::<Result<BTreeSet<_>, _>>()?,
            overrides: self
                .overrides
                .into_iter()
                .map(|entry| match entry {
                    Override::Requirement(requirement) => {
                        Ok(Override::Requirement(requirement.relative_to(root)?))
                    }
                    Override::Package(package) => Ok(Override::Package(PackageOverride {
                        package: package.package,
                        dependencies: package
                            .dependencies
                            .into_vec()
                            .into_iter()
                            .map(|requirement| requirement.relative_to(root))
                            .collect::<Result<Vec<_>, _>>()?
                            .into_boxed_slice(),
                    })),
                })
                .collect::<Result<BTreeSet<_>, io::Error>>()?,
            excludes: self.excludes,
            build_constraints: self
                .build_constraints
                .into_iter()
                .map(|requirement| requirement.relative_to(root))
                .collect::<Result<BTreeSet<_>, _>>()?,
            dependency_groups: self
                .dependency_groups
                .into_iter()
                .map(|(group, requirements)| {
                    Ok::<_, io::Error>((
                        group,
                        requirements
                            .into_iter()
                            .map(|requirement| requirement.relative_to(root))
                            .collect::<Result<BTreeSet<_>, _>>()?,
                    ))
                })
                .collect::<Result<BTreeMap<_, _>, _>>()?,
            dependency_metadata: self.dependency_metadata,
        })
    }
}

#[derive(Clone, Debug, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
struct LockWire {
    version: u32,
    revision: Option<u32>,
    #[serde(default)]
    requires_preview_features: BTreeSet<String>,
    requires_python: RequiresPython,
    /// If this lockfile was built from a forking resolution with non-identical forks, store the
    /// forks in the lockfile so we can recreate them in subsequent resolutions.
    #[serde(rename = "resolution-markers", default)]
    fork_markers: Vec<SimplifiedMarkerTree>,
    #[serde(rename = "supported-markers", default)]
    supported_environments: Vec<SimplifiedMarkerTree>,
    #[serde(rename = "required-markers", default)]
    required_environments: Vec<SimplifiedMarkerTree>,
    #[serde(rename = "conflicts", default)]
    conflicts: Option<Conflicts>,
    /// We discard the lockfile if these options match.
    #[serde(default)]
    options: ResolverOptionsWire,
    #[serde(default)]
    manifest: ResolverManifest,
    #[serde(rename = "package", alias = "distribution", default)]
    packages: Vec<PackageWire>,
}

impl TryFrom<LockWire> for Lock {
    type Error = LockError;

    fn try_from(wire: LockWire) -> Result<Self, LockError> {
        // When a name identifies a single package, dependencies can omit its source and version.
        // Store `None` for names shared by multiple packages.
        let mut package_ids = FxHashMap::default();
        for package in &wire.packages {
            package_ids
                .entry(package.id.name.clone())
                .and_modify(|id| *id = None)
                .or_insert_with(|| Some(package.id.clone()));
        }

        let fork_markers = wire
            .fork_markers
            .into_iter()
            .map(|simplified_marker| simplified_marker.into_marker(&wire.requires_python))
            .map(UniversalMarker::from_combined)
            .collect::<Vec<_>>();
        let environment = SimplifiedMarkerTree::new(
            &wire.requires_python,
            fork_markers_union(&fork_markers, &wire.requires_python),
        );
        // Most dependency entries omit their marker, so reuse the result of intersecting the
        // default marker with the lock's environment.
        let default =
            UniversalMarker::from_combined(environment.into_marker(&wire.requires_python));
        let packages = wire
            .packages
            .into_iter()
            .map(|dist| dist.unwire(&wire.requires_python, environment, default, &package_ids))
            .collect::<Result<Vec<_>, _>>()?;
        let supported_environments = wire
            .supported_environments
            .into_iter()
            .map(|simplified_marker| simplified_marker.into_marker(&wire.requires_python))
            .collect();
        let required_environments = wire
            .required_environments
            .into_iter()
            .map(|simplified_marker| simplified_marker.into_marker(&wire.requires_python))
            .collect();
        let mut options_wire = wire.options;
        if options_wire.exclude_newer.exclude_newer_span.is_some() {
            options_wire.exclude_newer.exclude_newer = None;
        }
        let options = ResolverOptions {
            resolution_mode: options_wire.resolution_mode,
            prerelease: options_wire.prerelease.into(),
            fork_strategy: options_wire.fork_strategy,
            minimum_libc_version: options_wire.minimum_libc_version,
            exclude_newer: options_wire.exclude_newer.into(),
        };
        Self::new(
            wire.version,
            wire.revision.unwrap_or(0),
            wire.requires_preview_features,
            packages,
            wire.requires_python,
            options,
            wire.manifest,
            wire.conflicts.unwrap_or_else(Conflicts::empty),
            supported_environments,
            required_environments,
            fork_markers,
        )
    }
}

/// Check the active preview configuration against the features required by a lockfile header.
fn check_preview_features(features: &BTreeSet<String>) -> Result<(), PreviewRequirement> {
    let mut unknown = Vec::new();
    let mut disabled = Vec::new();
    for name in features {
        match name.parse() {
            Ok(feature) if uv_preview::is_enabled(feature) => {}
            Ok(_) => disabled.push(name.clone()),
            Err(_) => unknown.push(name.clone()),
        }
    }
    // Enabling known features cannot make this lock usable if any requirement is unknown.
    if !unknown.is_empty() {
        Err(PreviewRequirement::Unknown(unknown))
    } else if !disabled.is_empty() {
        Err(PreviewRequirement::Disabled(disabled))
    } else {
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Package {
    id: PackageId,
    sdist: Option<SourceDist>,
    wheels: Vec<Wheel>,
    /// If there are multiple versions or sources for the same package name, we add the markers of
    /// the fork(s) that contained this version or source, so we can set the correct preferences in
    /// the next resolution.
    ///
    /// Named `resolution-markers` in `uv.lock`.
    fork_markers: Vec<UniversalMarker>,
    /// The resolved dependencies of the package.
    dependencies: Vec<Dependency>,
    /// The resolved optional dependencies of the package.
    optional_dependencies: BTreeMap<ExtraName, Vec<Dependency>>,
    /// The resolved PEP 735 dependency groups of the package.
    dependency_groups: BTreeMap<GroupName, Vec<Dependency>>,
    /// Nonstandard default dependency groups configured by the package.
    default_groups: Option<DefaultGroups>,
    /// Effective Python requirements for the package's dependency groups.
    group_requires_python: BTreeMap<GroupName, GroupMetadata>,
    /// The exact requirements from the package metadata.
    metadata: PackageMetadata,
}

impl Package {
    pub fn is_from_pypi_registry(&self) -> bool {
        self.id.source.is_pypi_registry()
    }

    fn from_annotated_dist(
        annotated_dist: &AnnotatedDist,
        fork_markers: Vec<UniversalMarker>,
        root: &Path,
        index_locations: &IndexLocations,
        requires_python: &RequiresPython,
        wheel_marker: &UniversalMarker,
    ) -> Result<Self, LockError> {
        let id = PackageId::from_annotated_dist(annotated_dist, root)?;
        let sdist = SourceDist::from_annotated_dist(&id, annotated_dist, index_locations)?;
        let wheels = Wheel::from_annotated_dist(
            annotated_dist,
            index_locations,
            requires_python,
            wheel_marker,
        )?;
        let metadata = if id.source.is_immutable() {
            PackageMetadata::default()
        } else {
            let metadata = annotated_dist.metadata().expect("metadata is present");
            PackageMetadata::from_distribution(metadata, root, annotated_dist.role)?
        };
        Ok(Self {
            id,
            sdist,
            wheels,
            fork_markers,
            dependencies: vec![],
            optional_dependencies: BTreeMap::default(),
            dependency_groups: BTreeMap::default(),
            default_groups: None,
            group_requires_python: BTreeMap::new(),
            metadata,
        })
    }

    /// Add the dependencies of a resolution node to the [`Package`] in the given context.
    fn add_dependencies(
        &mut self,
        context: DependencyContext<'_>,
        requires_python: &RequiresPython,
        resolution: &ResolverOutput,
        node_index: NodeIndex,
        environment: SimplifiedMarkerTree,
        root: &Path,
    ) -> Result<(), LockError> {
        let parent_marker = *resolution.graph[node_index].marker();
        let builder = LockedDependencyBuilder::new(
            requires_python,
            environment,
            parent_marker,
            parent_marker,
            parent_marker,
        );
        for edge in resolution.graph.edges(node_index) {
            let ResolutionGraphNode::Dist(distribution) = &resolution.graph[edge.target()] else {
                continue;
            };

            let package_id = PackageId::from_annotated_dist(distribution, root)?;
            let extras = distribution.kind.extra().into_iter().cloned().collect();

            // Preserve the distinction between an empty extra and an extra with dependencies.
            builder.add(
                context.dependencies_mut(self),
                package_id,
                extras,
                *edge.weight(),
            );
        }

        Ok(())
    }

    /// Convert the [`Package`] to a [`Dist`] that can be used in installation, along with its hash.
    fn to_dist(
        &self,
        workspace_root: &Path,
        tag_policy: TagPolicy<'_>,
        build_options: &BuildOptions,
        markers: &MarkerEnvironment,
        first_party: FirstParty,
    ) -> Result<HashedDist, LockError> {
        let no_binary = build_options.no_binary_package(&self.id.name);
        let no_build = build_options.no_build_package(&self.id.name);

        if !no_binary {
            if let Some(best_wheel_index) = self.find_best_wheel(tag_policy) {
                let hashes = {
                    let wheel = &self.wheels[best_wheel_index];
                    HashDigests::from(wheel.hash.iter().cloned().collect::<Vec<_>>())
                };

                let dist = match &self.id.source {
                    Source::Registry(source) => {
                        let wheels = self
                            .wheels
                            .iter()
                            .map(|wheel| wheel.to_registry_wheel(source, workspace_root))
                            .collect::<Result<_, LockError>>()?;
                        let reg_built_dist = RegistryBuiltDist {
                            wheels,
                            best_wheel_index,
                            sdist: None,
                        };
                        Dist::Built(BuiltDist::Registry(reg_built_dist))
                    }
                    Source::Path(path) => {
                        let filename: WheelFilename =
                            self.wheels[best_wheel_index].filename.clone();
                        let install_path = absolute_path(workspace_root, path)?;
                        let path_dist = PathBuiltDist {
                            filename,
                            url: verbatim_url(&install_path, &self.id)?,
                            install_path: absolute_path(workspace_root, path)?.into_boxed_path(),
                        };
                        let built_dist = BuiltDist::Path(path_dist);
                        Dist::Built(built_dist)
                    }
                    Source::Direct(url, direct) => {
                        let filename: WheelFilename =
                            self.wheels[best_wheel_index].filename.clone();
                        let url = SafeUrl::from(ParsedArchiveUrl {
                            url: url.to_url().map_err(LockErrorKind::InvalidUrl)?,
                            subdirectory: direct.subdirectory.clone(),
                            ext: DistExtension::Wheel,
                        });
                        let direct_dist = DirectUrlBuiltDist {
                            filename,
                            location: Box::new(url.clone()),
                            url: VerbatimUrl::from_url(url),
                            size: None,
                        };
                        let built_dist = BuiltDist::DirectUrl(direct_dist);
                        Dist::Built(built_dist)
                    }
                    Source::Git(url, git) => {
                        let Some(install_path) = git.path.as_ref() else {
                            return Err(LockErrorKind::InvalidWheelSource {
                                id: self.id.clone(),
                                source_type: "Git",
                            }
                            .into());
                        };

                        // Remove the fragment and query from the URL; they're already present in the
                        // `GitSource`.
                        let mut url = url.to_url().map_err(LockErrorKind::InvalidUrl)?;
                        url.set_fragment(None);
                        url.set_query(None);

                        // Reconstruct the `GitUrl` from the `GitSource`.
                        let git_url = GitUrl::from_commit(
                            url,
                            GitReference::from(git.kind.clone()),
                            git.precise,
                            git.lfs,
                        )?;

                        // Reconstruct the PEP 508-compatible URL from the `GitSource`.
                        let url = SafeUrl::from(ParsedGitPathUrl {
                            url: git_url.clone(),
                            install_path: install_path.clone(),
                            ext: DistExtension::Wheel,
                        });

                        let filename: WheelFilename =
                            self.wheels[best_wheel_index].filename.clone();

                        let git_dist = GitPathBuiltDist {
                            filename,
                            git: Box::new(git_url),
                            install_path: install_path.clone(),
                            url: VerbatimUrl::from_url(url),
                        };
                        let built_dist = BuiltDist::GitPath(git_dist);
                        Dist::Built(built_dist)
                    }
                    Source::Directory(_) => {
                        return Err(LockErrorKind::InvalidWheelSource {
                            id: self.id.clone(),
                            source_type: "directory",
                        }
                        .into());
                    }
                    Source::Editable(_) => {
                        return Err(LockErrorKind::InvalidWheelSource {
                            id: self.id.clone(),
                            source_type: "editable",
                        }
                        .into());
                    }
                    Source::Virtual(_) => {
                        return Err(LockErrorKind::InvalidWheelSource {
                            id: self.id.clone(),
                            source_type: "virtual",
                        }
                        .into());
                    }
                };

                return Ok(HashedDist { dist, hashes });
            }
        }

        if let Some(sdist) = self.to_source_dist(workspace_root, first_party)? {
            // Even with `--no-build`, allow virtual packages and first-party workspace members. In
            // the future, we may want to allow any local source tree, or at least editable source
            // trees, as we do in `uv pip`.
            if !no_build || sdist.is_virtual() || sdist.is_first_party() {
                let hashes = self
                    .sdist
                    .as_ref()
                    .and_then(|s| s.hash())
                    .map(|hash| HashDigests::from(vec![hash.clone()]))
                    .unwrap_or_else(|| HashDigests::from(vec![]));
                return Ok(HashedDist {
                    dist: Dist::Source(sdist),
                    hashes,
                });
            }
        }

        match (no_binary, no_build) {
            (true, true) => Err(LockErrorKind::NoBinaryNoBuild {
                id: self.id.clone(),
            }
            .into()),
            (true, false) if self.id.source.is_wheel() => Err(LockErrorKind::NoBinaryWheelOnly {
                id: self.id.clone(),
            }
            .into()),
            (true, false) => Err(LockErrorKind::NoBinary {
                id: self.id.clone(),
            }
            .into()),
            (false, true) => Err(LockErrorKind::NoBuild {
                id: self.id.clone(),
            }
            .into()),
            (false, false) if self.id.source.is_wheel() => Err(LockError {
                kind: Box::new(LockErrorKind::IncompatibleWheelOnly {
                    id: self.id.clone(),
                }),
                hint: self.tag_hint(tag_policy, markers),
            }),
            (false, false) => Err(LockError {
                kind: Box::new(LockErrorKind::NeitherSourceDistNorWheel {
                    id: self.id.clone(),
                }),
                hint: self.tag_hint(tag_policy, markers),
            }),
        }
    }

    /// Generate a [`WheelTagHint`] based on wheel-tag incompatibilities.
    fn tag_hint(
        &self,
        tag_policy: TagPolicy<'_>,
        markers: &MarkerEnvironment,
    ) -> Option<WheelTagHint> {
        let filenames = self
            .wheels
            .iter()
            .map(|wheel| &wheel.filename)
            .collect::<Vec<_>>();
        WheelTagHint::from_wheels(
            &self.id.name,
            self.id.version.as_ref(),
            &filenames,
            tag_policy.tags(),
            markers,
        )
    }

    /// Convert the source of this [`Package`] to a [`SourceDist`] that can be used in installation.
    ///
    /// Returns `Ok(None)` if the source cannot be converted because `self.sdist` is `None`. This is required
    /// for registry sources.
    fn to_source_dist(
        &self,
        workspace_root: &Path,
        first_party: FirstParty,
    ) -> Result<Option<uv_distribution_types::SourceDist>, LockError> {
        let sdist = match &self.id.source {
            Source::Path(path) => {
                // A direct path source can also be a wheel, so validate the extension.
                let DistExtension::Source(ext) = DistExtension::from_path(path).map_err(|err| {
                    LockErrorKind::MissingExtension {
                        id: self.id.clone(),
                        err,
                    }
                })?
                else {
                    return Ok(None);
                };
                if !ext.is_pep625_compliant() {
                    return Err(LockErrorKind::NotPep625Filename {
                        id: self.id.clone(),
                    }
                    .into());
                }
                let install_path = absolute_path(workspace_root, path)?;
                let given = path.to_str().expect("lock file paths must be UTF-8");
                let path_dist = PathSourceDist {
                    name: self.id.name.clone(),
                    version: self.id.version.clone(),
                    url: verbatim_url(&install_path, &self.id)?.with_given(given),
                    install_path: install_path.into_boxed_path(),
                    ext,
                };
                uv_distribution_types::SourceDist::Path(path_dist)
            }
            Source::Directory(path) => {
                let install_path = absolute_path(workspace_root, path)?;
                let given = path.to_str().expect("lock file paths must be UTF-8");
                let dir_dist = DirectorySourceDist {
                    name: self.id.name.clone(),
                    url: verbatim_url(&install_path, &self.id)?.with_given(given),
                    install_path: install_path.into_boxed_path(),
                    editable: Some(false),
                    r#virtual: Some(false),
                    first_party,
                };
                uv_distribution_types::SourceDist::Directory(dir_dist)
            }
            Source::Editable(path) => {
                let install_path = absolute_path(workspace_root, path)?;
                let given = path.to_str().expect("lock file paths must be UTF-8");
                let dir_dist = DirectorySourceDist {
                    name: self.id.name.clone(),
                    url: verbatim_url(&install_path, &self.id)?.with_given(given),
                    install_path: install_path.into_boxed_path(),
                    editable: Some(true),
                    r#virtual: Some(false),
                    first_party,
                };
                uv_distribution_types::SourceDist::Directory(dir_dist)
            }
            Source::Virtual(path) => {
                let install_path = absolute_path(workspace_root, path)?;
                let given = path.to_str().expect("lock file paths must be UTF-8");
                let dir_dist = DirectorySourceDist {
                    name: self.id.name.clone(),
                    url: verbatim_url(&install_path, &self.id)?.with_given(given),
                    install_path: install_path.into_boxed_path(),
                    editable: Some(false),
                    r#virtual: Some(true),
                    first_party,
                };
                uv_distribution_types::SourceDist::Directory(dir_dist)
            }
            Source::Git(url, git) => {
                // Remove the fragment and query from the URL; they're already present in the
                // `GitSource`.
                let mut url = url.to_url().map_err(LockErrorKind::InvalidUrl)?;
                url.set_fragment(None);
                url.set_query(None);

                let git_url = GitUrl::from_commit(
                    url,
                    GitReference::from(git.kind.clone()),
                    git.precise,
                    git.lfs,
                )?;

                if let Some(install_path) = git.path.as_ref() {
                    // A direct path source can also be a wheel, so validate the extension.
                    let DistExtension::Source(ext) = DistExtension::from_path(install_path)
                        .map_err(|err| LockErrorKind::MissingExtension {
                            id: self.id.clone(),
                            err,
                        })?
                    else {
                        return Ok(None);
                    };

                    // Reconstruct the PEP 508-compatible URL from the `GitSource`.
                    let url = SafeUrl::from(ParsedGitPathUrl {
                        url: git_url.clone(),
                        install_path: install_path.clone(),
                        ext: DistExtension::Source(ext),
                    });

                    let git_dist = GitPathSourceDist {
                        name: self.id.name.clone(),
                        url: VerbatimUrl::from_url(url),
                        git: Box::new(git_url),
                        install_path: install_path.clone(),
                        ext,
                    };
                    uv_distribution_types::SourceDist::GitPath(git_dist)
                } else {
                    // Reconstruct the PEP 508-compatible URL from the `GitSource`.
                    let url = SafeUrl::from(ParsedGitDirectoryUrl {
                        url: git_url.clone(),
                        subdirectory: git.subdirectory.clone(),
                    });

                    let git_dist = GitDirectorySourceDist {
                        name: self.id.name.clone(),
                        url: VerbatimUrl::from_url(url),
                        git: Box::new(git_url),
                        subdirectory: git.subdirectory.clone(),
                    };
                    uv_distribution_types::SourceDist::GitDirectory(git_dist)
                }
            }
            Source::Direct(url, direct) => {
                // A direct URL source can also be a wheel, so validate the extension.
                let DistExtension::Source(ext) =
                    DistExtension::from_path(url.base_str()).map_err(|err| {
                        LockErrorKind::MissingExtension {
                            id: self.id.clone(),
                            err,
                        }
                    })?
                else {
                    return Ok(None);
                };
                if !ext.is_pep625_compliant() {
                    return Err(LockErrorKind::NotPep625Filename {
                        id: self.id.clone(),
                    }
                    .into());
                }
                let location = url.to_url().map_err(LockErrorKind::InvalidUrl)?;
                let url = SafeUrl::from(ParsedArchiveUrl {
                    url: location.clone(),
                    subdirectory: direct.subdirectory.clone(),
                    ext: DistExtension::Source(ext),
                });
                let direct_dist = DirectUrlSourceDist {
                    name: self.id.name.clone(),
                    location: Box::new(location),
                    subdirectory: direct.subdirectory.clone(),
                    ext,
                    url: VerbatimUrl::from_url(url),
                    size: None,
                };
                uv_distribution_types::SourceDist::DirectUrl(direct_dist)
            }
            Source::Registry(RegistrySource::Url(url)) => {
                let Some(ref sdist) = self.sdist else {
                    return Ok(None);
                };

                let name = &self.id.name;
                let version = self
                    .id
                    .version
                    .as_ref()
                    .expect("version for registry source");

                let file_url = sdist.url().ok_or_else(|| LockErrorKind::MissingUrl {
                    name: name.clone(),
                    version: version.clone(),
                })?;
                let filename = sdist
                    .filename()
                    .ok_or_else(|| LockErrorKind::MissingFilename {
                        id: self.id.clone(),
                    })?;
                let ext = SourceDistExtension::from_path(filename.as_ref()).map_err(|err| {
                    LockErrorKind::MissingExtension {
                        id: self.id.clone(),
                        err,
                    }
                })?;
                let file = Box::new(uv_distribution_types::File {
                    dist_info_metadata: None,
                    filename: SmallString::from(filename),
                    hashes: sdist
                        .hash()
                        .map_or(HashDigests::empty(), |hash| HashDigests::from(hash.clone())),
                    requires_python: None,
                    size: sdist.size(),
                    upload_time_utc_ms: sdist.upload_time().map(Timestamp::as_millisecond),
                    location: CanonicalFileLocation::from_lockfile(file_url.clone()),
                    yanked: None,
                });

                let index = IndexUrl::from(VerbatimUrl::from_url(
                    url.to_url().map_err(LockErrorKind::InvalidUrl)?,
                ));

                let reg_dist = RegistrySourceDist {
                    name: name.clone(),
                    version: version.clone(),
                    file,
                    ext,
                    index,
                    wheels: vec![],
                    size_is_authoritative: false,
                };
                uv_distribution_types::SourceDist::Registry(reg_dist)
            }
            Source::Registry(RegistrySource::Path(path)) => {
                let Some(ref sdist) = self.sdist else {
                    return Ok(None);
                };

                let name = &self.id.name;
                let version = self
                    .id
                    .version
                    .as_ref()
                    .expect("version for registry source");

                let location = match sdist {
                    SourceDist::Url { url: file_url, .. } => {
                        CanonicalFileLocation::from_lockfile(file_url.clone())
                    }
                    SourceDist::Path {
                        path: file_path, ..
                    } => {
                        let file_path = workspace_root.join(path).join(file_path);
                        let file_url = SafeUrl::from_file_path(&file_path).map_err(|()| {
                            LockErrorKind::PathToUrl {
                                path: file_path.into_boxed_path(),
                            }
                        })?;
                        CanonicalFileLocation::from_lockfile(file_url.into())
                    }
                    SourceDist::Metadata { .. } => {
                        return Err(LockErrorKind::MissingPath {
                            name: name.clone(),
                            version: version.clone(),
                        }
                        .into());
                    }
                };
                let filename = sdist
                    .filename()
                    .ok_or_else(|| LockErrorKind::MissingFilename {
                        id: self.id.clone(),
                    })?;
                let ext = SourceDistExtension::from_path(filename.as_ref()).map_err(|err| {
                    LockErrorKind::MissingExtension {
                        id: self.id.clone(),
                        err,
                    }
                })?;
                let file = Box::new(uv_distribution_types::File {
                    dist_info_metadata: None,
                    filename: SmallString::from(filename),
                    hashes: sdist
                        .hash()
                        .map_or(HashDigests::empty(), |hash| HashDigests::from(hash.clone())),
                    requires_python: None,
                    size: sdist.size(),
                    upload_time_utc_ms: sdist.upload_time().map(Timestamp::as_millisecond),
                    location,
                    yanked: None,
                });

                let index = IndexUrl::from(
                    VerbatimUrl::from_absolute_path(workspace_root.join(path))
                        .map_err(LockErrorKind::RegistryVerbatimUrl)?,
                );

                let reg_dist = RegistrySourceDist {
                    name: name.clone(),
                    version: version.clone(),
                    file,
                    ext,
                    index,
                    wheels: vec![],
                    size_is_authoritative: false,
                };
                uv_distribution_types::SourceDist::Registry(reg_dist)
            }
        };

        Ok(Some(sdist))
    }

    fn find_best_wheel(&self, tag_policy: TagPolicy<'_>) -> Option<usize> {
        type WheelPriority<'lock> = (TagPriority, Option<&'lock BuildTag>);

        let mut best: Option<(WheelPriority, usize)> = None;
        for (i, wheel) in self.wheels.iter().enumerate() {
            let TagCompatibility::Compatible(tag_priority) =
                wheel.filename.compatibility(tag_policy.tags())
            else {
                continue;
            };
            let build_tag = wheel.filename.build_tag();
            let wheel_priority = (tag_priority, build_tag);
            match best {
                None => {
                    best = Some((wheel_priority, i));
                }
                Some((best_priority, _)) => {
                    if wheel_priority > best_priority {
                        best = Some((wheel_priority, i));
                    }
                }
            }
        }

        let best = best.map(|(_, i)| i);
        match tag_policy {
            TagPolicy::Required(_) => best,
            TagPolicy::Preferred(_) => best.or_else(|| self.wheels.first().map(|_| 0)),
        }
    }

    /// Returns the [`PackageName`] of the package.
    pub fn name(&self) -> &PackageName {
        &self.id.name
    }

    /// Returns the [`Version`] of the package.
    pub fn version(&self) -> Option<&Version> {
        self.id.version.as_ref()
    }

    /// Returns the Git SHA of the package, if it is a Git source.
    pub fn git_sha(&self) -> Option<&GitOid> {
        match &self.id.source {
            Source::Git(_, git) => Some(&git.precise),
            _ => None,
        }
    }

    /// Return the fork markers for this package, if any.
    pub fn fork_markers(&self) -> &[UniversalMarker] {
        self.fork_markers.as_slice()
    }

    /// The conditions, including conflicts, under which this package is selected.
    fn fork_marker(&self) -> UniversalMarker {
        self.fork_markers
            .iter()
            .copied()
            .reduce(|mut marker, fork| {
                marker.or(fork);
                marker
            })
            .unwrap_or(UniversalMarker::TRUE)
    }

    /// Intersect a root requirement with the forks that contain this package.
    fn root_requirement_marker(&self, requirement: &Requirement) -> MarkerTree {
        // TODO(konsti): Apply global overrides before evaluating variant markers on script
        // and projectless group roots. Use the effective marker for audits too. Matching
        // by name alone can audit a dependency active only in another group.
        let marker = requirement.marker.resolve_variants_off();
        if self.fork_markers.is_empty() {
            return marker;
        }
        let forks = self
            .fork_markers
            .iter()
            .fold(MarkerTree::FALSE, |markers, fork| markers.or(fork.pep508()));
        marker.and(forks)
    }

    /// Returns whether this package is included by the given PEP 508 marker.
    pub fn is_included_by_marker(&self, marker: MarkerTree) -> bool {
        self.fork_markers.is_empty()
            || self
                .fork_markers
                .iter()
                .any(|fork_marker| !fork_marker.pep508().is_disjoint(marker))
    }

    /// Returns the [`IndexUrl`] for the package, if it is a registry source.
    pub fn index(&self, root: &Path) -> Result<Option<IndexUrl>, LockError> {
        match &self.id.source {
            Source::Registry(RegistrySource::Url(url)) => {
                let index = IndexUrl::from(VerbatimUrl::from_url(
                    url.to_url().map_err(LockErrorKind::InvalidUrl)?,
                ));
                Ok(Some(index))
            }
            Source::Registry(RegistrySource::Path(path)) => {
                let index = IndexUrl::from(
                    VerbatimUrl::from_absolute_path(root.join(path))
                        .map_err(LockErrorKind::RegistryVerbatimUrl)?,
                );
                Ok(Some(index))
            }
            _ => Ok(None),
        }
    }

    /// Returns all the hashes associated with this [`Package`].
    fn hashes(&self) -> HashDigests {
        let mut hashes = Vec::with_capacity(
            usize::from(self.sdist.as_ref().and_then(|sdist| sdist.hash()).is_some())
                + self
                    .wheels
                    .iter()
                    .map(|wheel| usize::from(wheel.hash.is_some()))
                    .sum::<usize>(),
        );
        if let Some(ref sdist) = self.sdist {
            if let Some(hash) = sdist.hash() {
                hashes.push(hash.clone());
            }
        }
        for wheel in &self.wheels {
            hashes.extend(wheel.hash.clone());
        }
        HashDigests::from(hashes)
    }

    /// Returns the [`ResolvedRepositoryReference`] for the package, if it is a Git source.
    pub fn as_git_ref(&self) -> Result<Option<ResolvedRepositoryReference>, LockError> {
        match &self.id.source {
            Source::Git(url, git) => Ok(Some(ResolvedRepositoryReference {
                reference: RepositoryReference {
                    url: GitUpstreamUrl::new(url.to_url().map_err(LockErrorKind::InvalidUrl)?),
                    reference: GitReference::from(git.kind.clone()),
                },
                sha: git.precise,
            })),
            _ => Ok(None),
        }
    }

    /// Returns `true` if the package is a dynamic source tree.
    fn is_dynamic(&self) -> bool {
        self.id.version.is_none()
    }

    /// Returns `true` if the package contains the validation-only package metadata.
    fn has_metadata(&self) -> bool {
        self.metadata != PackageMetadata::default()
    }

    /// Returns the extras the package provides, if any.
    pub fn provides_extras(&self) -> &[ExtraName] {
        &self.metadata.provides_extra
    }

    /// Return whether a declared extra has any resolved dependency edges.
    fn has_extra_payload(&self, extra: &ExtraName) -> bool {
        self.optional_dependencies
            .get(extra)
            .is_some_and(|dependencies| !dependencies.is_empty())
    }

    /// Return whether checking a resolved dependency for one extra could select
    /// a different index than requesting all extras together.
    fn has_competing_extra_indexes(&self) -> bool {
        #[derive(Clone, Copy)]
        struct IndexPin<'a> {
            name: &'a PackageName,
            index: &'a IndexUrl,
            active_with_all_extras: bool,
        }

        let pins = self
            .metadata
            .requires_dist
            .iter()
            .filter_map(|requirement| {
                let RequirementSource::Registry {
                    index: Some(index),
                    conflict: None,
                    ..
                } = &requirement.source
                else {
                    return None;
                };
                if requirement.evaluate_markers(None, &[]) {
                    return None;
                }
                let active_with_all_extras =
                    requirement.evaluate_markers(None, &self.metadata.provides_extra);
                if !active_with_all_extras
                    && !self
                        .optional_dependencies
                        .iter()
                        .any(|(extra, dependencies)| {
                            let marker = requirement.marker.for_dependency_extra(Some(extra));
                            dependencies.iter().any(|dependency| {
                                dependency.package_name() == &requirement.name
                                    && !marker.is_disjoint(dependency.complexified_marker.pep508())
                            })
                        })
                {
                    return None;
                }
                Some(IndexPin {
                    name: &requirement.name,
                    index: &index.url,
                    active_with_all_extras,
                })
            });

        pins.array_combinations().any(|[left, right]| {
            left.name == right.name
                && left.index != right.index
                && left.active_with_all_extras != right.active_with_all_extras
        })
    }

    /// Returns the dependency groups the package provides, if any.
    pub fn dependency_groups(&self) -> &BTreeMap<GroupName, Box<[Requirement]>> {
        &self.metadata.dependency_groups
    }

    /// Returns the dependencies of the package.
    pub fn dependencies(&self) -> &[Dependency] {
        &self.dependencies
    }

    /// Does an unpinned group dependency use a later searchable registry?
    fn needs_group_index_metadata(
        &self,
        groups: &BTreeMap<GroupName, Box<[Requirement]>>,
        later_indexes: &FxHashSet<Source>,
    ) -> bool {
        // A backend can expand recursive extras before uv applies sources,
        // so comparing saved declarations can force a build for a dynamic version.
        if self.is_dynamic() || !self.id.source.is_implicit_root() || later_indexes.is_empty() {
            return false;
        }

        for (group, requirements) in groups {
            let context = DependencyContext::Group(group);
            for dependency in context.dependencies(self) {
                if !later_indexes.contains(&dependency.package_id.source) {
                    continue;
                }

                for requirement in requirements {
                    if &requirement.name != dependency.package_name() {
                        continue;
                    }
                    let RequirementSource::Registry { index: None, .. } = requirement.source else {
                        continue;
                    };

                    let marker = context.requirement_marker(requirement.marker);
                    if !marker.is_disjoint(dependency.complexified_marker.pep508()) {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Returns all production, optional, and development dependencies of the [`Package`].
    fn all_dependencies(&self) -> impl Iterator<Item = &Dependency> {
        self.dependencies
            .iter()
            .chain(self.optional_dependencies.values().flatten())
            .chain(self.dependency_groups.values().flatten())
    }

    /// Returns the optional dependencies of the package.
    pub fn optional_dependencies(&self) -> &BTreeMap<ExtraName, Vec<Dependency>> {
        &self.optional_dependencies
    }

    /// Returns the resolved PEP 735 dependency groups of the package.
    pub fn resolved_dependency_groups(&self) -> &BTreeMap<GroupName, Vec<Dependency>> {
        &self.dependency_groups
    }

    /// Returns an [`InstallTarget`] view for filtering decisions.
    fn as_install_target(&self) -> InstallTarget<'_> {
        InstallTarget {
            name: self.name(),
            is_local: self.id.source.is_local(),
        }
    }
}

/// Attempts to construct a `VerbatimUrl` from the given normalized `Path`.
fn verbatim_url(path: &Path, id: &PackageId) -> Result<VerbatimUrl, LockError> {
    let url =
        VerbatimUrl::from_normalized_path(path).map_err(|err| LockErrorKind::VerbatimUrl {
            id: id.clone(),
            err,
        })?;
    Ok(url)
}

/// Attempts to construct an absolute path from the given `Path`.
fn absolute_path(workspace_root: &Path, path: &Path) -> Result<PathBuf, LockError> {
    let path = uv_fs::normalize_absolute_path(&workspace_root.join(path))
        .map_err(LockErrorKind::AbsolutePath)?;
    Ok(path)
}

#[derive(Clone, Debug, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
struct PackageWire {
    #[serde(flatten)]
    id: PackageId,
    #[serde(default)]
    metadata: PackageMetadata,
    #[serde(default)]
    sdist: Option<SourceDist>,
    #[serde(default)]
    wheels: Vec<Wheel>,
    #[serde(default, rename = "resolution-markers")]
    fork_markers: Vec<SimplifiedMarkerTree>,
    #[serde(default)]
    dependencies: Vec<DependencyWire>,
    #[serde(default)]
    optional_dependencies: BTreeMap<ExtraName, Vec<DependencyWire>>,
    #[serde(default)]
    default_groups: Option<DefaultGroups>,
    #[serde(default, rename = "dev-dependencies", alias = "dependency-groups")]
    dependency_groups: BTreeMap<GroupName, Vec<DependencyWire>>,
    #[serde(default)]
    group_requires_python: BTreeMap<GroupName, GroupMetadata>,
}

#[derive(Clone, Default, Debug, Eq, PartialEq, serde::Deserialize)]
#[serde(from = "PackageMetadataWire")]
struct PackageMetadata {
    requires_dist: Box<[Requirement]>,
    provides_extra: Box<[ExtraName]>,
    dependency_groups: BTreeMap<GroupName, Box<[Requirement]>>,
}

#[derive(serde::Deserialize)]
#[serde(
    rename = "PackageMetadata",
    rename_all = "kebab-case",
    expecting = "struct PackageMetadata"
)]
struct PackageMetadataWire {
    #[serde(default)]
    requires_dist: BTreeSet<Requirement>,
    #[serde(default, rename = "provides-extras")]
    provides_extra: Box<[ExtraName]>,
    #[serde(default, rename = "requires-dev", alias = "dependency-groups")]
    dependency_groups: BTreeMap<GroupName, BTreeSet<Requirement>>,
}

impl From<PackageMetadataWire> for PackageMetadata {
    fn from(wire: PackageMetadataWire) -> Self {
        // The lock only reads these sets. Keep their canonical order without retaining spare
        // B-tree slots for each package and dependency group.
        Self {
            requires_dist: wire.requires_dist.into_iter().collect(),
            provides_extra: wire.provides_extra,
            dependency_groups: wire
                .dependency_groups
                .into_iter()
                .map(|(group, requirements)| (group, requirements.into_iter().collect()))
                .collect(),
        }
    }
}

impl PackageMetadata {
    fn from_distribution(
        metadata: &DistributionMetadata,
        root: &Path,
        package_role: PackageRole,
    ) -> Result<Self, LockError> {
        let normalize = uv_preview::is_enabled(PreviewFeature::LockfileNormalization);
        // We normally write dependency paths relative to the lockfile. For the current project and
        // workspace members, preserve the user's choice of relative or absolute paths instead.
        // Metadata from `tool.uv.dependency-metadata` already preserves that choice.
        // Apply the path policy to the cloned requirements so shared metadata remains unchanged.
        let relative_requirement = |requirement: &Requirement| {
            let mut requirement = requirement.clone();
            match package_role {
                PackageRole::Project | PackageRole::WorkspaceMember => {
                    requirement.set_force_relative(false);
                }
                PackageRole::Dependency => {}
            }
            requirement.relative_to(root)
        };
        let requires_dist = metadata
            .requires_dist
            .iter()
            .map(&relative_requirement)
            .collect::<Result<Vec<_>, _>>()
            .map(|requirements| {
                normalize_collection::<_, NormalizedRequirements>(requirements, normalize)
            })
            .map_err(LockErrorKind::RequirementRelativePath)?;
        let dependency_groups = metadata
            .dependency_groups
            .iter()
            .map(|(group, requirements)| {
                let requirements = requirements
                    .iter()
                    .map(&relative_requirement)
                    .collect::<Result<Vec<_>, _>>()
                    .map(|requirements| {
                        normalize_collection::<_, NormalizedRequirements>(requirements, normalize)
                    })
                    .map_err(LockErrorKind::RequirementRelativePath)?;
                Ok::<_, LockError>((group.clone(), requirements))
            })
            .collect::<Result<_, _>>()?;

        Ok(Self::from(PackageMetadataWire {
            requires_dist,
            provides_extra: metadata.provides_extra.clone(),
            dependency_groups,
        }))
    }
}

impl PackageWire {
    fn unwire(
        self,
        requires_python: &RequiresPython,
        environment: SimplifiedMarkerTree,
        default: UniversalMarker,
        package_ids: &FxHashMap<PackageName, Option<PackageId>>,
    ) -> Result<Package, LockError> {
        // Consistency check
        if !uv_flags::contains(uv_flags::EnvironmentFlags::SKIP_WHEEL_FILENAME_CHECK) {
            if let Some(version) = &self.id.version {
                for wheel in &self.wheels {
                    if *version != wheel.filename.version
                        && *version != wheel.filename.version.clone().without_local()
                    {
                        return Err(LockError::from(LockErrorKind::InconsistentVersions {
                            name: self.id.name,
                            version: version.clone(),
                            wheel: wheel.clone(),
                        }));
                    }
                }
                // We can't check the source dist version since it does not need to contain the version
                // in the filename.
            }
        }

        // A registry-source package must carry a version; downstream conversions
        // (e.g. `to_source_dist`, `satisfies`) rely on it.
        if matches!(self.id.source, Source::Registry(_)) && self.id.version.is_none() {
            return Err(LockErrorKind::MissingPackageVersion {
                name: self.id.name.clone(),
            }
            .into());
        }

        // A Git `path` points to a wheel or source archive within the repository.
        if let Source::Git(_, git) = &self.id.source
            && let Some(path) = &git.path
        {
            DistExtension::from_path(path).map_err(|err| LockErrorKind::InvalidGitPath {
                id: self.id.clone(),
                path: path.clone(),
                err,
            })?;
        }

        let unwire_deps = |deps: Vec<DependencyWire>| -> Result<Vec<Dependency>, LockError> {
            deps.into_iter()
                .map(|dep| dep.unwire(requires_python, environment, default, package_ids))
                .collect()
        };

        Ok(Package {
            id: self.id,
            metadata: self.metadata,
            default_groups: self.default_groups,
            group_requires_python: self.group_requires_python,
            sdist: self.sdist,
            wheels: self.wheels,
            fork_markers: self
                .fork_markers
                .into_iter()
                .map(|simplified_marker| simplified_marker.into_marker(requires_python))
                .map(UniversalMarker::from_combined)
                .collect(),
            dependencies: unwire_deps(self.dependencies)?,
            optional_dependencies: self
                .optional_dependencies
                .into_iter()
                .map(|(extra, deps)| Ok((extra, unwire_deps(deps)?)))
                .collect::<Result<_, LockError>>()?,
            dependency_groups: self
                .dependency_groups
                .into_iter()
                .map(|(group, deps)| Ok((group, unwire_deps(deps)?)))
                .collect::<Result<_, LockError>>()?,
        })
    }
}

/// Inside the lockfile, we match a dependency entry to a package entry through a key made up
/// of the name, the version and the source url.
#[derive(Clone, Debug, Eq, Hash, PartialEq, PartialOrd, Ord, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) struct PackageId {
    name: PackageName,
    version: Option<Version>,
    source: Source,
}

impl PackageId {
    fn from_annotated_dist(annotated_dist: &AnnotatedDist, root: &Path) -> Result<Self, LockError> {
        // Identify the source of the package.
        let source = Source::from_resolved_dist(&annotated_dist.dist, root)?;
        // Omit versions for dynamic source trees.
        let version = if source.is_source_tree()
            && annotated_dist
                .metadata()
                .is_some_and(|metadata| metadata.dynamic)
        {
            None
        } else {
            Some(annotated_dist.version.clone())
        };
        let name = annotated_dist.name.clone();
        Ok(Self {
            name,
            version,
            source,
        })
    }
}

impl Display for PackageId {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        if let Some(version) = &self.version {
            write!(f, "{}=={} @ {}", self.name, version, self.source)
        } else {
            write!(f, "{} @ {}", self.name, self.source)
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, PartialOrd, Ord, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
struct PackageIdForDependency {
    name: PackageName,
    version: Option<Version>,
    source: Option<Source>,
}

impl PackageIdForDependency {
    fn unwire(
        self,
        package_ids: &FxHashMap<PackageName, Option<PackageId>>,
    ) -> Result<PackageId, LockError> {
        let (version, source) = match (package_ids.get(&self.name), self.source) {
            (Some(Some(package_id)), source) => (
                self.version.or_else(|| package_id.version.clone()),
                source.unwrap_or_else(|| package_id.source.clone()),
            ),
            // An explicit ID needs no inference. Source trees can have dynamic versions.
            (None | Some(None), Some(source))
                if self.version.is_some() || source.is_source_tree() =>
            {
                (self.version, source)
            }
            (None, _) => {
                return Err(LockErrorKind::MissingDependencyPackage { name: self.name }.into());
            }
            (Some(None), None) => {
                return Err(LockErrorKind::MissingDependencySource { name: self.name }.into());
            }
            (Some(None), Some(_)) => {
                return Err(LockErrorKind::MissingDependencyVersion { name: self.name }.into());
            }
        };
        Ok(PackageId {
            name: self.name,
            version,
            source,
        })
    }
}

impl From<PackageId> for PackageIdForDependency {
    fn from(id: PackageId) -> Self {
        Self {
            name: id.name,
            version: id.version,
            source: Some(id.source),
        }
    }
}

/// A unique identifier to differentiate between different sources for the same version of a
/// package.
///
/// NOTE: Care should be taken when adding variants to this enum. Namely, new
/// variants should be added without changing the relative ordering of other
/// variants. Otherwise, this could cause the lockfile to have a different
/// canonical ordering of sources.
#[derive(Clone, Debug, Eq, Hash, PartialEq, PartialOrd, Ord, serde::Deserialize)]
#[serde(try_from = "SourceWire")]
enum Source {
    /// A registry or `--find-links` index.
    Registry(RegistrySource),
    /// A Git repository.
    Git(UrlString, GitSource),
    /// A direct HTTP(S) URL.
    Direct(UrlString, DirectSource),
    /// A path to a local source or built archive.
    Path(Box<Path>),
    /// A path to a local directory.
    Directory(Box<Path>),
    /// A path to a local directory that should be installed as editable.
    Editable(Box<Path>),
    /// A path to a local directory that should not be built or installed.
    Virtual(Box<Path>),
}

impl Source {
    fn from_resolved_dist(resolved_dist: &ResolvedDist, root: &Path) -> Result<Self, LockError> {
        match *resolved_dist {
            // We pass empty installed packages for locking.
            ResolvedDist::Installed { .. } => unreachable!(),
            ResolvedDist::Installable { ref dist, .. } => Self::from_dist(dist, root),
        }
    }

    fn from_dist(dist: &Dist, root: &Path) -> Result<Self, LockError> {
        match *dist {
            Dist::Built(ref built_dist) => Self::from_built_dist(built_dist, root),
            Dist::Source(ref source_dist) => Self::from_source_dist(source_dist, root),
        }
    }

    fn from_built_dist(built_dist: &BuiltDist, root: &Path) -> Result<Self, LockError> {
        match *built_dist {
            BuiltDist::Registry(ref reg_dist) => Self::from_registry_built_dist(reg_dist, root),
            BuiltDist::DirectUrl(ref direct_dist) => Ok(Self::from_direct_built_dist(direct_dist)),
            BuiltDist::Path(ref path_dist) => Self::from_path_built_dist(path_dist, root),
            BuiltDist::GitPath(ref git_dist) => Ok(Self::from_git_path_built_dist(git_dist)),
        }
    }

    fn from_source_dist(
        source_dist: &uv_distribution_types::SourceDist,
        root: &Path,
    ) -> Result<Self, LockError> {
        match *source_dist {
            uv_distribution_types::SourceDist::Registry(ref reg_dist) => {
                Self::from_registry_source_dist(reg_dist, root)
            }
            uv_distribution_types::SourceDist::DirectUrl(ref direct_dist) => {
                Ok(Self::from_direct_source_dist(direct_dist))
            }
            uv_distribution_types::SourceDist::GitDirectory(ref git_dist) => {
                Ok(Self::from_git_directory_source_dist(git_dist))
            }
            uv_distribution_types::SourceDist::GitPath(ref git_dist) => {
                Ok(Self::from_git_path_source_dist(git_dist))
            }
            uv_distribution_types::SourceDist::Path(ref path_dist) => {
                Self::from_path_source_dist(path_dist, root)
            }
            uv_distribution_types::SourceDist::Directory(ref directory) => {
                Self::from_directory_source_dist(directory, root)
            }
        }
    }

    fn from_registry_built_dist(
        reg_dist: &RegistryBuiltDist,
        root: &Path,
    ) -> Result<Self, LockError> {
        Self::from_index_url(&reg_dist.best_wheel().index, root)
    }

    fn from_registry_source_dist(
        reg_dist: &RegistrySourceDist,
        root: &Path,
    ) -> Result<Self, LockError> {
        Self::from_index_url(&reg_dist.index, root)
    }

    fn from_direct_built_dist(direct_dist: &DirectUrlBuiltDist) -> Self {
        Self::Direct(
            normalize_url(direct_dist.url.to_url()),
            DirectSource { subdirectory: None },
        )
    }

    fn from_direct_source_dist(direct_dist: &DirectUrlSourceDist) -> Self {
        Self::Direct(
            normalize_url(direct_dist.url.to_url()),
            DirectSource {
                subdirectory: direct_dist.subdirectory.clone(),
            },
        )
    }

    fn from_path_built_dist(path_dist: &PathBuiltDist, root: &Path) -> Result<Self, LockError> {
        let path = try_relative_to_if(
            &path_dist.install_path,
            root,
            path_dist.url.prefers_relative(),
        )
        .map_err(LockErrorKind::DistributionRelativePath)?;
        Ok(Self::Path(path.into_boxed_path()))
    }

    fn from_path_source_dist(path_dist: &PathSourceDist, root: &Path) -> Result<Self, LockError> {
        let path = try_relative_to_if(
            &path_dist.install_path,
            root,
            path_dist.url.prefers_relative(),
        )
        .map_err(LockErrorKind::DistributionRelativePath)?;
        Ok(Self::Path(path.into_boxed_path()))
    }

    fn from_directory_source_dist(
        directory_dist: &DirectorySourceDist,
        root: &Path,
    ) -> Result<Self, LockError> {
        let path = try_relative_to_if(
            &directory_dist.install_path,
            root,
            directory_dist.url.prefers_relative(),
        )
        .map_err(LockErrorKind::DistributionRelativePath)?;
        if directory_dist.editable.unwrap_or(false) {
            Ok(Self::Editable(path.into_boxed_path()))
        } else if directory_dist.r#virtual.unwrap_or(false) {
            Ok(Self::Virtual(path.into_boxed_path()))
        } else {
            Ok(Self::Directory(path.into_boxed_path()))
        }
    }

    /// Return named searchable registries after the first, ignoring its aliases.
    /// With the default index strategy, removing a pin to the first registry
    /// still selects it when it supplies the package.
    fn later_indexes(indexes: &IndexLocations, root: &Path) -> FxHashSet<Self> {
        // A file index for another platform may not have a usable local path.
        // It still occupies its position in the search order.
        let mut sources = indexes.indexes();
        let first = sources
            .next()
            .and_then(|index| Self::from_index_url(index.url(), root).ok());
        // Adding an index before unnamed default PyPI shouldn't invalidate
        // every dependency that came from PyPI.
        sources
            .filter(|index| index.name.is_some())
            .filter_map(|index| Self::from_index_url(index.url(), root).ok())
            .filter(|source| Some(source) != first.as_ref())
            .collect()
    }

    fn from_index_url(index_url: &IndexUrl, root: &Path) -> Result<Self, LockError> {
        match index_url {
            IndexUrl::Pypi(_) | IndexUrl::Url(_) => {
                // Remove any sensitive credentials from the index URL.
                let redacted = index_url.without_credentials();
                let source = RegistrySource::Url(UrlString::from(redacted.as_ref()));
                Ok(Self::Registry(source))
            }
            IndexUrl::Path(url) => {
                let path = url.to_file_path().map_err(|()| LockErrorKind::UrlToPath {
                    url: url.to_url().into_url(),
                })?;
                let path = try_relative_to_if(&path, root, url.prefers_relative())
                    .map_err(LockErrorKind::IndexRelativePath)?;
                let source = RegistrySource::Path(path.into_boxed_path());
                Ok(Self::Registry(source))
            }
        }
    }

    fn from_git_path_built_dist(git_dist: &GitPathBuiltDist) -> Self {
        let path = git_dist.install_path.clone();
        Self::Git(
            UrlString::from(locked_git_url(&git_dist.git, None, Some(&path))),
            GitSource {
                kind: GitSourceKind::from(git_dist.git.reference().clone()),
                precise: git_dist.git.precise().unwrap_or_else(|| {
                    panic!("Git distribution is missing a precise hash: {git_dist}")
                }),
                subdirectory: None,
                path: Some(path),
                lfs: git_dist.git.lfs(),
            },
        )
    }

    fn from_git_path_source_dist(git_dist: &GitPathSourceDist) -> Self {
        let path = git_dist.install_path.clone();
        Self::Git(
            UrlString::from(locked_git_url(&git_dist.git, None, Some(&path))),
            GitSource {
                kind: GitSourceKind::from(git_dist.git.reference().clone()),
                precise: git_dist.git.precise().unwrap_or_else(|| {
                    panic!("Git distribution is missing a precise hash: {git_dist}")
                }),
                subdirectory: None,
                path: Some(path),
                lfs: git_dist.git.lfs(),
            },
        )
    }

    fn from_git_directory_source_dist(git_dist: &GitDirectorySourceDist) -> Self {
        Self::Git(
            UrlString::from(locked_git_url(
                &git_dist.git,
                git_dist.subdirectory.as_deref(),
                None,
            )),
            GitSource {
                kind: GitSourceKind::from(git_dist.git.reference().clone()),
                precise: git_dist.git.precise().unwrap_or_else(|| {
                    panic!("Git distribution is missing a precise hash: {git_dist}")
                }),
                subdirectory: git_dist.subdirectory.clone(),
                path: None,
                lfs: git_dist.git.lfs(),
            },
        )
    }

    /// Returns `true` if the source is a registry entry pointing at PyPI (`https://pypi.org/simple`).
    fn is_pypi_registry(&self) -> bool {
        matches!(
            self,
            Self::Registry(RegistrySource::Url(url)) if url.as_ref() == PYPI_URL.as_str()
        )
    }

    /// Return whether this locked source exactly matches a refreshed declaration.
    fn satisfies_requirement_source(
        &self,
        requirement: &RequirementSource,
        root: &Path,
    ) -> Result<bool, LockError> {
        let result = match (self, requirement) {
            (Self::Registry(_), RequirementSource::Registry { index: None, .. }) => true,
            (
                Self::Registry(RegistrySource::Path(actual)),
                RequirementSource::Registry {
                    index:
                        Some(IndexMetadata {
                            url: IndexUrl::Path(expected),
                            ..
                        }),
                    ..
                },
            ) => {
                let expected = expected
                    .to_file_path()
                    .map_err(|()| LockErrorKind::UrlToPath {
                        url: expected.to_url().into_url(),
                    })?;
                normalize_path(root.join(actual)).as_ref() == normalize_path(expected).as_ref()
            }
            (
                Self::Registry(_),
                RequirementSource::Registry {
                    index: Some(index), ..
                },
            ) => Self::from_index_url(&index.url, root)? == *self,
            (
                Self::Direct(url, source),
                RequirementSource::Url {
                    location,
                    subdirectory,
                    ..
                },
            ) => {
                let mut actual = url.to_url().map_err(LockErrorKind::InvalidUrl)?;
                actual.remove_credentials();
                let mut expected = location.clone();
                expected.remove_credentials();
                normalize_url(actual) == normalize_url(expected.into_url())
                    && source.subdirectory == *subdirectory
            }
            (Self::Path(path), RequirementSource::Path { install_path, .. }) => {
                normalize_path(root.join(path)).as_ref() == install_path.as_ref()
            }
            (
                Self::Directory(path) | Self::Editable(path) | Self::Virtual(path),
                RequirementSource::Directory {
                    install_path,
                    editable,
                    r#virtual,
                    ..
                },
            ) => {
                let actual = normalize_path(root.join(path));
                actual.as_ref() == install_path.as_ref()
                    && matches!(self, Self::Editable(_)) == editable.unwrap_or(false)
                    && (matches!(self, Self::Virtual(_)) == r#virtual.unwrap_or(false)
                        || matches!(self, Self::Virtual(_))
                            && install_path.as_ref() == normalize_path(root).as_ref())
            }
            (
                Self::Git(url, source),
                RequirementSource::GitDirectory {
                    git, subdirectory, ..
                },
            ) => {
                let mut expected = locked_git_url(git, subdirectory.as_deref(), None);
                expected.set_fragment(None);
                let mut actual = url.to_url().map_err(LockErrorKind::InvalidUrl)?;
                actual.set_fragment(None);
                expected == actual
                    && source.path.is_none()
                    && git
                        .precise()
                        .as_ref()
                        .is_none_or(|precise| precise == &source.precise)
            }
            (
                Self::Git(url, source),
                RequirementSource::GitPath {
                    git, install_path, ..
                },
            ) => {
                let mut expected = locked_git_url(git, None, Some(install_path));
                expected.set_fragment(None);
                let mut actual = url.to_url().map_err(LockErrorKind::InvalidUrl)?;
                actual.set_fragment(None);
                expected == actual
                    && source.path.is_some()
                    && git
                        .precise()
                        .as_ref()
                        .is_none_or(|precise| precise == &source.precise)
            }
            _ => false,
        };
        Ok(result)
    }

    /// Returns `true` if the source should be considered immutable.
    ///
    /// We assume that registry sources are immutable. In other words, we expect that once a
    /// package-version is published to a registry, its metadata will not change.
    ///
    /// We also assume that Git sources are immutable, since a Git source encodes a specific commit.
    fn is_immutable(&self) -> bool {
        matches!(self, Self::Registry(..) | Self::Git(_, _))
    }

    /// Returns `true` if the source is that of a wheel.
    fn is_wheel(&self) -> bool {
        match self {
            Self::Path(path) => {
                matches!(
                    DistExtension::from_path(path).ok(),
                    Some(DistExtension::Wheel)
                )
            }
            Self::Direct(url, _) => {
                matches!(
                    DistExtension::from_path(url.as_ref()).ok(),
                    Some(DistExtension::Wheel)
                )
            }
            Self::Directory(..) => false,
            Self::Editable(..) => false,
            Self::Virtual(..) => false,
            Self::Git(..) => false,
            Self::Registry(..) => false,
        }
    }

    /// Returns `true` if the source is that of a source tree.
    fn is_source_tree(&self) -> bool {
        match self {
            Self::Directory(..) | Self::Editable(..) | Self::Virtual(..) => true,
            Self::Path(..) | Self::Git(..) | Self::Registry(..) | Self::Direct(..) => false,
        }
    }

    /// Returns the path to the source tree, if the source is a source tree.
    fn as_source_tree(&self) -> Option<&Path> {
        match self {
            Self::Directory(path) | Self::Editable(path) | Self::Virtual(path) => Some(path),
            Self::Path(..) | Self::Git(..) | Self::Registry(..) | Self::Direct(..) => None,
        }
    }

    /// Check if a package is local by examining its source.
    fn is_local(&self) -> bool {
        matches!(
            self,
            Self::Path(_) | Self::Directory(_) | Self::Editable(_) | Self::Virtual(_)
        )
    }
}

impl Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Self::Registry(RegistrySource::Url(url)) | Self::Git(url, _) | Self::Direct(url, _) => {
                write!(f, "{}+{}", self.name(), url)
            }
            Self::Registry(RegistrySource::Path(path))
            | Self::Path(path)
            | Self::Directory(path)
            | Self::Editable(path)
            | Self::Virtual(path) => {
                write!(f, "{}+{}", self.name(), PortablePath::from(path))
            }
        }
    }
}

impl Source {
    /// Return whether this source identifies an implicit single-project root.
    ///
    /// Directory sources require explicit workspace membership.
    fn is_implicit_root(&self) -> bool {
        match self {
            Self::Editable(path) | Self::Virtual(path) => path.as_ref() == Path::new(""),
            Self::Registry(_)
            | Self::Git(..)
            | Self::Direct(..)
            | Self::Path(_)
            | Self::Directory(_) => false,
        }
    }

    fn name(&self) -> &str {
        match self {
            Self::Registry(..) => "registry",
            Self::Git(..) => "git",
            Self::Direct(..) => "direct",
            Self::Path(..) => "path",
            Self::Directory(..) => "directory",
            Self::Editable(..) => "editable",
            Self::Virtual(..) => "virtual",
        }
    }

    /// Returns `Some(true)` to indicate that the source kind _must_ include a
    /// hash.
    ///
    /// Returns `Some(false)` to indicate that the source kind _must not_
    /// include a hash.
    ///
    /// Returns `None` to indicate that the source kind _may_ include a hash.
    fn requires_hash(&self) -> Option<bool> {
        match self {
            Self::Registry(..) => None,
            Self::Direct(..) | Self::Path(..) => Some(true),
            Self::Git(.., GitSource { path, .. }) => Some(path.is_some()),
            Self::Directory(..) | Self::Editable(..) | Self::Virtual(..) => Some(false),
        }
    }
}

#[derive(Clone, Debug, serde::Deserialize)]
#[serde(untagged, rename_all = "kebab-case")]
enum SourceWire {
    Registry {
        registry: RegistrySourceWire,
    },
    Git {
        git: String,
    },
    Direct {
        url: UrlString,
        subdirectory: Option<PortablePathBuf>,
    },
    Path {
        path: PortablePathBuf,
    },
    Directory {
        directory: PortablePathBuf,
    },
    Editable {
        editable: PortablePathBuf,
    },
    Virtual {
        r#virtual: PortablePathBuf,
    },
}

impl TryFrom<SourceWire> for Source {
    type Error = LockError;

    fn try_from(wire: SourceWire) -> Result<Self, LockError> {
        use self::SourceWire::{Direct, Directory, Editable, Git, Path, Registry, Virtual};

        match wire {
            Registry { registry } => Ok(Self::Registry(registry.into())),
            Git { git } => {
                let url = SafeUrl::parse(&git)
                    .map_err(|err| SourceParseError::InvalidUrl {
                        given: git.clone(),
                        err,
                    })
                    .map_err(LockErrorKind::InvalidGitSourceUrl)?;

                let git_source = GitSource::from_url(&url).map_err(|err| match err {
                    GitSourceError::InvalidSha => {
                        LockErrorKind::InvalidGitSourceUrl(SourceParseError::InvalidSha {
                            given: git,
                        })
                    }
                    GitSourceError::MissingSha => {
                        LockErrorKind::InvalidGitSourceUrl(SourceParseError::MissingSha {
                            given: git,
                        })
                    }
                    GitSourceError::RevisionMismatch { revision, precise } => {
                        let mut repository_url = url.clone();
                        repository_url.set_query(None);
                        repository_url.set_fragment(None);
                        LockErrorKind::GitUrlParse(GitUrlParseError::MismatchedRevision {
                            revision,
                            precise,
                            url: Box::new(repository_url),
                        })
                    }
                })?;

                // Downstream consumers assume that locked Git sources use supported URL schemes.
                let mut repository_url = url.clone();
                repository_url.set_query(None);
                repository_url.set_fragment(None);
                GitUrl::from_commit(
                    repository_url,
                    git_source.kind.clone().into(),
                    git_source.precise,
                    git_source.lfs,
                )?;

                Ok(Self::Git(UrlString::from(url), git_source))
            }
            Direct { url, subdirectory } => Ok(Self::Direct(
                url,
                DirectSource {
                    subdirectory: subdirectory.map(Box::<std::path::Path>::from),
                },
            )),
            Path { path } => Ok(Self::Path(path.into())),
            Directory { directory } => Ok(Self::Directory(directory.into())),
            Editable { editable } => Ok(Self::Editable(editable.into())),
            Virtual { r#virtual } => Ok(Self::Virtual(r#virtual.into())),
        }
    }
}

/// The source for a registry, which could be a URL or a relative path.
#[derive(Clone, Debug, Eq, Hash, PartialEq, PartialOrd, Ord)]
enum RegistrySource {
    /// Ex) `https://pypi.org/simple`
    Url(UrlString),
    /// Ex) `../path/to/local/index`
    Path(Box<Path>),
}

impl Display for RegistrySource {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Self::Url(url) => write!(f, "{url}"),
            Self::Path(path) => write!(f, "{}", path.display()),
        }
    }
}

#[derive(Clone, Debug)]
enum RegistrySourceWire {
    /// Ex) `https://pypi.org/simple`
    Url(UrlString),
    /// Ex) `../path/to/local/index`
    Path(PortablePathBuf),
}

impl<'de> serde::de::Deserialize<'de> for RegistrySourceWire {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::de::Deserializer<'de>,
    {
        struct Visitor;

        impl serde::de::Visitor<'_> for Visitor {
            type Value = RegistrySourceWire;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a valid URL or a file path")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                if split_scheme(value).is_some_and(|(scheme, _)| Scheme::parse(scheme).is_some()) {
                    Ok(
                        serde::Deserialize::deserialize(serde::de::value::StrDeserializer::new(
                            value,
                        ))
                        .map(RegistrySourceWire::Url)?,
                    )
                } else {
                    Ok(
                        serde::Deserialize::deserialize(serde::de::value::StrDeserializer::new(
                            value,
                        ))
                        .map(RegistrySourceWire::Path)?,
                    )
                }
            }
        }

        deserializer.deserialize_str(Visitor)
    }
}

impl From<RegistrySourceWire> for RegistrySource {
    fn from(wire: RegistrySourceWire) -> Self {
        match wire {
            RegistrySourceWire::Url(url) => Self::Url(url),
            RegistrySourceWire::Path(path) => Self::Path(path.into()),
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, PartialOrd, Ord, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
struct DirectSource {
    subdirectory: Option<Box<Path>>,
}

/// NOTE: Care should be taken when adding variants to this enum. Namely, new
/// variants should be added without changing the relative ordering of other
/// variants. Otherwise, this could cause the lockfile to have a different
/// canonical ordering of package entries.
#[derive(Clone, Debug, Eq, Hash, PartialEq, PartialOrd, Ord)]
struct GitSource {
    precise: GitOid,
    subdirectory: Option<Box<Path>>,
    path: Option<PathBuf>,
    kind: GitSourceKind,
    lfs: GitLfs,
}

/// An error that occurs when a source string could not be parsed.
#[derive(Clone, Debug, Eq, PartialEq)]
enum GitSourceError {
    InvalidSha,
    MissingSha,
    RevisionMismatch { revision: String, precise: GitOid },
}

impl GitSource {
    /// Extracts a Git source reference from the query pairs and the hash
    /// fragment in the given URL.
    fn from_url(url: &SafeUrl) -> Result<Self, GitSourceError> {
        let mut kind = GitSourceKind::DefaultBranch;
        let mut subdirectory = None;
        let mut lfs = GitLfs::Disabled;
        let mut path = None;
        for (key, val) in url.query_pairs() {
            match &*key {
                "tag" => kind = GitSourceKind::Tag(val.into_owned()),
                "branch" => kind = GitSourceKind::Branch(val.into_owned()),
                "rev" => kind = GitSourceKind::Rev(val.into_owned()),
                "subdirectory" => subdirectory = Some(PortablePathBuf::from(val.as_ref()).into()),
                "lfs" => lfs = GitLfs::from(val.eq_ignore_ascii_case("true")),
                "path" => {
                    path = Some(PathBuf::from(Box::<Path>::from(PortablePathBuf::from(
                        val.as_ref(),
                    ))));
                }
                _ => {}
            }
        }

        let precise = GitOid::from_str(url.fragment().ok_or(GitSourceError::MissingSha)?)
            .map_err(|_| GitSourceError::InvalidSha)?;

        // A full commit requested as `rev` is already precise and must not resolve to another
        // commit through the lockfile fragment.
        if let GitSourceKind::Rev(revision) = &kind
            && let Some(commit) = GitReference::from_rev(revision.clone()).as_commit()
            && commit != precise
        {
            return Err(GitSourceError::RevisionMismatch {
                revision: revision.clone(),
                precise,
            });
        }

        Ok(Self {
            precise,
            subdirectory,
            path,
            kind,
            lfs,
        })
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, PartialOrd, Ord, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
enum GitSourceKind {
    Tag(String),
    Branch(String),
    Rev(String),
    DefaultBranch,
}

/// Inspired by: <https://discuss.python.org/t/lock-files-again-but-this-time-w-sdists/46593>
#[derive(Clone, Debug, PartialEq, Eq)]
struct SourceDistMetadata {
    /// A hash of the source distribution.
    hash: Option<HashDigest>,
    /// The size of the source distribution in bytes.
    ///
    /// This is only present for source distributions that come from registries.
    size: Option<u64>,
    /// The upload time of the source distribution.
    upload_time: Option<Timestamp>,
}

/// A URL or file path where the source dist that was
/// locked against was found. The location does not need to exist in the
/// future, so this should be treated as only a hint to where to look
/// and/or recording where the source dist file originally came from.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SourceDist {
    Url {
        url: UrlString,
        metadata: SourceDistMetadata,
    },
    Path {
        path: Box<Path>,
        metadata: SourceDistMetadata,
    },
    Metadata {
        metadata: SourceDistMetadata,
    },
}

impl<'de> serde::Deserialize<'de> for SourceDist {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "kebab-case")]
        struct Fields {
            url: Option<UrlString>,
            path: Option<PortablePathBuf>,
            #[serde(default, deserialize_with = "deserialize_optional_hash_digest")]
            hash: Option<HashDigest>,
            size: Option<u64>,
            #[serde(alias = "upload_time")]
            upload_time: Option<Timestamp>,
        }

        let Fields {
            url,
            path,
            hash,
            size,
            upload_time,
        } = serde::Deserialize::deserialize(deserializer)?;

        let metadata = SourceDistMetadata {
            hash,
            size,
            upload_time,
        };

        Ok(match (url, path) {
            (Some(url), _) => Self::Url { url, metadata },
            (None, Some(path)) => Self::Path {
                path: path.into(),
                metadata,
            },
            (None, None) => Self::Metadata { metadata },
        })
    }
}

impl SourceDist {
    fn filename(&self) -> Option<Cow<'_, str>> {
        match self {
            Self::Metadata { .. } => None,
            Self::Url { url, .. } => url.filename().ok(),
            Self::Path { path, .. } => path.file_name().map(|filename| filename.to_string_lossy()),
        }
    }

    fn url(&self) -> Option<&UrlString> {
        match self {
            Self::Metadata { .. } => None,
            Self::Url { url, .. } => Some(url),
            Self::Path { .. } => None,
        }
    }

    fn hash(&self) -> Option<&HashDigest> {
        match self {
            Self::Metadata { metadata } => metadata.hash.as_ref(),
            Self::Url { metadata, .. } => metadata.hash.as_ref(),
            Self::Path { metadata, .. } => metadata.hash.as_ref(),
        }
    }

    fn size(&self) -> Option<u64> {
        match self {
            Self::Metadata { metadata } => metadata.size,
            Self::Url { metadata, .. } => metadata.size,
            Self::Path { metadata, .. } => metadata.size,
        }
    }

    fn upload_time(&self) -> Option<Timestamp> {
        match self {
            Self::Metadata { metadata } => metadata.upload_time,
            Self::Url { metadata, .. } => metadata.upload_time,
            Self::Path { metadata, .. } => metadata.upload_time,
        }
    }
}

impl SourceDist {
    fn from_annotated_dist(
        id: &PackageId,
        annotated_dist: &AnnotatedDist,
        index_locations: &IndexLocations,
    ) -> Result<Option<Self>, LockError> {
        match annotated_dist.dist {
            // We pass empty installed packages for locking.
            ResolvedDist::Installed { .. } => unreachable!(),
            ResolvedDist::Installable { ref dist, .. } => Self::from_dist(
                id,
                dist,
                annotated_dist.hashes.as_slice(),
                annotated_dist.index(),
                index_locations,
            ),
        }
    }

    fn from_dist(
        id: &PackageId,
        dist: &Dist,
        hashes: &[HashDigest],
        index: Option<&IndexUrl>,
        index_locations: &IndexLocations,
    ) -> Result<Option<Self>, LockError> {
        match *dist {
            Dist::Built(BuiltDist::Registry(ref built_dist)) => {
                let Some(sdist) = built_dist.sdist.as_ref() else {
                    return Ok(None);
                };
                Self::from_registry_dist(sdist, index, index_locations)
            }
            Dist::Built(_) => Ok(None),
            Dist::Source(ref source_dist) => {
                Self::from_source_dist(id, source_dist, hashes, index, index_locations)
            }
        }
    }

    fn from_source_dist(
        id: &PackageId,
        source_dist: &uv_distribution_types::SourceDist,
        hashes: &[HashDigest],
        index: Option<&IndexUrl>,
        index_locations: &IndexLocations,
    ) -> Result<Option<Self>, LockError> {
        match *source_dist {
            uv_distribution_types::SourceDist::Registry(ref reg_dist) => {
                Self::from_registry_dist(reg_dist, index, index_locations)
            }
            uv_distribution_types::SourceDist::DirectUrl(_) => {
                Self::from_direct_dist(id, hashes).map(Some)
            }
            uv_distribution_types::SourceDist::Path(_) => {
                Self::from_path_dist(id, hashes).map(Some)
            }
            uv_distribution_types::SourceDist::GitPath(_) => {
                Self::from_git_path_dist(id, hashes).map(Some)
            }
            uv_distribution_types::SourceDist::GitDirectory(_)
            | uv_distribution_types::SourceDist::Directory(_) => Ok(None),
        }
    }

    fn from_registry_dist(
        reg_dist: &RegistrySourceDist,
        index: Option<&IndexUrl>,
        index_locations: &IndexLocations,
    ) -> Result<Option<Self>, LockError> {
        // Reject distributions from registries that don't match the index URL, as can occur with
        // `--find-links`.
        if index.is_none_or(|index| *index != reg_dist.index) {
            return Ok(None);
        }

        let hash = select_registry_hash(
            &reg_dist.file.hashes,
            &reg_dist.index,
            index_locations,
            reg_dist.file.filename.as_ref(),
        )?;

        match &reg_dist.index {
            IndexUrl::Pypi(_) | IndexUrl::Url(_) => {
                let url = normalize_file_location(&reg_dist.file.location)
                    .map_err(LockErrorKind::InvalidUrl)
                    .map_err(LockError::from)?;
                let size = reg_dist.file.size;
                let upload_time = reg_dist
                    .file
                    .upload_time_utc_ms
                    .map(Timestamp::from_millisecond)
                    .transpose()
                    .map_err(LockErrorKind::InvalidTimestamp)?;
                Ok(Some(Self::Url {
                    url,
                    metadata: SourceDistMetadata {
                        hash,
                        size,
                        upload_time,
                    },
                }))
            }
            IndexUrl::Path(path) => {
                let index_path = path.to_file_path().map_err(|()| LockErrorKind::UrlToPath {
                    url: path.to_url().into_url(),
                })?;
                let url = reg_dist
                    .file
                    .location
                    .to_url()
                    .map_err(LockErrorKind::InvalidUrl)?;

                if url.scheme() == "file" {
                    let reg_dist_path = url
                        .to_file_path()
                        .map_err(|()| LockErrorKind::UrlToPath { url })?;
                    let path =
                        try_relative_to_if(&reg_dist_path, index_path, path.prefers_relative())
                            .map_err(LockErrorKind::DistributionRelativePath)?
                            .into_boxed_path();
                    let size = reg_dist.file.size;
                    let upload_time = reg_dist
                        .file
                        .upload_time_utc_ms
                        .map(Timestamp::from_millisecond)
                        .transpose()
                        .map_err(LockErrorKind::InvalidTimestamp)?;
                    Ok(Some(Self::Path {
                        path,
                        metadata: SourceDistMetadata {
                            hash,
                            size,
                            upload_time,
                        },
                    }))
                } else {
                    let url = normalize_file_location(&reg_dist.file.location)
                        .map_err(LockErrorKind::InvalidUrl)
                        .map_err(LockError::from)?;
                    let size = reg_dist.file.size;
                    let upload_time = reg_dist
                        .file
                        .upload_time_utc_ms
                        .map(Timestamp::from_millisecond)
                        .transpose()
                        .map_err(LockErrorKind::InvalidTimestamp)?;
                    Ok(Some(Self::Url {
                        url,
                        metadata: SourceDistMetadata {
                            hash,
                            size,
                            upload_time,
                        },
                    }))
                }
            }
        }
    }

    fn from_direct_dist(id: &PackageId, hashes: &[HashDigest]) -> Result<Self, LockError> {
        let Some(hash) = hashes.iter().max().cloned() else {
            let kind = LockHashError::source_requirement(
                id.clone(),
                "direct URL source distribution",
                true,
            );
            return Err(kind.into());
        };
        Ok(Self::Metadata {
            metadata: SourceDistMetadata {
                hash: Some(hash),
                size: None,
                upload_time: None,
            },
        })
    }

    fn from_path_dist(id: &PackageId, hashes: &[HashDigest]) -> Result<Self, LockError> {
        let Some(hash) = hashes.iter().max().cloned() else {
            let kind =
                LockHashError::source_requirement(id.clone(), "path source distribution", true);
            return Err(kind.into());
        };
        Ok(Self::Metadata {
            metadata: SourceDistMetadata {
                hash: Some(hash),
                size: None,
                upload_time: None,
            },
        })
    }

    fn from_git_path_dist(id: &PackageId, hashes: &[HashDigest]) -> Result<Self, LockError> {
        let Some(hash) = hashes.iter().max().cloned() else {
            let kind = LockHashError::source_requirement(
                id.clone(),
                "Git archive source distribution",
                true,
            );
            return Err(kind.into());
        };
        Ok(Self::Metadata {
            metadata: SourceDistMetadata {
                hash: Some(hash),
                size: None,
                upload_time: None,
            },
        })
    }
}

impl From<GitReference> for GitSourceKind {
    fn from(value: GitReference) -> Self {
        match value {
            GitReference::Commit(commit) => Self::Rev(commit.to_string()),
            GitReference::Branch(branch) => Self::Branch(branch),
            GitReference::Tag(tag) => Self::Tag(tag),
            GitReference::BranchOrTag(rev) => Self::Rev(rev),
            GitReference::BranchOrTagOrCommit(rev) => Self::Rev(rev),
            GitReference::NamedRef(rev) => Self::Rev(rev),
            GitReference::DefaultBranch => Self::DefaultBranch,
        }
    }
}

impl From<GitSourceKind> for GitReference {
    fn from(value: GitSourceKind) -> Self {
        match value {
            GitSourceKind::Branch(branch) => Self::Branch(branch),
            GitSourceKind::Tag(tag) => Self::Tag(tag),
            GitSourceKind::Rev(rev) => Self::from_rev(rev),
            GitSourceKind::DefaultBranch => Self::DefaultBranch,
        }
    }
}

/// Construct the lockfile-compatible [`SafeUrl`] for a [`GitUrl`].
fn locked_git_url(git: &GitUrl, subdirectory: Option<&Path>, path: Option<&Path>) -> SafeUrl {
    let mut url = git.url().clone();

    // Remove the credentials.
    url.remove_credentials();

    // Clear out any existing state.
    url.set_fragment(None);
    url.set_query(None);

    // Put the subdirectory in the query.
    if let Some(subdirectory) = subdirectory
        .map(PortablePath::from)
        .as_ref()
        .map(PortablePath::to_string)
    {
        url.query_pairs_mut()
            .append_pair("subdirectory", &subdirectory);
    }

    // Put the path in the query.
    if let Some(path) = path
        .map(PortablePath::from)
        .as_ref()
        .map(PortablePath::to_string)
    {
        url.query_pairs_mut().append_pair("path", &path);
    }

    // Put lfs=true in the package source git url only when explicitly enabled.
    if git.lfs().enabled() {
        url.query_pairs_mut().append_pair("lfs", "true");
    }

    // Put the requested reference in the query.
    match git.reference() {
        GitReference::Commit(commit) => {
            url.query_pairs_mut().append_pair("rev", commit.as_str());
        }
        GitReference::Branch(branch) => {
            url.query_pairs_mut().append_pair("branch", branch.as_str());
        }
        GitReference::Tag(tag) => {
            url.query_pairs_mut().append_pair("tag", tag.as_str());
        }
        GitReference::BranchOrTag(rev)
        | GitReference::BranchOrTagOrCommit(rev)
        | GitReference::NamedRef(rev) => {
            url.query_pairs_mut().append_pair("rev", rev.as_str());
        }
        GitReference::DefaultBranch => {}
    }

    // Put the precise commit in the fragment.
    url.set_fragment(git.precise().as_ref().map(GitOid::to_string).as_deref());

    url
}

/// Inspired by: <https://discuss.python.org/t/lock-files-again-but-this-time-w-sdists/46593>
#[derive(Clone, Debug, serde::Deserialize, PartialEq, Eq)]
#[serde(try_from = "WheelWire")]
struct Wheel {
    /// A URL or file path (via `file://`) where the wheel that was locked
    /// against was found. The location does not need to exist in the future,
    /// so this should be treated as only a hint to where to look and/or
    /// recording where the wheel file originally came from.
    url: WheelWireSource,
    /// A hash of the built distribution.
    ///
    /// This is only present for wheels that come from registries and direct
    /// URLs. Wheels from git or path dependencies do not have hashes
    /// associated with them.
    hash: Option<HashDigest>,
    /// The size of the built distribution in bytes.
    ///
    /// This is only present for wheels that come from registries.
    size: Option<u64>,
    /// The upload time of the built distribution.
    ///
    /// This is only present for wheels that come from registries.
    upload_time: Option<Timestamp>,
    /// The filename of the wheel.
    ///
    /// This isn't part of the wire format since it's redundant with the
    /// URL. But we do use it for various things, and thus compute it at
    /// deserialization time. Not being able to extract a wheel filename from a
    /// wheel URL is thus a deserialization error.
    filename: WheelFilename,
}

impl Wheel {
    /// Convert reachable wheels to lock entries, applying index hash requirements only to those wheels.
    fn from_annotated_dist(
        annotated_dist: &AnnotatedDist,
        index_locations: &IndexLocations,
        requires_python: &RequiresPython,
        marker: &UniversalMarker,
    ) -> Result<Vec<Self>, LockError> {
        let dist = match &annotated_dist.dist {
            // We pass empty installed packages for locking.
            ResolvedDist::Installed { .. } => unreachable!(),
            ResolvedDist::Installable { dist, .. } => dist.as_ref(),
        };
        let is_reachable = |filename: &WheelFilename| {
            !is_wheel_unreachable_for_marker(filename, requires_python, marker, None)
        };
        let hashes = annotated_dist.hashes.as_slice();
        let wheels = match dist {
            Dist::Built(BuiltDist::Registry(dist)) => &dist.wheels,
            Dist::Source(uv_distribution_types::SourceDist::Registry(dist)) => &dist.wheels,
            Dist::Source(_) => return Ok(vec![]),
            Dist::Built(dist) if !is_reachable(dist.wheel_filename()) => return Ok(vec![]),
            Dist::Built(BuiltDist::DirectUrl(dist)) => {
                return Ok(vec![Self::from_direct_dist(dist, hashes)]);
            }
            Dist::Built(BuiltDist::Path(dist)) => {
                return Ok(vec![Self::from_path_dist(dist, hashes)]);
            }
            Dist::Built(BuiltDist::GitPath(dist)) => {
                return Ok(vec![Self::from_git_path_dist(dist, hashes)]);
            }
        };
        let index = annotated_dist.index();
        wheels
            .iter()
            // Reject distributions from registries that don't match the index URL, as can occur with
            // `--find-links`.
            .filter(|wheel| Some(&wheel.index) == index)
            .filter(|wheel| is_reachable(&wheel.filename))
            .map(|wheel| Self::from_registry_wheel(wheel, index_locations))
            .collect()
    }

    fn from_registry_wheel(
        wheel: &RegistryBuiltWheel,
        index_locations: &IndexLocations,
    ) -> Result<Self, LockError> {
        let url = if let Some(path) = registry_file_path(&wheel.index, &wheel.file.location)? {
            WheelWireSource::Path { path }
        } else {
            let url =
                normalize_file_location(&wheel.file.location).map_err(LockErrorKind::InvalidUrl)?;
            WheelWireSource::Url { url }
        };
        let filename = wheel.filename.clone();
        let hash = select_registry_hash(
            &wheel.file.hashes,
            &wheel.index,
            index_locations,
            wheel.file.filename.as_ref(),
        )?;
        let size = wheel.file.size;
        let upload_time = wheel
            .file
            .upload_time_utc_ms
            .map(Timestamp::from_millisecond)
            .transpose()
            .map_err(LockErrorKind::InvalidTimestamp)?;
        Ok(Self {
            url,
            hash,
            size,
            upload_time,
            filename,
        })
    }

    fn from_direct_dist(direct_dist: &DirectUrlBuiltDist, hashes: &[HashDigest]) -> Self {
        Self {
            url: WheelWireSource::Url {
                url: normalize_url(direct_dist.url.to_url()),
            },
            hash: hashes.iter().max().cloned(),
            size: None,
            upload_time: None,
            filename: direct_dist.filename.clone(),
        }
    }

    fn from_path_dist(path_dist: &PathBuiltDist, hashes: &[HashDigest]) -> Self {
        Self {
            url: WheelWireSource::Filename {
                filename: path_dist.filename.clone(),
            },
            hash: hashes.iter().max().cloned(),
            size: None,
            upload_time: None,
            filename: path_dist.filename.clone(),
        }
    }

    fn from_git_path_dist(path_dist: &GitPathBuiltDist, hashes: &[HashDigest]) -> Self {
        Self {
            url: WheelWireSource::Filename {
                filename: path_dist.filename.clone(),
            },
            hash: hashes.iter().max().cloned(),
            size: None,
            upload_time: None,
            filename: path_dist.filename.clone(),
        }
    }

    fn to_registry_wheel(
        &self,
        source: &RegistrySource,
        root: &Path,
    ) -> Result<RegistryBuiltWheel, LockError> {
        let filename: WheelFilename = self.filename.clone();

        match source {
            RegistrySource::Url(url) => {
                let location = match &self.url {
                    WheelWireSource::Url { url: file_url } => {
                        CanonicalFileLocation::from_lockfile(file_url.clone())
                    }
                    WheelWireSource::Path { .. } | WheelWireSource::Filename { .. } => {
                        return Err(LockErrorKind::MissingUrl {
                            name: filename.name,
                            version: filename.version,
                        }
                        .into());
                    }
                };
                let file = Box::new(uv_distribution_types::File {
                    dist_info_metadata: None,
                    filename: SmallString::from(filename.to_string()),
                    hashes: self.hash.iter().cloned().collect(),
                    requires_python: None,
                    size: self.size,
                    upload_time_utc_ms: self.upload_time.map(Timestamp::as_millisecond),
                    location,
                    yanked: None,
                });
                let index = IndexUrl::from(VerbatimUrl::from_url(
                    url.to_url().map_err(LockErrorKind::InvalidUrl)?,
                ));
                Ok(RegistryBuiltWheel {
                    filename,
                    file,
                    index,
                    size_is_authoritative: false,
                })
            }
            RegistrySource::Path(index_path) => {
                let location = match &self.url {
                    WheelWireSource::Url { url: file_url } => {
                        CanonicalFileLocation::from_lockfile(file_url.clone())
                    }
                    WheelWireSource::Path { path: file_path } => {
                        let file_path = root.join(index_path).join(file_path);
                        let file_url = SafeUrl::from_file_path(&file_path).map_err(|()| {
                            LockErrorKind::PathToUrl {
                                path: file_path.into_boxed_path(),
                            }
                        })?;
                        CanonicalFileLocation::from_lockfile(file_url.into())
                    }
                    WheelWireSource::Filename { .. } => {
                        return Err(LockErrorKind::MissingPath {
                            name: filename.name,
                            version: filename.version,
                        }
                        .into());
                    }
                };
                let file = Box::new(uv_distribution_types::File {
                    dist_info_metadata: None,
                    filename: SmallString::from(filename.to_string()),
                    hashes: self.hash.iter().cloned().collect(),
                    requires_python: None,
                    size: self.size,
                    upload_time_utc_ms: self.upload_time.map(Timestamp::as_millisecond),
                    location,
                    yanked: None,
                });
                let index = IndexUrl::from(
                    VerbatimUrl::from_absolute_path(root.join(index_path))
                        .map_err(LockErrorKind::RegistryVerbatimUrl)?,
                );
                Ok(RegistryBuiltWheel {
                    filename,
                    file,
                    index,
                    size_is_authoritative: false,
                })
            }
        }
    }
}

/// Unknown fields, including deprecated pyx-specific zstd wheel metadata, are intentionally ignored.
#[derive(Clone, Debug, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
struct WheelWire {
    url: Option<UrlString>,
    path: Option<Box<Path>>,
    filename: Option<WheelFilename>,
    /// A hash of the built distribution.
    ///
    /// This is only present for wheels that come from registries and direct
    /// URLs. Wheels from git or path dependencies do not have hashes
    /// associated with them.
    #[serde(default, deserialize_with = "deserialize_optional_hash_digest")]
    hash: Option<HashDigest>,
    /// The size of the built distribution in bytes.
    ///
    /// This is only present for wheels that come from registries.
    size: Option<u64>,
    /// The upload time of the built distribution.
    ///
    /// This is only present for wheels that come from registries.
    #[serde(alias = "upload_time")]
    upload_time: Option<Timestamp>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum WheelWireSource {
    /// Used for all wheels that come from remote sources.
    Url {
        /// A URL where the wheel that was locked against was found. The location
        /// does not need to exist in the future, so this should be treated as
        /// only a hint to where to look and/or recording where the wheel file
        /// originally came from.
        url: UrlString,
    },
    /// Used for wheels that come from local registries (like `--find-links`).
    Path {
        /// The path to the wheel, relative to the index.
        path: Box<Path>,
    },
    /// Used for path wheels.
    ///
    /// We only store the filename for path wheel, since we can't store a relative path in the url
    Filename {
        /// We duplicate the filename since a lot of code relies on having the filename on the
        /// wheel entry.
        filename: WheelFilename,
    },
}

impl TryFrom<WheelWire> for Wheel {
    type Error = String;

    fn try_from(wire: WheelWire) -> Result<Self, String> {
        let source = if let Some(url) = wire.url {
            WheelWireSource::Url { url }
        } else if let Some(path) = wire.path {
            WheelWireSource::Path { path }
        } else if let Some(filename) = wire.filename {
            WheelWireSource::Filename { filename }
        } else {
            return Err("wheel has no URL, path, or filename".to_string());
        };

        let filename = match &source {
            WheelWireSource::Url { url } => {
                let filename = url.filename().map_err(|err| err.to_string())?;
                filename.parse::<WheelFilename>().map_err(|err| {
                    format!("failed to parse `{filename}` as wheel filename: {err}")
                })?
            }
            WheelWireSource::Path { path } => {
                let filename = path
                    .file_name()
                    .and_then(|file_name| file_name.to_str())
                    .ok_or_else(|| {
                        format!("path `{}` has no filename component", path.display())
                    })?;
                filename.parse::<WheelFilename>().map_err(|err| {
                    format!("failed to parse `{filename}` as wheel filename: {err}")
                })?
            }
            WheelWireSource::Filename { filename } => filename.clone(),
        };

        Ok(Self {
            url: source,
            hash: wire.hash,
            size: wire.size,
            upload_time: wire.upload_time,
            filename,
        })
    }
}

/// The position of a package in [`Lock::packages`], valid only for that lock's ordering.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct PackageIndex(usize);

/// A single dependency of a package in a lockfile.
#[derive(Clone, Debug, Eq)]
pub struct Dependency {
    package_id: PackageId,
    /// The target's position in [`Lock::packages`], initialized by [`Lock::new`].
    /// This cache is excluded from equality and ordering, since the position can differ between
    /// locks that contain the same dependency.
    index: PackageIndex,
    extra: BTreeSet<ExtraName>,
    /// A marker simplified from the PEP 508 marker in `complexified_marker`
    /// by assuming `requires-python` and the PEP 508 portion of the parent package's reachability
    /// marker are satisfied. The parent's conflict predicates are retained for compatibility with
    /// older lockfile readers. So if
    /// `requires-python = '>=3.8'`, then
    /// `python_version >= '3.8' and python_version < '3.12'`
    /// gets simplified to `python_version < '3.12'`.
    ///
    /// Generally speaking, this marker should not be exposed to anything outside this module
    /// unless it's for a specialized use case. But specifically, it should never be used to
    /// evaluate against a marker environment or for disjointness checks or any other kind of
    /// marker algebra. It is only meaningful while traversing from its parent package.
    ///
    /// It exists because there are some cases where we do actually
    /// want to compare markers in their "simplified" form. For
    /// example, when collapsing the extras on duplicate dependencies.
    /// Even if a dependency has different complexified markers,
    /// they might have identical markers once simplified. And since
    /// `requires-python` applies to the entire lock file, it's
    /// acceptable to do comparisons on the simplified form.
    simplified_marker: SimplifiedMarkerTree,
    /// The "complexified" marker is independent of `requires-python`, but remains contextual to
    /// the PEP 508 reachability of its parent package. It can be evaluated while traversing
    /// dependencies from that package.
    complexified_marker: UniversalMarker,
}

impl Dependency {
    fn new(
        requires_python: &RequiresPython,
        package_id: PackageId,
        extra: BTreeSet<ExtraName>,
        simplified_marker: SimplifiedMarkerTree,
    ) -> Self {
        let complexified_marker = simplified_marker.into_marker(requires_python);
        Self {
            package_id,
            index: PackageIndex(0),
            extra,
            simplified_marker,
            complexified_marker: UniversalMarker::from_combined(complexified_marker),
        }
    }

    /// Returns the package name of this dependency.
    pub fn package_name(&self) -> &PackageName {
        &self.package_id.name
    }

    /// Returns the extras specified on this dependency.
    pub fn extra(&self) -> &BTreeSet<ExtraName> {
        &self.extra
    }
}

impl PartialEq for Dependency {
    fn eq(&self, other: &Self) -> bool {
        self.package_id == other.package_id
            && self.extra == other.extra
            && self.simplified_marker == other.simplified_marker
            && self.complexified_marker == other.complexified_marker
    }
}

impl PartialOrd for Dependency {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Dependency {
    fn cmp(&self, other: &Self) -> Ordering {
        (
            &self.package_id,
            &self.extra,
            &self.simplified_marker,
            &self.complexified_marker,
        )
            .cmp(&(
                &other.package_id,
                &other.extra,
                &other.simplified_marker,
                &other.complexified_marker,
            ))
    }
}

impl Display for Dependency {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match (self.extra.is_empty(), self.package_id.version.as_ref()) {
            (true, Some(version)) => write!(f, "{}=={}", self.package_id.name, version),
            (true, None) => write!(f, "{}", self.package_id.name),
            (false, Some(version)) => write!(
                f,
                "{}[{}]=={}",
                self.package_id.name,
                self.extra.iter().join(","),
                version
            ),
            (false, None) => write!(
                f,
                "{}[{}]",
                self.package_id.name,
                self.extra.iter().join(",")
            ),
        }
    }
}

/// A single dependency of a package in a lockfile.
#[derive(Clone, Debug, Eq, PartialEq, PartialOrd, Ord, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
struct DependencyWire {
    #[serde(flatten)]
    package_id: PackageIdForDependency,
    #[serde(default)]
    extra: BTreeSet<ExtraName>,
    #[serde(default)]
    marker: SimplifiedMarkerTree,
}

impl DependencyWire {
    fn unwire(
        self,
        requires_python: &RequiresPython,
        environment: SimplifiedMarkerTree,
        default: UniversalMarker,
        package_ids: &FxHashMap<PackageName, Option<PackageId>>,
    ) -> Result<Dependency, LockError> {
        let (simplified_marker, complexified_marker) =
            if self.marker.as_simplified_marker_tree().is_true() {
                (environment, default)
            } else {
                let mut simplified_marker = self.marker;
                simplified_marker.and(environment);
                let complexified_marker =
                    UniversalMarker::from_combined(simplified_marker.into_marker(requires_python));
                (simplified_marker, complexified_marker)
            };
        Ok(Dependency {
            package_id: self.package_id.unwire(package_ids)?,
            index: PackageIndex(0),
            extra: self.extra,
            simplified_marker,
            complexified_marker,
        })
    }
}

/// Select the configured hash algorithm for a registry artifact, preserving the default hash
/// selection when the index has no requirement.
///
/// Returns an error if the required algorithm is not advertised.
fn select_registry_hash(
    hashes: &HashDigests,
    index: &IndexUrl,
    index_locations: &IndexLocations,
    filename: &str,
) -> Result<Option<HashDigest>, LockError> {
    let Some(algorithm) = index_locations.hash_algorithm_for(index) else {
        return Ok(hashes.iter().max().cloned());
    };
    warn_index_hash_algorithm_preview();

    hashes
        .iter()
        .find(|hash| hash.algorithm() == algorithm)
        .cloned()
        .map(Some)
        .ok_or_else(|| {
            LockErrorKind::MissingHashAlgorithm {
                index: index.clone(),
                filename: filename.to_string(),
                algorithm,
            }
            .into()
        })
}

/// Warn if an index-specific hash algorithm is used without its preview feature enabled.
fn warn_index_hash_algorithm_preview() {
    if !uv_preview::is_enabled(PreviewFeature::IndexHashAlgorithm) {
        warn_user_once!(
            "Setting `hash-algorithm` on configured indexes is experimental and may change without warning. Pass `--preview-features {}` to disable this warning.",
            PreviewFeature::IndexHashAlgorithm
        );
    }
}

/// Deserialize an optional hash from the lockfile's `{algorithm}:{digest}` string format.
fn deserialize_optional_hash_digest<'de, D>(deserializer: D) -> Result<Option<HashDigest>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let hash: Option<String> = serde::Deserialize::deserialize(deserializer)?;
    hash.map(|hash| HashDigest::from_str(&hash).map_err(serde::de::Error::custom))
        .transpose()
}

/// Local indexes can link to remote files. Only store a path for files on disk.
fn registry_file_path<P>(
    index: &IndexUrl,
    location: &FileLocation<P>,
) -> Result<Option<Box<Path>>, LockError> {
    let IndexUrl::Path(index) = index else {
        return Ok(None);
    };
    let base = index
        .to_file_path()
        .map_err(|()| LockErrorKind::UrlToPath {
            url: index.to_url().into_url(),
        })?;
    let url = location.to_url().map_err(LockErrorKind::InvalidUrl)?;
    if url.scheme() != "file" {
        return Ok(None);
    }
    let path = url
        .to_file_path()
        .map_err(|()| LockErrorKind::UrlToPath { url })?;
    let path = try_relative_to_if(&path, base, index.prefers_relative())
        .map_err(LockErrorKind::DistributionRelativePath)?;
    Ok(Some(path.into_boxed_path()))
}

/// Convert a [`CanonicalFileLocation`] into a normalized [`UrlString`].
fn normalize_file_location(location: &CanonicalFileLocation) -> Result<UrlString, ToUrlError> {
    if let Some(absolute) = location.as_absolute() {
        Ok(absolute.without_fragment().into_owned())
    } else {
        Ok(normalize_url(location.to_url()?))
    }
}

/// Convert a [`SafeUrl`] into a normalized [`UrlString`] by removing the fragment.
fn normalize_url(mut url: SafeUrl) -> UrlString {
    url.set_fragment(None);
    UrlString::from(url)
}

#[derive(Debug)]
pub struct LockError {
    kind: Box<LockErrorKind>,
    hint: Option<WheelTagHint>,
}

impl std::error::Error for LockError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.kind.source()
    }
}

impl Hinted for LockError {
    fn hints(&self) -> Hints<'_> {
        if let LockErrorKind::DynamicVersionScope { name, .. } = &*self.kind {
            Hints::from(format!(
                "Remove `version` from the scope or declare a static version for `{name}`."
            ))
        } else if let Some(hint) = &self.hint {
            Hints::from(hint.to_string())
        } else {
            Hints::none()
        }
    }
}

impl std::fmt::Display for LockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.kind)
    }
}

impl LockError {
    /// Returns true if a version scope targets a dynamic local package.
    pub fn is_dynamic_version_scope(&self) -> bool {
        matches!(&*self.kind, LockErrorKind::DynamicVersionScope { .. })
    }

    /// Returns true if the [`LockError`] is a resolver error.
    pub fn is_resolution(&self) -> bool {
        matches!(&*self.kind, LockErrorKind::Resolution { .. })
    }

    /// Returns true if the [`LockError`] is caused by disabled builds.
    pub fn is_no_build(&self) -> bool {
        matches!(
            &*self.kind,
            LockErrorKind::NoBuild { .. } | LockErrorKind::NoBinaryNoBuild { .. }
        )
    }

    /// Returns true if the [`LockError`] indicates that the lockfile references a
    /// non-PEP 625-compliant source distribution.
    pub fn is_not_pep625(&self) -> bool {
        matches!(&*self.kind, LockErrorKind::NotPep625Filename { .. })
    }
}

impl<E> From<E> for LockError
where
    LockErrorKind: From<E>,
{
    fn from(err: E) -> Self {
        Self {
            kind: Box::new(LockErrorKind::from(err)),
            hint: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(clippy::enum_variant_names)]
enum WheelTagHint {
    /// None of the available wheels for a package have a compatible Python language tag (e.g.,
    /// `cp310` in `cp310-abi3-manylinux_2_17_x86_64.whl`).
    LanguageTags {
        package: PackageName,
        version: Option<Version>,
        tags: BTreeSet<LanguageTag>,
        best: Option<LanguageTag>,
    },
    /// None of the available wheels for a package have a compatible ABI tag (e.g., `abi3` in
    /// `cp310-abi3-manylinux_2_17_x86_64.whl`).
    AbiTags {
        package: PackageName,
        version: Option<Version>,
        tags: BTreeSet<AbiTag>,
        best: Option<AbiTag>,
    },
    /// None of the available wheels for a package have a compatible platform tag (e.g.,
    /// `manylinux_2_17_x86_64` in `cp310-abi3-manylinux_2_17_x86_64.whl`).
    PlatformTags {
        package: PackageName,
        version: Option<Version>,
        tags: BTreeSet<PlatformTag>,
        best: Option<PlatformTag>,
        markers: MarkerEnvironment,
    },
}

impl WheelTagHint {
    /// Generate a [`WheelTagHint`] from the given (incompatible) wheels.
    fn from_wheels(
        name: &PackageName,
        version: Option<&Version>,
        filenames: &[&WheelFilename],
        tags: &Tags,
        markers: &MarkerEnvironment,
    ) -> Option<Self> {
        let incompatibility = filenames
            .iter()
            .map(|filename| filename.compatibility(tags))
            .max()?;
        match incompatibility {
            TagCompatibility::Incompatible(IncompatibleTag::Python) => {
                let best = tags.python_tag();
                let tags = Self::python_tags(filenames.iter().copied()).collect::<BTreeSet<_>>();
                if tags.is_empty() {
                    None
                } else {
                    Some(Self::LanguageTags {
                        package: name.clone(),
                        version: version.cloned(),
                        tags,
                        best,
                    })
                }
            }
            TagCompatibility::Incompatible(IncompatibleTag::Abi) => {
                let best = tags.abi_tag();
                let tags = Self::abi_tags(filenames.iter().copied())
                    // Ignore `none`, which is universally compatible.
                    //
                    // As an example, `none` can appear here if we're solving for Python 3.13, and
                    // the distribution includes a wheel for `cp312-none-macosx_11_0_arm64`.
                    //
                    // In that case, the wheel isn't compatible, but when solving for Python 3.13,
                    // the `cp312` Python tag _can_ be compatible (e.g., for `cp312-abi3-macosx_11_0_arm64.whl`),
                    // so this is considered an ABI incompatibility rather than Python incompatibility.
                    .filter(|tag| *tag != AbiTag::None)
                    .collect::<BTreeSet<_>>();
                if tags.is_empty() {
                    None
                } else {
                    Some(Self::AbiTags {
                        package: name.clone(),
                        version: version.cloned(),
                        tags,
                        best,
                    })
                }
            }
            TagCompatibility::Incompatible(IncompatibleTag::Platform) => {
                let best = tags.platform_tag().cloned();
                let incompatible_tags = Self::platform_tags(filenames.iter().copied(), tags)
                    .cloned()
                    .collect::<BTreeSet<_>>();
                if incompatible_tags.is_empty() {
                    None
                } else {
                    Some(Self::PlatformTags {
                        package: name.clone(),
                        version: version.cloned(),
                        tags: incompatible_tags,
                        best,
                        markers: markers.clone(),
                    })
                }
            }
            _ => None,
        }
    }

    /// Returns an iterator over the compatible Python tags of the available wheels.
    fn python_tags<'a>(
        filenames: impl Iterator<Item = &'a WheelFilename> + 'a,
    ) -> impl Iterator<Item = LanguageTag> + 'a {
        filenames.flat_map(WheelFilename::python_tags).copied()
    }

    /// Returns an iterator over the compatible Python tags of the available wheels.
    fn abi_tags<'a>(
        filenames: impl Iterator<Item = &'a WheelFilename> + 'a,
    ) -> impl Iterator<Item = AbiTag> + 'a {
        filenames.flat_map(WheelFilename::abi_tags).copied()
    }

    /// Returns the set of platform tags for the distribution that are ABI-compatible with the given
    /// tags.
    fn platform_tags<'a>(
        filenames: impl Iterator<Item = &'a WheelFilename> + 'a,
        tags: &'a Tags,
    ) -> impl Iterator<Item = &'a PlatformTag> + 'a {
        filenames.flat_map(move |filename| {
            if filename.python_tags().iter().any(|wheel_py| {
                filename
                    .abi_tags()
                    .iter()
                    .any(|wheel_abi| tags.is_compatible_abi(*wheel_py, *wheel_abi))
            }) {
                filename.platform_tags().iter()
            } else {
                [].iter()
            }
        })
    }

    fn suggest_environment_marker(markers: &MarkerEnvironment) -> String {
        let sys_platform = markers.sys_platform();
        let platform_machine = markers.platform_machine();

        // Generate the marker string based on actual environment values
        if platform_machine.is_empty() {
            format!("sys_platform == '{sys_platform}'")
        } else {
            format!("sys_platform == '{sys_platform}' and platform_machine == '{platform_machine}'")
        }
    }
}

impl std::fmt::Display for WheelTagHint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LanguageTags {
                package,
                version,
                tags,
                best,
            } => {
                if let Some(best) = best {
                    let s = if tags.len() == 1 { "" } else { "s" };
                    let best = if let Some(pretty) = best.pretty() {
                        format!("{} (`{}`)", pretty.cyan(), best.cyan())
                    } else {
                        format!("{}", best.cyan())
                    };
                    if let Some(version) = version {
                        write!(
                            f,
                            "You're using {}, but `{}` ({}) only has wheels with the following Python implementation tag{s}: {}",
                            best,
                            package.cyan(),
                            format!("v{version}").cyan(),
                            tags.iter()
                                .map(|tag| format!("`{}`", tag.cyan()))
                                .join(", "),
                        )
                    } else {
                        write!(
                            f,
                            "You're using {}, but `{}` only has wheels with the following Python implementation tag{s}: {}",
                            best,
                            package.cyan(),
                            tags.iter()
                                .map(|tag| format!("`{}`", tag.cyan()))
                                .join(", "),
                        )
                    }
                } else {
                    let s = if tags.len() == 1 { "" } else { "s" };
                    if let Some(version) = version {
                        write!(
                            f,
                            "Wheels are available for `{}` ({}) with the following Python implementation tag{s}: {}",
                            package.cyan(),
                            format!("v{version}").cyan(),
                            tags.iter()
                                .map(|tag| format!("`{}`", tag.cyan()))
                                .join(", "),
                        )
                    } else {
                        write!(
                            f,
                            "Wheels are available for `{}` with the following Python implementation tag{s}: {}",
                            package.cyan(),
                            tags.iter()
                                .map(|tag| format!("`{}`", tag.cyan()))
                                .join(", "),
                        )
                    }
                }
            }
            Self::AbiTags {
                package,
                version,
                tags,
                best,
            } => {
                if let Some(best) = best {
                    let s = if tags.len() == 1 { "" } else { "s" };
                    let best = if let Some(pretty) = best.pretty() {
                        format!("{} (`{}`)", pretty.cyan(), best.cyan())
                    } else {
                        format!("{}", best.cyan())
                    };
                    if let Some(version) = version {
                        write!(
                            f,
                            "You're using {}, but `{}` ({}) only has wheels with the following Python ABI tag{s}: {}",
                            best,
                            package.cyan(),
                            format!("v{version}").cyan(),
                            tags.iter()
                                .map(|tag| format!("`{}`", tag.cyan()))
                                .join(", "),
                        )
                    } else {
                        write!(
                            f,
                            "You're using {}, but `{}` only has wheels with the following Python ABI tag{s}: {}",
                            best,
                            package.cyan(),
                            tags.iter()
                                .map(|tag| format!("`{}`", tag.cyan()))
                                .join(", "),
                        )
                    }
                } else {
                    let s = if tags.len() == 1 { "" } else { "s" };
                    if let Some(version) = version {
                        write!(
                            f,
                            "Wheels are available for `{}` ({}) with the following Python ABI tag{s}: {}",
                            package.cyan(),
                            format!("v{version}").cyan(),
                            tags.iter()
                                .map(|tag| format!("`{}`", tag.cyan()))
                                .join(", "),
                        )
                    } else {
                        write!(
                            f,
                            "Wheels are available for `{}` with the following Python ABI tag{s}: {}",
                            package.cyan(),
                            tags.iter()
                                .map(|tag| format!("`{}`", tag.cyan()))
                                .join(", "),
                        )
                    }
                }
            }
            Self::PlatformTags {
                package,
                version,
                tags,
                best,
                markers,
            } => {
                let s = if tags.len() == 1 { "" } else { "s" };
                if let Some(best) = best {
                    let example_marker = Self::suggest_environment_marker(markers);
                    let best = if let Some(pretty) = best.pretty() {
                        format!("{} (`{}`)", pretty.cyan(), best.cyan())
                    } else {
                        format!("`{}`", best.cyan())
                    };
                    let package_ref = if let Some(version) = version {
                        format!("`{}` ({})", package.cyan(), format!("v{version}").cyan())
                    } else {
                        format!("`{}`", package.cyan())
                    };
                    write!(
                        f,
                        "You're on {}, but {} only has wheels for the following platform{s}: {}; consider adding {} to `{}` to ensure uv resolves to a version with compatible wheels",
                        best,
                        package_ref,
                        tags.iter()
                            .map(|tag| format!("`{}`", tag.cyan()))
                            .join(", "),
                        format!("\"{example_marker}\"").cyan(),
                        "tool.uv.required-environments".green()
                    )
                } else {
                    if let Some(version) = version {
                        write!(
                            f,
                            "Wheels are available for `{}` ({}) on the following platform{s}: {}",
                            package.cyan(),
                            format!("v{version}").cyan(),
                            tags.iter()
                                .map(|tag| format!("`{}`", tag.cyan()))
                                .join(", "),
                        )
                    } else {
                        write!(
                            f,
                            "Wheels are available for `{}` on the following platform{s}: {}",
                            package.cyan(),
                            tags.iter()
                                .map(|tag| format!("`{}`", tag.cyan()))
                                .join(", "),
                        )
                    }
                }
            }
        }
    }
}

/// An error that occurs when generating a `Lock` data structure.
///
/// These errors are sometimes the result of possible programming bugs.
/// For example, if there are two or more duplicative distributions given
/// to `Lock::new`, then an error is returned. It's likely that the fault
/// is with the caller somewhere in such cases.
#[derive(DebugNoInline, thiserror::Error)]
enum LockErrorKind {
    #[error(
        "Scoping `{setting}` to `{name}=={version}` may select stale dependencies because \
         the local package's dynamic version is omitted from the lockfile"
    )]
    DynamicVersionScope {
        setting: &'static str,
        name: PackageName,
        version: Version,
    },
    /// An error that occurs when collecting dependency-group settings.
    #[error(transparent)]
    DependencyGroups(#[from] DependencyGroupError),
    /// An error that occurs when the overrides for validating a
    /// metadata-free lockfile cannot be scoped to their packages.
    #[error(transparent)]
    InvalidScopedOverride(#[from] ScopedOverrideSourceError),
    /// An error that occurs when multiple packages with the same
    /// ID were found.
    #[error("Found duplicate package `{id}`", id = id.cyan())]
    DuplicatePackage {
        /// The ID of the conflicting package.
        id: PackageId,
    },
    /// An error that occurs when there are multiple dependencies for the
    /// same package that have identical identifiers.
    #[error("For package `{id}`, found duplicate dependency `{dependency}`", id = id.cyan(), dependency = dependency.cyan())]
    DuplicateDependency {
        /// The ID of the package for which a duplicate dependency was
        /// found.
        id: PackageId,
        /// The ID of the conflicting dependency.
        dependency: Dependency,
    },
    /// An error that occurs when there are multiple dependencies for the
    /// same package that have identical identifiers, as part of the
    /// that package's optional dependencies.
    #[error("For package `{id}`, found duplicate dependency `{dependency}`", id = format!("{id}[{extra}]").cyan(), dependency = dependency.cyan())]
    DuplicateOptionalDependency {
        /// The ID of the package for which a duplicate dependency was
        /// found.
        id: PackageId,
        /// The name of the extra.
        extra: ExtraName,
        /// The ID of the conflicting dependency.
        dependency: Dependency,
    },
    /// An error that occurs when there are multiple dependencies for the
    /// same package that have identical identifiers, as part of the
    /// that package's development dependencies.
    #[error("For package `{id}`, found duplicate dependency `{dependency}`", id = format!("{id}:{group}").cyan(), dependency = dependency.cyan())]
    DuplicateDevDependency {
        /// The ID of the package for which a duplicate dependency was
        /// found.
        id: PackageId,
        /// The name of the dev dependency group.
        group: GroupName,
        /// The ID of the conflicting dependency.
        dependency: Dependency,
    },
    /// An error that occurs when the URL to a file for a wheel or
    /// source dist could not be converted to a structured `url::Url`.
    #[error(transparent)]
    InvalidUrl(
        /// The underlying error that occurred. This includes the
        /// errant URL in its error message.
        #[from]
        ToUrlError,
    ),
    /// An error that occurs when the extension can't be determined
    /// for a given wheel or source distribution.
    #[error("Failed to parse file extension for `{id}`; expected one of: {err}", id = id.cyan())]
    MissingExtension {
        /// The filename that was expected to have an extension.
        id: PackageId,
        /// The list of valid extensions that were expected.
        err: ExtensionError,
    },
    /// A Git archive path does not have a supported distribution extension.
    #[error("Git archive path `{path}` for `{id}` must end in a supported file extension: {err}", path = path.display().cyan(), id = id.cyan())]
    InvalidGitPath {
        /// The ID of the package containing the Git archive path.
        id: PackageId,
        /// The path to the archive within the Git repository.
        path: PathBuf,
        /// The list of valid extensions that were expected.
        err: ExtensionError,
    },
    /// An error that occurs when a locked source distribution has a
    /// non-PEP 625-compliant filename (e.g., `.tar.bz2`).
    #[error(
        "Source distribution for `{id}` has a non-PEP 625-compliant filename; only `.tar.gz` and `.zip` archives are accepted",
        id = id.cyan()
    )]
    NotPep625Filename {
        /// The ID of the package whose source distribution has a non-PEP 625-compliant filename.
        id: PackageId,
    },
    /// Failed to parse a Git source URL.
    #[error("Failed to parse Git URL")]
    InvalidGitSourceUrl(
        /// The underlying error that occurred. This includes the
        /// errant URL in the message.
        #[source]
        SourceParseError,
    ),
    #[error("Failed to parse timestamp")]
    InvalidTimestamp(
        /// The underlying error that occurred. This includes the
        /// errant timestamp in the message.
        #[source]
        jiff::Error,
    ),
    /// An error that occurs when there's an unrecognized dependency.
    ///
    /// That is, a dependency for a package that isn't in the lockfile.
    #[error("For package `{id}`, found dependency `{dependency}` with no locked package", id = id.cyan(), dependency = dependency.cyan())]
    UnrecognizedDependency {
        /// The ID of the package that has an unrecognized dependency.
        id: PackageId,
        /// The ID of the dependency that doesn't have a corresponding package
        /// entry.
        dependency: Dependency,
    },
    /// An artifact does not satisfy the lockfile's hash requirement.
    #[error(transparent)]
    Hash(#[from] LockHashError),
    /// An error that occurs when an index requires a hash algorithm that an artifact does not
    /// advertise.
    #[error(
        "The index `{index}` requires `{algorithm}` hashes, but `{filename}` does not provide one"
    )]
    MissingHashAlgorithm {
        index: IndexUrl,
        filename: String,
        algorithm: HashAlgorithm,
    },
    /// An error that occurs when a package is included with an extra name,
    /// but no corresponding base package (i.e., without the extra) exists.
    #[error("Found package `{id}` with extra `{extra}` but no base package", id = id.cyan(), extra = extra.cyan())]
    MissingExtraBase {
        /// The ID of the package that has a missing base.
        id: PackageId,
        /// The extra name that was found.
        extra: ExtraName,
    },
    /// An error that occurs when a package is included with a development
    /// dependency group, but no corresponding base package (i.e., without
    /// the group) exists.
    #[error("Found package `{id}` with development dependency group `{group}` but no base package", id = id.cyan())]
    MissingDevBase {
        /// The ID of the package that has a missing base.
        id: PackageId,
        /// The development dependency group that was found.
        group: GroupName,
    },
    /// An error that occurs from an invalid lockfile where a wheel comes from a non-wheel source
    /// such as a directory.
    #[error("Wheels cannot come from {source_type} sources")]
    InvalidWheelSource {
        /// The ID of the distribution that has a missing base.
        id: PackageId,
        /// The kind of the invalid source.
        source_type: &'static str,
    },
    /// An error that occurs when a distribution indicates that it is sourced from a remote
    /// registry, but is missing a URL.
    #[error("Found registry distribution `{name}` ({version}) without a valid URL", name = name.cyan(), version = format!("v{version}").cyan())]
    MissingUrl {
        /// The name of the distribution that is missing a URL.
        name: PackageName,
        /// The version of the distribution that is missing a URL.
        version: Version,
    },
    /// An error that occurs when a distribution indicates that it is sourced from a local registry,
    /// but is missing a path.
    #[error("Found registry distribution `{name}` ({version}) without a valid path", name = name.cyan(), version = format!("v{version}").cyan())]
    MissingPath {
        /// The name of the distribution that is missing a path.
        name: PackageName,
        /// The version of the distribution that is missing a path.
        version: Version,
    },
    /// An error that occurs when a distribution indicates that it is sourced from a registry, but
    /// is missing a filename.
    #[error("Found registry distribution `{id}` without a valid filename", id = id.cyan())]
    MissingFilename {
        /// The ID of the distribution that is missing a filename.
        id: PackageId,
    },
    /// An error that occurs when a distribution is included with neither wheels nor a source
    /// distribution.
    #[error("Distribution `{id}` can't be installed because it doesn't have a source distribution or wheel for the current platform", id = id.cyan())]
    NeitherSourceDistNorWheel {
        /// The ID of the distribution.
        id: PackageId,
    },
    /// An error that occurs when a distribution is marked as both `--no-binary` and `--no-build`.
    #[error("Distribution `{id}` can't be installed because it is marked as both `--no-binary` and `--no-build`", id = id.cyan())]
    NoBinaryNoBuild {
        /// The ID of the distribution.
        id: PackageId,
    },
    /// An error that occurs when a distribution is marked as `--no-binary`, but no source
    /// distribution is available.
    #[error("Distribution `{id}` can't be installed because it is marked as `--no-binary` but has no source distribution", id = id.cyan())]
    NoBinary {
        /// The ID of the distribution.
        id: PackageId,
    },
    /// An error that occurs when a distribution is marked as `--no-build`, but no binary
    /// distribution is available.
    #[error("Distribution `{id}` can't be installed because it is marked as `--no-build` but has no binary distribution", id = id.cyan())]
    NoBuild {
        /// The ID of the distribution.
        id: PackageId,
    },
    /// An error that occurs when a wheel-only distribution is incompatible with the current
    /// platform.
    #[error("Distribution `{id}` can't be installed because the binary distribution is incompatible with the current platform", id = id.cyan())]
    IncompatibleWheelOnly {
        /// The ID of the distribution.
        id: PackageId,
    },
    /// An error that occurs when a wheel-only source is marked as `--no-binary`.
    #[error("Distribution `{id}` can't be installed because it is marked as `--no-binary` but is itself a binary distribution", id = id.cyan())]
    NoBinaryWheelOnly {
        /// The ID of the distribution.
        id: PackageId,
    },
    /// An error that occurs when converting between URLs and paths.
    #[error("Found dependency `{id}` with no locked distribution", id = id.cyan())]
    VerbatimUrl {
        /// The ID of the distribution that has a missing base.
        id: PackageId,
        /// The inner error we forward.
        #[source]
        err: VerbatimUrlError,
    },
    /// An error that occurs when parsing an existing requirement.
    #[error("Could not compute relative path between workspace and distribution")]
    DistributionRelativePath(
        /// The inner error we forward.
        #[source]
        io::Error,
    ),
    /// An error that occurs when converting an index URL to a relative path
    #[error("Could not compute relative path between workspace and index")]
    IndexRelativePath(
        /// The inner error we forward.
        #[source]
        io::Error,
    ),
    /// An error that occurs when converting a lockfile path from relative to absolute.
    #[error("Could not compute absolute path from workspace root and lockfile path")]
    AbsolutePath(
        /// The inner error we forward.
        #[source]
        io::Error,
    ),
    /// A dependency omits part of its ID, but no package has its name.
    #[error("Dependency `{name}` has no matching package entry in the lockfile", name = name.cyan())]
    MissingDependencyPackage { name: PackageName },
    /// An error that occurs when an ambiguous `package.dependency` is
    /// missing a `version` field.
    #[error("Dependency `{name}` has missing `version` field but has more than one matching package", name = name.cyan())]
    MissingDependencyVersion {
        /// The name of the dependency that is missing a `version` field.
        name: PackageName,
    },
    /// An error that occurs when a registry-source package is missing a
    /// `version` field.
    #[error("Package `{name}` from a registry source has a missing `version` field", name = name.cyan())]
    MissingPackageVersion {
        /// The name of the package that is missing a `version` field.
        name: PackageName,
    },
    /// An error that occurs when an ambiguous `package.dependency` is
    /// missing a `source` field.
    #[error("Dependency `{name}` has missing `source` field but has more than one matching package", name = name.cyan())]
    MissingDependencySource {
        /// The name of the dependency that is missing a `source` field.
        name: PackageName,
    },
    /// An error that occurs when parsing an existing requirement.
    #[error("Could not compute relative path between workspace and requirement")]
    RequirementRelativePath(
        /// The inner error we forward.
        #[source]
        io::Error,
    ),
    /// An error that occurs when parsing an existing requirement.
    #[error("Could not convert between URL and path")]
    RequirementVerbatimUrl(
        /// The inner error we forward.
        #[source]
        VerbatimUrlError,
    ),
    /// An error that occurs when parsing a registry's index URL.
    #[error("Could not convert between URL and path")]
    RegistryVerbatimUrl(
        /// The inner error we forward.
        #[source]
        VerbatimUrlError,
    ),
    /// An error that occurs when converting a path to a URL.
    #[error("Failed to convert path to URL: {path}", path = path.display().cyan())]
    PathToUrl { path: Box<Path> },
    /// An error that occurs when converting a URL to a path
    #[error("Failed to convert URL to path: {url}", url = url.cyan())]
    UrlToPath { url: SafeUrl },
    /// An error that occurs when multiple packages with the same
    /// name were found when identifying the root packages.
    #[error("Found multiple packages matching `{name}`", name = name.cyan())]
    MultipleRootPackages {
        /// The ID of the package.
        name: PackageName,
    },
    /// An error that occurs when a root package can't be found.
    #[error("Could not find root package `{name}`", name = name.cyan())]
    MissingRootPackage {
        /// The ID of the package.
        name: PackageName,
    },
    /// An error that occurs when a concrete root package does not belong to the lock.
    #[error("Could not find root package `{id}` in lock", id = id.cyan())]
    RootPackageMissingFromLock {
        /// The ID of the package.
        id: PackageId,
    },
    /// A dependency marker depends on a package outside the selected subgraph.
    #[error(
        "Cannot materialize dependency `{dependency}` of `{package}` because its conflict marker depends on a package outside the selected subgraph",
        package = package.cyan(),
        dependency = dependency.cyan()
    )]
    DependencyConflictOutsideSubgraph {
        /// The ID of the package that declares the dependency.
        package: PackageId,
        /// The ID of the dependency whose inclusion is ambiguous.
        dependency: PackageId,
    },
    /// Recursive extra conditions leave a package's export marker undetermined.
    #[error(
        "Cannot determine whether to export `{package}` because its dependency markers contain recursive extra conditions",
        package = package.cyan()
    )]
    UnresolvedExportConflict {
        /// The package whose inclusion remains undetermined.
        package: PackageId,
    },
    /// An error that occurs when resolving metadata for a package.
    #[error("Failed to generate package metadata for `{id}`", id = id.cyan())]
    Resolution {
        /// The ID of the distribution that failed to resolve.
        id: PackageId,
        /// The inner error we forward.
        #[source]
        err: uv_distribution::Error,
    },
    /// A package has inconsistent versions in a single entry
    // Using name instead of id since the version in the id is part of the conflict.
    #[error("The entry for package `{name}` ({version}) has wheel `{wheel_filename}` with inconsistent version ({wheel_version}), which indicates a malformed wheel. If this is intentional, set `{env_var}`.", name = name.cyan(), wheel_filename = wheel.filename, wheel_version = wheel.filename.version, env_var = "UV_SKIP_WHEEL_FILENAME_CHECK=1".green())]
    InconsistentVersions {
        /// The name of the package with the inconsistent entry.
        name: PackageName,
        /// The version of the package with the inconsistent entry.
        version: Version,
        /// The wheel with the inconsistent version.
        wheel: Wheel,
    },
    #[error(
        "Found conflicting extras `{package1}[{extra1}]` \
         and `{package2}[{extra2}]` enabled simultaneously"
    )]
    ConflictingExtra {
        package1: PackageName,
        extra1: ExtraName,
        package2: PackageName,
        extra2: ExtraName,
    },
    #[error(transparent)]
    GitUrlParse(#[from] GitUrlParseError),
    #[error("Failed to read `{path}`")]
    UnreadablePyprojectToml {
        path: PathBuf,
        #[source]
        err: std::io::Error,
    },
    #[error("Failed to parse `{path}`")]
    InvalidPyprojectToml {
        path: PathBuf,
        #[source]
        err: uv_pypi_types::MetadataError,
    },
    /// An error that occurs when a workspace member has a non-local source.
    #[error("Workspace member `{id}` has non-local source", id = id.cyan())]
    NonLocalWorkspaceMember {
        /// The ID of the workspace member with an invalid source.
        id: PackageId,
    },
}

/// An error that occurs when a source string could not be parsed.
#[derive(Debug, thiserror::Error)]
enum SourceParseError {
    /// An error that occurs when the URL in the source is invalid.
    #[error("Invalid URL in source `{given}`")]
    InvalidUrl {
        /// The source string given.
        given: String,
        /// The URL parse error.
        #[source]
        err: SafeUrlError,
    },
    /// An error that occurs when a Git URL is missing a precise commit SHA.
    #[error("Missing SHA in source `{given}`")]
    MissingSha {
        /// The source string given.
        given: String,
    },
    /// An error that occurs when a Git URL has an invalid SHA.
    #[error("Invalid SHA in source `{given}`")]
    InvalidSha {
        /// The source string given.
        given: String,
    },
}

/// Return the PEP 508 marker space covered by the resolution.
fn fork_markers_union(
    fork_markers: &[UniversalMarker],
    requires_python: &RequiresPython,
) -> MarkerTree {
    if fork_markers.is_empty() {
        return requires_python.to_marker_tree();
    }
    let mut environment = MarkerTree::FALSE;
    for fork_marker in fork_markers {
        environment = environment.or(fork_marker.pep508());
    }
    environment
}

/// Return whether a marker has no satisfiable branch in the supported Python environment.
fn marker_is_unreachable(requires_python: &RequiresPython, marker: MarkerTree) -> bool {
    let marker = requires_python.simplify_markers(marker);
    if marker.is_false() {
        return true;
    }
    if marker.is_true() {
        return false;
    }
    let environment = requires_python.simplify_markers(marker.without_extras());
    if environment.is_false() {
        return true;
    }
    if environment.is_true() {
        return false;
    }

    environment.is_unreachable()
}

/// Simplify an edge marker using the PEP 508 conditions that must already hold to reach its parent
/// node. Parent conflict predicates remain on the edge for compatibility with older lockfile
/// readers that evaluate dependency markers independently during conflict discovery.
fn simplify_dependency_marker(
    requires_python: &RequiresPython,
    environment: SimplifiedMarkerTree,
    parent: UniversalMarker,
    marker: UniversalMarker,
) -> SimplifiedMarkerTree {
    let parent =
        SimplifiedMarkerTree::new(requires_python, parent.pep508()).as_simplified_marker_tree();
    let marker =
        SimplifiedMarkerTree::new(requires_python, marker.combined()).as_simplified_marker_tree();
    let marker = marker.restrict(parent);

    // Retain the resolution environment internally. The lockfile writer removes it from the wire
    // marker, and the reader restores it, keeping freshly resolved and deserialized locks equal.
    let mut marker = SimplifiedMarkerTree::new(requires_python, marker);
    marker.and(environment);
    marker
}

/// Format the canonical fork markers without discarding conflict conditions.
fn simplified_universal_markers(
    markers: &[UniversalMarker],
    requires_python: &RequiresPython,
) -> Vec<String> {
    markers
        .iter()
        .filter_map(|marker| {
            SimplifiedMarkerTree::new(requires_python, marker.combined()).try_to_string()
        })
        .collect()
}

/// Which conditions to retain in the resolution markers written to `uv.lock`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ForkMarkerPolicy {
    /// Use only the distinct PEP 508 markers when they are pairwise disjoint.
    /// If they overlap, keep the conflict conditions to distinguish the forks.
    PreferPep508,
    /// Keep each fork's conflict conditions so a root group can select between
    /// versions with identical PEP 508 markers.
    PreserveConflicts,
}

/// Canonicalize universal markers for `uv.lock`, omitting markers that simplify to `true`.
fn canonicalize_universal_markers(
    markers: &[UniversalMarker],
    requires_python: &RequiresPython,
    policy: ForkMarkerPolicy,
) -> Vec<UniversalMarker> {
    let canonicalize = |marker: MarkerTree| {
        (!marker.is_true())
            .then(|| UniversalMarker::from_combined(requires_python.complexify_markers(marker)))
    };
    if policy != ForkMarkerPolicy::PreserveConflicts {
        let mut seen = FxHashSet::default();
        let pep508_only = markers
            .iter()
            .map(|marker| requires_python.simplify_markers(marker.pep508()))
            .filter(|marker| seen.insert(*marker))
            .collect::<Vec<_>>();
        if pep508_only
            .iter()
            .tuple_combinations()
            .all(|(&left, &right)| left.is_disjoint(right))
        {
            return pep508_only.into_iter().filter_map(canonicalize).collect();
        }
    }

    markers
        .iter()
        .map(|marker| requires_python.simplify_markers(marker.combined()))
        .filter_map(canonicalize)
        .collect()
}

/// Filter out wheels that can't be selected for installation due to environment markers.
///
/// For example, a package included under `sys_platform == 'win32'` does not need Linux
/// wheels.
///
/// Returns `true` if the wheel is definitely unreachable, and `false` if it may be reachable,
/// including if the wheel tag isn't recognized.
fn is_wheel_unreachable_for_marker(
    filename: &WheelFilename,
    requires_python: &RequiresPython,
    marker: &UniversalMarker,
    tags: Option<&Tags>,
) -> bool {
    // TODO(konsti): Include wheel variants in lockfiles when supported.
    if filename.variant().is_some() {
        return true;
    }
    if let Some(tags) = tags
        && !filename.compatibility(tags).is_compatible()
    {
        return true;
    }
    // Remove wheels that don't match `requires-python` and can't be selected for installation.
    if !requires_python.matches_wheel_tag(filename) {
        return true;
    }

    // Filter by platform tags.

    // Naively, we'd check whether `platform_system == 'Linux'` is disjoint, or
    // `os_name == 'posix'` is disjoint, or `sys_platform == 'linux'` is disjoint (each on its
    // own sufficient to exclude linux wheels), but due to
    // `(A ∩ (B ∩ C) = ∅) => ((A ∩ B = ∅) or (A ∩ C = ∅))`
    // a single disjointness check with the intersection is sufficient, so we have one
    // constant per platform.
    let platform_tags = filename.platform_tags();

    if platform_tags.iter().all(PlatformTag::is_any) {
        return false;
    }

    // Emulated x86_64 Python on Windows ARM64 reports `ARM64` for `platform_machine` but requires
    // `win_amd64` wheels. Keep them unless concrete tags or `Requires-Python` already rejected them.
    if platform_tags.contains(&PlatformTag::WinAmd64) && !marker.is_disjoint(*WINDOWS_ARM_MARKERS) {
        return false;
    }

    if platform_tags.iter().all(PlatformTag::is_linux) {
        if platform_tags.iter().all(PlatformTag::is_arm) {
            if marker.is_disjoint(*LINUX_ARM_MARKERS) {
                return true;
            }
        } else if platform_tags.iter().all(PlatformTag::is_x86_64) {
            if marker.is_disjoint(*LINUX_X86_64_MARKERS) {
                return true;
            }
        } else if platform_tags.iter().all(PlatformTag::is_x86) {
            if marker.is_disjoint(*LINUX_X86_MARKERS) {
                return true;
            }
        } else if platform_tags.iter().all(PlatformTag::is_ppc64le) {
            if marker.is_disjoint(*LINUX_PPC64LE_MARKERS) {
                return true;
            }
        } else if platform_tags.iter().all(PlatformTag::is_ppc64) {
            if marker.is_disjoint(*LINUX_PPC64_MARKERS) {
                return true;
            }
        } else if platform_tags.iter().all(PlatformTag::is_s390x) {
            if marker.is_disjoint(*LINUX_S390X_MARKERS) {
                return true;
            }
        } else if platform_tags.iter().all(PlatformTag::is_riscv64) {
            if marker.is_disjoint(*LINUX_RISCV64_MARKERS) {
                return true;
            }
        } else if platform_tags.iter().all(PlatformTag::is_loongarch64) {
            if marker.is_disjoint(*LINUX_LOONGARCH64_MARKERS) {
                return true;
            }
        } else if platform_tags.iter().all(PlatformTag::is_armv7l) {
            if marker.is_disjoint(*LINUX_ARMV7L_MARKERS) {
                return true;
            }
        } else if platform_tags.iter().all(PlatformTag::is_armv6l) {
            if marker.is_disjoint(*LINUX_ARMV6L_MARKERS) {
                return true;
            }
        } else if marker.is_disjoint(*LINUX_MARKERS) {
            return true;
        }
    }

    if platform_tags.iter().all(PlatformTag::is_windows) {
        if platform_tags.iter().all(PlatformTag::is_arm) {
            if marker.is_disjoint(*WINDOWS_ARM_MARKERS) {
                return true;
            }
        } else if platform_tags.iter().all(PlatformTag::is_x86_64) {
            if marker.is_disjoint(*WINDOWS_X86_64_MARKERS) {
                return true;
            }
        } else if platform_tags.iter().all(PlatformTag::is_x86) {
            if marker.is_disjoint(*WINDOWS_X86_MARKERS) {
                return true;
            }
        } else if marker.is_disjoint(*WINDOWS_MARKERS) {
            return true;
        }
    }

    if platform_tags.iter().all(PlatformTag::is_macos) {
        if platform_tags.iter().all(PlatformTag::is_arm) {
            if marker.is_disjoint(*MAC_ARM_MARKERS) {
                return true;
            }
        } else if platform_tags.iter().all(PlatformTag::is_x86_64) {
            if marker.is_disjoint(*MAC_X86_64_MARKERS) {
                return true;
            }
        } else if platform_tags.iter().all(PlatformTag::is_x86) {
            if marker.is_disjoint(*MAC_X86_MARKERS) {
                return true;
            }
        } else if marker.is_disjoint(*MAC_MARKERS) {
            return true;
        }
    }

    if platform_tags.iter().all(PlatformTag::is_android) {
        if platform_tags.iter().all(PlatformTag::is_arm) {
            if marker.is_disjoint(*ANDROID_ARM_MARKERS) {
                return true;
            }
        } else if platform_tags.iter().all(PlatformTag::is_x86_64) {
            if marker.is_disjoint(*ANDROID_X86_64_MARKERS) {
                return true;
            }
        } else if platform_tags.iter().all(PlatformTag::is_x86) {
            if marker.is_disjoint(*ANDROID_X86_MARKERS) {
                return true;
            }
        } else if marker.is_disjoint(*ANDROID_MARKERS) {
            return true;
        }
    }

    if platform_tags.iter().all(PlatformTag::is_arm) {
        if marker.is_disjoint(*ARM_MARKERS) {
            return true;
        }
    }

    if platform_tags.iter().all(PlatformTag::is_x86_64) {
        if marker.is_disjoint(*X86_64_MARKERS) {
            return true;
        }
    }

    if platform_tags.iter().all(PlatformTag::is_x86) {
        if marker.is_disjoint(*X86_MARKERS) {
            return true;
        }
    }

    if platform_tags.iter().all(PlatformTag::is_ppc64le) {
        if marker.is_disjoint(*PPC64LE_MARKERS) {
            return true;
        }
    }

    if platform_tags.iter().all(PlatformTag::is_ppc64) {
        if marker.is_disjoint(*PPC64_MARKERS) {
            return true;
        }
    }

    if platform_tags.iter().all(PlatformTag::is_s390x) {
        if marker.is_disjoint(*S390X_MARKERS) {
            return true;
        }
    }

    if platform_tags.iter().all(PlatformTag::is_riscv64) {
        if marker.is_disjoint(*RISCV64_MARKERS) {
            return true;
        }
    }

    if platform_tags.iter().all(PlatformTag::is_loongarch64) {
        if marker.is_disjoint(*LOONGARCH64_MARKERS) {
            return true;
        }
    }

    if platform_tags.iter().all(PlatformTag::is_armv7l) {
        if marker.is_disjoint(*ARMV7L_MARKERS) {
            return true;
        }
    }

    if platform_tags.iter().all(PlatformTag::is_armv6l) {
        if marker.is_disjoint(*ARMV6L_MARKERS) {
            return true;
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use std::slice;

    use test_case::test_case;
    use uv_distribution_types::HashOutput;
    use uv_pep440::VersionSpecifiers;
    use uv_pep508::MarkerEnvironmentBuilder;
    use uv_warnings::anstream;

    use super::*;

    /// The disjunctions retain an impossible platform combination across decision branches.
    /// Removing the extra must still leave that combination unreachable.
    #[test]
    fn marker_reachability_checks_platform_exclusions() {
        let requires_python =
            RequiresPython::from_specifiers(">=3.8".parse().expect("valid bounds"));
        let extra: MarkerTree = "extra == 'a'".parse().expect("valid marker");
        let posix: MarkerTree = "os_name == 'posix'".parse().expect("valid marker");
        let windows: MarkerTree = "sys_platform == 'win32'".parse().expect("valid marker");
        let marker = posix.or(extra).and(windows.or(extra)).and(extra.negate());

        assert!(marker_is_unreachable(&requires_python, marker));
        assert!(!marker_is_unreachable(&requires_python, marker.or(windows)));
    }

    /// A reachable Python branch can mask incompatible platforms until the project's
    /// Python bounds eliminate it.
    #[test]
    fn marker_reachability_checks_python_bounds() {
        let python: MarkerTree = "python_full_version < '3.10'"
            .parse()
            .expect("valid marker");
        let posix: MarkerTree = "os_name == 'posix'".parse().expect("valid marker");
        let windows: MarkerTree = "sys_platform == 'win32'".parse().expect("valid marker");
        let marker = posix.or(python).and(windows.or(python));

        let requires_python =
            RequiresPython::from_specifiers(">=3.8".parse().expect("valid bounds"));
        assert!(!marker_is_unreachable(&requires_python, marker));

        let requires_python =
            RequiresPython::from_specifiers(">=3.10".parse().expect("valid bounds"));
        assert!(marker_is_unreachable(&requires_python, marker));
    }

    /// Assert a given display snapshot, stripping ANSI color codes.
    macro_rules! assert_stripped_snapshot {
        ($expr:expr, @$snapshot:literal) => {{
            let expr = format!("{}", $expr);
            let expr = format!("{}", anstream::adapter::strip_str(&expr));
            insta::assert_snapshot!(expr, @$snapshot);
        }};
    }

    /// Two sources can have the same diagnostic label after their URL queries are removed.
    #[test]
    fn selection_conflict_retains_distinct_sources() -> Result<(), Box<dyn Error>> {
        let lock: Lock = toml::from_str(
            r#"
version = 1
revision = 5
requires-python = ">=3.12"

[manifest]
requirements = [{ name = "demo" }]

[[package]]
name = "demo"
version = "1.0.0"
source = { registry = "https://example.org/simple?token=one" }

[[package]]
name = "demo"
version = "1.0.0"
source = { registry = "https://example.org/simple?token=two" }
"#,
        )?;
        let Some(LockSatisfactionError::ConflictingDependencySelections(conflict)) =
            VersionChecker::check(
                &lock,
                &BTreeMap::new(),
                &DependencyMetadata::default(),
                Constraints::default(),
                &DependencyModifiers::default(),
            )
        else {
            return Err("expected conflicting selections".into());
        };
        assert_ne!(conflict.first.source, conflict.second.source);
        assert_stripped_snapshot!(conflict, @"Locked packages `demo==1.0.0 @ registry+https://example.org/simple` and `demo==1.0.0 @ registry+https://example.org/simple` can be selected together.");
        insta::assert_debug_snapshot!(conflict, @r#"
        DependencySelectionConflict {
            first: "demo==1.0.0 @ registry+https://example.org/simple",
            second: "demo==1.0.0 @ registry+https://example.org/simple",
        }
        "#);
        Ok(())
    }

    fn marker_environment() -> MarkerEnvironment {
        MarkerEnvironment::try_from(MarkerEnvironmentBuilder {
            implementation_name: "cpython",
            implementation_version: "3.12.0",
            os_name: "posix",
            platform_machine: "arm64",
            platform_python_implementation: "CPython",
            platform_release: "23.0.0",
            platform_system: "Darwin",
            platform_version: "test",
            python_full_version: "3.12.0",
            python_version: "3.12",
            sys_platform: "darwin",
        })
        .expect("valid marker environment")
    }

    #[test]
    fn git_source_rejects_mismatched_exact_revision() -> Result<(), Box<dyn Error>> {
        let url = SafeUrl::parse(
            "https://example.com/repository?rev=0dacfd662c64cb4ceb16e6cf65a157a8b715b979#b270df1a2fb5d012294e9aaf05e7e0bab1e6a389",
        )?;
        assert_eq!(
            GitSource::from_url(&url),
            Err(GitSourceError::RevisionMismatch {
                revision: "0dacfd662c64cb4ceb16e6cf65a157a8b715b979".to_string(),
                precise: GitOid::from_str("b270df1a2fb5d012294e9aaf05e7e0bab1e6a389")?,
            })
        );

        let url = SafeUrl::parse(
            "https://example.com/repository?rev=0DACFD662C64CB4CEB16E6CF65A157A8B715B979#0dacfd662c64cb4ceb16e6cf65a157a8b715b979",
        )?;
        assert!(GitSource::from_url(&url).is_ok());

        let url = SafeUrl::parse(
            "https://example.com/repository?rev=0dacfd6#b270df1a2fb5d012294e9aaf05e7e0bab1e6a389",
        )?;
        assert!(GitSource::from_url(&url).is_ok());

        let url = SafeUrl::parse(
            "https://example.com/repository?branch=0dacfd662c64cb4ceb16e6cf65a157a8b715b979#b270df1a2fb5d012294e9aaf05e7e0bab1e6a389",
        )?;
        assert!(GitSource::from_url(&url).is_ok());

        Ok(())
    }

    #[test]
    fn hash_strategy_includes_direct_and_local_wheels() {
        let lock: Lock = toml::from_str(
            r#"
version = 1
revision = 3
requires-python = ">=3.12"

[[package]]
name = "remote"
version = "1.0.0"
source = { url = "https://example.com/remote-1.0.0-py3-none-any.whl" }
wheels = [{ filename = "remote-1.0.0-py3-none-any.whl", hash = "sha256:53a42340ae36747fb1471f9b4b7958be1f6e2e5fc234f931aafa3e454fd31dfb" }]

[[package]]
name = "local"
version = "1.0.0"
source = { path = "local-1.0.0-py3-none-any.whl" }
wheels = [{ filename = "local-1.0.0-py3-none-any.whl", hash = "sha256:53a42340ae36747fb1471f9b4b7958be1f6e2e5fc234f931aafa3e454fd31dfb" }]
"#,
        )
        .expect("valid lock");
        let root = std::env::current_dir().expect("current directory");
        let hasher = lock
            .hash_strategy(&root, &FxHashSet::default())
            .expect("valid source paths");
        let digest = HashDigest::from_str(
            "sha256:53a42340ae36747fb1471f9b4b7958be1f6e2e5fc234f931aafa3e454fd31dfb",
        )
        .expect("valid digest");
        let remote = "https://example.com/remote-1.0.0-py3-none-any.whl"
            .parse()
            .expect("valid URL");
        let local = SafeUrl::from_file_path(root.join("local-1.0.0-py3-none-any.whl"))
            .expect("valid file URL");
        let unknown = "https://example.com/unknown-1.0.0-py3-none-any.whl"
            .parse()
            .expect("valid URL");
        assert_eq!(hasher.output(), HashOutput::None);
        assert_eq!(
            hasher.expected_for_url(&remote),
            ExpectedHashes::all(slice::from_ref(&digest))
        );
        assert_eq!(
            hasher.expected_for_url(&local),
            ExpectedHashes::all(slice::from_ref(&digest))
        );
        assert_eq!(hasher.expected_for_url(&unknown), ExpectedHashes::none());
    }

    #[test]
    fn dependency_marker_preserves_parent_conflicts() {
        let requires_python = RequiresPython::from_specifiers(
            VersionSpecifiers::from_str(">=3.12").expect("valid version specifier"),
        );
        let parent = UniversalMarker::from_combined(
            MarkerTree::from_str(
                "python_full_version >= '3.12' and sys_platform == 'darwin' and extra != 'extra-1-x-foo'",
            )
            .expect("valid parent marker"),
        );
        let environment = SimplifiedMarkerTree::new(&requires_python, MarkerTree::TRUE);

        let simplified_marker =
            simplify_dependency_marker(&requires_python, environment, parent, parent);
        assert_eq!(
            simplified_marker.try_to_string().as_deref(),
            Some("extra != 'extra-1-x-foo'")
        );

        let marker = simplified_marker.into_marker(&requires_python);
        assert_eq!(
            marker.try_to_string().as_deref(),
            Some("python_full_version >= '3.12' and extra != 'extra-1-x-foo'")
        );
    }

    #[test]
    fn dependency_selection_resolves_included_groups_to_same_package() {
        let lock: Lock = toml::from_str(
            r#"
version = 1
revision = 3
requires-python = ">=3.12"

[[package]]
name = "project"
version = "0.1.0"
source = { virtual = "." }
dependencies = [{ name = "ty" }]

[package.dependency-groups]
dev = [{ name = "ty" }]
typing = [{ name = "ty" }]

[[package]]
name = "ty"
version = "1.0.0"
source = { registry = "https://example.com/simple" }
"#,
        )
        .expect("valid lock");
        let project_name = PackageName::from_str("project").expect("valid package name");
        let dependency_name = PackageName::from_str("ty").expect("valid package name");
        let dev = GroupName::from_str("dev").expect("valid group name");
        let typing = GroupName::from_str("typing").expect("valid group name");
        let marker_environment = marker_environment();

        let selection = lock
            .dependency_selection(Some(&project_name), &dependency_name, &marker_environment)
            .expect("unique project package");
        let preferred = selection.group(&dev).expect("dev dependency").package();
        let included = selection
            .group(&typing)
            .expect("typing dependency")
            .package();
        let production = selection
            .production()
            .expect("production dependency")
            .package();

        assert!(std::ptr::eq(preferred, included));
        assert!(std::ptr::eq(preferred, production));
    }

    #[test]
    fn dependency_selection_resolves_lock_manifest_requirement() {
        let lock: Lock = toml::from_str(
            r#"
version = 1
revision = 3
requires-python = ">=3.12"

[manifest]
requirements = [{ name = "ty" }]

[[package]]
name = "ty"
version = "1.0.0"
source = { registry = "https://example.com/simple" }
"#,
        )
        .expect("valid lock");
        let dependency_name = PackageName::from_str("ty").expect("valid package name");
        let marker_environment = marker_environment();

        let selection = lock
            .dependency_selection(None, &dependency_name, &marker_environment)
            .expect("unique root package");
        let root = selection.root().expect("root dependency");

        assert_eq!(root.package().name(), &dependency_name);
        assert!(selection.production().is_none());
    }

    #[test]
    fn dependency_selection_returns_any_selection_error() {
        let lock: Lock = toml::from_str(
            r#"
version = 1
revision = 3
requires-python = ">=3.12"

[[package]]
name = "project"
version = "0.1.0"
source = { virtual = "." }
dependencies = [
    { name = "ty", version = "1.0.0", source = { registry = "https://example.com/simple" } },
    { name = "ty", version = "2.0.0", source = { registry = "https://example.com/simple" } },
]

[package.dependency-groups]
dev = [
    { name = "ty", version = "1.0.0", source = { registry = "https://example.com/simple" } },
]

[[package]]
name = "ty"
version = "1.0.0"
source = { registry = "https://example.com/simple" }

[[package]]
name = "ty"
version = "2.0.0"
source = { registry = "https://example.com/simple" }
"#,
        )
        .expect("valid lock");
        let project_name = PackageName::from_str("project").expect("valid package name");
        let dependency_name = PackageName::from_str("ty").expect("valid package name");
        let marker_environment = marker_environment();

        let error = lock
            .dependency_selection(Some(&project_name), &dependency_name, &marker_environment)
            .expect_err("ambiguous production selection");
        insta::assert_snapshot!(error, @"found multiple packages matching production dependency `ty` for `project`");
    }

    #[test]
    fn missing_dependency_source_unambiguous() {
        let data = r#"
version = 1
requires-python = ">=3.12"

[[package]]
name = "a"
version = "0.1.0"
source = { registry = "https://pypi.org/simple" }
sdist = { url = "https://example.com", hash = "sha256:37dd54208da7e1cd875388217d5e00ebd4179249f90fb72437e91a35459a0ad3", size = 0 }

[[package]]
name = "b"
version = "0.1.0"
source = { registry = "https://pypi.org/simple" }
sdist = { url = "https://example.com", hash = "sha256:37dd54208da7e1cd875388217d5e00ebd4179249f90fb72437e91a35459a0ad3", size = 0 }

[[package.dependencies]]
name = "a"
version = "0.1.0"
"#;
        let result: Result<Lock, _> = toml::from_str(data);
        insta::assert_debug_snapshot!(result);
    }

    #[test]
    fn missing_dependency_version_unambiguous() {
        let data = r#"
version = 1
requires-python = ">=3.12"

[[package]]
name = "a"
version = "0.1.0"
source = { registry = "https://pypi.org/simple" }
sdist = { url = "https://example.com", hash = "sha256:37dd54208da7e1cd875388217d5e00ebd4179249f90fb72437e91a35459a0ad3", size = 0 }

[[package]]
name = "b"
version = "0.1.0"
source = { registry = "https://pypi.org/simple" }
sdist = { url = "https://example.com", hash = "sha256:37dd54208da7e1cd875388217d5e00ebd4179249f90fb72437e91a35459a0ad3", size = 0 }

[[package.dependencies]]
name = "a"
source = { registry = "https://pypi.org/simple" }
"#;
        let result: Result<Lock, _> = toml::from_str(data);
        insta::assert_debug_snapshot!(result);
    }

    #[test]
    fn missing_dependency_source_version_unambiguous() {
        let data = r#"
version = 1
requires-python = ">=3.12"

[[package]]
name = "a"
version = "0.1.0"
source = { registry = "https://pypi.org/simple" }
sdist = { url = "https://example.com", hash = "sha256:37dd54208da7e1cd875388217d5e00ebd4179249f90fb72437e91a35459a0ad3", size = 0 }

[[package]]
name = "b"
version = "0.1.0"
source = { registry = "https://pypi.org/simple" }
sdist = { url = "https://example.com", hash = "sha256:37dd54208da7e1cd875388217d5e00ebd4179249f90fb72437e91a35459a0ad3", size = 0 }

[[package.dependencies]]
name = "a"
"#;
        let result: Result<Lock, _> = toml::from_str(data);
        insta::assert_debug_snapshot!(result);
    }

    #[test]
    fn missing_dependency_source_ambiguous() {
        let data = r#"
version = 1
requires-python = ">=3.12"

[[package]]
name = "a"
version = "0.1.0"
source = { registry = "https://pypi.org/simple" }
sdist = { url = "https://example.com", hash = "sha256:37dd54208da7e1cd875388217d5e00ebd4179249f90fb72437e91a35459a0ad3", size = 0 }

[[package]]
name = "a"
version = "0.1.1"
source = { registry = "https://pypi.org/simple" }
sdist = { url = "https://example.com", hash = "sha256:37dd54208da7e1cd875388217d5e00ebd4179249f90fb72437e91a35459a0ad3", size = 0 }

[[package]]
name = "b"
version = "0.1.0"
source = { registry = "https://pypi.org/simple" }
sdist = { url = "https://example.com", hash = "sha256:37dd54208da7e1cd875388217d5e00ebd4179249f90fb72437e91a35459a0ad3", size = 0 }

[[package.dependencies]]
name = "a"
version = "0.1.0"
"#;
        let result = toml::from_str::<Lock>(data).unwrap_err();
        assert_stripped_snapshot!(result, @"Dependency `a` has missing `source` field but has more than one matching package");
    }

    #[test]
    fn missing_dependency_version_ambiguous() {
        let data = r#"
version = 1
requires-python = ">=3.12"

[[package]]
name = "a"
version = "0.1.0"
source = { registry = "https://pypi.org/simple" }
sdist = { url = "https://example.com", hash = "sha256:37dd54208da7e1cd875388217d5e00ebd4179249f90fb72437e91a35459a0ad3", size = 0 }

[[package]]
name = "a"
version = "0.1.1"
source = { registry = "https://pypi.org/simple" }
sdist = { url = "https://example.com", hash = "sha256:37dd54208da7e1cd875388217d5e00ebd4179249f90fb72437e91a35459a0ad3", size = 0 }

[[package]]
name = "b"
version = "0.1.0"
source = { registry = "https://pypi.org/simple" }
sdist = { url = "https://example.com", hash = "sha256:37dd54208da7e1cd875388217d5e00ebd4179249f90fb72437e91a35459a0ad3", size = 0 }

[[package.dependencies]]
name = "a"
source = { registry = "https://pypi.org/simple" }
"#;
        let result = toml::from_str::<Lock>(data).unwrap_err();
        assert_stripped_snapshot!(result, @"Dependency `a` has missing `version` field but has more than one matching package");
    }

    #[test]
    fn missing_package_version_registry() {
        let data = r#"
version = 1
requires-python = ">=3.12"

[[package]]
name = "a"
source = { registry = "https://pypi.org/simple" }
sdist = { url = "https://example.com", hash = "sha256:37dd54208da7e1cd875388217d5e00ebd4179249f90fb72437e91a35459a0ad3", size = 0 }
"#;
        let result = toml::from_str::<Lock>(data).unwrap_err();
        assert_stripped_snapshot!(result, @"Package `a` from a registry source has a missing `version` field");
    }

    #[test]
    fn missing_dependency_source_version_ambiguous() {
        let data = r#"
version = 1
requires-python = ">=3.12"

[[package]]
name = "a"
version = "0.1.0"
source = { registry = "https://pypi.org/simple" }
sdist = { url = "https://example.com", hash = "sha256:37dd54208da7e1cd875388217d5e00ebd4179249f90fb72437e91a35459a0ad3", size = 0 }

[[package]]
name = "a"
version = "0.1.1"
source = { registry = "https://pypi.org/simple" }
sdist = { url = "https://example.com", hash = "sha256:37dd54208da7e1cd875388217d5e00ebd4179249f90fb72437e91a35459a0ad3", size = 0 }

[[package]]
name = "b"
version = "0.1.0"
source = { registry = "https://pypi.org/simple" }
sdist = { url = "https://example.com", hash = "sha256:37dd54208da7e1cd875388217d5e00ebd4179249f90fb72437e91a35459a0ad3", size = 0 }

[[package.dependencies]]
name = "a"
"#;
        let result = toml::from_str::<Lock>(data).unwrap_err();
        assert_stripped_snapshot!(result, @"Dependency `a` has missing `source` field but has more than one matching package");
    }

    #[test]
    fn missing_dependency_version_dynamic() {
        let data = r#"
version = 1
requires-python = ">=3.12"

[[package]]
name = "a"
source = { editable = "path/to/a" }

[[package]]
name = "a"
version = "0.1.1"
source = { registry = "https://pypi.org/simple" }
sdist = { url = "https://example.com", hash = "sha256:37dd54208da7e1cd875388217d5e00ebd4179249f90fb72437e91a35459a0ad3", size = 0 }

[[package]]
name = "b"
version = "0.1.0"
source = { registry = "https://pypi.org/simple" }
sdist = { url = "https://example.com", hash = "sha256:37dd54208da7e1cd875388217d5e00ebd4179249f90fb72437e91a35459a0ad3", size = 0 }

[[package.dependencies]]
name = "a"
source = { editable = "path/to/a" }
"#;
        let result = toml::from_str::<Lock>(data);
        insta::assert_debug_snapshot!(result);
    }

    #[test_case(r#"url = "https://example.com/dependency-1.0.0-py3-none-any.whl""#; "url")]
    #[test_case(r#"path = "dependency-1.0.0-py3-none-any.whl""#; "path")]
    #[test_case(r#"filename = "dependency-1.0.0-py3-none-any.whl""#; "filename")]
    fn wheel_sources_deserialize(source: &str) {
        let wheel: Wheel = toml::from_str(source).expect("valid wheel source");
        assert_eq!(
            wheel.filename.to_string(),
            "dependency-1.0.0-py3-none-any.whl"
        );
    }

    #[test]
    fn hash_optional_missing() {
        let data = r#"
version = 1
requires-python = ">=3.12"

[[package]]
name = "anyio"
version = "4.3.0"
source = { registry = "https://pypi.org/simple" }
wheels = [{ url = "https://files.pythonhosted.org/packages/14/fd/2f20c40b45e4fb4324834aea24bd4afdf1143390242c0b33774da0e2e34f/anyio-4.3.0-py3-none-any.whl" }]
"#;
        let result: Result<Lock, _> = toml::from_str(data);
        insta::assert_debug_snapshot!(result);
    }

    #[test]
    fn hash_optional_present() {
        let data = r#"
version = 1
requires-python = ">=3.12"

[[package]]
name = "anyio"
version = "4.3.0"
source = { registry = "https://pypi.org/simple" }
wheels = [{ url = "https://files.pythonhosted.org/packages/14/fd/2f20c40b45e4fb4324834aea24bd4afdf1143390242c0b33774da0e2e34f/anyio-4.3.0-py3-none-any.whl", hash = "sha256:048e05d0f6caeed70d731f3db756d35dcc1f35747c8c403364a8332c630441b8" }]
"#;
        let result: Result<Lock, _> = toml::from_str(data);
        insta::assert_debug_snapshot!(result);
    }

    #[test]
    fn hash_required_present() {
        let data = r#"
version = 1
requires-python = ">=3.12"

[[package]]
name = "anyio"
version = "4.3.0"
source = { path = "file:///foo/bar" }
wheels = [{ url = "file:///foo/bar/anyio-4.3.0-py3-none-any.whl", hash = "sha256:048e05d0f6caeed70d731f3db756d35dcc1f35747c8c403364a8332c630441b8" }]
"#;
        let result: Result<Lock, _> = toml::from_str(data);
        insta::assert_debug_snapshot!(result);
    }

    #[test]
    fn source_direct_no_subdir() {
        let data = r#"
version = 1
requires-python = ">=3.12"

[[package]]
name = "anyio"
version = "4.3.0"
source = { url = "https://burntsushi.net" }
"#;
        let result: Result<Lock, _> = toml::from_str(data);
        insta::assert_debug_snapshot!(result);
    }

    #[test]
    fn source_direct_has_subdir() {
        let data = r#"
version = 1
requires-python = ">=3.12"

[[package]]
name = "anyio"
version = "4.3.0"
source = { url = "https://burntsushi.net", subdirectory = "wat/foo/bar" }
"#;
        let result: Result<Lock, _> = toml::from_str(data);
        insta::assert_debug_snapshot!(result);
    }

    #[test]
    fn source_directory() {
        let data = r#"
version = 1
requires-python = ">=3.12"

[[package]]
name = "anyio"
version = "4.3.0"
source = { directory = "path/to/dir" }
"#;
        let result: Result<Lock, _> = toml::from_str(data);
        insta::assert_debug_snapshot!(result);
    }

    #[test]
    fn source_editable() {
        let data = r#"
version = 1
requires-python = ">=3.12"

[[package]]
name = "anyio"
version = "4.3.0"
source = { editable = "path/to/dir" }
"#;
        let result: Result<Lock, _> = toml::from_str(data);
        insta::assert_debug_snapshot!(result);
    }

    /// Windows drive letter paths like `C:/...` should be deserialized as local path registry
    /// sources, not as URLs. The `C:` prefix must not be misinterpreted as a URL scheme.
    #[test]
    fn registry_source_windows_drive_letter() {
        let data = r#"
version = 1
requires-python = ">=3.12"

[[package]]
name = "tqdm"
version = "1000.0.0"
source = { registry = "C:/Users/user/links" }
wheels = [
    { path = "C:/Users/user/links/tqdm-1000.0.0-py3-none-any.whl" },
]
"#;
        let lock: Lock = toml::from_str(data).unwrap();
        assert_eq!(
            lock.packages[0].id.source,
            Source::Registry(RegistrySource::Path(
                Path::new("C:/Users/user/links").into()
            ))
        );
    }
}
