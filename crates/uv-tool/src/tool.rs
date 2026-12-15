use std::collections::BTreeSet;
use std::fmt::{self, Display, Formatter};
use std::path::PathBuf;

use serde::Deserialize;
use toml_edit::{Array, Item, Table, Value, value};

use uv_configuration::ExcludeDependency;
use uv_distribution_types::{NameRequirementSpecification, Requirement, RequirementSource};
use uv_fs::{PortablePath, Simplified};
use uv_installer::SitePackages;
use uv_macros::DeserializeUntagged;
use uv_normalize::PackageName;
use uv_pypi_types::VerbatimParsedUrl;
use uv_python_interpreter::PythonEnvironment;
use uv_python_types::PythonRequest;
use uv_settings::{
    ToolBuildDefaults, ToolBuildMetadata, ToolBuildRules, ToolOptions, ToolOptionsWire,
};

/// A tool entry.
#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "ToolWire", into = "ToolWire")]
pub struct Tool {
    /// The requirements requested by the user during installation.
    ///
    /// The first requirement is the tool target itself; any remaining requirements come from
    /// `--with`.
    requirements: Vec<Requirement>,
    /// The constraints requested by the user during installation.
    constraints: Vec<Requirement>,
    /// The overrides requested by the user during installation.
    overrides: Vec<Requirement>,
    /// The excludes requested by the user during installation.
    excludes: Vec<ExcludeDependency>,
    /// The build constraints requested by the user during installation.
    build_constraints: Vec<NameRequirementSpecification>,
    /// The Python requested by the user during installation.
    python: Option<PythonRequest>,
    /// A mapping of entry point names to their metadata.
    entrypoints: Vec<ToolEntrypoint>,
    /// The [`ToolOptions`] used to install this tool.
    options: ToolOptions,
    build_defaults: ToolBuildDefaults,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct ToolWire {
    #[serde(default)]
    requirements: Vec<RequirementWire>,
    #[serde(default)]
    constraints: Vec<Requirement>,
    #[serde(default)]
    overrides: Vec<Requirement>,
    #[serde(default)]
    excludes: Vec<ExcludeDependency>,
    #[serde(default)]
    build_constraint_dependencies: Vec<NameRequirementSpecification>,
    python: Option<PythonRequest>,
    entrypoints: Vec<ToolEntrypoint>,
    #[serde(default)]
    options: ToolOptionsWire,
    #[serde(default)]
    reset_no_build: bool,
    #[serde(default)]
    reset_no_binary: bool,
    #[serde(default)]
    explicit_no_build_package: BTreeSet<PackageName>,
    #[serde(default)]
    explicit_no_binary_package: BTreeSet<PackageName>,
    #[serde(default)]
    build_overrides: BTreeSet<PackageName>,
    #[serde(flatten)]
    build_metadata: ToolBuildMetadata,
    #[serde(default)]
    additional_source_exclusions: BTreeSet<PackageName>,
}

#[derive(Debug, Clone, PartialEq, Eq, DeserializeUntagged)]
enum RequirementWire {
    /// A [`Requirement`] following our uv-specific schema.
    #[untagged(map)]
    Requirement(Requirement),
    /// A PEP 508-compatible requirement. We no longer write these, but there might be receipts out
    /// there that still use them.
    #[untagged(string)]
    Deprecated(uv_pep508::Requirement<VerbatimParsedUrl>),
}

impl From<Tool> for ToolWire {
    fn from(tool: Tool) -> Self {
        let additional_source_exclusions = tool
            .build_defaults
            .additional_source_exclusions(&tool.options);
        let (options, build_metadata) = tool.build_defaults.receipt_options(tool.options);
        Self {
            requirements: tool
                .requirements
                .into_iter()
                .map(RequirementWire::Requirement)
                .collect(),
            constraints: tool.constraints,
            overrides: tool.overrides,
            excludes: tool.excludes,
            build_constraint_dependencies: tool.build_constraints,
            python: tool.python,
            entrypoints: tool.entrypoints,
            options,
            build_metadata,
            additional_source_exclusions,
            reset_no_build: tool.build_defaults.reset_no_build,
            reset_no_binary: tool.build_defaults.reset_no_binary,
            explicit_no_build_package: tool.build_defaults.rules.no_build_package,
            explicit_no_binary_package: tool.build_defaults.rules.no_binary_package,
            build_overrides: tool.build_defaults.rules.overrides,
        }
    }
}

impl TryFrom<ToolWire> for Tool {
    type Error = serde::de::value::Error;

