//! Plan the subset of extraneous distributions to uninstall after editing a project.

use rustc_hash::{FxHashMap, FxHashSet};
use tracing::debug;

use uv_configuration::Modifications;
use uv_distribution_types::{InstalledDist, Name, Resolution, ResolvedDist};
use uv_installer::{BuildSettings, Plan, PlanError, SitePackages, satisfies_locked};
use uv_lock::{Lock, Package};
use uv_normalize::{ExtraName, PackageName};
use uv_pep508::{Requirement, VersionOrUrl};
use uv_platform_tags::Tags;
use uv_pypi_types::ResolverMarkerEnvironment;

/// How to handle distributions outside the selected resolution.
#[derive(Debug)]
pub enum RemovalPolicy<'a> {
    /// Uninstall all extraneous distributions.
    Exact,
    /// Retain all extraneous distributions.
    Sufficient,
    /// Prune dependencies of the removed requirements.
    Prune {
        lock: &'a Lock,
        previous: Option<&'a Lock>,
        requirements: &'a [Requirement],
    },
}

impl From<Modifications> for RemovalPolicy<'_> {
    fn from(modifications: Modifications) -> Self {
        match modifications {
            Modifications::Exact => Self::Exact,
            Modifications::Sufficient => Self::Sufficient,
        }
    }
}

impl RemovalPolicy<'_> {
    pub(super) fn plan(
        self,
        site_packages: SitePackages,
        resolution: &Resolution,
        tags: &Tags,
        build_settings: BuildSettings<'_>,
        build: impl FnOnce(SitePackages) -> Result<Plan, PlanError>,
    ) -> Result<Plan, PlanError> {
        let (lock, previous, requirements) = match self {
            Self::Exact => return build(site_packages),
            Self::Sufficient => return Ok(keep_installed(build(site_packages)?, |_| true)),
            Self::Prune {
                lock,
                previous,
                requirements,
            } => (lock, previous, requirements),
        };
        let markers = site_packages.interpreter().to_resolver_marker_environment();
        let selected = resolution
            .distributions()
            .map(|dist| (dist.name(), dist))
            .collect();
        let installed = InstalledGraph::new(&site_packages, &selected, &markers);
        let candidates = {
            // Virtual packages and distributions with unreadable metadata can use the
            // previous lock. An absent distribution owns no installed dependencies.
            let fallback = locked_edges(previous, &markers, |package| {
                !installed.readable.contains(package.name())
                    && (package.is_virtual()
                        || site_packages
                            .get_packages(package.name())
                            .iter()
                            .any(|dist| package.version() == Some(dist.version())))
            });
            let roots = removed_roots(requirements, previous, &markers);
            reachable(roots, |state| {
                installed.edges.get(state).or_else(|| fallback.get(state))
            })
        };
        let plan = build(site_packages)?;
        if plan.extraneous.is_empty() {
            return Ok(plan);
        }

        // An unchanged wheel can still provide extras requested by other installed
        // packages. A rebuilt source tree can change its requirements at the same version.
        let replaced: FxHashSet<_> = plan
            .reinstalls
            .iter()
            .filter(|dist| {
                selected.get(dist.name()).is_none_or(|replacement| {
                    replacement.source_tree().is_some()
                        || !satisfies_locked(dist, replacement, tags, build_settings)
                })
            })
            .map(Name::name)
            .collect();
        let use_installed =
            |name: &PackageName| installed.readable.contains(name) && !replaced.contains(name);
        let declarations = lock.workspace_dependencies(&markers);
        let locked_extras = |name: &PackageName| {
            let extras = declarations.get(name)?.as_ref()?;
            (!extras.is_empty() && selected.contains_key(name)).then_some(extras)
        };
        let fallback = locked_edges(Some(lock), &markers, |package| {
            (!use_installed(package.name()) || locked_extras(package.name()).is_some())
                && selected
                    .get(package.name())
                    .and_then(|dist| dist.version())
                    .is_none_or(|version| Some(version) == package.version())
        });

        // The environment is shared by all workspace members, with their groups and
        // extras. Packages installed independently contribute their base dependencies.
        let workspace = declarations
            .iter()
            .flat_map(|(name, extras)| extras.iter().flat_map(move |extras| states(name, extras)));
        let unrelated = plan
            .extraneous
            .iter()
            .map(|dist| (dist.name().clone(), None))
            .filter(|state| !candidates.contains(state));
        let edges = |state: &State| {
            let (name, extra) = state;
            // The resolution covers selected base dependencies. For workspace extras,
            // the locked edges reflect exclusions. Independently requested extras may
            // only appear in the installed metadata.
            if selected.contains_key(name) {
                let extra = extra.as_ref()?;
                if locked_extras(name).is_some_and(|extras| extras.contains(extra)) {
                    return fallback.get(state);
                }
            }
            if use_installed(name) {
                installed.edges.get(state)
            } else {
                fallback.get(state)
            }
        };
        let incompatible = installed
            .incompatible_dependents(|state| edges(state).filter(|_| use_installed(&state.0)));
        let roots = workspace
            .chain(unrelated)
            .filter(|root| !incompatible.contains(root));
        let required = reachable(roots, edges);

        Ok(keep_installed(plan, |dist| {
            let state = (dist.name().clone(), None);
            !incompatible.contains(&state)
                && (!candidates.contains(&state) || required.contains(&state))
        }))
    }
}

