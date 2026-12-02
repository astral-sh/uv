use astral_ini::{Delimiters, Options, Section};
use icu_properties::CodePointMapData;
use icu_properties::props::{GeneralCategory, GeneralCategoryGroup};
use regex::regex;
use serde::Serialize;
use std::borrow::Cow;
use std::io;
use std::path::Path;

use crate::{Error, FormatError};

/// A script defining the name of the runnable entrypoint and the module and function that should be
/// run.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct Script {
    pub(crate) name: String,
    pub(crate) module: String,
    pub(crate) function: String,
}

impl Script {
    /// Parses a script definition like `foo.bar:main` or `foomod:main_bar [bar,baz]`
    ///
    /// <https://packaging.python.org/en/latest/specifications/entry-points/>
    ///
    /// Extras declared by an entry point are accepted but ignored.
    pub(crate) fn from_value(script_name: &str, value: &str) -> Result<Self, FormatError> {
        // "Within a value, readers must accept and ignore spaces (including multiple consecutive spaces) before or after the colon,
        //  between the object reference and the left square bracket, between the extra names and the square brackets and colons delimiting them,
        //  and after the right square bracket."
        // – https://packaging.python.org/en/latest/specifications/entry-points/#file-format
        let captures = regex!(
            r"^(?P<module>[\w\d_\-.]+)\s*:\s*(?P<function>[\w\d_\-.]+)(?:\s*\[\s*(?P<extras>(?:[^,]+,?\s*)+)\])?\s*$"
        )
            .captures(value)
            .ok_or_else(|| FormatError::InvalidConsoleScript(value.to_owned()))?;
        Ok(Self {
            name: script_name.to_string(),
            module: captures.name("module").unwrap().as_str().to_string(),
            function: captures.name("function").unwrap().as_str().to_string(),
        })
    }

    pub(crate) fn import_name(&self) -> &str {
        self.function
            .split_once('.')
            .map_or(&self.function, |(import_name, _)| import_name)
    }
}

/// Warehouse uses Python's `[\w.-]+`. Python's Unicode word characters are
/// letters, numbers and underscore, which differ from Rust regex's `\w`.
fn valid_script_char(c: char) -> bool {
    if c.is_ascii() {
        return c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-');
    }
    let category = CodePointMapData::<GeneralCategory>::new().get(c);
    GeneralCategoryGroup::Letter.contains(category)
        || GeneralCategoryGroup::Number.contains(category)
}

/// `ConfigParser.read_string` splits only on LF, while astral-ini also splits
/// on bare CR. Encode CR as whitespace, keeping indentation width and distinct
/// keys and section names. Escape literal vertical tabs in the line body too.
fn escape_bare_cr(ini: &str) -> Option<String> {
    if !ini.lines().any(|line| line.contains('\r')) {
        return None;
    }
    let mut escaped = String::with_capacity(ini.len());
    for line in ini.lines() {
        let mut indent = true;
        for c in line.chars() {
            indent &= c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}');
            match c {
                '\r' if indent => escaped.push(' '),
                '\r' => escaped.push_str("\x0b\t"),
                '\x0b' if !indent => escaped.push_str("\x0b "),
                _ => escaped.push(c),
            }
        }
        escaped.push('\n');
    }
    Some(escaped)
}

fn unescape_bare_cr(value: &str, escaped: bool) -> Cow<'_, str> {
    if escaped && value.contains('\x0b') {
        Cow::Owned(value.replace("\x0b\t", "\r").replace("\x0b ", "\x0b"))
    } else {
        Cow::Borrowed(value)
    }
}

/// Console and GUI scripts declared by an `entry_points.txt` metadata file.
#[derive(Default)]
pub(crate) struct EntryPoints {
    pub(crate) console_scripts: Vec<Script>,
    pub(crate) gui_scripts: Vec<Script>,
}

impl EntryPoints {
    pub(crate) fn read(path: impl AsRef<Path>, python_minor: u8) -> Result<Self, Error> {
        let ini = match fs_err::read_to_string(path) {
            Ok(ini) => ini,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(err.into()),
        };

        Ok(Self::parse(&ini, python_minor)?)
    }

