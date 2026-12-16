use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use itertools::Itertools;
use petgraph::algo::kosaraju_scc;
use petgraph::graph::{DiGraph, NodeIndex};
use petgraph::visit::{
    EdgeFiltered, EdgeRef, IntoEdgeReferences, IntoNeighborsDirected, IntoNodeIdentifiers,
    NodeCount, Visitable,
};
use rayon::Scope;
use rayon::prelude::{IntoParallelRefIterator, ParallelIterator};
use rustc_hash::{FxHashMap, FxHashSet};
use tracing::debug;

use uv_distribution_types::{CachedDist, Edge, Name, Node, Resolution, UnresolvedDependencies};
use uv_metadata::read_flat_wheel_metadata;
use uv_normalize::PackageName;
use uv_threads::initialize_rayon_once;

use crate::installer::InstallError;

/// A schedule for installing prepared wheels in dependency order.
#[derive(Default)]
pub(crate) struct InstallOrder {
    components: Vec<Component>,
    ready: Vec<usize>,
}

struct Component {
    /// Indices in the input wheel list, in installation order.
    wheels: Vec<usize>,
    dependents: Vec<usize>,
    pending: AtomicUsize,
}

impl InstallOrder {
    /// Build a schedule if the wheels have dependencies on each other.
    pub(crate) fn new(
        wheels: &[CachedDist],
        resolution: Option<&Resolution>,
    ) -> Result<Option<Self>, InstallError> {
        let Some(resolution) = resolution.filter(|_| wheels.len() > 1) else {
            return Ok(None);
        };
        if let Some(unresolved) = resolution.unresolved_dependencies() {
            let prepared = index_wheels(wheels)?;
            let graph = wheel_dependencies(wheels, &prepared, unresolved);
            return Ok((graph.edge_count() > 0)
                .then(|| Self::from_graph(wheels, &graph, |node| Some(node.index()))));
        }

        let graph = resolution.graph();
        // Like an edge from the root, `Edge::Dev` records a request to install a package.
        // For example, a group can request a plugin that depends on the project. Treating
        // the plugin as a dependency of the project would create a false cycle. The plugin
        // still installs after its own dependencies, including those from selected extras.
        let dependency_graph = EdgeFiltered::from_fn(graph, |edge| match edge.weight() {
            Edge::Prod | Edge::Optional(_) => !matches!(graph[edge.source()], Node::Root),
            Edge::Dev(_) => false,
        });
        if dependency_graph.edge_references().next().is_none() {
            return Ok(None);
        }

        let mut prepared = index_wheels(wheels)?;
        let order = Self::from_graph(wheels, &dependency_graph, |node| match &graph[node] {
            Node::Dist { dist, .. } => prepared.remove(dist.name()),
            Node::Root | Node::Excluded { .. } => None,
        });
        if let Some(name) = prepared.into_keys().min() {
            return Err(InstallError::MissingFromResolution(name.clone()));
        }
        Ok(Some(order))
    }

    fn from_graph<G>(
        wheels: &[CachedDist],
        graph: G,
        mut wheel_index: impl FnMut(NodeIndex) -> Option<usize>,
    ) -> Self
    where
        G: IntoNeighborsDirected<NodeId = NodeIndex> + IntoNodeIdentifiers + Visitable + NodeCount,
    {
        // Kosaraju's iterative traversal returns strongly connected components with dependencies
        // first. An edge within the current component has no entry in `component_by_node` yet.
        let mut order = Self::default();
        let mut component_by_node = vec![None; graph.node_count()];
        for nodes in kosaraju_scc(graph) {
            let members = nodes
                .iter()
                .copied()
                .filter_map(&mut wheel_index)
                .sorted_unstable_by_key(|&wheel| wheels[wheel].name())
                .collect::<Vec<_>>();
            let dependencies = nodes
                .iter()
                .flat_map(|&node| graph.neighbors(node))
                .filter_map(|dependency| component_by_node[dependency.index()])
                .sorted_unstable()
                .dedup()
                .collect::<Vec<_>>();

            // Preserve paths through installed and excluded packages. An empty component only
            // needs a task when it joins multiple dependencies.
            let component = if members.is_empty() && dependencies.len() <= 1 {
                dependencies.first().copied()
            } else {
                Some(order.push(members, &dependencies))
            };
            for node in nodes {
                component_by_node[node.index()] = component;
            }
        }

        order
    }