    fn try_from(tool: ToolWire) -> Result<Self, Self::Error> {
        let mut build_defaults = ToolBuildDefaults {
            reset_no_build: tool.reset_no_build,
            reset_no_binary: tool.reset_no_binary,
            rules: ToolBuildRules {
                no_build_package: tool.explicit_no_build_package,
                no_binary_package: tool.explicit_no_binary_package,
                overrides: tool.build_overrides,
            },
            ..ToolBuildDefaults::default()
        };
        let options = build_defaults.effective_options(
            tool.options,
            &tool.build_metadata,
            tool.additional_source_exclusions,
        );

        Ok(Self {
            requirements: tool
                .requirements
                .into_iter()
                .map(|req| match req {
                    RequirementWire::Requirement(requirements) => requirements,
                    RequirementWire::Deprecated(requirement) => Requirement::from(requirement),
                })
                .collect(),
            constraints: tool.constraints,
            overrides: tool.overrides,
            excludes: tool.excludes,
            build_constraints: tool.build_constraint_dependencies,
            python: tool.python,
            entrypoints: tool.entrypoints,
            options,
            build_defaults,
        })
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Ord, PartialOrd, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct ToolEntrypoint {
    pub name: String,
    pub install_path: PathBuf,
    pub from: Option<String>,
}

impl Display for ToolEntrypoint {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        cfg_select! {
            windows => {
                write!(
                    f,
                    "{} ({})",
                    self.name,
                    self.install_path
                        .simplified_display()
                        .to_string()
                        .replace('/', "\\")
                )
            },
            unix => {
                write!(
                    f,
                    "{} ({})",
                    self.name,
                    self.install_path.simplified_display()
                )
            },
        }
    }
}

/// Format an array so that each element is on its own line and has a trailing comma.
///
/// Example:
///
/// ```toml
/// requirements = [
///     "foo",
///     "bar",
/// ]
/// ```
fn each_element_on_its_line_array(elements: impl Iterator<Item = impl Into<Value>>) -> Array {
    let mut array = elements
        .map(Into::into)
        .map(|mut value| {
            // Each dependency is on its own line and indented.
            value.decor_mut().set_prefix("\n    ");
            value
        })
        .collect::<Array>();
    // With a trailing comma, inserting another entry doesn't change the preceding line,
    // reducing the diff noise.
    array.set_trailing_comma(true);
    // The line break between the last element's comma and the closing square bracket.
    array.set_trailing("\n");
    array
}

impl Tool {
    /// Create a new `Tool`.
    pub fn new(
        requirements: Vec<Requirement>,
        constraints: Vec<Requirement>,
        overrides: Vec<Requirement>,
        excludes: Vec<ExcludeDependency>,
        build_constraints: Vec<NameRequirementSpecification>,
        python: Option<PythonRequest>,
        entrypoints: impl IntoIterator<Item = ToolEntrypoint>,
        options: ToolOptions,
        build_defaults: ToolBuildDefaults,
    ) -> Self {
        let mut entrypoints: Vec<_> = entrypoints.into_iter().collect();
        entrypoints.sort();
        Self {
            requirements,
            constraints,
            overrides,
            excludes,
            build_constraints,
            python,
            entrypoints,
            options,
            build_defaults,
        }
    }

    /// Create a new [`Tool`] with the given [`ToolOptions`].
    #[must_use]
    pub fn with_options(self, options: ToolOptions, build_defaults: ToolBuildDefaults) -> Self {
        Self {
            options,
            build_defaults,
            ..self
        }
    }