    fn parse(ini: &str, python_minor: u8) -> Result<Self, FormatError> {
        // Per the Entry Points specification, `entry_points.txt` is a case-sensitive
        // INI file that only uses `=` as the field delimiter.
        // See: <https://packaging.python.org/en/latest/specifications/entry-points/#file-format>
        let escaped = escape_bare_cr(ini);
        let entry_points = Options::default()
            .case_sensitive(true)
            .delimiters(Delimiters::Equals)
            .parse(escaped.as_deref().unwrap_or(ini))
            .map_err(FormatError::InvalidEntryPoints)?;

        for section in ["console_scripts", "gui_scripts"] {
            for (name, _) in entry_points
                .section(section)
                .into_iter()
                .flat_map(Section::iter)
            {
                if matches!(name, "" | "." | "..") || !name.chars().all(valid_script_char) {
                    let name = unescape_bare_cr(name, escaped.is_some());
                    return Err(FormatError::InvalidEntryPointName {
                        section,
                        name: name.into_owned(),
                    });
                }
            }
        }

        let read_scripts = |section| {
            entry_points
                .section(section)
                .into_iter()
                .flat_map(Section::iter)
                .map(|(name, value)| {
                    Script::from_value(name, &unescape_bare_cr(value, escaped.is_some()))
                })
                .collect::<Result<Vec<_>, _>>()
        };
        let mut console_scripts = read_scripts("console_scripts")?;
        let gui_scripts = read_scripts("gui_scripts")?;

        // Special case to generate versioned pip launchers.
        // https://github.com/pypa/pip/blob/3898741e29b7279e7bffe044ecfbe20f6a438b1e/src/pip/_internal/operations/install/wheel.py#L283
        // https://github.com/astral-sh/uv/issues/1593
        // Older pip versions have a wrong `pip3.x` launcher we have to remove, while newer pip versions
        // (post https://github.com/pypa/pip/pull/12536) don't, ...
        console_scripts.retain(|script| {
            let Some((left, right)) = script.name.split_once('.') else {
                return true;
            };
            !(left == "pip3" && right.parse::<u8>().is_ok())
        });
        // ... either has a `pip3` launcher we can use as template for the `pip3.x` users expect.
        if let Some(pip_script) = console_scripts.iter().find(|script| script.name == "pip3") {
            console_scripts.push(Script {
                name: format!("pip3.{python_minor}"),
                ..pip_script.clone()
            });
        }

        Ok(Self {
            console_scripts,
            gui_scripts,
        })
    }
}

#[cfg(test)]
mod test {
    use test_case::test_case;

    use crate::script::{EntryPoints, Script};
    use crate::{Error, FormatError};

