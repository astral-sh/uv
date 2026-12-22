//! Reuse dependency expansions across universal forks.
use std::cell::RefCell;
use std::fmt;
use std::sync::{Arc, Weak};

use indexmap::IndexSet;
use rustc_hash::{FxBuildHasher, FxHashMap};

use uv_pep440::Version;
use uv_pep508::{MarkerEnvironment, MarkerTree};
use uv_pypi_types::{ConflictItem, ConflictItemRef};

use super::{
    MetadataResponse, PubGrubDependency, PubGrubPackage, PythonRequirement, ResolverEnvironment,
};

type Checks = IndexSet<(Check, bool), FxBuildHasher>;

#[derive(Eq, Hash, PartialEq)]
enum Check {
    Python(MarkerTree),
    Marker(MarkerTree),
    Group(ConflictItem),
}

/// All fork-dependent filters used while expanding requirements. Specific
/// marker environments bypass the cache. In universal mode we can record
/// exactly which tests determined the output, in order.
pub(super) struct Applicability<'a> {
    env: &'a ResolverEnvironment,
    pub(super) python_requirement: &'a PythonRequirement,
    record: Option<&'a RefCell<Checks>>,
}

impl<'a> Applicability<'a> {
    pub(super) fn new(
        env: &'a ResolverEnvironment,
        python_requirement: &'a PythonRequirement,
    ) -> Self {
        Self {
            env,
            python_requirement,
            record: None,
        }
    }

    pub(super) fn marker_environment(&self) -> Option<&MarkerEnvironment> {
        self.env.marker_environment()
    }

    pub(super) fn excluded_by_python(&self, marker: MarkerTree) -> bool {
        self.observe(
            || Check::Python(marker),
            self.python_requirement.to_marker_tree().is_disjoint(marker),
        )
    }

    pub(super) fn included_by_marker(&self, marker: MarkerTree) -> bool {
        self.observe(
            || Check::Marker(marker),
            self.env.included_by_marker(marker),
        )
    }

    pub(super) fn included_by_group(&self, group: ConflictItemRef<'_>) -> bool {
        self.observe(
            || Check::Group(group.to_owned()),
            self.env.included_by_group(group),
        )
    }

    fn observe(&self, check: impl FnOnce() -> Check, answer: bool) -> bool {
        if let Some(record) = self.record {
            record.borrow_mut().insert((check(), answer));
        }
        answer
    }

    /// Replay in discovery order. Through the first disagreement, every
    /// check is one that ordinary expansion would also make in this fork.
    fn agrees(&self, checks: &[(Check, bool)]) -> bool {
        checks.iter().all(|(check, answer)| {
            let current = match *check {
                Check::Python(m) => self.excluded_by_python(m),
                Check::Marker(m) => self.included_by_marker(m),
                Check::Group(ref g) => self.included_by_group(g.as_ref()),
            };
            *answer == current
        })
    }
}

impl fmt::Display for Applicability<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.env.fmt(f)
    }
}

struct Expansion {
    // Keep this address reserved even if an index evicts the response.
    metadata: Weak<MetadataResponse>,
    checks: Box<[(Check, bool)]>,
    dependencies: Vec<PubGrubDependency>,
}

/// Constraints, overrides and declared conflicts are fixed for this solve.
/// Keep the last successful expansion for each package and version across forks.
#[derive(Default)]
pub(super) struct ExpansionCache {
    enabled: bool,
    entries: FxHashMap<(PubGrubPackage, Version), Expansion>,
}

impl ExpansionCache {
    pub(super) fn enable(&mut self) {
        self.enabled = true;
    }

