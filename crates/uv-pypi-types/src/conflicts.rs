use indexmap::IndexSet;
use itertools::Itertools;
use petgraph::{
    algo::toposort,
    graph::{DiGraph, NodeIndex},
};
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};
#[cfg(feature = "schemars")]
use std::borrow::Cow;
use std::{collections::BTreeSet, hash::Hash, rc::Rc};
use uv_normalize::{ExtraName, GroupName, PackageName};

use crate::dependency_groups::{DependencyGroupSpecifier, DependencyGroups};

/// A list of conflicting sets of extras/groups pre-defined by an end user.
///
/// This is useful to force the resolver to fork according to extras that have
/// unavoidable conflicts with each other. (The alternative is that resolution
/// will fail.)
#[derive(Debug, Default, Clone, Eq, PartialEq, serde::Deserialize)]
pub struct Conflicts(Vec<ConflictSet>);

impl Conflicts {
    /// Returns no conflicts.
    ///
    /// This results in no effect on resolution.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Push a single set of conflicts.
    pub fn push(&mut self, set: ConflictSet) {
        self.0.push(set);
    }

    /// Returns an iterator over all sets of conflicting sets.
    pub fn iter(&self) -> impl Iterator<Item = &'_ ConflictSet> + Clone + '_ {
        self.0.iter()
    }

