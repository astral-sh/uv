use petgraph::Direction;
use petgraph::prelude::EdgeRef;
use petgraph::visit::IntoNodeReferences;
use rustc_hash::FxHashMap;

use uv_configuration::{
    DependencyGroupsWithDefaults, ExportFormat, ExtrasSpecificationWithDefaults, InstallOptions,
};
use uv_normalize::PackageName;
use uv_pep508::MarkerTree;

pub use crate::lock::export::metadata::{Metadata, PythonReport};
pub(crate) use crate::lock::export::metadata::{
    MetadataNode, MetadataNodeId, MetadataNodeKind, MetadataScript, MetadataWorkspace,
    MetadataWorkspaceMember,
};
pub use crate::lock::export::pylock_toml::{PylockToml, PylockTomlError, PylockTomlErrorKind};
pub use crate::lock::export::requirements_txt::RequirementsTxtExport;
use crate::lock::selection::{ConflictResolution, Node, SelectionGraph};
use crate::lock::{LockErrorKind, Source, implicit_constraints_marker};
use crate::{Installable, LockError, Package};

pub mod cyclonedx_json;
mod metadata;
mod pylock_toml;
mod requirements_txt;

/// A flat requirement, with its associated marker.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExportableRequirement<'lock> {
    /// The [`Package`] associated with the requirement.
    package: &'lock Package,
    /// The marker that must be satisfied to install the package.
    marker: MarkerTree,
    /// The list of packages that depend on this package.
    dependents: Vec<&'lock Package>,
}

/// A set of flattened, exportable requirements, generated from a lockfile.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExportableRequirements<'lock>(Vec<ExportableRequirement<'lock>>);

impl<'lock> ExportableRequirements<'lock> {
    /// Generate the set of exportable [`ExportableRequirement`] entries from the given lockfile.
    ///
    /// Excluded virtual packages still contribute dependencies.
    fn from_lock(
        target: &impl Installable<'lock>,
        prune: &[PackageName],
        extras: &ExtrasSpecificationWithDefaults,
        groups: &DependencyGroupsWithDefaults,
        annotate: bool,
        install_options: &'lock InstallOptions,
        format: ExportFormat,
    ) -> Result<Self, LockError> {
        let SelectionGraph {
            graph,
            root,
            activated_items,
        } = SelectionGraph::from_target(target, prune, extras, groups)?;
        let include_package = |package: &Package| {
            let include_source = match &package.id.source {
                Source::Virtual(_) => format == ExportFormat::CycloneDX1_5,
                Source::Registry(_)
                | Source::Git(..)
                | Source::Direct(..)
                | Source::Path(_)
                | Source::Directory(_)
                | Source::Editable(_) => true,
            };

            include_source
                && install_options.include_package(
                    package.as_install_target(),
                    target.project_name(),
                    target.lock().members(),
                )
        };

        let lock = target.lock();
        let resolution =
            ConflictResolution::solve(&graph, root, &activated_items, lock.conflicts());
        let environments = implicit_constraints_marker(
            lock.requires_python().to_marker_tree(),
            lock.supported_environments(),
        );
        // A software bill of materials can describe mutually exclusive dependencies.
        if format != ExportFormat::CycloneDX1_5 {
            resolution.validate(lock.conflicts(), |marker| !marker.is_disjoint(environments))?;
        }

        // Omitted packages still participate in the analysis. Only emitted packages
        // need a definite answer in every supported environment.
        let mut resolved = FxHashMap::default();
        let mut nodes = Vec::new();
        for (index, node) in graph.node_references() {
            let Node::Package(package) = node else {
                continue;
            };
            if !include_package(package) {
                continue;
            }
            let marker = resolution.reachability(index);
            let (lower, upper) = *resolved
                .entry(marker)
                .or_insert_with(|| resolution.resolve(marker));
            if !upper.and(lower.negate()).is_disjoint(environments) {
                return Err(LockErrorKind::UnresolvedExportConflict {
                    package: package.id.clone(),
                }
                .into());
            }
            if lower.is_false() {
                continue;
            }
            nodes.push(ExportableRequirement {
                package,
                marker: lower,
                dependents: if annotate {
                    let mut dependents = graph
                        .edges_directed(index, Direction::Incoming)
                        .map(|edge| &graph[edge.source()])
                        .filter_map(|node| match node {
                            Node::Package(package) => Some(*package),
                            Node::Root => None,
                        })
                        .collect::<Vec<_>>();
                    dependents.sort_unstable_by_key(|package| package.name());
                    dependents.dedup_by_key(|package| package.name());
                    dependents
                } else {
                    Vec::new()
                },
            });
        }

        Ok(Self(nodes))
    }
}
