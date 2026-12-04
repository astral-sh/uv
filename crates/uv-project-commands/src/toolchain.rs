use anyhow::Result;

use uv_configuration::{
    BuildOptions, DependencyGroupsWithDefaults, ExtrasSpecificationWithDefaults, InstallOptions,
};
use uv_distribution_types::Resolution;
use uv_lock::{Installable, Lock, SelectedDependency};
use uv_normalize::{GroupName, PackageName};
use uv_python_interpreter::Interpreter;
use uv_resolve_operations::{resolution_markers, resolution_tags};
use uv_workspace::VirtualProject;

/// A locked package selected for use as a project tool.
pub(super) struct LockedTool<'lock> {
    dependency: SelectedDependency<'lock>,
    requires_separate_environment: bool,
}

impl<'lock> LockedTool<'lock> {
    fn dependency(&self) -> &SelectedDependency<'lock> {
        &self.dependency
    }

    /// Returns `true` if the tool must be installed outside the selected project environment.
    pub(super) fn requires_separate_environment(&self) -> bool {
        self.requires_separate_environment
    }
}

/// Find a tool in a dependency group, falling back to the current project's production
/// dependencies.
pub(super) fn find_locked_tool<'lock>(
    project: &VirtualProject,
    target: &impl Installable<'lock>,
    interpreter: &Interpreter,
    package_name: &PackageName,
    dependency_group: &GroupName,
    extras: &ExtrasSpecificationWithDefaults,
    groups: &DependencyGroupsWithDefaults,
) -> Result<Option<LockedTool<'lock>>> {
    let marker_environment = interpreter.to_resolver_marker_environment();
    let select = |group: Option<&GroupName>| {
        target
            .select_dependency(
                project.project_name(),
                package_name,
                group,
                marker_environment.markers(),
                extras,
                groups,
            )
            .map_err(anyhow::Error::msg)
    };
    let (dependency, installed) = if let Some(dependency) = select(Some(dependency_group))? {
        (
            dependency,
            target.includes_group(project.project_name(), dependency_group, groups),
        )
    } else if project.project_name().is_some()
        && let Some(dependency) = select(None)?
    {
        (dependency, groups.prod())
    } else {
        return Ok(None);
    };

    Ok(Some(LockedTool {
        dependency,
        requires_separate_environment: !installed,
    }))
}

/// Materialize the exact dependency subgraph for a locked tool selection.
pub(super) fn resolution_from_lock(
    project: &VirtualProject,
    lock: &Lock,
    tool: &LockedTool<'_>,
    interpreter: &Interpreter,
    build_options: &BuildOptions,
) -> Result<Resolution> {
    let marker_environment = resolution_markers(None, None, interpreter);
    let tags = resolution_tags(None, None, interpreter)?;
    Ok(lock.to_resolution_from_dependency(
        project.workspace().install_path(),
        tool.dependency(),
        project.project_name(),
        &marker_environment,
        &tags,
        build_options,
        &InstallOptions::default(),
    )?)
}