    /// Returns true if these conflicts contain any set that contains the given
    /// package and extra name pair.
    pub fn contains<'a>(
        &self,
        package: &PackageName,
        kind: impl Into<ConflictKindRef<'a>>,
    ) -> bool {
        let kind = kind.into();
        self.iter().any(|set| set.contains(package, kind))
    }

    /// Returns true if there are no conflicts.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Appends the given conflicts to this one. This drains all sets from the
    /// conflicts given, such that after this call, it is empty.
    pub fn append(&mut self, other: &mut Self) {
        self.0.append(&mut other.0);
    }

    /// Expand [`Conflicts`]s to include all [`ConflictSet`]s that can
    /// be transitively inferred from group conflicts directly defined
    /// in configuration.
    ///
    /// A directed acyclic graph (DAG) is created representing all
    /// transitive group includes, with nodes corresponding to group conflict
    /// items. For every conflict item directly mentioned in configuration,
    /// its node starts with a set of canonical items with itself as the only
    /// member.
    ///
    /// The graph is traversed one node at a time in topological order and
    /// canonical items are propagated to each neighbor. We also update our
    /// substitutions at each neighbor to reflect that this neighbor transitively
    /// includes all canonical items visited so far to reach it.
    ///
    /// Finally, we apply the substitutions to the conflict sets that were
    /// directly defined in configuration to generate all transitively inferable
    /// [`ConflictSet`]s.
    ///
    /// There is an assumption that inclusion graphs will not be very large
    /// or complex. This algorithm creates all combinations of substitutions.
    /// Each resulting [`ConflictSet`] would also later correspond to a separate
    /// resolver fork during resolution.
    pub fn expand_transitive_group_includes(
        &mut self,
        package: Option<&PackageName>,
        groups: &DependencyGroups,
    ) -> Result<(), ConflictError> {
        // Nothing to infer without a conflicting group and at least one
        // group include.
        if !self.0.iter().any(|set| {
            set.iter()
                .any(|item| item.package() == package && item.group().is_some())
        }) {
            return Ok(());
        }
        if !groups.iter().any(|(_, specifiers)| {
            specifiers
                .iter()
                .any(|specifier| matches!(specifier, DependencyGroupSpecifier::IncludeGroup { .. }))
        }) {
            return Ok(());
        }

        let mut graph = DiGraph::new();
        let mut group_node_idxs: FxHashMap<&GroupName, NodeIndex> = FxHashMap::default();
        let mut node_conflict_items: FxHashMap<NodeIndex, Rc<ConflictItem>> = FxHashMap::default();
        // Used for transitively deriving new conflict sets with substitutions.
        // The keys are canonical items (mentioned directly in configured conflicts).
        // The values correspond to groups that transitively include them.
        let mut substitutions: FxHashMap<Rc<ConflictItem>, FxHashSet<Rc<ConflictItem>>> =
            FxHashMap::default();

        // Track all existing conflict sets to avoid duplicates.
        let mut conflict_sets: IndexSet<ConflictSet, FxBuildHasher> = IndexSet::default();

        // Add groups in directly defined conflict sets to the graph.
        let mut seen: FxHashSet<&GroupName> = FxHashSet::default();

        for set in &self.0 {
            conflict_sets.insert(set.clone());
            for item in set.iter() {
                let ConflictKind::Group(group) = &item.kind else {
                    // TODO(john): Do we also want to handle extras here?
                    continue;
                };
                if item.package() != package || !seen.insert(group) {
                    continue;
                }
                let item = Rc::new(item.clone());
                let mut canonical_items = FxHashSet::default();
                canonical_items.insert(item.clone());
                let node_id = graph.add_node(canonical_items);
                group_node_idxs.insert(group, node_id);
                node_conflict_items.insert(node_id, item.clone());
            }
        }
        let seeded = conflict_sets.len();

        // Create conflict items for remaining groups and add them to the graph.
        for group in groups.keys() {
            if !seen.insert(group) {
                continue;
            }
            let group_conflict_item = ConflictItem {
                package: package.cloned(),
                kind: ConflictKind::Group(group.clone()),
            };
            let node_id = graph.add_node(FxHashSet::default());
            group_node_idxs.insert(group, node_id);
            node_conflict_items.insert(node_id, Rc::new(group_conflict_item));
        }

        // Create edges representing group inclusion (with edges reversed so that
        // included groups point to including groups).
        for (group, specifiers) in groups {
            if let Some(includer) = group_node_idxs.get(group) {
                for specifier in specifiers {
                    if let DependencyGroupSpecifier::IncludeGroup { include_group } = specifier
                        && let Some(included) = group_node_idxs.get(include_group)
                    {
                        graph.add_edge(*included, *includer, ());
                    }
                }
            }
        }

        let Ok(topo_nodes) = toposort(&graph, None) else {
            return Ok(());
        };
        // Propagate canonical items through the graph and populate substitutions.
        for node in topo_nodes {
            let mut neighbors = graph.neighbors(node).detach();
            while let Some(neighbor_idx) = neighbors.next_node(&graph) {
                let mut neighbor_canonical_items = Vec::new();
                if let Some(canonical_items) = graph.node_weight(node) {
                    let neighbor_item = node_conflict_items
                        .get(&neighbor_idx)
                        .expect("ConflictItem should already be in graph")
                        .clone();
                    for canonical_item in canonical_items {
                        neighbor_canonical_items.push(canonical_item.clone());
                        substitutions
                            .entry(canonical_item.clone())
                            .or_default()
                            .insert(neighbor_item.clone());
                    }
                }
                graph
                    .node_weight_mut(neighbor_idx)
                    .expect("Graph node should have weight")
                    .extend(neighbor_canonical_items);
            }
        }

        // Create new conflict sets for all possible replacements of canonical
        // items by substitution items.
        // Note that new sets are (potentially) added to transitive_conflict_sets
        // at the end of each iteration.
        for (canonical_item, subs) in substitutions {
            let mut new_conflict_sets = FxHashSet::default();
            for conflict_set in conflict_sets
                .iter()
                .filter(|set| set.contains_item(&canonical_item))
            {
                for sub in &subs {
                    // If the same group replaces two alternatives, selecting it would
                    // enable mutually exclusive groups. A singleton conflict cannot express this.
                    if conflict_set.contains_item(sub) {
                        return Err(ConflictError::ConflictingIncludes(
                            sub.group()
                                .expect("only groups can include other groups")
                                .clone(),
                        ));
                    }
                    let mut new_set = conflict_set.clone();
                    new_set.set.remove(&canonical_item);
                    new_set.set.insert((**sub).clone());
                    if !conflict_sets.contains(&new_set) {
                        new_conflict_sets.insert(new_set);
                    }
                }
            }
            conflict_sets.extend(new_conflict_sets);
        }

        // Keep declared conflicts in their original order. Sort the inferred sets so that
        // hash table iteration order doesn't affect the lockfile.
        self.0
            .extend(conflict_sets.into_iter().skip(seeded).sorted_unstable());
        Ok(())
    }
}