    /// Only omit names from the list read by older versions of `uvx` if the
    /// exclusions do not apply to the tool or any of its installed dependencies.
    pub(crate) fn prepare_source_exclusions(
        &mut self,
        environment: &PythonEnvironment,
    ) -> Result<(), crate::Error> {
        let additional = self
            .build_defaults
            .additional_source_exclusions(&self.options);
        if !additional.is_empty() {
            let packages = SitePackages::from_environment(environment).map_err(|err| {
                crate::Error::EnvironmentRead(environment.root().to_path_buf(), err.to_string())
            })?;
            if additional
                .iter()
                .any(|name| !packages.get_packages(name).is_empty())
            {
                self.build_defaults
                    .use_effective_source_exclusions(&self.options);
            }
        }
        Ok(())
    }

    /// Only an unconditional archive requirement pins the tool directly.
    /// A marker or override can leave the choice to a project's `tool.uv.sources`.
    pub fn direct_archive_name(&self) -> Option<&PackageName> {
        let tool = self.requirements.first()?;
        if !tool.marker.is_true() || self.overrides.iter().any(|rule| rule.name == tool.name) {
            return None;
        }
        match &tool.source {
            RequirementSource::Path { .. } | RequirementSource::Url { .. } => Some(&tool.name),
            RequirementSource::Registry { .. }
            | RequirementSource::Directory { .. }
            | RequirementSource::GitDirectory { .. }
            | RequirementSource::GitPath { .. } => None,
        }
    }

    /// Returns the TOML table for this tool.
    pub(crate) fn to_toml(&self) -> Result<Table, toml_edit::ser::Error> {
        let mut table = Table::new();

        if !self.requirements.is_empty() {
            table.insert("requirements", {
                let requirements = self
                    .requirements
                    .iter()
                    .map(|requirement| {
                        serde::Serialize::serialize(
                            &requirement,
                            toml_edit::ser::ValueSerializer::new(),
                        )
                    })
                    .collect::<Result<Vec<_>, _>>()?;

                let requirements = match requirements.as_slice() {
                    [] => Array::new(),
                    [requirement] => Array::from_iter([requirement]),
                    requirements => each_element_on_its_line_array(requirements.iter()),
                };
                value(requirements)
            });
        }

        if !self.constraints.is_empty() {
            table.insert("constraints", {
                let constraints = self
                    .constraints
                    .iter()
                    .map(|constraint| {
                        serde::Serialize::serialize(
                            &constraint,
                            toml_edit::ser::ValueSerializer::new(),
                        )
                    })
                    .collect::<Result<Vec<_>, _>>()?;

                let constraints = match constraints.as_slice() {
                    [] => Array::new(),
                    [constraint] => Array::from_iter([constraint]),
                    constraints => each_element_on_its_line_array(constraints.iter()),
                };
                value(constraints)
            });
        }

        if !self.overrides.is_empty() {
            table.insert("overrides", {
                let overrides = self
                    .overrides
                    .iter()
                    .map(|r#override| {
                        serde::Serialize::serialize(
                            &r#override,
                            toml_edit::ser::ValueSerializer::new(),
                        )
                    })
                    .collect::<Result<Vec<_>, _>>()?;

                let overrides = match overrides.as_slice() {
                    [] => Array::new(),
                    [r#override] => Array::from_iter([r#override]),
                    overrides => each_element_on_its_line_array(overrides.iter()),
                };
                value(overrides)
            });
        }

        if !self.excludes.is_empty() {
            table.insert("excludes", {
                let excludes = self
                    .excludes
                    .iter()
                    .map(|r#exclude| {
                        serde::Serialize::serialize(
                            &r#exclude,
                            toml_edit::ser::ValueSerializer::new(),
                        )
                    })
                    .collect::<Result<Vec<_>, _>>()?;

                let excludes = match excludes.as_slice() {
                    [] => Array::new(),
                    [r#exclude] => Array::from_iter([r#exclude]),
                    excludes => each_element_on_its_line_array(excludes.iter()),
                };
                value(excludes)
            });
        }

        if !self.build_constraints.is_empty() {
            table.insert("build-constraint-dependencies", {
                let build_constraints = self
                    .build_constraints
                    .iter()
                    .map(|r#build_constraint| {
                        serde::Serialize::serialize(
                            &r#build_constraint,
                            toml_edit::ser::ValueSerializer::new(),
                        )
                    })
                    .collect::<Result<Vec<_>, _>>()?;

                let build_constraints = match build_constraints.as_slice() {
                    [] => Array::new(),
                    [r#build_constraint] => Array::from_iter([r#build_constraint]),
                    build_constraints => each_element_on_its_line_array(build_constraints.iter()),
                };
                value(build_constraints)
            });
        }

        if let Some(ref python) = self.python {
            table.insert(
                "python",
                value(serde::Serialize::serialize(
                    &python,
                    toml_edit::ser::ValueSerializer::new(),
                )?),
            );
        }

        table.insert("entrypoints", {
            let entrypoints = each_element_on_its_line_array(
                self.entrypoints
                    .iter()
                    .map(ToolEntrypoint::to_toml)
                    .map(Table::into_inline_table),
            );
            value(entrypoints)
        });

        // Older versions of uv accept new fields on `[tool]` but reject unknown
        // entries in `[tool.options]`, which would make the whole receipt unreadable.
        if self.build_defaults.reset_no_build {
            table.insert("reset-no-build", value(true));
        }
        if self.build_defaults.reset_no_binary {
            table.insert("reset-no-binary", value(true));
        }
        let (options, metadata) = self.build_defaults.receipt_options(self.options.clone());
        let additional_source_exclusions = self
            .build_defaults
            .additional_source_exclusions(&self.options);
        let rules = &self.build_defaults.rules;
        for (key, names) in [
            ("explicit-no-build-package", &rules.no_build_package),
            ("explicit-no-binary-package", &rules.no_binary_package),
            ("build-overrides", &rules.overrides),
            ("build-conflicts", &metadata.build_conflicts),
            (
                "additional-build-restrictions",
                &metadata.additional_build_restrictions,
            ),
            (
                "additional-wheel-restrictions",
                &metadata.additional_wheel_restrictions,
            ),
            (
                "additional-source-exclusions",
                &additional_source_exclusions,
            ),
        ] {
            if !names.is_empty() {
                table.insert(
                    key,
                    value(Array::from_iter(names.iter().map(PackageName::as_str))),
                );
            }
        }

        if self.options != ToolOptions::default()
            || self.build_defaults.reset_no_build
            || self.build_defaults.reset_no_binary
        {
            let serialized =
                serde::Serialize::serialize(&options, toml_edit::ser::ValueSerializer::new())?;
            let Value::InlineTable(serialized) = serialized else {
                return Err(toml_edit::ser::Error::Custom(
                    "Expected an inline table".to_string(),
                ));
            };
            table.insert("options", Item::Table(serialized.into_table()));
        }

        Ok(table)
    }

