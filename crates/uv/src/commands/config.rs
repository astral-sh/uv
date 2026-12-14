use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::Path;

use anyhow::{Context, Result, bail};
use owo_colors::OwoColorize;
use serde::Serialize;

use uv_cli::ConfigOutputFormat;
use uv_command_support::{ExitStatus, Printer};
use uv_fs::Simplified;
use uv_preview::{Preview, PreviewFeature};
use uv_settings::{
    ConfigEntry, ConfigSource, discover_config_files, is_known_config_key, load_config_layers,
    lookup_config_entry, resolve_config_entries, user_config_uv_dir,
};
use uv_warnings::warn_user;

fn warn_if_not_preview(preview: Preview) {
    if !preview.is_enabled(PreviewFeature::Config) {
        warn_user!(
            "`uv config` is experimental and may change without warning. Pass `--preview-features {}` to disable this warning.",
            PreviewFeature::Config
        );
    }
}

/// Show the user configuration directory.
pub(crate) fn config_dir(printer: Printer, preview: Preview) -> Result<ExitStatus> {
    warn_if_not_preview(preview);
    let dir = user_config_uv_dir().context("Failed to determine user configuration directory")?;
    writeln!(printer.stdout(), "{}", dir.simplified_display().cyan())?;
    Ok(ExitStatus::Success)
}

/// Show discovered configuration files in precedence order.
pub(crate) fn config_files(
    discovery_root: &Path,
    config_file: Option<&Path>,
    config_discovery: bool,
    output_format: ConfigOutputFormat,
    printer: Printer,
    preview: Preview,
) -> Result<ExitStatus> {
    warn_if_not_preview(preview);
    let files = discover_config_files(discovery_root, config_file, config_discovery)?;

    match output_format {
        ConfigOutputFormat::Text => {
            for file in &files {
                let status = if file.exists { "exists" } else { "missing" };
                writeln!(
                    printer.stdout(),
                    "{}\t{}\t({status})",
                    file.origin.bold(),
                    file.path.simplified_display().cyan(),
                )?;
            }
        }
        ConfigOutputFormat::Json => {
            #[derive(Serialize)]
            struct JsonConfigFile<'a> {
                origin: uv_settings::ConfigOrigin,
                path: &'a Path,
                exists: bool,
            }
            let payload: Vec<JsonConfigFile<'_>> = files
                .iter()
                .map(|file| JsonConfigFile {
                    origin: file.origin,
                    path: &file.path,
                    exists: file.exists,
                })
                .collect();
            let json = serde_json::to_string_pretty(&payload)?;
            writeln!(printer.stdout(), "{json}")?;
        }
    }

    Ok(ExitStatus::Success)
}

/// List active configuration settings.
pub(crate) fn config_list(
    discovery_root: &Path,
    config_file: Option<&Path>,
    config_discovery: bool,
    show_origin: bool,
    output_format: ConfigOutputFormat,
    printer: Printer,
    preview: Preview,
) -> Result<ExitStatus> {
    warn_if_not_preview(preview);
    let layers = load_config_layers(discovery_root, config_file, config_discovery)?;
    let entries = resolve_config_entries(&layers);

    match output_format {
        ConfigOutputFormat::Text => {
            for entry in &entries {
                let formatted = format_toml_value(&entry.value)?;
                if show_origin {
                    let origin = format_sources(&entry.sources);
                    writeln!(
                        printer.stdout(),
                        "{}\t{} = {}",
                        origin.dimmed(),
                        entry.key.bold(),
                        formatted
                    )?;
                } else {
                    writeln!(printer.stdout(), "{} = {}", entry.key.bold(), formatted)?;
                }
            }
        }
        ConfigOutputFormat::Json => {
            if show_origin {
                #[derive(Serialize)]
                struct JsonEntry<'a> {
                    value: &'a toml::Value,
                    sources: &'a [ConfigSource],
                }
                let map: BTreeMap<&str, JsonEntry<'_>> = entries
                    .iter()
                    .map(|entry| {
                        (
                            entry.key.as_str(),
                            JsonEntry {
                                value: &entry.value,
                                sources: &entry.sources,
                            },
                        )
                    })
                    .collect();
                let json = serde_json::to_string_pretty(&map)?;
                writeln!(printer.stdout(), "{json}")?;
            } else {
                let map: BTreeMap<&str, &toml::Value> = entries
                    .iter()
                    .map(|entry| (entry.key.as_str(), &entry.value))
                    .collect();
                let json = serde_json::to_string_pretty(&map)?;
                writeln!(printer.stdout(), "{json}")?;
            }
        }
    }

    Ok(ExitStatus::Success)
}

/// Get the value of a single configuration setting.
pub(crate) fn config_get(
    key: &str,
    discovery_root: &Path,
    config_file: Option<&Path>,
    config_discovery: bool,
    show_origin: bool,
    output_format: ConfigOutputFormat,
    printer: Printer,
    preview: Preview,
) -> Result<ExitStatus> {
    warn_if_not_preview(preview);

    if !is_known_config_key(key) {
        bail!("Unknown configuration key `{key}`");
    }

    let layers = load_config_layers(discovery_root, config_file, config_discovery)?;
    let entries = resolve_config_entries(&layers);

    let Some(entry) = lookup_config_entry(&entries, key) else {
        return Ok(ExitStatus::Failure);
    };

    print_single_entry(&entry, show_origin, output_format, printer)?;
    Ok(ExitStatus::Success)
}

fn print_single_entry(
    entry: &ConfigEntry,
    show_origin: bool,
    output_format: ConfigOutputFormat,
    printer: Printer,
) -> Result<()> {
    match output_format {
        ConfigOutputFormat::Text => {
            let formatted = format_toml_scalar_or_value(&entry.value)?;
            if show_origin {
                let origin = format_sources(&entry.sources);
                writeln!(printer.stdout(), "{}\t{formatted}", origin.dimmed())?;
            } else {
                writeln!(printer.stdout(), "{formatted}")?;
            }
        }
        ConfigOutputFormat::Json => {
            if show_origin {
                #[derive(Serialize)]
                struct JsonGetEntry<'a> {
                    key: &'a str,
                    value: &'a toml::Value,
                    sources: &'a [ConfigSource],
                }
                let payload = JsonGetEntry {
                    key: &entry.key,
                    value: &entry.value,
                    sources: &entry.sources,
                };
                let json = serde_json::to_string_pretty(&payload)?;
                writeln!(printer.stdout(), "{json}")?;
            } else {
                let json = serde_json::to_string_pretty(&entry.value)?;
                writeln!(printer.stdout(), "{json}")?;
            }
        }
    }
    Ok(())
}

fn format_sources(sources: &[ConfigSource]) -> String {
    sources
        .iter()
        .map(|source| format!("{}:{}", source.origin, source.path.simplified_display()))
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_toml_value(value: &toml::Value) -> Result<String> {
    Ok(value.to_string())
}

fn format_toml_scalar_or_value(value: &toml::Value) -> Result<String> {
    match value {
        toml::Value::String(s) => Ok(s.clone()),
        toml::Value::Integer(i) => Ok(i.to_string()),
        toml::Value::Float(f) => Ok(f.to_string()),
        toml::Value::Boolean(b) => Ok(b.to_string()),
        toml::Value::Datetime(dt) => Ok(dt.to_string()),
        _ => format_toml_value(value),
    }
}