/// A single set of package-extra pairs that conflict with one another.
///
/// Within each set of conflicts, the resolver should isolate the requirements
/// corresponding to each extra from the requirements of other extras in
/// this set. That is, the resolver should put each set of requirements in a
/// different fork.
///
/// A `TryFrom<Vec<ConflictItem>>` impl may be used to build a set from a
/// sequence. Note though that at least 2 items are required.
#[derive(Debug, Default, Clone, Hash, Eq, PartialEq, PartialOrd, Ord)]
pub struct ConflictSet {
    set: BTreeSet<ConflictItem>,
}

impl ConflictSet {
    /// Returns an iterator over all conflicting items.
    pub fn iter(&self) -> impl Iterator<Item = &'_ ConflictItem> + Clone + '_ {
        self.set.iter()
    }

    /// Returns true if this conflicting item contains the given package and
    /// extra name pair.
    pub fn contains<'a>(
        &self,
        package: &PackageName,
        kind: impl Into<ConflictKindRef<'a>>,
    ) -> bool {
        let kind = kind.into();
        self.iter()
            .any(|set| set.package() == Some(package) && *set.kind() == kind)
    }

    /// Returns true if this set contains the given [`ConflictItem`].
    pub fn contains_item(&self, conflict_item: &ConflictItem) -> bool {
        self.set.contains(conflict_item)
    }
}

impl<'de> serde::Deserialize<'de> for ConflictSet {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let set = Vec::<ConflictItem>::deserialize(deserializer)?;
        Self::try_from(set).map_err(serde::de::Error::custom)
    }
}

impl TryFrom<Vec<ConflictItem>> for ConflictSet {
    type Error = ConflictError;

    fn try_from(items: Vec<ConflictItem>) -> Result<Self, ConflictError> {
        let set = BTreeSet::from_iter(items);
        match set.len() {
            0 => return Err(ConflictError::ZeroItems),
            1 => return Err(ConflictError::OneItem),
            _ => {}
        }
        Ok(Self { set })
    }
}

/// A single item in a conflicting set.
///
/// A project or extra always belongs to a named package. A group can also
/// belong to a workspace root without a `[project]` table.
#[derive(
    Debug, Clone, Eq, Hash, PartialEq, PartialOrd, Ord, serde::Deserialize, serde::Serialize,
)]
#[serde(
    deny_unknown_fields,
    try_from = "SchemaConflictItem",
    into = "SchemaConflictItem"
)]
pub struct ConflictItem {
    package: Option<PackageName>,
    kind: ConflictKind,
}

impl ConflictItem {
    /// Returns the owning package, or `None` for a workspace-root group.
    pub fn package(&self) -> Option<&PackageName> {
        self.package.as_ref()
    }

    /// Returns the kind of conflict.
    pub fn kind(&self) -> &ConflictKind {
        &self.kind
    }

    /// Returns the extra name of this conflicting item.
    pub fn extra(&self) -> Option<&ExtraName> {
        self.kind.extra()
    }

    /// Returns the group name of this conflicting item.
    pub fn group(&self) -> Option<&GroupName> {
        self.kind.group()
    }

    /// Return the group if it belongs to a workspace root without a project.
    pub fn workspace_group(&self) -> Option<&GroupName> {
        self.group().filter(|_| self.package.is_none())
    }

    /// Returns this item as a new type with its fields borrowed.
    pub fn as_ref(&self) -> ConflictItemRef<'_> {
        ConflictItemRef {
            package: self.package(),
            kind: self.kind.as_ref(),
        }
    }
}

impl From<PackageName> for ConflictItem {
    fn from(package: PackageName) -> Self {
        Self {
            package: Some(package),
            kind: ConflictKind::Project,
        }
    }
}

