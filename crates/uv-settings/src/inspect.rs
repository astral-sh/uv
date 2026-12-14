use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::Serialize;
use tracing::info_span;

use uv_dirs::{system_config_file, user_config_dir};
use uv_options_metadata::{OptionField, OptionSet, OptionsMetadata, Visit};
use uv_static::{EnvVars, parse_boolish_environment_variable};
use uv_warnings::warn_user;

use crate::{Error, Options, PyProjectToml, read_file, validate_uv_toml};

/// The source layer of a configuration file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConfigOrigin {
    /// An explicit `--config-file` or `UV_CONFIG_FILE`.
    CommandLine,
    /// A project or workspace `uv.toml` or `pyproject.toml`.
    Project,
    /// The user-level `uv.toml`.
    User,
    /// The system-level `uv.toml`.
    System,
}

impl ConfigOrigin {
    /// Return the human-readable name of this configuration origin.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CommandLine => "config-file",
            Self::Project => "project",
            Self::User => "user",
            Self::System => "system",
        }
    }
}

impl fmt::Display for ConfigOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A discovered configuration file candidate.
#[derive(Debug, Clone, Serialize)]
pub struct ConfigFileLocation {
    pub origin: ConfigOrigin,
    pub path: PathBuf,
    pub exists: bool,
}

/// A single source file that contributed to a configuration value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfigSource {
    pub origin: ConfigOrigin,
    pub path: PathBuf,
}

/// A loaded and validated configuration layer.
#[derive(Debug, Clone)]
struct ConfigLayer {
    origin: ConfigOrigin,
    path: PathBuf,
    table: toml::map::Map<String, toml::Value>,
}

/// A resolved configuration key-value pair with its contributing sources.
#[derive(Debug, Clone)]
pub struct ConfigEntry {
    pub key: String,
    pub value: toml::Value,
    pub sources: Vec<ConfigSource>,
}

/// Return the user-level uv configuration directory (`$XDG_CONFIG_HOME/uv` or platform equivalent).
pub fn user_config_uv_dir() -> Option<PathBuf> {
    user_config_dir().map(|dir| dir.join("uv"))
}

/// Discover configuration files in precedence order (highest precedence first).
pub fn discover_config_files(
    discovery_root: &Path,
    config_file: Option<&Path>,
    config_discovery: bool,
) -> Result<Vec<ConfigFileLocation>, Error> {
    if let Some(config_file) = config_file {
        return Ok(vec![ConfigFileLocation {
            origin: ConfigOrigin::CommandLine,
            path: config_file.to_path_buf(),
            exists: config_file.is_file(),
        }]);
    }

    if !config_discovery {
        return Ok(Vec::new());
    }

    let mut locations = Vec::new();

    if let Some(project_path) = find_project_config_file(discovery_root)? {
        locations.push(ConfigFileLocation {
            origin: ConfigOrigin::Project,
            path: project_path,
            exists: true,
        });
    }

    if let Some(dir) = user_config_dir() {
        let user_file = dir.join("uv").join("uv.toml");
        locations.push(ConfigFileLocation {
            origin: ConfigOrigin::User,
            exists: user_file.is_file(),
            path: user_file,
        });
    }

    if parse_boolish_environment_variable(EnvVars::UV_NO_SYSTEM_CONFIG)? != Some(true)
        && let Some(system_file) = system_config_file()
    {
        locations.push(ConfigFileLocation {
            origin: ConfigOrigin::System,
            exists: system_file.is_file(),
            path: system_file,
        });
    }

    Ok(locations)
}

/// Load and validate all existing configuration layers, then resolve merged entries.
pub fn load_config_entries(
    discovery_root: &Path,
    config_file: Option<&Path>,
    config_discovery: bool,
) -> Result<Vec<ConfigEntry>, Error> {
    let layers = load_config_layers(discovery_root, config_file, config_discovery)?;
    Ok(resolve_config_entries(&layers))
}

/// Load and validate all existing configuration layers in precedence order.
fn load_config_layers(
    discovery_root: &Path,
    config_file: Option<&Path>,
    config_discovery: bool,
) -> Result<Vec<ConfigLayer>, Error> {
    let locations = discover_config_files(discovery_root, config_file, config_discovery)?;
    let mut layers = Vec::new();

    for location in locations {
        if !location.exists && location.origin != ConfigOrigin::CommandLine {
            continue;
        }

        let table = match location.origin {
            ConfigOrigin::CommandLine | ConfigOrigin::User | ConfigOrigin::System => {
                load_uv_toml_table(&location.path)?
            }
            ConfigOrigin::Project => {
                if location
                    .path
                    .file_name()
                    .is_some_and(|name| name == "pyproject.toml")
                {
                    load_pyproject_uv_table(&location.path)?
                } else {
                    load_uv_toml_table(&location.path)?
                }
            }
        };

        layers.push(ConfigLayer {
            origin: location.origin,
            path: location.path,
            table,
        });
    }

    Ok(layers)
}

