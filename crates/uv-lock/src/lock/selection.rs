//! Determine which locked packages and extras are reachable from a selection of roots.

use std::collections::VecDeque;
use std::mem;

use either::Either;
use itertools::Itertools;
use petgraph::algo::kosaraju_scc;
use petgraph::graph::{EdgeIndex, NodeIndex};
use petgraph::prelude::EdgeRef;
use petgraph::{Direction, Graph};
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};

use uv_configuration::{DependencyGroupsWithDefaults, ExtrasSpecificationWithDefaults};
use uv_normalize::{ExtraName, GroupName, PackageName};
use uv_pep508::{ExtraOperator, MarkerEnvironment, MarkerExpression, MarkerTree, MarkerValueExtra};
use uv_pypi_types::{ConflictItem, ConflictKind, ConflictSet, Conflicts};

use uv_resolver_types::universal_marker::{ActivatedConflictItems, encode_conflict_item};
use uv_resolver_types::{ConflictMarker, UniversalMarker};

use crate::lock::{LockErrorKind, PackageIndex};
use crate::{Installable, InstallableRootKind, Lock, LockError, Package};

/// The candidate edges for a selection, before evaluating conflict markers.
pub(super) struct SelectionGraph<'lock> {
    pub(super) graph: Graph<Node<'lock>, Edge<'lock>>,
    pub(super) root: NodeIndex,
    pub(super) activated_items: FxHashSet<ConflictItem>,
}