impl From<(PackageName, ExtraName)> for ConflictItem {
    fn from((package, extra): (PackageName, ExtraName)) -> Self {
        Self {
            package: Some(package),
            kind: ConflictKind::Extra(extra),
        }
    }
}

impl From<(PackageName, GroupName)> for ConflictItem {
    fn from((package, group): (PackageName, GroupName)) -> Self {
        Self {
            package: Some(package),
            kind: ConflictKind::Group(group),
        }
    }
}

impl From<GroupName> for ConflictItem {
    fn from(group: GroupName) -> Self {
        Self {
            package: None,
            kind: ConflictKind::Group(group),
        }
    }
}

/// A borrowed [`ConflictItem`].
#[derive(Debug, Clone, Copy, Eq, Hash, PartialEq, PartialOrd, Ord)]
pub struct ConflictItemRef<'a> {
    package: Option<&'a PackageName>,
    kind: ConflictKindRef<'a>,
}

impl<'a> ConflictItemRef<'a> {
    /// Returns the owning package, or `None` for a workspace-root group.
    pub fn package(&self) -> Option<&'a PackageName> {
        self.package
    }

    /// Returns the kind of conflict.
    pub fn kind(&self) -> ConflictKindRef<'a> {
        self.kind
    }

    /// Converts this borrowed conflicting item to its owned variant.
    pub fn to_owned(&self) -> ConflictItem {
        ConflictItem {
            package: self.package().cloned(),
            kind: self.kind.to_owned(),
        }
    }
}

impl<'a> From<&'a PackageName> for ConflictItemRef<'a> {
    fn from(package: &'a PackageName) -> Self {
        Self {
            package: Some(package),
            kind: ConflictKindRef::Project,
        }
    }
}

impl<'a> From<(&'a PackageName, &'a ExtraName)> for ConflictItemRef<'a> {
    fn from((package, extra): (&'a PackageName, &'a ExtraName)) -> Self {
        Self {
            package: Some(package),
            kind: ConflictKindRef::Extra(extra),
        }
    }
}

impl<'a> From<(&'a PackageName, &'a GroupName)> for ConflictItemRef<'a> {
    fn from((package, group): (&'a PackageName, &'a GroupName)) -> Self {
        Self {
            package: Some(package),
            kind: ConflictKindRef::Group(group),
        }
    }
}

impl<'a> From<&'a GroupName> for ConflictItemRef<'a> {
    fn from(group: &'a GroupName) -> Self {
        Self {
            package: None,
            kind: ConflictKindRef::Group(group),
        }
    }
}

impl hashbrown::Equivalent<ConflictItem> for ConflictItemRef<'_> {
    fn equivalent(&self, key: &ConflictItem) -> bool {
        key.as_ref() == *self
    }
}

/// The actual conflicting data for a package.
///
/// That is, either an extra or a group name, or the entire project itself.
#[derive(Debug, Clone, Eq, Hash, PartialEq, PartialOrd, Ord)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum ConflictKind {
    Extra(ExtraName),
    Group(GroupName),
    Project,
}

impl ConflictKind {
    /// If this conflict corresponds to an extra, then return the
    /// extra name.
    fn extra(&self) -> Option<&ExtraName> {
        match self {
            Self::Extra(extra) => Some(extra),
            Self::Group(_) | Self::Project => None,
        }
    }

    /// If this conflict corresponds to a group, then return the
    /// group name.
    fn group(&self) -> Option<&GroupName> {
        match self {
            Self::Group(group) => Some(group),
            Self::Extra(_) | Self::Project => None,
        }
    }

    /// Returns this conflict as a new type with its fields borrowed.
    pub fn as_ref(&self) -> ConflictKindRef<'_> {
        match self {
            Self::Extra(extra) => ConflictKindRef::Extra(extra),
            Self::Group(group) => ConflictKindRef::Group(group),
            Self::Project => ConflictKindRef::Project,
        }
    }
}