    #[test]
    fn warehouse_script_names() -> Result<(), Error> {
        for section in ["console_scripts", "gui_scripts"] {
            for name in [
                "Tool_2", ".tool", "tool.", "café", "cmd²", "\u{088f}", "a-b",
            ] {
                let points = EntryPoints::parse(&format!("[{section}]\n{name} = pkg:main"), 12)?;
                let scripts = if section == "console_scripts" {
                    points.console_scripts
                } else {
                    points.gui_scripts
                };
                assert_eq!(scripts[0].name, name);
            }
            for name in [
                ".",
                "..",
                "foo+bar",
                "two words",
                "tool[extra]",
                "subdir/tool",
                r"subdir\tool",
                "cafe\u{301}",
                "a\u{203f}b",
                "[example",
                "pip3.+1",
                "a\rb",
                "a\x0b\rb",
                "a\tb",
            ] {
                let result = EntryPoints::parse(&format!("[{section}]\n{name} = pkg:main"), 12);
                assert!(
                    matches!(result, Err(FormatError::InvalidEntryPointName { section: group, name: invalid }) if group == section && invalid == name),
                    "[{section}]: {name:?}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn warehouse_ini_boundaries() -> Result<(), Error> {
        for section in ["custom", "Console_scripts", "DEFAULT"] {
            EntryPoints::parse(&format!("[{section}]\nsubdir/tool = pkg:main"), 12)?;
        }
        for section in ["console_scripts", "gui_scripts"] {
            assert!(
                EntryPoints::parse(
                    &format!("[DEFAULT]\nsubdir/tool = pkg:main\n[{section}]"),
                    12
                )
                .is_err()
            );
        }
        let points = EntryPoints::parse(
            "[console_scripts]\n[example] = pkg:main\nbad+key = value",
            12,
        )?;
        assert!(points.console_scripts.is_empty());
        for newline in ["\n", "\r\n"] {
            assert!(
                EntryPoints::parse(&format!("[console_scripts]{newline}bad+key = pkg:main"), 12)
                    .is_err()
            );
        }
        let points = EntryPoints::parse("[console_scripts]\rbad+key = pkg:main", 12)?;
        assert!(points.console_scripts.is_empty());
        Ok(())
    }

    #[test_case("foomod:main"; "no extras")]
    #[test_case("foomod:main_bar [bar,baz]"; "multiple extras")]
    #[test_case("pylutron_caseta.cli:lap_pair[cli]"; "dotted module")]
    fn test_valid_script_names(value: &str) {
        assert!(Script::from_value("script", value).is_ok());
    }

    #[test_case(""; "empty")]
    #[test_case(":weh"; "missing module")]
    #[test_case("foomod:main_bar [bar"; "malformed extras")]
    #[test_case("pylutron_caseta"; "missing function part")]
    #[test_case("weh:"; "empty function")]
    fn test_invalid_script_names(value: &str) {
        assert!(Script::from_value("script", value).is_err());
    }

    #[test]
    fn test_split_of_import_name_from_function() {
        let entrypoint = "foomod:mod_bar.sub_foo.func_baz";

        let script = Script::from_value("script", entrypoint).unwrap();
        assert_eq!(script.function, "mod_bar.sub_foo.func_baz");
        assert_eq!(script.import_name(), "mod_bar");
    }

    #[test]
    fn test_pip3_entry_point_modification() {
        // Notably pip only applies the modification hack to entry points
        // called "pip" and "easy_install" -- if there are abi3 style wheels
        // that contain other versioned entry points, they keep their (probably
        // incorrect) suffixes.
        let sample_ini = "
[console_scripts]
pip = a:b1
pip3 = a:b2
pip3.11 = a:b3
pip3.x = a:b4
pip4.11 = a:b5
memray = a:b6
memray3.11 = a:b7
";
        let mut console_scripts = EntryPoints::parse(sample_ini, 99).unwrap().console_scripts;
        console_scripts.sort();

        assert_eq!(
            Some(&Script {
                name: "memray".to_string(),
                module: "a".to_string(),
                function: "b6".to_string()
            }),
            console_scripts.first()
        );
        assert_eq!(
            Some(&Script {
                name: "memray3.11".to_string(),
                module: "a".to_string(),
                function: "b7".to_string()
            }),
            console_scripts.get(1)
        );
        assert_eq!(
            Some(&Script {
                name: "pip".to_string(),
                module: "a".to_string(),
                function: "b1".to_string()
            }),
            console_scripts.get(2)
        );
        assert_eq!(
            Some(&Script {
                name: "pip3".to_string(),
                module: "a".to_string(),
                function: "b2".to_string()
            }),
            console_scripts.get(3)
        );
        assert_eq!(
            Some(&Script {
                name: "pip3.99".to_string(),
                module: "a".to_string(),
                function: "b2".to_string()
            }),
            console_scripts.get(4)
        );
        assert_eq!(
            Some(&Script {
                name: "pip3.x".to_string(),
                module: "a".to_string(),
                function: "b4".to_string()
            }),
            console_scripts.get(5)
        );
    }

    #[test]
    fn test_rejects_non_equals_entry_point_delimiters() {
        let sample_ini = "
[console_scripts]
script: package.module:main
";

        assert!(EntryPoints::parse(sample_ini, 99).is_err());
    }

    #[test]
    fn test_case_sensitive_entry_points() -> Result<(), Error> {
        let sample_ini = "
[console_scripts]
Command = example:main
command = example:other
";
        let entry_points = EntryPoints::parse(sample_ini, 99)?;

        assert_eq!(
            entry_points
                .console_scripts
                .iter()
                .map(|script| script.name.as_str())
                .collect::<Vec<_>>(),
            ["Command", "command"]
        );
        Ok(())
    }
}