impl<'lock> SelectionGraph<'lock> {
    /// Collect the dependencies of selected roots, including every possible conflict fork.
    pub(super) fn from_target(
        target: &(impl Installable<'lock> + ?Sized),
        prune: &[PackageName],
        extras: &ExtrasSpecificationWithDefaults,
        groups: &DependencyGroupsWithDefaults,
    ) -> Result<Self, LockError> {
        let roots = target
            .roots()
            .map(|root| (root, InstallableRootKind::Production))
            .chain(
                target
                    .group_root(groups)
                    .map(|root| (root, InstallableRootKind::DependencyGroups)),
            )
            .filter(|(name, _)| !prune.contains(name))
            .map(|(name, kind)| Ok((target.lock().find_root(name)?, kind)))
            .collect::<Result<Vec<_>, LockError>>()?;
        Ok(Self::from_roots(
            target.lock(),
            roots,
            true,
            prune,
            extras,
            groups.prod(),
            |package, group| target.includes_group(package, group, groups),
        ))
    }

    /// Include only the given packages when materializing a subgraph of a lock.
    pub(super) fn from_roots(
        lock: &'lock Lock,
        roots: impl IntoIterator<Item = (&'lock Package, InstallableRootKind)>,
        include_manifest: bool,
        prune: &[PackageName],
        extras: &ExtrasSpecificationWithDefaults,
        prod: bool,
        includes_group: impl Fn(Option<&PackageName>, &GroupName) -> bool,
    ) -> Self {
        let size_guess = lock.packages.len();
        let mut graph = Graph::<Node<'lock>, Edge<'lock>>::with_capacity(size_guess, size_guess);
        let mut node_by_package = vec![None; size_guess];

        let mut queue: VecDeque<(PackageIndex, Option<&ExtraName>)> = VecDeque::new();
        let mut seen = FxHashSet::default();
        let mut activated_items = FxHashSet::default();

        let root = graph.add_node(Node::Root);

        // Add the workspace packages and any additional dependency-group roots to the queue.
        for (dist, root_kind) in roots {
            if root_kind == InstallableRootKind::Production && prod {
                // Track the activated package in the list of known conflicts.
                activated_items.insert(ConflictItem::from(dist.id.name.clone()));

                let package_index = lock.by_id[&dist.id];

                // Add the workspace package to the graph.
                let index = *node_by_package[package_index.0]
                    .get_or_insert_with(|| graph.add_node(Node::Package(dist)));
                graph.add_edge(
                    root,
                    index,
                    Edge::Prod {
                        marker: MarkerTree::TRUE,
                        dep_extras: Vec::new(),
                    },
                );

                // Push its dependencies on the queue.
                queue.push_back((package_index, None));
                for extra in dist
                    .optional_dependencies
                    .keys()
                    .filter(|extra| extras.contains(extra))
                {
                    queue.push_back((package_index, Some(extra)));
                    activated_items
                        .insert(ConflictItem::from((dist.id.name.clone(), extra.clone())));
                }
            }

            // Add any development dependencies.
            for (group, dependencies) in dist
                .dependency_groups
                .iter()
                .filter(|(group, _)| includes_group(Some(&dist.id.name), group))
            {
                // Empty selected groups still participate in conflicts.
                activated_items.insert(ConflictItem::from((dist.id.name.clone(), group.clone())));

                for dep in dependencies {
                    if prune.contains(&dep.package_id.name) {
                        continue;
                    }

                    let dep_dist = lock.package(dep.index);

                    // Add the dependency to the graph.
                    let dep_index = *node_by_package[dep.index.0]
                        .get_or_insert_with(|| graph.add_node(Node::Package(dep_dist)));

                    // Add an edge from the root. Development dependencies may be installed without
                    // installing the workspace package itself (which can never have markers on it
                    // anyway), so they're directly connected to the root.
                    graph.add_edge(
                        root,
                        dep_index,
                        Edge::Prod {
                            marker: dep.simplified_marker.as_simplified_marker_tree(),
                            dep_extras: dep.extra.iter().collect(),
                        },
                    );

                    // Push its dependencies on the queue.
                    if seen.insert((dep.index, None)) {
                        queue.push_back((dep.index, None));
                    }
                    for extra in &dep.extra {
                        if seen.insert((dep.index, Some(extra))) {
                            queue.push_back((dep.index, Some(extra)));
                        }
                    }
                }
            }
        }

        if include_manifest {
            // Add requirements that are exclusive to the workspace root (e.g., dependency groups in
            // non-project workspace roots).
            let root_requirements = lock
                .requirements()
                .iter()
                .chain(
                    lock.dependency_groups()
                        .iter()
                        .filter(|(group, _)| includes_group(None, group))
                        .flat_map(|(group, deps)| {
                            activated_items.insert(ConflictItem::from(group.clone()));
                            deps
                        }),
                )
                .filter(|dep| !prune.contains(&dep.name))
                .collect::<Vec<_>>();

            // Index the lockfile by package name, to avoid making multiple passes over the lockfile.
            if !root_requirements.is_empty() {
                let by_name: FxHashMap<_, Vec<_>> = {
                    let names = root_requirements
                        .iter()
                        .map(|dep| &dep.name)
                        .collect::<FxHashSet<_>>();
                    lock.packages().iter().fold(
                        FxHashMap::with_capacity_and_hasher(size_guess, FxBuildHasher),
                        |mut map, package| {
                            if names.contains(&package.id.name) {
                                map.entry(&package.id.name).or_default().push(package);
                            }
                            map
                        },
                    )
                };

                for requirement in root_requirements {
                    for dist in by_name.get(&requirement.name).into_iter().flatten() {
                        // Determine whether this entry is relevant for the requirement by
                        // intersecting and simplifying the markers.
                        let Some(marker) = lock.root_requirement_marker(requirement, dist) else {
                            continue;
                        };
                        let package_index = lock.by_id[&dist.id];

                        // Add the dependency to the graph and get its index.
                        let dep_index = *node_by_package[package_index.0]
                            .get_or_insert_with(|| graph.add_node(Node::Package(dist)));

                        // Add an edge from the root.
                        graph.add_edge(
                            root,
                            dep_index,
                            Edge::Prod {
                                marker,
                                dep_extras: requirement.extras.iter().collect(),
                            },
                        );

                        // Push its dependencies on the queue.
                        if seen.insert((package_index, None)) {
                            queue.push_back((package_index, None));
                        }
                        for extra in &requirement.extras {
                            if seen.insert((package_index, Some(extra))) {
                                queue.push_back((package_index, Some(extra)));
                            }
                        }
                    }
                }
            }
        }

        // Traverse each package's regular and requested optional dependencies separately.
        while let Some((package_index, extra)) = queue.pop_front() {
            let index = node_by_package[package_index.0].expect("queued package has a graph node");
            let package = lock.package(package_index);

            let deps = if let Some(extra) = extra {
                Either::Left(
                    package
                        .optional_dependencies
                        .get(extra)
                        .into_iter()
                        .flatten(),
                )
            } else {
                Either::Right(package.dependencies.iter())
            };

            for dep in deps {
                if prune.contains(&dep.package_id.name) {
                    continue;
                }

                let dep_dist = lock.package(dep.index);

                // Add the dependency to the graph.
                let dep_index = *node_by_package[dep.index.0]
                    .get_or_insert_with(|| graph.add_node(Node::Package(dep_dist)));

                let dep_extras = dep.extra.iter().collect::<Vec<_>>();
                graph.add_edge(
                    index,
                    dep_index,
                    if let Some(extra) = extra {
                        Edge::Optional {
                            extra,
                            marker: dep.simplified_marker.as_simplified_marker_tree(),
                            dep_extras,
                        }
                    } else {
                        Edge::Prod {
                            marker: dep.simplified_marker.as_simplified_marker_tree(),
                            dep_extras,
                        }
                    },
                );

                // Push its dependencies on the queue.
                if seen.insert((dep.index, None)) {
                    queue.push_back((dep.index, None));
                }
                for extra in &dep.extra {
                    if seen.insert((dep.index, Some(extra))) {
                        queue.push_back((dep.index, Some(extra)));
                    }
                }
            }
        }

        Self {
            graph,
            root,
            activated_items,
        }
    }

    /// Resolve all conflict markers in the same environment before installing any dependencies.
    pub(super) fn activate(
        &self,
        conflicts: &Conflicts,
        environment: &MarkerEnvironment,
    ) -> Result<ActivatedConflictItems, LockError> {
        let resolution =
            ConflictResolution::solve(&self.graph, self.root, &self.activated_items, conflicts);
        let applies = |marker: MarkerTree| marker.evaluate(environment, &[]);
        resolution.validate(conflicts, applies)?;
        let mut activated = Vec::new();
        for (item, &index) in &resolution.variables.by_item {
            let (lower, upper) = resolution.bounds[index];
            if applies(lower) {
                activated.push(item);
            } else if applies(upper) {
                return Err(LockErrorKind::UnresolvedInstallConflict.into());
            }
        }
        Ok(activated.into_iter().collect())
    }

    /// Return the conditions under which each edge can occur in a tree of conflicting alternatives.
    ///
    /// A tree can request both sides of a conflict (e.g., with `--all-groups`). Keep each
    /// choice symbolic while following indirect requests. In particular, an extra requested
    /// along one fork must not affect siblings on an incompatible fork.
    pub(super) fn alternative_markers(&self, lock: &Lock) -> Vec<UniversalMarker> {
        let conflicts = lock.conflicts();
        let (variables, mut solver) = SymbolicReachability::from_graph(
            &self.graph,
            self.root,
            &self.activated_items,
            conflicts,
        );
        solver.solve(&variables);

        let items = conflicts.iter().flat_map(ConflictSet::iter);
        let mut bounds = ActivationBounds::new(&solver.activations, &variables);
        bounds
            .choices
            .extend(items.clone().map(|item| variables.by_item[item]));
        let bounds = bounds.solve();

        // An item may only be selected where it is requested. For each definite request,
        // show either that item or one of its conflicting alternatives.
        let mut selection =
            UniversalMarker::new(MarkerTree::TRUE, ConflictMarker::from_conflicts(conflicts))
                .combined();
        for item in items {
            let fact = variables.by_item[item];
            let selected = conflict_variable(&variables.names[fact]);
            let (required, possible) = variables.resolve(solver.activations[fact], &bounds);
            selection = selection.and(selected.negate().or(possible)).and(
                required
                    .negate()
                    .or(selected)
                    .or(lock.conflicting_alternatives(item).combined()),
            );
        }

        let mut markers = vec![UniversalMarker::FALSE; self.graph.edge_count()];
        for node in &solver.nodes {
            let (_, reachable) = variables.resolve(node.marker, &bounds);
            for &edge in &node.outgoing {
                markers[edge.index()] = UniversalMarker::from_combined(
                    reachable.and(*self.graph[edge].marker()).and(selection),
                );
            }
        }
        markers
    }
}

/// A node in the graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Node<'lock> {
    Root,
    Package(&'lock Package),
}

/// An edge in the resolution graph, along with the marker that must be satisfied to traverse it.
#[derive(Debug, Clone)]
pub(super) enum Edge<'lock> {
    Prod {
        marker: MarkerTree,
        dep_extras: Vec<&'lock ExtraName>,
    },
    Optional {
        extra: &'lock ExtraName,
        marker: MarkerTree,
        dep_extras: Vec<&'lock ExtraName>,
    },
}

impl Edge<'_> {
    /// Return the [`MarkerTree`] for this edge.
    fn marker(&self) -> &MarkerTree {
        match self {
            Self::Prod { marker, .. } => marker,
            Self::Optional { marker, .. } => marker,
        }
    }

