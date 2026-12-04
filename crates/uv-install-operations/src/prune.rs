//! Plan the subset of extraneous distributions to uninstall after editing a project.

use rustc_hash::{FxHashMap, FxHashSet};
use tracing::debug;

use uv_configuration::Modifications;
use uv_distribution_types::{Name, Resolution, ResolvedDist};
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
            Self::Sufficient => {
                let mut plan = build(site_packages)?;
                plan.extraneous.clear();
                return Ok(plan);
            }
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
        let InstalledGraph {
            mut graph,
            mut readable,
            mut incompatible,
        } = InstalledGraph::new(&site_packages, &selected, &markers);

        // The previous lock describes virtual packages and can fill gaps in installed
        // metadata, but an absent distribution doesn't own any installed dependencies.
        if let Some(previous) = previous {
            add_locked(&mut graph, previous, &markers, |package, _| {
                !readable.contains(package.name())
                    && (package.is_virtual()
                        || site_packages
                            .get_packages(package.name())
                            .iter()
                            .any(|dist| package.version() == Some(dist.version())))
            });
        }

        let roots = removed_roots(requirements, previous, &markers);
        let candidates = reachable(&graph, roots);
        let mut plan = build(site_packages)?;
        if plan.extraneous.is_empty() {
            return Ok(plan);
        }

        // The resolution covers base dependencies of every selected package.
        // Installed edges also cover extras requested outside the resolution, even
        // on a reinstall of the same release. A rebuilt source tree can change its
        // requirements without changing its version.
        for dist in &plan.reinstalls {
            if selected.get(dist.name()).is_none_or(|replacement| {
                replacement.source_tree().is_some()
                    || !satisfies_locked(dist, replacement, tags, build_settings)
            }) {
                readable.remove(dist.name());
            }
        }
        let needs_edges = |name: &PackageName, extra: Option<&ExtraName>| {
            extra.is_some() || !selected.contains_key(name)
        };
        let use_installed =
            |(name, extra): &State| readable.contains(name) && needs_edges(name, extra.as_ref());
        graph.retain(|state, _| use_installed(state));
        incompatible.retain(use_installed);
        let incompatible = incompatible_dependents(&graph, incompatible);

        add_locked(&mut graph, lock, &markers, |package, extra| {
            !readable.contains(package.name())
                && needs_edges(package.name(), extra)
                && selected
                    .get(package.name())
                    .and_then(|dist| dist.version())
                    .is_none_or(|version| Some(version) == package.version())
        });

        // The environment is shared by all workspace members, with their groups and
        // extras. Packages installed independently contribute their base dependencies.
        let mut roots = Vec::new();
        for (name, extras) in lock.workspace_dependencies(&markers) {
            if let Some(extras) = extras {
                roots.extend(states(&name, &extras));
            }
        }
        for dist in &plan.extraneous {
            let state = (dist.name().clone(), None);
            if !candidates.contains(&state) {
                roots.push(state);
            }
        }
        let retained = reachable(
            &graph,
            roots
                .into_iter()
                .filter(|root| !incompatible.contains(root)),
        );
        plan.extraneous.retain(|dist| {
            let state = (dist.name().clone(), None);
            incompatible.contains(&state)
                || (candidates.contains(&state) && !retained.contains(&state))
        });
        Ok(plan)
    }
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

fn reachable(graph: &Graph, roots: impl IntoIterator<Item = State>) -> FxHashSet<State> {
    let mut seen = roots.into_iter().collect::<FxHashSet<_>>();
    let mut stack = seen.iter().cloned().collect::<Vec<_>>();
    while let Some(parent) = stack.pop() {
        if let Some(dependencies) = graph.get(&parent) {
            for dependency in dependencies {
                if seen.insert(dependency.clone()) {
                    stack.push(dependency.clone());
                }
            }
        }
    }
    seen
}

/// Add locked dependency edges for distributions without applicable installed metadata.
fn add_locked(
    graph: &mut Graph,
    lock: &Lock,
    markers: &ResolverMarkerEnvironment,
    include: impl Fn(&Package, Option<&ExtraName>) -> bool,
) {
    for package in lock.packages() {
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
            if !include(package, extra) {
                continue;
            }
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
}

/// Find packages whose installed requirements would be broken by a version change,
/// including their installed dependents.
fn incompatible_dependents(graph: &Graph, incompatible: FxHashSet<State>) -> FxHashSet<State> {
    if incompatible.is_empty() {
        return incompatible;
    }
    let mut dependents = Graph::default();
    for (parent, dependencies) in graph {
        for dependency in dependencies {
            dependents
                .entry(dependency.clone())
                .or_default()
                .push(parent.clone());
        }
    }
    reachable(&dependents, incompatible)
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

struct InstalledGraph {
    graph: Graph,
    readable: FxHashSet<PackageName>,
    incompatible: FxHashSet<State>,
}

impl InstalledGraph {
    fn new(
        site_packages: &SitePackages,
        selected: &FxHashMap<&PackageName, &ResolvedDist>,
        markers: &ResolverMarkerEnvironment,
    ) -> Self {
        let mut graph = Graph::default();
        let mut readable = FxHashSet::default();
        let mut incompatible = FxHashSet::default();
        for distribution in site_packages.iter() {
            let requirements = match distribution.read_requires_dist() {
                Ok(requirements) => requirements,
                Err(err) => {
                    debug!("Unable to read dependencies for {distribution}: {err}");
                    continue;
                }
            };
            readable.insert(distribution.name().clone());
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
                        incompatible.insert(parent.clone());
                    }
                    graph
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

        Self {
            graph,
            readable,
            incompatible,
        }
    }
}
