use icu_properties::CodePointMapData;
use icu_properties::props::{GeneralCategory, GeneralCategoryGroup};

/// Whether uv accepts this console or GUI script name.
///
/// Warehouse requires a full match against Python's `[\w.-]+` and rejects
/// `.` and `..`. uv rejects any name made entirely of dots.
pub fn is_valid_script_name(name: &str) -> bool {
    name.chars().any(|c| c != '.') && name.chars().all(valid_script_char)
}

/// Python's Unicode word characters are letters, numbers and underscore,
/// which differ from Rust regex's `\w`.
fn valid_script_char(c: char) -> bool {
    if c.is_ascii() {
        return c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-');
    }
    let category = CodePointMapData::<GeneralCategory>::new().get(c);
    GeneralCategoryGroup::Letter.contains(category)
        || GeneralCategoryGroup::Number.contains(category)
}