    /// Return the dependency extras activated by traversing this edge.
    fn dep_extras(&self) -> &[&ExtraName] {
        match self {
            Self::Prod { dep_extras, .. } => dep_extras,
            Self::Optional { dep_extras, .. } => dep_extras,
        }
    }
}

/// The conditions under which a selection activates each conflict item and reaches each package.
pub(super) struct ConflictResolution {
    variables: ConflictVariables,
    bounds: Vec<(MarkerTree, MarkerTree)>,
    reachability: Vec<MarkerTree>,
}

impl SymbolicReachability {
    /// Bind dependency markers and seed the selected roots before resolving any choice of forks.
    fn from_graph<'lock>(
        graph: &Graph<Node<'lock>, Edge<'lock>>,
        root: NodeIndex,
        known_conflicts: &FxHashSet<ConflictItem>,
        conflicts: &Conflicts,
    ) -> (ConflictVariables, Self) {
        let variables = ConflictVariables::from_graph(graph, known_conflicts, conflicts);

        // Give each requested package extra its own reachability node. For `a -> foo[ssl]`, the
        // edge reaches both `foo` and `foo[ssl]`; the optional dependencies of `foo[ssl]` leave
        // from the extra node, so reaching `foo` alone cannot activate them.
        let mut solver = Self {
            edges: Vec::with_capacity(graph.edge_count()),
            nodes: vec![ReachabilityNode::new(); graph.node_count()],
            activations: vec![MarkerTree::FALSE; variables.len()],
            queue: VecDeque::new(),
        };
        let mut extra_nodes = FxHashMap::default();
        for edge in graph.edge_references() {
            let source = match edge.weight() {
                Edge::Optional { extra, .. } => *extra_nodes
                    .entry((edge.source(), *extra))
                    .or_insert_with(|| solver.add_node()),
                Edge::Prod { .. } => edge.source().index(),
            };
            let mut targets = vec![edge.target().index()];
            for extra in edge.weight().dep_extras() {
                targets.push(
                    *extra_nodes
                        .entry((edge.target(), *extra))
                        .or_insert_with(|| solver.add_node()),
                );
            }
            solver.edges.push(SelectionEdge {
                targets,
                marker: *edge.weight().marker(),
            });
            solver.nodes[source].outgoing.push(edge.id());
        }

        // A dependency can activate a conflicting project or extra even when the user
        // didn't select it directly. Link both kinds of nodes to their global facts.
        for index in graph.node_indices() {
            if let Node::Package(package) = graph[index] {
                let item = ConflictItem::from(package.name().clone());
                solver.nodes[index.index()].fact = variables.by_item.get(&item).copied();
            }
        }
        for ((package_index, extra), extra_index) in extra_nodes {
            if let Node::Package(package) = graph[package_index] {
                let item = ConflictItem::from((package.name().clone(), extra.clone()));
                solver.nodes[extra_index].fact = variables.by_item.get(&item).copied();
                if known_conflicts.contains(&item) {
                    // Selected extras belong to unique, unconditionally reached production roots.
                    solver.add_reachability(extra_index, MarkerTree::TRUE);
                }
            }
        }
        for item in known_conflicts {
            if let Some(&fact) = variables.by_item.get(item) {
                solver.activations[fact] = MarkerTree::TRUE;
            }
        }
        solver.add_reachability(root.index(), MarkerTree::TRUE);

        resolve_marker_bindings(graph, root, &mut solver, &variables, conflicts);
        (variables, solver)
    }
}