/// Resolve and merge configuration entries across layers using uv's precedence rules.
fn resolve_config_entries(layers: &[ConfigLayer]) -> Vec<ConfigEntry> {
    let mut entries: BTreeMap<String, ConfigEntry> = BTreeMap::new();

    for layer in layers {
        let source = ConfigSource {
            origin: layer.origin,
            path: layer.path.clone(),
        };
        insert_table(&layer.table, None, &source, &mut entries);
    }

    entries.into_values().collect()
}

/// Look up a resolved configuration entry by dotted key (including sub-keys of map settings).
pub fn lookup_config_entry(entries: &[ConfigEntry], key: &str) -> Option<ConfigEntry> {
    if let Some(entry) = entries.iter().find(|entry| entry.key == key) {
        return Some(entry.clone());
    }

    for entry in entries {
        if let Some(rest) = key
            .strip_prefix(&entry.key)
            .and_then(|suffix| suffix.strip_prefix('.'))
            && let Some(subvalue) = lookup_nested_table_value(&entry.value, rest)
        {
            return Some(ConfigEntry {
                key: key.to_string(),
                value: subvalue.clone(),
                sources: entry.sources.clone(),
            });
        }
    }

    None
}

fn lookup_nested_table_value<'a>(value: &'a toml::Value, dotted: &str) -> Option<&'a toml::Value> {
    let mut current = value;
    for part in dotted.split('.') {
        current = current.as_table()?.get(part)?;
    }
    Some(current)
}

/// Return `true` if `key` matches a known uv configuration option or a sub-key of a map option.
pub fn is_known_config_key(key: &str) -> bool {
    let mut visitor = KeyLookupVisitor {
        prefix: String::new(),
        target: key,
        found: false,
    };
    Options::metadata().record(&mut visitor);
    visitor.found
}

struct KeyLookupVisitor<'a> {
    prefix: String,
    target: &'a str,
    found: bool,
}

impl Visit for KeyLookupVisitor<'_> {
    fn record_field(&mut self, name: &str, field: OptionField) {
        if self.found {
            return;
        }
        let full_name = if self.prefix.is_empty() {
            name.to_string()
        } else {
            format!("{}.{name}", self.prefix)
        };
        if full_name == self.target {
            self.found = true;
            return;
        }
        // Allow dotted lookups into map-valued settings (e.g., `exclude-newer-package.foo`).
        if (field.value_type.starts_with("dict")
            || field.value_type.starts_with("map")
            || field.value_type.contains("table"))
            && self
                .target
                .strip_prefix(&full_name)
                .is_some_and(|rest| rest.starts_with('.'))
        {
            self.found = true;
        }
    }

    fn record_set(&mut self, name: &str, group: OptionSet) {
        if self.found {
            return;
        }
        let full_name = if self.prefix.is_empty() {
            name.to_string()
        } else {
            format!("{}.{name}", self.prefix)
        };
        let mut child = KeyLookupVisitor {
            prefix: full_name,
            target: self.target,
            found: false,
        };
        group.record(&mut child);
        self.found = child.found;
    }
}

fn insert_table(
    table: &toml::map::Map<String, toml::Value>,
    prefix: Option<&str>,
    source: &ConfigSource,
    entries: &mut BTreeMap<String, ConfigEntry>,
) {
    for (key, value) in table {
        let full_key = match prefix {
            Some(prefix) => format!("{prefix}.{key}"),
            None => key.clone(),
        };

        match value {
            toml::Value::Table(subtable) if is_option_group(&full_key) => {
                insert_table(subtable, Some(&full_key), source, entries);
            }
            toml::Value::Table(subtable) => {
                merge_map_entry(&full_key, subtable, source, entries);
            }
            toml::Value::Array(items) => {
                if let Some(existing) = entries.get_mut(&full_key) {
                    if let toml::Value::Array(existing_items) = &mut existing.value {
                        existing_items.extend(items.iter().cloned());
                        if !existing.sources.contains(source) {
                            existing.sources.push(source.clone());
                        }
                    }
                } else {
                    entries.insert(
                        full_key.clone(),
                        ConfigEntry {
                            key: full_key,
                            value: toml::Value::Array(items.clone()),
                            sources: vec![source.clone()],
                        },
                    );
                }
            }
            scalar => {
                entries
                    .entry(full_key.clone())
                    .or_insert_with(|| ConfigEntry {
                        key: full_key,
                        value: scalar.clone(),
                        sources: vec![source.clone()],
                    });
            }
        }
    }
}