    fn push(&mut self, wheels: Vec<usize>, dependencies: &[usize]) -> usize {
        let index = self.components.len();
        if dependencies.is_empty() {
            self.ready.push(index);
        }
        for &dependency in dependencies {
            self.components[dependency].dependents.push(index);
        }
        self.components.push(Component {
            wheels,
            dependents: Vec::new(),
            pending: AtomicUsize::new(dependencies.len()),
        });
        index
    }

    /// Release each component as its last dependency finishes.
    pub(crate) fn install<E: Send + Sync>(
        self,
        install: impl Fn(usize) -> Result<(), E> + Sync,
    ) -> Result<(), E> {
        let error = OnceLock::new();
        rayon::scope(|scope| {
            for &index in &self.ready {
                self.spawn(scope, index, &install, &error);
            }
        });
        error.into_inner().map_or(Ok(()), Err)
    }

    fn spawn<'scope, E: Send + Sync>(
        &'scope self,
        scope: &Scope<'scope>,
        index: usize,
        install: &'scope (impl Fn(usize) -> Result<(), E> + Sync),
        error: &'scope OnceLock<E>,
    ) {
        scope.spawn(move |scope| {
            let component = &self.components[index];
            for &wheel in &component.wheels {
                if error.get().is_some() {
                    return;
                }
                if let Err(err) = install(wheel) {
                    let _ = error.set(err);
                    return;
                }
            }
            for &dependent in &component.dependents {
                if self.components[dependent]
                    .pending
                    .fetch_sub(1, Ordering::AcqRel)
                    == 1
                {
                    self.spawn(scope, dependent, install, error);
                }
            }
        });
    }
}

fn index_wheels(wheels: &[CachedDist]) -> Result<FxHashMap<&PackageName, usize>, InstallError> {
    let mut prepared = FxHashMap::default();
    for (index, wheel) in wheels.iter().enumerate() {
        if prepared.insert(wheel.name(), index).is_some() {
            return Err(InstallError::DuplicateWheel(wheel.name().clone()));
        }
    }
    Ok(prepared)
}