impl ConflictResolution {
    /// Compute package reachability before resolving global conflict activations.
    ///
    /// Package and optional-extra reachability form a monotone graph problem while conflict
    /// variables remain symbolic. Combining complete paths first preserves correlations between
    /// alternative forks. Each referenced conflict item then has one activation equation, shared
    /// by every branch of the dependency graph.
    ///
    /// For example, if the only path requesting `foo[ssl]` has marker `sys_platform == 'linux'`,
    /// that condition replaces references to `foo[ssl]` throughout the graph, including on siblings.
    pub(super) fn solve<'lock>(
        graph: &Graph<Node<'lock>, Edge<'lock>>,
        root: NodeIndex,
        known_conflicts: &FxHashSet<ConflictItem>,
        conflicts: &Conflicts,
    ) -> Self {
        let (variables, mut solver) =
            SymbolicReachability::from_graph(graph, root, known_conflicts, conflicts);
        solver.simplify_unconditional_activations(&variables);
        solver.solve(&variables);

        let bounds = ActivationBounds::new(&solver.activations, &variables).solve();
        let reachability = solver
            .nodes
            .iter()
            .take(graph.node_count())
            .map(|node| node.marker)
            .collect();
        Self {
            variables,
            bounds,
            reachability,
        }
    }

    /// Return the union of paths to a package, with conflict variables still symbolic.
    pub(super) fn reachability(&self, index: NodeIndex) -> MarkerTree {
        self.reachability[index.index()]
    }

    /// Return where a conflict item is definitely and possibly active, respectively.
    fn activation(&self, item: &ConflictItem) -> (MarkerTree, MarkerTree) {
        self.variables
            .by_item
            .get(item)
            .map_or((MarkerTree::FALSE, MarkerTree::FALSE), |&fact| {
                self.bounds[fact]
            })
    }

    /// Reject conflicting items that are both definitely active in the same target environment.
    pub(super) fn validate(
        &self,
        conflicts: &Conflicts,
        applies: impl Fn(MarkerTree) -> bool,
    ) -> Result<(), LockError> {
        for set in conflicts.iter() {
            let active = set.iter().filter_map(|item| {
                let (lower, _) = self.activation(item);
                (!lower.is_false()).then_some((item, lower))
            });
            for ((first, left), (second, right)) in active.tuple_combinations() {
                if !applies(left.and(right)) {
                    continue;
                }
                if let (Some(package1), Some(extra1), Some(package2), Some(extra2)) = (
                    first.package(),
                    first.extra(),
                    second.package(),
                    second.extra(),
                ) {
                    return Err(LockErrorKind::ConflictingExtra {
                        package1: package1.clone(),
                        extra1: extra1.clone(),
                        package2: package2.clone(),
                        extra2: extra2.clone(),
                    }
                    .into());
                }
                let describe = |item: &ConflictItem| {
                    if let Some(group) = item.workspace_group() {
                        return format!("workspace group `{group}`");
                    }
                    let package = item
                        .package()
                        .expect("only workspace groups omit the package");
                    match item.kind() {
                        ConflictKind::Project => format!("package `{package}`"),
                        ConflictKind::Extra(extra) => format!("extra `{package}[{extra}]`"),
                        ConflictKind::Group(group) => format!("group `{package}:{group}`"),
                    }
                };
                return Err(LockErrorKind::ConflictingItems {
                    first: describe(first),
                    second: describe(second),
                }
                .into());
            }
        }
        Ok(())
    }

    /// Return where a marker definitely holds and where it can possibly hold.
    /// Recursive requests for extras can leave the two bounds different.
    pub(super) fn resolve(&self, marker: MarkerTree) -> (MarkerTree, MarkerTree) {
        self.variables.resolve(marker, &self.bounds)
    }
}

