use std::sync::Arc;

use rustc_hash::{FxHashMap, FxHashSet};

use uv_distribution_types::{RequirementSource, ResolutionRecorder};
use uv_normalize::PackageName;
use uv_pep440::Version;
use uv_pep508::MarkerTree;

use crate::manifest::requirement_owner;
use crate::universal_marker::{ConflictMarker, UniversalMarker};
use crate::{DependencyMode, Manifest, ResolverEnvironment};

/// A set of package versions that are permitted, even if they're marked as yanked by the
/// relevant index.
#[derive(Debug, Default, Clone)]
pub struct AllowedYanks {
    versions: Arc<FxHashMap<PackageName, FxHashSet<Version>>>,
    scoped: Arc<FxHashMap<PackageName, Vec<(UniversalMarker, Version)>>>,
    recorder: Option<ResolutionRecorder>,
}

impl AllowedYanks {
    pub fn from_manifest(
        manifest: &Manifest,
        env: &ResolverEnvironment,
        dependencies: DependencyMode,
    ) -> Self {
        let mut allowed_yanks = FxHashMap::<PackageName, FxHashSet<Version>>::default();
        let mut scoped = FxHashMap::<PackageName, Vec<(UniversalMarker, Version)>>::default();

        // Allow yanks for any pinned input requirements.
        for (owner, requirement) in
            manifest.candidate_selection_requirements_with_owner(env, dependencies)
        {
            let RequirementSource::Registry {
                specifier,
                conflict,
                ..
            } = &requirement.source
            else {
                continue;
            };
            let [specifier] = specifier.as_ref() else {
                continue;
            };
            if matches!(
                specifier.operator(),
                uv_pep440::Operator::Equal | uv_pep440::Operator::ExactEqual
            ) {
                let version = specifier.version().clone();
                allowed_yanks
                    .entry(requirement.name.clone())
                    .or_default()
                    .insert(version.clone());

                let owner = owner.or_else(|| requirement_owner(&requirement));
                let mut marker = UniversalMarker::from_package_marker(owner, requirement.marker);
                if let Some(scope_conflict) = requirement.scope.conflict_item() {
                    marker.and(UniversalMarker::new(
                        MarkerTree::TRUE,
                        ConflictMarker::from_conflict_item(&scope_conflict),
                    ));
                }
                if let Some(source_conflict) = conflict {
                    marker.and(UniversalMarker::new(
                        MarkerTree::TRUE,
                        ConflictMarker::from_conflict_item(source_conflict),
                    ));
                }

                let entries = scoped.entry(requirement.name.clone()).or_default();
                let entry = (marker, version);
                if !entries.contains(&entry) {
                    entries.push(entry);
                }
            }
        }

        // Allow yanks for any packages that are already pinned in the lockfile.
        for (name, entries) in manifest.preferences.iter() {
            let versions = allowed_yanks.entry(name.clone()).or_default();
            let scoped_entries = scoped.entry(name.clone()).or_default();
            for (marker, _index, version) in entries {
                versions.insert(version.clone());
                let entry = (*marker, version.clone());
                if !scoped_entries.contains(&entry) {
                    scoped_entries.push(entry);
                }
            }
        }

        Self {
            versions: Arc::new(allowed_yanks),
            scoped: Arc::new(scoped),
            recorder: manifest.recorder.clone(),
        }
    }

    /// Returns `true` if the package-version is allowed, even if it's marked as yanked.
    pub(crate) fn contains(&self, package_name: &PackageName, version: &Version) -> bool {
        if let Some(recorder) = &self.recorder {
            recorder.candidate_policy(package_name);
        }
        self.versions
            .get(package_name)
            .is_some_and(|versions| versions.contains(version))
    }