/// The actual conflicting data for a package, by reference.
///
/// That is, either a borrowed extra name or a borrowed group name.
#[derive(Debug, Clone, Copy, Eq, Hash, PartialEq, PartialOrd, Ord)]
pub enum ConflictKindRef<'a> {
    Extra(&'a ExtraName),
    Group(&'a GroupName),
    Project,
}

impl ConflictKindRef<'_> {
    /// Converts this borrowed conflict to its owned variant.
    fn to_owned(self) -> ConflictKind {
        match self {
            Self::Extra(extra) => ConflictKind::Extra((*extra).clone()),
            Self::Group(group) => ConflictKind::Group((*group).clone()),
            Self::Project => ConflictKind::Project,
        }
    }
}

impl<'a> From<&'a ExtraName> for ConflictKindRef<'a> {
    fn from(extra: &'a ExtraName) -> Self {
        Self::Extra(extra)
    }
}

impl<'a> From<&'a GroupName> for ConflictKindRef<'a> {
    fn from(group: &'a GroupName) -> Self {
        Self::Group(group)
    }
}

impl PartialEq<ConflictKind> for ConflictKindRef<'_> {
    fn eq(&self, other: &ConflictKind) -> bool {
        other.as_ref() == *self
    }
}

impl<'a> PartialEq<ConflictKindRef<'a>> for ConflictKind {
    fn eq(&self, other: &ConflictKindRef<'a>) -> bool {
        self.as_ref() == *other
    }
}

impl hashbrown::Equivalent<ConflictKind> for ConflictKindRef<'_> {
    fn equivalent(&self, key: &ConflictKind) -> bool {
        key.as_ref() == *self
    }
}

/// An error that occurs when the given conflicting set is invalid somehow.
#[derive(Debug, thiserror::Error)]
pub enum ConflictError {
    /// An error for when there are zero conflicting items.
    #[error("Each set of conflicts must have at least two entries, but found none")]
    ZeroItems,
    /// An error for when there is one conflicting items.
    #[error("Each set of conflicts must have at least two entries, but found only one")]
    OneItem,
    /// An extra needs a package when there is no default project.
    #[error(r#"Expected `package` field in conflicting entry: {{ extra = "{0}" }}"#)]
    MissingPackage(ExtraName),
    /// An error that occurs when all of `package`, `extra` and `group` are missing.
    #[error("Expected `package`, `extra` or `group` field in conflicting entry")]
    MissingPackageAndExtraAndGroup,
    /// An error that occurs when both `extra` and `group` are present.
    #[error("Expected one of `extra` or `group` in conflicting entry, but found both")]
    FoundExtraAndGroup,
    #[error("Dependency group `{0}` includes conflicting groups")]
    ConflictingIncludes(GroupName),
}

/// Conflicts declared in `pyproject.toml`.
///
/// An entry without a package refers to the current project. In a workspace root
/// without a `[project]` table, only dependency groups can omit the package.
#[derive(Debug, Default, Clone, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct SchemaConflicts(Vec<SchemaConflictSet>);

impl SchemaConflicts {
    /// Resolve entries without an explicit package relative to the declaring project.
    pub fn to_conflicts(&self, package: Option<&PackageName>) -> Result<Conflicts, ConflictError> {
        let mut conflicting = Conflicts::empty();
        for tool_uv_set in &self.0 {
            let mut set = vec![];
            for item in &tool_uv_set.0 {
                set.push(ConflictItem::try_from(SchemaConflictItem {
                    package: item.package.as_ref().or(package).cloned(),
                    kind: item.kind.clone(),
                })?);
            }
            let set = ConflictSet::try_from(set)?;
            conflicting.push(set);
        }
        Ok(conflicting)
    }
}

/// A set of mutually exclusive entries in `tool.uv.conflicts`.
#[derive(Debug, Default, Clone, Eq, PartialEq, serde::Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
struct SchemaConflictSet(Vec<SchemaConflictItem>);