/// Global conflict variables, indexed by both their conflict item and encoded marker name.
#[derive(Default)]
struct ConflictVariables {
    by_item: FxHashMap<ConflictItem, usize>,
    by_encoded_name: FxHashMap<ExtraName, usize>,
    names: Vec<ExtraName>,
    /// Extras that select an alternative to their own project's production dependencies.
    project_extras: FxHashMap<usize, Vec<usize>>,
}

impl ConflictVariables {
    fn from_graph(
        graph: &Graph<Node<'_>, Edge<'_>>,
        known_conflicts: &FxHashSet<ConflictItem>,
        conflicts: &Conflicts,
    ) -> Self {
        let mut referenced_names = FxHashSet::default();
        let mut referenced_scoped = FxHashSet::default();
        for edge in graph.edge_references() {
            edge.weight().marker().visit_extras(|_, extra| {
                referenced_names.insert(extra.clone());
                if let Node::Package(package) = graph[edge.source()] {
                    referenced_scoped
                        .insert(ConflictItem::from((package.name().clone(), extra.clone())));
                }
            });
        }

        // Intern the global facts used by marker inputs. Include declared conflicts as well: their
        // encoded names can shadow literal extra names even when no path activates them.
        let conflict_items = conflicts
            .iter()
            .flat_map(ConflictSet::iter)
            .collect::<FxHashSet<_>>();
        let mut variables = Self::default();
        let mut add_fact = |item: ConflictItem| {
            let name = encode_conflict_item(&item);
            if referenced_names.contains(&name)
                || referenced_scoped.contains(&item)
                || conflict_items.contains(&item)
            {
                variables.intern(item, name);
            }
        };

        for item in &conflict_items {
            add_fact((*item).clone());
        }
        for item in known_conflicts {
            add_fact(item.clone());
        }

        for edge in graph.edge_references() {
            if let Node::Package(package) = graph[edge.target()] {
                for extra in edge.weight().dep_extras() {
                    add_fact(ConflictItem::from((
                        package.name().clone(),
                        (*extra).clone(),
                    )));
                }
            }
        }

        for set in conflicts.iter() {
            for project in set
                .iter()
                .filter(|item| item.kind() == &ConflictKind::Project)
            {
                for extra in set
                    .iter()
                    .filter(|item| item.package() == project.package() && item.extra().is_some())
                {
                    variables
                        .project_extras
                        .entry(variables.by_item[project])
                        .or_default()
                        .push(variables.by_item[extra]);
                }
            }
        }
        variables
    }

    fn intern(&mut self, item: ConflictItem, name: ExtraName) {
        let index = *self.by_item.entry(item).or_insert_with(|| {
            let index = self.names.len();
            self.names.push(name.clone());
            index
        });
        self.by_encoded_name.insert(name, index);
    }

    fn len(&self) -> usize {
        self.names.len()
    }

    /// Substitute solved activation conditions for the conflict facts in a marker.
    fn resolve(
        &self,
        marker: MarkerTree,
        bounds: &[(MarkerTree, MarkerTree)],
    ) -> (MarkerTree, MarkerTree) {
        marker.resolve_extras_with_bounds(
            self.inputs(marker)
                .into_iter()
                .map(|fact| (self.names[fact].clone(), bounds[fact])),
        )
    }

    /// Return the distinct canonical conflict variables read by a marker.
    fn inputs(&self, marker: MarkerTree) -> Vec<usize> {
        let mut inputs = Vec::new();
        marker.visit_extras(|_, name| inputs.push(self.by_encoded_name[name]));
        inputs.sort_unstable();
        inputs.dedup();
        inputs
    }
}

/// A dependency's package/extra targets and its canonical marker.
#[derive(Debug)]
struct SelectionEdge {
    targets: Vec<usize>,
    marker: MarkerTree,
}