/// Direct-only installs skip dependency resolution. Use the requirements of the prepared
/// wheels to order this batch without adding packages or changing any selected versions.
fn wheel_dependencies(
    wheels: &[CachedDist],
    prepared: &FxHashMap<&PackageName, usize>,
    unresolved: &UnresolvedDependencies,
) -> DiGraph<(), ()> {
    initialize_rayon_once();
    let requirements = wheels
        .par_iter()
        .map(|wheel| {
            // Direct-only installs do not require valid dependency metadata.
            read_flat_wheel_metadata(wheel.filename(), wheel.path())
                .map(|metadata| metadata.requires_dist)
                .unwrap_or_else(|err| {
                    debug!(
                        "Ignoring dependencies of `{}` for installation order: {err}",
                        wheel.filename()
                    );
                    Box::default()
                })
        })
        .collect::<Vec<_>>();

    // Each wheel contributes its base requirements. An extra can be requested directly
    // or by another wheel. For example, `app` can require `lib[feature]` even if the
    // requirements file lists only `lib` and `app`.
    let mut graph = DiGraph::with_capacity(wheels.len(), wheels.len());
    let mut pending = wheels
        .iter()
        .map(|_| (graph.add_node(()), None))
        .collect::<Vec<_>>();
    pending.extend(
        unresolved
            .extras
            .iter()
            .filter_map(|(name, extra)| Some((NodeIndex::new(*prepared.get(name)?), Some(extra)))),
    );

    // Extras can request each other, including on the same wheel.
    let mut seen = FxHashSet::default();
    while let Some((node, extra)) = pending.pop() {
        if let Some(extra) = extra
            && !seen.insert((node, extra))
        {
            continue;
        }
        for requirement in &requirements[node.index()] {
            let Some(&dependency) = prepared.get(&requirement.name) else {
                continue;
            };
            if !requirement
                .marker
                .for_dependency_extra(extra)
                .evaluate(&unresolved.markers, &[])
            {
                continue;
            }
            let dependency = NodeIndex::new(dependency);
            if dependency != node {
                graph.add_edge(node, dependency, ());
            }
            pending.extend(
                requirement
                    .extras
                    .iter()
                    .map(|extra| (dependency, Some(extra))),
            );
        }
    }
    graph
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::path::PathBuf;
    use std::str::FromStr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Mutex, mpsc};
    use std::time::Duration;

    use petgraph::graph::DiGraph;
    use rayon::ThreadPoolBuilder;

    use uv_cache_info::CacheInfo;
    use uv_distribution_filename::WheelFilename;
    use uv_distribution_types::{CachedDist, Dist, Edge, Node, Resolution, ResolvedDist};
    use uv_pep508::Pep508Url;
    use uv_pypi_types::{HashDigests, VerbatimParsedUrl};

    use super::InstallOrder;

    /// A frozen lockfile can have a long dependency path with only its endpoints to install.
    #[test]
    fn deep_dependency_path() -> anyhow::Result<()> {
        fn wheel(name: &str) -> anyhow::Result<(CachedDist, Node)> {
            let filename = format!("{name}-1.0-py3-none-any.whl");
            let url = format!("https://example.org/{filename}");
            let dist = Dist::from_url(name.parse()?, VerbatimParsedUrl::parse_url(&url, None)?)?;
            let wheel = CachedDist::from_remote(
                dist.clone(),
                WheelFilename::from_str(&filename)?,
                HashDigests::empty(),
                CacheInfo::default(),
                None,
                PathBuf::new().into_boxed_path(),
            );
            let node = Node::Dist {
                dist: ResolvedDist::Installable {
                    dist: Arc::new(dist),
                    version: None,
                },
                hashes: HashDigests::empty(),
            };
            Ok((wheel, node))
        }

        let (app, app_node) = wheel("app")?;
        let (base, base_node) = wheel("base")?;
        let mut graph = DiGraph::new();
        let mut parent = graph.add_node(app_node);
        for index in 0..16_000 {
            let node = graph.add_node(Node::Excluded {
                name: format!("bridge-{index}").parse()?,
                version: None,
            });
            graph.add_edge(parent, node, Edge::Prod);
            parent = node;
        }
        let dependency = graph.add_node(base_node);
        graph.add_edge(parent, dependency, Edge::Prod);

        let order = InstallOrder::new(&[app, base], Some(&Resolution::new(graph)))?
            .expect("the wheels have a dependency path");
        assert_eq!(order.components.len(), 2);
        let installed = Mutex::new(Vec::new());
        order.install(|wheel| {
            installed
                .lock()
                .expect("lock should be available")
                .push(wheel);
            Ok::<_, Infallible>(())
        })?;
        assert_eq!(installed.into_inner()?, [1, 0]);
        Ok(())
    }

    #[test]
    fn ready_dependent_can_run_while_unrelated_wheel_is_installing() {
        let mut order = InstallOrder::default();
        let dependency = order.push(vec![0], &[]);
        order.push(vec![1], &[]);
        order.push(vec![2], &[dependency]);
        let (sender, receiver) = mpsc::channel();
        let receiver = Mutex::new(receiver);
        let pool = ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .expect("thread pool should be available");

        pool.install(|| {
            order.install(|wheel| {
                if wheel == 1 {
                    receiver
                        .lock()
                        .expect("receiver should be available")
                        .recv_timeout(Duration::from_secs(10))?;
                } else if wheel == 2 {
                    sender.send(()).expect("receiver should be available");
                }
                Ok::<(), mpsc::RecvTimeoutError>(())
            })
        })
        .expect("independent wheels should not block each other");
    }

    #[test]
    fn failure_stops_the_cycle_and_its_dependents() {
        let mut order = InstallOrder::default();
        let cycle = order.push(vec![0, 1], &[]);
        order.push(vec![2], &[cycle]);
        let attempts = AtomicUsize::new(0);
        let result = order.install(|wheel| {
            attempts.fetch_add(1, Ordering::Relaxed);
            Err(wheel)
        });
        assert_eq!(result, Err(0));
        assert_eq!(attempts.into_inner(), 1);
    }
}