    /// Returns `true` if the package-version is explicitly allowed in the given resolver fork.
    pub(crate) fn contains_in_env(
        &self,
        package_name: &PackageName,
        version: &Version,
        env: &ResolverEnvironment,
    ) -> bool {
        if let Some(recorder) = &self.recorder {
            recorder.candidate_policy(package_name);
        }
        let Some(entries) = self.scoped.get(package_name) else {
            return false;
        };
        let env_marker = env.try_universal_markers();
        entries.iter().any(|(marker, allowed)| {
            allowed == version
                && match env_marker {
                    Some(env_marker) => !env_marker.is_disjoint(*marker),
                    None => env
                        .marker_environment()
                        .is_none_or(|marker_env| marker.pep508().evaluate(marker_env, &[])),
                }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use uv_distribution_types::{Requirement, RequirementScope};
    use uv_normalize::{ExtraName, GroupName, PackageName};
    use uv_pep440::Version;
    use uv_pep508::{MarkerEnvironment, MarkerEnvironmentBuilder, MarkerTree};
    use uv_pypi_types::{ConflictItem, ResolverMarkerEnvironment, VerbatimParsedUrl};
    use uv_types::RequestedRequirements;

    use crate::preferences::PreferenceSource;
    use crate::{DependencyMode, Manifest, Preferences, ResolverEnvironment};

    use super::*;

    fn darwin_marker_env() -> ResolverMarkerEnvironment {
        ResolverMarkerEnvironment::from(
            MarkerEnvironment::try_from(MarkerEnvironmentBuilder {
                implementation_name: "cpython",
                implementation_version: "3.12.0",
                os_name: "posix",
                platform_machine: "arm64",
                platform_python_implementation: "CPython",
                platform_release: "23.0.0",
                platform_system: "Darwin",
                platform_version: "Darwin Kernel Version 23.0.0",
                python_full_version: "3.12.0",
                python_version: "3.12",
                sys_platform: "darwin",
            })
            .unwrap(),
        )
    }

    fn package_name(name: &str) -> PackageName {
        PackageName::from_str(name).unwrap()
    }

    fn parse_version(version: &str) -> Version {
        Version::from_str(version).unwrap()
    }

    fn parse_requirement(specifier: &str) -> Requirement {
        uv_pep508::Requirement::<VerbatimParsedUrl>::from_str(specifier)
            .unwrap()
            .into()
    }

    #[test]
    fn allows_yank_only_in_matching_marker_fork() {
        let root_env = ResolverEnvironment::universal(vec![]);
        let win32_marker: MarkerTree = "sys_platform == 'win32'".parse().unwrap();
        let win32_env = root_env.narrow_environment(win32_marker);
        let non_win32_env = root_env.narrow_environment(win32_marker.negate());

        let manifest = Manifest::simple(vec![parse_requirement(
            "pkg-c==2.0.0; sys_platform == 'win32'",
        )]);
        let yanks = AllowedYanks::from_manifest(&manifest, &root_env, DependencyMode::Transitive);

        assert!(yanks.contains(&package_name("pkg-c"), &parse_version("2.0.0")));
        assert!(yanks.contains_in_env(&package_name("pkg-c"), &parse_version("2.0.0"), &win32_env));
        assert!(!yanks.contains_in_env(
            &package_name("pkg-c"),
            &parse_version("2.0.0"),
            &non_win32_env,
        ));
        assert!(!yanks.contains_in_env(
            &package_name("pkg-c"),
            &parse_version("2.0.0"),
            &ResolverEnvironment::specific(darwin_marker_env()),
        ));
    }

    #[test]
    fn allows_yank_only_in_matching_conflicting_extra_fork() {
        let root_env = ResolverEnvironment::universal(vec![]);
        let extra_a =
            ConflictItem::from((package_name("app"), ExtraName::from_str("extra-a").unwrap()));
        let extra_b =
            ConflictItem::from((package_name("app"), ExtraName::from_str("extra-b").unwrap()));
        let fork_a = root_env
            .filter_by_group([Ok(extra_a.clone()), Err(extra_b.clone())])
            .unwrap();
        let fork_b = root_env
            .filter_by_group([Err(extra_a), Ok(extra_b)])
            .unwrap();

        let lookahead = RequestedRequirements::new(
            package_name("app"),
            parse_version("0.1.0"),
            Box::new([
                ExtraName::from_str("extra-a").unwrap(),
                ExtraName::from_str("extra-b").unwrap(),
            ]),
            Box::new([parse_requirement("pkg-c==2.0.0; extra == 'extra-b'")]),
            true,
        );
        let manifest = Manifest::simple(vec![]).with_lookaheads(vec![lookahead]);
        let yanks = AllowedYanks::from_manifest(&manifest, &root_env, DependencyMode::Transitive);

        assert!(yanks.contains(&package_name("pkg-c"), &parse_version("2.0.0")));
        assert!(!yanks.contains_in_env(&package_name("pkg-c"), &parse_version("2.0.0"), &fork_a));
        assert!(yanks.contains_in_env(&package_name("pkg-c"), &parse_version("2.0.0"), &fork_b));
    }

    #[test]
    fn allows_yank_only_in_matching_conflicting_group_fork() {
        let root_env = ResolverEnvironment::universal(vec![]);
        let group_a =
            ConflictItem::from((package_name("app"), GroupName::from_str("group-a").unwrap()));
        let group_b_name = GroupName::from_str("group-b").unwrap();
        let group_b = ConflictItem::from((package_name("app"), group_b_name.clone()));
        let fork_a = root_env
            .filter_by_group([Ok(group_a.clone()), Err(group_b.clone())])
            .unwrap();
        let fork_b = root_env
            .filter_by_group([Err(group_a), Ok(group_b)])
            .unwrap();

        let mut pinned = parse_requirement("pkg-c==2.0.0");
        pinned.scope = RequirementScope::Group {
            package: package_name("app"),
            group: group_b_name,
        };
        let manifest = Manifest::simple(vec![pinned]);
        let yanks = AllowedYanks::from_manifest(&manifest, &root_env, DependencyMode::Transitive);

        assert!(yanks.contains(&package_name("pkg-c"), &parse_version("2.0.0")));
        assert!(!yanks.contains_in_env(&package_name("pkg-c"), &parse_version("2.0.0"), &fork_a));
        assert!(yanks.contains_in_env(&package_name("pkg-c"), &parse_version("2.0.0"), &fork_b));
    }

    #[test]
    fn allows_yank_from_preferences_only_in_matching_fork() {
        let root_env = ResolverEnvironment::universal(vec![]);
        let win32_marker: MarkerTree = "sys_platform == 'win32'".parse().unwrap();
        let win32_env = root_env.narrow_environment(win32_marker);
        let non_win32_env = root_env.narrow_environment(win32_marker.negate());

        let mut preferences = Preferences::default();
        preferences.insert(
            package_name("pkg-c"),
            None,
            UniversalMarker::from_package_marker(None, win32_marker),
            parse_version("2.0.0"),
            PreferenceSource::Lock,
        );
        let mut manifest = Manifest::simple(vec![]);
        manifest.preferences = preferences;
        let yanks = AllowedYanks::from_manifest(&manifest, &root_env, DependencyMode::Transitive);

        assert!(yanks.contains_in_env(&package_name("pkg-c"), &parse_version("2.0.0"), &win32_env));
        assert!(!yanks.contains_in_env(
            &package_name("pkg-c"),
            &parse_version("2.0.0"),
            &non_win32_env,
        ));
        assert!(!yanks.contains_in_env(
            &package_name("pkg-c"),
            &parse_version("2.0.0"),
            &ResolverEnvironment::specific(darwin_marker_env()),
        ));
    }
}