/// Bind raw and encoded extra names before evaluating their activation conditions.
///
/// For example, on an edge out of `bar`, `extra == 'extra-3-foo-ssl'` could refer to the
/// encoded conflict `foo[ssl]` or the literal extra `bar[extra-3-foo-ssl]`. The encoded fact
/// wins when it is structurally present at the edge, even through a path with a false marker.
/// Its activation value is resolved later.
fn resolve_marker_bindings(
    graph: &Graph<Node<'_>, Edge<'_>>,
    root: NodeIndex,
    solver: &mut SymbolicReachability,
    variables: &ConflictVariables,
    conflicts: &Conflicts,
) {
    // Request lists follow edge order, so membership checks can use binary search.
    let mut requests = vec![Vec::new(); variables.len()];
    for (index, edge) in solver.edges.iter().enumerate() {
        for &target in &edge.targets {
            if let Some(fact) = solver.nodes[target].fact {
                requests[fact].push(EdgeIndex::new(index));
            }
        }
    }

    let scoped_fact = |source: NodeIndex, name: &ExtraName| match graph[source] {
        Node::Package(package) => variables
            .by_item
            .get(&ConflictItem::from((package.name().clone(), name.clone())))
            .copied(),
        Node::Root => None,
    };

    // Find names that could refer to either a local extra or an encoded conflict.
    let mut aliases: FxHashMap<usize, Vec<(EdgeIndex, usize)>> = FxHashMap::default();
    for edge in graph.edge_references() {
        edge.weight().marker().visit_extras(|_, name| {
            if let Some(scoped) = scoped_fact(edge.source(), name)
                && let Some(&encoded) = variables.by_encoded_name.get(name)
            {
                aliases
                    .entry(encoded)
                    .or_default()
                    .push((edge.id(), scoped));
            }
        });
    }

    let mut overrides = FxHashMap::default();
    for (fact, bindings) in aliases {
        // Selected facts are present from the root; requested facts become present at the target.
        let mut pending = if solver.activations[fact].is_true() {
            vec![root]
        } else {
            Vec::new()
        };
        pending.extend(requests[fact].iter().map(|&edge| {
            graph
                .edge_endpoints(edge)
                .expect("request belongs to an export edge")
                .1
        }));

        let mut present = vec![false; graph.node_count()];
        while let Some(index) = pending.pop() {
            if present[index.index()] {
                continue;
            }
            present[index.index()] = true;
            pending.extend(graph.neighbors_directed(index, Direction::Outgoing));
        }

        for (index, scoped) in bindings {
            let (parent, _) = graph
                .edge_endpoints(index)
                .expect("binding belongs to an export edge");
            if !present[parent.index()] && requests[fact].binary_search(&index).is_err() {
                overrides.insert((index, fact), scoped);
            }
        }
    }

    // The lock can simplify a request's marker assuming its alternatives are inactive.
    // For example, an edge requesting `a` on Linux can have marker `a and (linux or b)`
    // when `a` conflicts with `b`. Evaluate the request under that same assumption so
    // requesting `b` on another platform doesn't activate `a` there too.
    let mut sets = vec![Vec::new(); variables.len()];
    for set in conflicts.iter() {
        for item in set.iter() {
            sets[variables.by_item[item]].push(set);
        }
    }

    for edge in graph.edge_references() {
        let reaches = |fact: usize| requests[fact].binary_search(&edge.id()).is_ok();
        let requested = |fact| {
            reaches(fact)
                && !variables
                    .project_extras
                    .get(&fact)
                    .is_some_and(|extras| extras.iter().any(|&extra| reaches(extra)))
        };
        let mut replacements = Vec::new();
        edge.weight().marker().visit_extras(|_, name| {
            let fact = variables
                .by_encoded_name
                .get(name)
                .map(|&fact| overrides.get(&(edge.id(), fact)).copied().unwrap_or(fact))
                .or_else(|| scoped_fact(edge.source(), name));
            let marker = fact.map_or(MarkerTree::FALSE, |fact| {
                if requested(fact) {
                    MarkerTree::TRUE
                } else if sets[fact]
                    .iter()
                    .any(|set| set.iter().any(|item| requested(variables.by_item[item])))
                {
                    MarkerTree::FALSE
                } else {
                    conflict_variable(&variables.names[fact])
                }
            });
            replacements.push((name.clone(), marker));
        });
        solver.edges[edge.id().index()].marker =
            edge.weight().marker().resolve_extras(replacements);
    }
}

/// Least package and optional-extra reachability with conflict variables held symbolic.
///
/// Original graph nodes keep their indices, and optional-extra nodes are appended. Edge indices
/// also match the original graph. `activations` is indexed by global fact rather than node.
struct SymbolicReachability {
    edges: Vec<SelectionEdge>,
    nodes: Vec<ReachabilityNode>,
    activations: Vec<MarkerTree>,
    queue: VecDeque<usize>,
}

