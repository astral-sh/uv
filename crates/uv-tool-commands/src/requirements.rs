use std::sync::Arc;

use uv_cache::Cache;
use uv_client::{BaseClientBuilder, RegistryClientBuilder};
use uv_command_support::Printer;
use uv_configuration::{Concurrency, Constraints, ExtrasSpecification, GitLfsSetting};
use uv_dispatch::{BuildDispatch, SharedState};
use uv_distribution::{DistributionDatabase, LoweredExtraBuildDependencies};
use uv_distribution_types::{Requirement, UnresolvedRequirementSpecification};
use uv_normalize::PackageName;
use uv_preview::Preview;
use uv_python_interpreter::{Interpreter, PythonEnvironment};
use uv_requirements::{
    NamedRequirementsResolver, SourceTree, SourceTreeResolution, SourceTreeResolver,
    partition_requirements,
};
use uv_resolve_operations::reporters::ResolverReporter;
use uv_resolver::FlatIndex;
use uv_settings::ResolverSettings;
use uv_torch::TorchStrategy;
use uv_types::{BuildIsolation, HashStrategy, SourceTreeEditablePolicy};
use uv_workspace::WorkspaceCache;

use crate::error::ToolError;

pub(super) struct ResolvedRequirements {
    pub(super) requirements: Vec<Requirement>,
    pub(super) project: Option<PackageName>,
}

/// Resolve unnamed requirements and project dependencies into named requirements.
pub(super) async fn resolve_requirements(
    requirements: Vec<UnresolvedRequirementSpecification>,
    source_trees: &[SourceTree],
    interpreter: &Interpreter,
    settings: &ResolverSettings,
    build_constraints: &Constraints,
    client_builder: &BaseClientBuilder<'_>,
    state: &SharedState,
    concurrency: &Concurrency,
    cache: &Cache,
    workspace_cache: &WorkspaceCache,
    printer: Printer,
    preview: Preview,
    lfs: GitLfsSetting,
) -> Result<ResolvedRequirements, ToolError> {
    let requirements: Vec<_> = requirements
        .into_iter()
        .map(|mut spec| {
            spec.requirement =
                spec.requirement
                    .augment_requirement(None, None, None, lfs.into(), None);
            spec
        })
        .collect();
    let (mut requirements, unnamed) = partition_requirements(requirements);

    if unnamed.is_empty() && source_trees.is_empty() {
        return Ok(ResolvedRequirements {
            requirements,
            project: None,
        });
    }

    // Extract the project settings.
    let ResolverSettings {
        build_options,
        config_setting,
        config_settings_package,
        dependency_metadata,
        variants_target,
        exclude_newer,
        fork_strategy: _,
        index_locations,
        index_strategy,
        keyring_provider,
        link_mode,
        build_isolation,
        build_hash_checking,
        extra_build_dependencies,
        extra_build_variables,
        prerelease: _,
        resolution: _,
        sources,
        torch_backend,
        cuda_driver_version,
        amd_gpu_architecture,
        upgrade: _,
    } = settings;

    let client_builder = client_builder.clone().keyring(*keyring_provider);

    // Determine the PyTorch backend.
    let torch_backend = torch_backend
        .map(|mode| {
            TorchStrategy::from_mode(
                mode,
                interpreter.platform().os(),
                cuda_driver_version.clone(),
                *amd_gpu_architecture,
            )
        })
        .transpose()
        .ok()
        .flatten();

    // Initialize the registry client.
    let client = RegistryClientBuilder::new(client_builder, cache.clone())
        .index_locations(index_locations.clone())
        .index_strategy(*index_strategy)
        .torch_backend(torch_backend.clone())
        .markers(interpreter.markers())
        .platform(interpreter.platform())
        .build()?;

    // Determine whether to enable build isolation.
    let environment;
    let build_isolation = match build_isolation {
        uv_configuration::BuildIsolation::Isolate => BuildIsolation::Isolated,
        uv_configuration::BuildIsolation::Shared => {
            environment = PythonEnvironment::from_interpreter(interpreter.clone());
            BuildIsolation::Shared(&environment)
        }
        uv_configuration::BuildIsolation::SharedPackage(packages) => {
            environment = PythonEnvironment::from_interpreter(interpreter.clone());
            BuildIsolation::SharedPackage(&environment, packages)
        }
    };

    // TODO(charlie): These are all default values. We should consider whether we want to make them
    // optional on the downstream APIs.
    let hasher = HashStrategy::default();
    let build_hasher = HashStrategy::from_constraints(
        build_constraints,
        Some(&interpreter.to_resolver_marker_environment()),
        *build_hash_checking,
    )
    .map_err(uv_requirements::Error::from)?;
    let flat_index = FlatIndex::load(&client, cache, index_locations)
        .await
        .map_err(|error| uv_requirements::Error::FlatIndex(Box::new(error)))?;

    // Lower the extra build dependencies, if any.
    let extra_build_requires =
        LoweredExtraBuildDependencies::from_non_lowered(extra_build_dependencies.clone())
            .into_inner();

    // Create a build dispatch.
    let build_dispatch = BuildDispatch::new(
        &client,
        cache,
        build_constraints,
        interpreter,
        variants_target.as_ref(),
        index_locations,
        &flat_index,
        dependency_metadata,
        state.clone(),
        *index_strategy,
        config_setting,
        config_settings_package,
        build_isolation,
        &extra_build_requires,
        extra_build_variables,
        *link_mode,
        build_options,
        &build_hasher,
        exclude_newer.clone(),
        sources.clone(),
        SourceTreeEditablePolicy::Project,
        workspace_cache.clone(),
        concurrency.clone(),
        preview,
    );

    let database = || {
        DistributionDatabase::new(
            &client,
            &build_dispatch,
            concurrency.downloads_semaphore.clone(),
        )
    };
    let reporter = Arc::new(ResolverReporter::from(printer));
    if !unnamed.is_empty() {
        requirements.extend(
            NamedRequirementsResolver::new(&hasher, state.index(), database())
                .with_reporter(reporter.clone())
                .resolve(unnamed.into_iter())
                .await?,
        );
    }
    let mut project = None;
    if !source_trees.is_empty() {
        let projects = SourceTreeResolver::new(
            &ExtrasSpecification::default(),
            &hasher,
            state.index(),
            database(),
        )
        .with_reporter(reporter)
        .resolve(source_trees.iter())
        .await?;
        if let [resolution] = projects.as_slice() {
            project = Some(resolution.project().clone());
        }
        requirements.extend(
            projects
                .into_iter()
                .flat_map(SourceTreeResolution::into_requirements),
        );
    }

    Ok(ResolvedRequirements {
        requirements,
        project,
    })
}