/// A conflict entry before resolving the default package.
#[derive(
    Debug, Clone, Eq, Hash, PartialEq, PartialOrd, Ord, serde::Deserialize, serde::Serialize,
)]
#[serde(
    deny_unknown_fields,
    try_from = "ConflictItemWire",
    into = "ConflictItemWire"
)]
struct SchemaConflictItem {
    package: Option<PackageName>,
    kind: ConflictKind,
}

#[cfg(feature = "schemars")]
impl schemars::JsonSchema for SchemaConflictItem {
    fn schema_name() -> Cow<'static, str> {
        Cow::Borrowed("SchemaConflictItem")
    }

    fn json_schema(generator: &mut schemars::generate::SchemaGenerator) -> schemars::Schema {
        <ConflictItemWire as schemars::JsonSchema>::json_schema(generator)
    }
}

impl<'de> serde::Deserialize<'de> for SchemaConflictSet {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let items = Vec::<SchemaConflictItem>::deserialize(deserializer)?;
        Self::try_from(items).map_err(serde::de::Error::custom)
    }
}

impl TryFrom<Vec<SchemaConflictItem>> for SchemaConflictSet {
    type Error = ConflictError;

    fn try_from(items: Vec<SchemaConflictItem>) -> Result<Self, ConflictError> {
        match items.iter().collect::<BTreeSet<_>>().len() {
            0 => return Err(ConflictError::ZeroItems),
            1 => return Err(ConflictError::OneItem),
            _ => {}
        }
        Ok(Self(items))
    }
}

/// A single item in a conflicting set.
///
/// Each item is a pair of an (optional) package and a corresponding extra or group name for that
/// package.
#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
struct ConflictItemWire {
    #[serde(default)]
    package: Option<PackageName>,
    #[serde(default)]
    extra: Option<ExtraName>,
    #[serde(default)]
    group: Option<GroupName>,
}

impl TryFrom<SchemaConflictItem> for ConflictItem {
    type Error = ConflictError;

    fn try_from(item: SchemaConflictItem) -> Result<Self, ConflictError> {
        match (item.package, item.kind) {
            (Some(package), kind) => Ok(Self {
                package: Some(package),
                kind,
            }),
            (None, ConflictKind::Group(group)) => Ok(Self::from(group)),
            (None, ConflictKind::Extra(extra)) => Err(ConflictError::MissingPackage(extra)),
            (None, ConflictKind::Project) => Err(ConflictError::MissingPackageAndExtraAndGroup),
        }
    }
}

impl From<ConflictItem> for SchemaConflictItem {
    fn from(item: ConflictItem) -> Self {
        Self {
            package: item.package,
            kind: item.kind,
        }
    }
}

impl TryFrom<ConflictItemWire> for SchemaConflictItem {
    type Error = ConflictError;

    fn try_from(wire: ConflictItemWire) -> Result<Self, ConflictError> {
        let package = wire.package;
        match (wire.extra, wire.group) {
            (Some(_), Some(_)) => Err(ConflictError::FoundExtraAndGroup),
            (None, None) => {
                let Some(package) = package else {
                    return Err(ConflictError::MissingPackageAndExtraAndGroup);
                };
                Ok(Self {
                    package: Some(package),
                    kind: ConflictKind::Project,
                })
            }
            (Some(extra), None) => Ok(Self {
                package,
                kind: ConflictKind::Extra(extra),
            }),
            (None, Some(group)) => Ok(Self {
                package,
                kind: ConflictKind::Group(group),
            }),
        }
    }
}

impl From<SchemaConflictItem> for ConflictItemWire {
    fn from(item: SchemaConflictItem) -> Self {
        match item.kind {
            ConflictKind::Extra(extra) => Self {
                package: item.package,
                extra: Some(extra),
                group: None,
            },
            ConflictKind::Group(group) => Self {
                package: item.package,
                extra: None,
                group: Some(group),
            },
            ConflictKind::Project => Self {
                package: item.package,
                extra: None,
                group: None,
            },
        }
    }
}