/// Reachability and worklist state for one package or optional-extra node.
#[derive(Clone)]
struct ReachabilityNode {
    marker: MarkerTree,
    outgoing: Vec<EdgeIndex>,
    fact: Option<usize>,
    queued: bool,
}

impl ReachabilityNode {
    /// Create an unreachable node with no outgoing edges or global activation.
    fn new() -> Self {
        Self {
            marker: MarkerTree::FALSE,
            outgoing: Vec::new(),
            fact: None,
            queued: false,
        }
    }
}

impl SymbolicReachability {
    /// Add an optional-extra node that can be reached only by an actual request.
    fn add_node(&mut self) -> usize {
        let index = self.nodes.len();
        self.nodes.push(ReachabilityNode::new());
        index
    }

    /// Merge complete symbolic paths and schedule only changed sources.
    fn add_reachability(&mut self, index: usize, marker: MarkerTree) {
        let node = &mut self.nodes[index];
        let combined = node.marker.or(marker);
        if combined != node.marker {
            node.marker = combined;
            if !mem::replace(&mut node.queued, true) {
                self.queue.push_back(index);
            }
        }
    }

    /// Fold activations proved by unconditional request paths before building symbolic paths.
    ///
    /// Only constant-true guards and seeds establish these facts, independently of any
    /// assumed activation. All unproved activations remain symbolic.
    fn simplify_unconditional_activations(&mut self, variables: &ConflictVariables) {
        if self.activations.is_empty() {
            return;
        }

        let mut active = self
            .activations
            .iter()
            .map(|marker| marker.is_true())
            .collect::<Vec<_>>();

        let mut reached = vec![false; self.nodes.len()];
        let mut pending = self.queue.iter().copied().collect::<Vec<_>>();
        while let Some(source) = pending.pop() {
            if mem::replace(&mut reached[source], true) {
                continue;
            }
            if let Some(fact) = self.nodes[source].fact
                && !variables.project_extras.contains_key(&fact)
            {
                active[fact] = true;
            }
            for &edge in &self.nodes[source].outgoing {
                let edge = &self.edges[edge.index()];
                if !edge.marker.is_true() {
                    continue;
                }
                pending.extend(edge.targets.iter().copied());
            }
        }

        if active.iter().any(|&active| active) {
            for edge in &mut self.edges {
                edge.marker = edge
                    .marker
                    .simplify_extras_with(|name| active[variables.by_encoded_name[name]]);
            }
        }
    }

    /// Close package/extra reachability, then derive each global activation from its local nodes.
    fn solve(&mut self, variables: &ConflictVariables) {
        while let Some(source) = self.queue.pop_front() {
            self.nodes[source].queued = false;
            let marker = self.nodes[source].marker;
            for outgoing in 0..self.nodes[source].outgoing.len() {
                let edge = self.nodes[source].outgoing[outgoing].index();
                let condition = marker.and(self.edges[edge].marker);
                for target in 0..self.edges[edge].targets.len() {
                    self.add_reachability(self.edges[edge].targets[target], condition);
                }
            }
        }

        for node in &self.nodes {
            if let Some(fact) = node.fact {
                // Requesting a project's own conflicting extra reaches the base package too,
                // but selects the extra's fork instead of the project's production fork.
                let mut marker = node.marker;
                if let Some(extras) = variables.project_extras.get(&fact) {
                    for &extra in extras {
                        marker = marker.and(conflict_variable(&variables.names[extra]).negate());
                    }
                }
                self.activations[fact] = self.activations[fact].or(marker);
            }
        }
    }
}

/// The canonical Boolean variable for one global conflict item.
fn conflict_variable(name: &ExtraName) -> MarkerTree {
    MarkerTree::expression(MarkerExpression::Extra {
        operator: ExtraOperator::Equal,
        name: MarkerValueExtra::Extra(name.clone()),
    })
}

/// Which side of an activation interval is being computed with the other side fixed.
#[derive(Clone, Copy)]
enum Bound {
    Lower,
    Upper,
}

/// Solve global activation equations in dependency order, iterating only recursive components.
///
/// Under founded evaluation, a positive cycle cannot activate itself. Each `(lower, upper)` pair
/// describes environments where an item is definitely or possibly active under that rule. For
/// example, `a = a` has no external support, so both bounds are false. Mutually negative
/// equations such as `a = !b; b = !a` can remain uncertain.
struct ActivationBounds<'a> {
    /// Activation condition for each global fact; it may refer to itself or other facts.
    conditions: &'a [MarkerTree],
    /// Facts that can be selected independently when displaying conflicting alternatives.
    choices: FxHashSet<usize>,
    variables: &'a ConflictVariables,
    inputs: Vec<Vec<usize>>,
    dependents: Vec<Vec<usize>>,
    component_by_fact: Vec<usize>,
    queued: Vec<bool>,
    bounds: Vec<(MarkerTree, MarkerTree)>,
}