fn merge_map_entry(
    full_key: &str,
    subtable: &toml::map::Map<String, toml::Value>,
    source: &ConfigSource,
    entries: &mut BTreeMap<String, ConfigEntry>,
) {
    if let Some(existing) = entries.get_mut(full_key) {
        if let toml::Value::Table(existing_table) = &mut existing.value {
            let mut changed = false;
            for (k, v) in subtable {
                if !existing_table.contains_key(k) {
                    existing_table.insert(k.clone(), v.clone());
                    changed = true;
                }
            }
            if changed && !existing.sources.contains(source) {
                existing.sources.push(source.clone());
            }
        }
    } else {
        entries.insert(
            full_key.to_string(),
            ConfigEntry {
                key: full_key.to_string(),
                value: toml::Value::Table(subtable.clone()),
                sources: vec![source.clone()],
            },
        );
    }
}

/// Return `true` if `key` is a nested option group (e.g., `pip`, `audit`) rather than a
/// map-valued leaf option (e.g., `config-settings`).
fn is_option_group(key: &str) -> bool {
    struct GroupVisitor<'a> {
        prefix: String,
        target: &'a str,
        is_group: bool,
    }

    impl Visit for GroupVisitor<'_> {
        fn record_field(&mut self, _name: &str, _field: OptionField) {}

        fn record_set(&mut self, name: &str, group: OptionSet) {
            if self.is_group {
                return;
            }
            let full_name = if self.prefix.is_empty() {
                name.to_string()
            } else {
                format!("{}.{name}", self.prefix)
            };
            if full_name == self.target {
                self.is_group = true;
                return;
            }
            let mut child = GroupVisitor {
                prefix: full_name,
                target: self.target,
                is_group: false,
            };
            group.record(&mut child);
            self.is_group = child.is_group;
        }
    }

    let mut visitor = GroupVisitor {
        prefix: String::new(),
        target: key,
        is_group: false,
    };
    Options::metadata().record(&mut visitor);
    visitor.is_group
}

fn find_project_config_file(path: &Path) -> Result<Option<PathBuf>, Error> {
    for ancestor in path.ancestors() {
        let uv_toml = ancestor.join("uv.toml");
        if uv_toml.is_file() {
            return Ok(Some(uv_toml));
        }

        let pyproject = ancestor.join("pyproject.toml");
        match fs_err::read_to_string(&pyproject) {
            Ok(content) => {
                let parsed = info_span!(
                    "toml::from_str inspect pyproject.toml",
                    path = %pyproject.display()
                )
                .in_scope(|| toml::from_str::<PyProjectToml>(&content));
                match parsed {
                    Ok(doc) if doc.tool.as_ref().and_then(|t| t.uv.as_ref()).is_some() => {
                        return Ok(Some(pyproject));
                    }
                    Ok(_) => {}
                    Err(err) => {
                        warn_user!(
                            "Failed to parse `{}` during settings discovery:\n{}",
                            pyproject.display(),
                            textwrap::indent(&err.to_string(), "  ")
                        );
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(None)
}

fn load_uv_toml_table(path: &Path) -> Result<toml::map::Map<String, toml::Value>, Error> {
    let _ = validate_uv_toml(path, read_file(path)?)?;
    let content = fs_err::read_to_string(path)?;
    let table = toml::from_str::<toml::Table>(&content)
        .map_err(|err| Error::UvToml(path.to_path_buf(), Box::new(err)))?;
    Ok(table)
}

fn load_pyproject_uv_table(path: &Path) -> Result<toml::map::Map<String, toml::Value>, Error> {
    let content = fs_err::read_to_string(path)?;
    let table = toml::from_str::<toml::Table>(&content)
        .map_err(|err| Error::PyprojectToml(path.to_path_buf(), Box::new(err)))?;
    let uv_table = table
        .get("tool")
        .and_then(toml::Value::as_table)
        .and_then(|tool| tool.get("uv"))
        .and_then(toml::Value::as_table)
        .cloned()
        .unwrap_or_default();
    Ok(uv_table)
}