    pub(super) fn expand<E>(
        &mut self,
        package: &PubGrubPackage,
        version: &Version,
        metadata: &Arc<MetadataResponse>,
        env: Applicability<'_>,
        compute: impl FnOnce(Applicability<'_>) -> Result<Vec<PubGrubDependency>, E>,
    ) -> Result<Vec<PubGrubDependency>, E> {
        if !self.enabled
            || env.marker_environment().is_some()
            || super::requirements::is_tracing_skipped_requirements()
        {
            return compute(env);
        }
        // The same package and version can come from different indexes.
        // Only a result computed from this metadata allocation is reusable.
        let key = (package.clone(), version.clone());
        if let Some(entry) = self.entries.get(&key)
            && entry.metadata.as_ptr() == Arc::as_ptr(metadata)
            && env.agrees(&entry.checks)
        {
            return Ok(entry.dependencies.clone());
        }

        // Record distinct checks in discovery order, then retain only the checks
        // and their answers for replay. A failed expansion leaves the entry intact.
        let checks = RefCell::new(Checks::default());
        let dependencies = compute(Applicability {
            record: Some(&checks),
            ..env
        })?;
        self.entries.insert(
            key,
            Expansion {
                metadata: Arc::downgrade(metadata),
                checks: checks.into_inner().into_iter().collect(),
                dependencies: dependencies.clone(),
            },
        );
        Ok(dependencies)
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use uv_distribution::ArchiveMetadata;
    use uv_distribution_types::RequiresPython;
    use uv_normalize::PackageName;
    use uv_pep508::MarkerEnvironmentBuilder;
    use uv_pypi_types::ResolutionMetadata;
    use uv_resolver_types::PackageNodeKind;

    use super::*;

    /// Only the last of 33 checks differs between the forks. A failed expansion
    /// must leave the previous result available until a successful replacement.
    #[test]
    fn reuse_and_replace_long_expansion() -> Result<(), Box<dyn Error>> {
        let python = PythonRequirement::from_marker_environment(
            &MarkerEnvironment::try_from(MarkerEnvironmentBuilder {
                implementation_name: "cpython",
                implementation_version: "3.12.0",
                os_name: "posix",
                platform_machine: "x86_64",
                platform_python_implementation: "CPython",
                platform_release: "",
                platform_system: "Linux",
                platform_version: "",
                python_full_version: "3.12.0",
                python_version: "3.12",
                sys_platform: "linux",
            })?,
            RequiresPython::greater_than_equal_version(&Version::new([3, 12])),
        );
        let metadata = ResolutionMetadata::parse_metadata(b"Name: demo\nVersion: 1\n")?;
        let package = PubGrubPackage::from_package(
            metadata.name.clone(),
            PackageNodeKind::Base,
            MarkerTree::TRUE,
        );
        let version = metadata.version.clone();
        let archive = ArchiveMetadata::from_metadata23(metadata);
        let first = Arc::new(MetadataResponse::Found(archive.clone()));
        let second = Arc::new(MetadataResponse::Found(archive));
        let groups = (0..33)
            .map(|i| PackageName::from_owned(format!("dep-{i}")).map(ConflictItem::from))
            .collect::<Result<Vec<_>, _>>()?;
        let all = ResolverEnvironment::universal(vec![]);
        let excluded = all
            .filter_by_group([Err(groups[32].clone())])
            .expect("valid exclusion");

        let mut cache = ExpansionCache::default();
        cache.enable();
        let mut visit = |env: &ResolverEnvironment, response: &Arc<_>, on_miss| {
            let scope = Applicability::new(env, &python);
            cache.expand(&package, &version, response, scope, |scope| {
                for group in &groups {
                    scope.included_by_group(group.as_ref());
                }
                on_miss
            })
        };

        visit(&excluded, &first, Ok(vec![]))?;
        assert_eq!(visit(&excluded, &first, Err("miss")), Ok(vec![]));
        assert_eq!(visit(&excluded, &second, Err("miss")), Err("miss"));
        assert_eq!(visit(&all, &first, Err("miss")), Err("miss"));
        assert_eq!(visit(&excluded, &first, Err("miss")), Ok(vec![]));

        visit(&all, &first, Ok(vec![]))?;
        assert_eq!(visit(&all, &first, Err("miss")), Ok(vec![]));
        assert_eq!(visit(&excluded, &first, Err("miss")), Err("miss"));
        Ok(())
    }
}