/// An inference about whether a conflicting item is always included or
/// excluded.
///
/// We collect these for each node in the graph after determining which
/// extras/groups are activated for each node. Once we know what's
/// activated, we can infer what must also be *inactivated* based on what's
/// conflicting with it. So for example, if we have a conflict marker like
/// `extra == 'foo' and extra != 'bar'`, and `foo` and `bar` have been
/// declared as conflicting, and we are in a part of the graph where we
/// know `foo` must be activated, then it follows that `extra != 'bar'`
/// must always be true. Because if it were false, it would imply both
/// `foo` and `bar` were activated simultaneously, which uv guarantees
/// won't happen.
///
/// We then use these inferences to simplify the conflict markers.
#[derive(Clone, Debug, Eq, Hash, PartialEq, PartialOrd, Ord)]
pub struct Inference {
    pub included: bool,
    pub item: ConflictItem,
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use anyhow::Result;
    use uv_normalize::{GroupName, PackageName};

    use super::{ConflictItem, ConflictSet, Conflicts};
    use crate::DependencyGroups;

    fn conflict_set(package: &PackageName, left: &str, right: &str) -> Result<ConflictSet> {
        Ok(ConflictSet::try_from(vec![
            ConflictItem::from((package.clone(), GroupName::from_str(left)?)),
            ConflictItem::from((package.clone(), GroupName::from_str(right)?)),
        ])?)
    }

    /// A group included at the workspace root can share a name with a member's group.
    #[test]
    fn expand_workspace_group_includes() -> Result<()> {
        let mut conflicts: Conflicts = serde_json::from_value(serde_json::json!([
            [{"package": "member", "group": "test"}, {"package": "member", "group": "docs"}],
            [{"group": "test"}, {"group": "docs"}],
        ]))?;
        let groups: DependencyGroups = serde_json::from_value(serde_json::json!({
            "test": [],
            "docs": [],
            "dev": [{ "include-group": "test" }],
        }))?;

        conflicts.expand_transitive_group_includes(None, &groups)?;

        let expected: Conflicts = serde_json::from_value(serde_json::json!([
            [{"package": "member", "group": "test"}, {"package": "member", "group": "docs"}],
            [{"group": "test"}, {"group": "docs"}],
            [{"group": "dev"}, {"group": "docs"}],
        ]))?;
        assert_eq!(conflicts, expected);
        Ok(())
    }

    #[test]
    fn reject_conflicting_group_includes() -> Result<()> {
        let mut conflicts: Conflicts = serde_json::from_value(serde_json::json!([
            [{"group": "a"}, {"group": "b"}],
        ]))?;
        let groups: DependencyGroups = serde_json::from_value(serde_json::json!({
            "a": [],
            "b": [],
            "dev": [{ "include-group": "a" }, { "include-group": "b" }],
        }))?;

        let error = conflicts
            .expand_transitive_group_includes(None, &groups)
            .expect_err("a group cannot include both sides of a conflict");
        assert_eq!(
            error.to_string(),
            "Dependency group `dev` includes conflicting groups"
        );
        Ok(())
    }

    #[test]
    fn expand_transitive_group_includes_sorts_only_inferred_sets() -> Result<()> {
        let package = PackageName::from_str("example")?;
        let mut conflicts = Conflicts(vec![
            conflict_set(&package, "outer-a", "inner-b")?,
            conflict_set(&package, "inner-a", "inner-b")?,
        ]);
        let groups: DependencyGroups = serde_json::from_value(serde_json::json!({
            "inner-a": [],
            "inner-b": [],
            "outer-a": [{ "include-group": "inner-a" }],
            "outer-b": [{ "include-group": "inner-b" }],
        }))?;

        conflicts.expand_transitive_group_includes(Some(&package), &groups)?;

        assert_eq!(
            conflicts.0,
            [
                conflict_set(&package, "outer-a", "inner-b")?,
                conflict_set(&package, "inner-a", "inner-b")?,
                conflict_set(&package, "inner-a", "outer-b")?,
                conflict_set(&package, "outer-a", "outer-b")?,
            ]
        );

        Ok(())
    }
}