/// Keep distributions matching the predicate installed by excluding them from the uninstall plan.
fn keep_installed(mut plan: Plan, keep: impl Fn(&InstalledDist) -> bool) -> Plan {
    plan.extraneous.retain(|dist| !keep(dist));
    plan
}

// A dependency on a package with extras activates its base requirements as well as
// the requirements of each requested extra.
type State = (PackageName, Option<ExtraName>);
type Graph = FxHashMap<State, Vec<State>>;

fn states<'a>(
    name: &'a PackageName,
    extras: impl IntoIterator<Item = &'a ExtraName>,
) -> impl Iterator<Item = State> {
    std::iter::once((name.clone(), None)).chain(
        extras
            .into_iter()
            .map(|extra| (name.clone(), Some(extra.clone()))),
    )
}

fn reachable<'a>(
    roots: impl IntoIterator<Item = State>,
    edges: impl Fn(&State) -> Option<&'a Vec<State>>,
) -> FxHashSet<State> {
    let mut seen = roots.into_iter().collect::<FxHashSet<_>>();
    let mut stack = seen.iter().cloned().collect::<Vec<_>>();
    while let Some(parent) = stack.pop() {
        if let Some(dependencies) = edges(&parent) {
            for dependency in dependencies {
                if seen.insert(dependency.clone()) {
                    stack.push(dependency.clone());
                }
            }
        }
    }
    seen
}

/// Collect dependency edges from lockfile packages whose requirements may be needed.
fn locked_edges(
    lock: Option<&Lock>,
    markers: &ResolverMarkerEnvironment,
    include: impl Fn(&Package) -> bool,
) -> Graph {
    let mut graph = Graph::default();
    for package in lock
        .into_iter()
        .flat_map(Lock::packages)
        .filter(|package| include(package))
    {
        if !package.fork_markers().is_empty()
            && !package
                .fork_markers()
                .iter()
                .any(|fork| fork.pep508().evaluate(markers, &[]))
        {
            continue;
        }
        for (extra, dependencies) in std::iter::once((None, package.dependencies())).chain(
            package
                .optional_dependencies()
                .iter()
                .map(|(extra, dependencies)| (Some(extra), dependencies.as_slice())),
        ) {
            for dependency in dependencies {
                if dependency.applies_to_environment(markers) {
                    graph
                        .entry((package.name().clone(), extra.cloned()))
                        .or_default()
                        .extend(states(dependency.package_name(), dependency.extra()));
                }
            }
        }
    }
    graph
}

