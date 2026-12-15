use serde::Serialize;
use uv_distribution_types::Name;
use uv_normalize::PackageName;

use crate::{ChangeEventKind, Changelog};

#[derive(Serialize, Debug, Default)]
#[serde(rename_all = "snake_case")]
enum SchemaVersion {
    /// An unstable, experimental schema.
    #[default]
    Preview,
}

#[derive(Serialize, Debug, Default)]
pub struct SchemaReport {
    /// The version of the schema.
    version: SchemaVersion,
}

/// A summary of all package changes made or planned during an installation.
#[derive(Serialize, Debug, Clone, Default)]
pub struct PackageChangesReport(Vec<PackageChangeReport>);

impl PackageChangesReport {
    /// Return `true` if the report has no package or metadata changes.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn from_changelog(changelog: &Changelog) -> Self {
        let mut changes: Vec<_> = changelog
            .changes
            .iter()
            .map(|event| PackageChangeReport {
                name: event.dist.name().clone(),
                version: event.dist.version().cloned(),
                action: event.kind,
            })
            .collect();

        changes.sort_by(|a, b| {
            a.name
                .cmp(&b.name)
                .then_with(|| a.action.cmp(&b.action))
                .then_with(|| a.version.cmp(&b.version))
        });
        Self(changes)
    }
}

/// A summary of a single package change made or planned during an installation.
#[derive(Serialize, Debug, Clone)]
struct PackageChangeReport {
    /// The normalized package name.
    name: PackageName,
    /// The resolved version of the package.
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<uv_pep440::Version>,
    /// The action that was taken for the package.
    action: ChangeEventKind,
}