    pub fn entrypoints(&self) -> &[ToolEntrypoint] {
        &self.entrypoints
    }

    pub fn requirements(&self) -> &[Requirement] {
        &self.requirements
    }

    pub fn constraints(&self) -> &[Requirement] {
        &self.constraints
    }

    pub fn overrides(&self) -> &[Requirement] {
        &self.overrides
    }

    pub fn excludes(&self) -> &[ExcludeDependency] {
        &self.excludes
    }

    pub fn build_constraints(&self) -> &[NameRequirementSpecification] {
        &self.build_constraints
    }

    pub fn python(&self) -> &Option<PythonRequest> {
        &self.python
    }

    pub fn options(&self) -> &ToolOptions {
        &self.options
    }

    pub fn build_defaults(&self) -> &ToolBuildDefaults {
        &self.build_defaults
    }
}

impl ToolEntrypoint {
    /// Create a new [`ToolEntrypoint`].
    pub fn new(name: &str, install_path: PathBuf, from: String) -> Self {
        let name = name
            .trim_end_matches(std::env::consts::EXE_SUFFIX)
            .to_string();
        Self {
            name,
            install_path,
            from: Some(from),
        }
    }

    /// Returns the TOML table for this entrypoint.
    fn to_toml(&self) -> Table {
        let mut table = Table::new();
        table.insert("name", value(&self.name));
        table.insert(
            "install-path",
            // Use cross-platform slashes so the toml string type does not change
            value(PortablePath::from(&self.install_path).to_string()),
        );
        if let Some(from) = &self.from {
            table.insert("from", value(from));
        }
        table
    }
}