fn removed_roots(
    requirements: &[Requirement],
    previous: Option<&Lock>,
    markers: &ResolverMarkerEnvironment,
) -> Vec<State> {
    // Resolved edges include the effects of overrides and group Python requirements.
    // Fall back to the declarations in pyproject.toml if the previous lock lacks them.
    let declarations = previous
        .map(|lock| lock.workspace_dependencies(markers))
        .unwrap_or_default();
    let mut roots = Vec::new();
    for requirement in requirements {
        match declarations.get(&requirement.name) {
            Some(Some(extras)) => roots.extend(states(&requirement.name, extras)),
            Some(None) => (),
            None => {
                if requirement.marker.without_extras().evaluate(markers, &[]) {
                    roots.extend(states(&requirement.name, &requirement.extras));
                }
            }
        }
    }
    roots
}

#[derive(Default)]
struct InstalledGraph {
    edges: Graph,
    readable: FxHashSet<PackageName>,
    incompatible: FxHashMap<State, FxHashSet<PackageName>>,
}

impl InstalledGraph {
    fn new(
        site_packages: &SitePackages,
        selected: &FxHashMap<&PackageName, &ResolvedDist>,
        markers: &ResolverMarkerEnvironment,
    ) -> Self {
        let mut installed = Self::default();
        for distribution in site_packages.iter() {
            let requirements = match distribution.read_requires_dist() {
                Ok(requirements) => requirements,
                Err(err) => {
                    debug!("Unable to read dependencies for {distribution}: {err}");
                    continue;
                }
            };
            installed.readable.insert(distribution.name().clone());
            for dependency in &requirements {
                let would_break = if let Some(VersionOrUrl::VersionSpecifier(specifier)) =
                    &dependency.version_or_url
                {
                    selected
                        .get(&dependency.name)
                        .and_then(|dist| dist.version())
                        .is_some_and(|version| !specifier.contains(version))
                        && site_packages
                            .get_packages(&dependency.name)
                            .iter()
                            .any(|dist| specifier.contains(dist.version()))
                } else {
                    false
                };
                let mut add = |extra: Option<&ExtraName>| {
                    let parent = (distribution.name().clone(), extra.cloned());
                    if would_break {
                        installed
                            .incompatible
                            .entry(parent.clone())
                            .or_default()
                            .insert(dependency.name.clone());
                    }
                    installed
                        .edges
                        .entry(parent)
                        .or_default()
                        .extend(states(&dependency.name, &dependency.extras));
                };
                // Index each requirement under the extras that can enable it. Scanning
                // Requires-Dist for each activated extra makes large extras quadratic.
                if dependency.evaluate_markers(markers, &[]) {
                    add(None);
                } else {
                    dependency.marker.visit_extras(|_, extra| {
                        if dependency.evaluate_markers(markers, std::slice::from_ref(extra)) {
                            add(Some(extra));
                        }
                    });
                }
            }
        }

        installed
    }

    /// Find packages whose installed requirements would be broken by a version
    /// change, including their dependents in the planned environment.
    fn incompatible_dependents<'a>(
        &self,
        edges: impl Fn(&State) -> Option<&'a Vec<State>>,
    ) -> FxHashSet<State> {
        if self.incompatible.is_empty() {
            return FxHashSet::default();
        }
        let mut dependents = Graph::default();
        for parent in self.edges.keys() {
            let Some(dependencies) = edges(parent) else {
                continue;
            };
            // An extra also depends on its base package.
            let base = parent.1.as_ref().map(|_| (parent.0.clone(), None));
            for dependency in dependencies.iter().chain(&base) {
                dependents
                    .entry(dependency.clone())
                    .or_default()
                    .push(parent.clone());
            }
        }
        // A broken installed pin only matters if its dependency survives exclusions.
        let roots = self
            .incompatible
            .iter()
            .filter(|(state, broken)| {
                edges(state).is_some_and(|dependencies| {
                    dependencies.iter().any(|(name, _)| broken.contains(name))
                })
            })
            .map(|(state, _)| state.clone());
        reachable(roots, |state| dependents.get(state))
    }
}