impl<'a> ActivationBounds<'a> {
    /// Index each equation by the conflict facts whose values can change it.
    fn new(conditions: &'a [MarkerTree], variables: &'a ConflictVariables) -> Self {
        let inputs = conditions
            .iter()
            .map(|&marker| variables.inputs(marker))
            .collect::<Vec<_>>();
        let mut dependents = vec![Vec::new(); conditions.len()];
        for (fact, inputs) in inputs.iter().enumerate() {
            for &input in inputs {
                dependents[input].push(fact);
            }
        }

        Self {
            conditions,
            choices: FxHashSet::default(),
            variables,
            inputs,
            dependents,
            component_by_fact: vec![0; conditions.len()],
            queued: vec![false; conditions.len()],
            bounds: vec![(MarkerTree::FALSE, MarkerTree::FALSE); conditions.len()],
        }
    }

    /// Compute founded bounds while retaining uncertainty from predecessor components.
    fn solve(mut self) -> Vec<(MarkerTree, MarkerTree)> {
        let mut graph = Graph::<(), ()>::with_capacity(self.conditions.len(), 0);
        for _ in self.conditions {
            graph.add_node(());
        }

        for (fact, inputs) in self.inputs.iter().enumerate() {
            for &input in inputs {
                // SCC postorder then visits an equation's dependencies before its readers.
                graph.add_edge(NodeIndex::new(fact), NodeIndex::new(input), ());
            }
        }

        let components = kosaraju_scc(&graph);
        for (component_index, component) in components.iter().enumerate() {
            for fact in component {
                self.component_by_fact[fact.index()] = component_index;
            }
        }

        for (component_index, component) in components.iter().enumerate() {
            let component = component
                .iter()
                .map(|fact| fact.index())
                .collect::<Vec<_>>();

            self.solve_component(&component, component_index);
        }

        self.bounds
    }

    /// Solve one component using bounds already established for its dependencies.
    fn solve_component(&mut self, component: &[usize], component_index: usize) {
        // A nonrecursive equation can be evaluated once after its inputs have been solved.
        if let [fact] = component
            && self.inputs[*fact].binary_search(fact).is_err()
        {
            self.bounds[*fact] = self.evaluate(*fact);
            return;
        }

        // Negative inputs use the fixed opposite bound, so each inner worklist grows
        // monotonically. Restart upper passes from the new lower bound to discard
        // support from paths whose negative conditions have closed.
        self.solve_bound(component, component_index, Bound::Upper);
        loop {
            let previous_upper = component
                .iter()
                .map(|&fact| self.bounds[fact].1)
                .collect::<Vec<_>>();
            for &fact in component {
                self.bounds[fact].0 = MarkerTree::FALSE;
            }
            self.solve_bound(component, component_index, Bound::Lower);

            for &fact in component {
                self.bounds[fact].1 = self.bounds[fact].0;
            }
            self.solve_bound(component, component_index, Bound::Upper);

            // With an unchanged upper bound, another lower pass would produce the same result.
            if component
                .iter()
                .zip(previous_upper)
                .all(|(&fact, previous)| self.bounds[fact].1 == previous)
            {
                break;
            }
        }
    }

    /// Evaluate a complete activation equation over the current global intervals.
    fn evaluate(&self, fact: usize) -> (MarkerTree, MarkerTree) {
        let (lower, upper) = self.conditions[fact].resolve_extras_with_bounds(
            self.inputs[fact]
                .iter()
                .map(|&input| (self.variables.names[input].clone(), self.bounds[input])),
        );
        if self.choices.contains(&fact) {
            // A request only activates an item on forks that select it. Substitution is
            // simultaneous, so this variable stays symbolic in downstream conditions.
            let selected = conflict_variable(&self.variables.names[fact]);
            (lower.and(selected), upper.and(selected))
        } else {
            (lower, upper)
        }
    }

    /// Compute one least fixed point without revisiting unrelated components.
    fn solve_bound(&mut self, component: &[usize], component_index: usize, bound: Bound) {
        let mut queue = component.iter().copied().collect::<VecDeque<_>>();
        for &fact in component {
            self.queued[fact] = true;
        }

        while let Some(fact) = queue.pop_front() {
            self.queued[fact] = false;
            let (lower, upper) = self.evaluate(fact);
            let (current, next) = match bound {
                Bound::Lower => (&mut self.bounds[fact].0, lower),
                Bound::Upper => (&mut self.bounds[fact].1, upper),
            };
            debug_assert!(current.and(next.negate()).is_false());
            if *current == next {
                continue;
            }
            *current = next;

            for &dependent in &self.dependents[fact] {
                if self.component_by_fact[dependent] == component_index
                    && !mem::replace(&mut self.queued[dependent], true)
                {
                    queue.push_back(dependent);
                }
            }
        }
    }
}
