use arcstr::ArcStr;
use itertools::Itertools;
use smallvec::SmallVec;
use std::str::FromStr;
use std::sync::Arc;
use uv_normalize::{
    ExtraName, GroupName, InvalidVariantComponent, VariantFeature, VariantNamespace, VariantValue,
};
use uv_pep440::{Version, VersionPattern, VersionSpecifier};

use crate::cursor::Cursor;
use crate::marker::MarkerValueExtra;
use crate::marker::lowering::CanonicalMarkerListPair;
use crate::marker::tree::{ContainerOperator, MarkerValueList};
use crate::{
    ExtraOperator, MarkerExpression, MarkerOperator, MarkerTree, MarkerValue, MarkerValueString,
    MarkerValueVersion, MarkerWarningKind, Pep508Error, Pep508ErrorSource, Pep508Url, Reporter,
};

/// Where a marker is declared determines whether it can refer to a wheel variant.
#[derive(Debug, Clone, Copy)]
pub(crate) enum MarkerContext {
    Environment,
    Dependency,
    UnnamedRequirement { marker_start: usize },
}

/// ```text
/// version_cmp   = wsp* <'<=' | '<' | '!=' | '==' | '>=' | '>' | '~=' | '==='>
/// marker_op     = version_cmp | (wsp* 'in') | (wsp* 'not' wsp+ 'in')
/// ```
/// The `wsp*` has already been consumed by the caller.
fn parse_marker_operator<T: Pep508Url>(
    cursor: &mut Cursor,
) -> Result<MarkerOperator, Pep508Error<T>> {
    let (start, len) = if cursor.peek_char().is_some_and(char::is_alphabetic) {
        // "in" or "not"
        cursor.take_while(|char| !char.is_whitespace() && char != '\'' && char != '"')
    } else {
        // A mathematical operator
        cursor.take_while(|char| matches!(char, '<' | '=' | '>' | '~' | '!'))
    };
    let operator = cursor.slice(start, len);
    if operator == "not" {
        // 'not' wsp+ 'in'
        match cursor.next() {
            None => {
                return Err(Pep508Error {
                    message: Pep508ErrorSource::String(
                        "Expected whitespace after 'not', found end of input".to_string(),
                    ),
                    start: cursor.pos(),
                    len: 1,
                    input: cursor.to_string(),
                });
            }
            Some((_, whitespace)) if whitespace.is_whitespace() => {}
            Some((pos, other)) => {
                return Err(Pep508Error {
                    message: Pep508ErrorSource::String(format!(
                        "Expected whitespace after `not`, found `{other}`"
                    )),
                    start: pos,
                    len: other.len_utf8(),
                    input: cursor.to_string(),
                });
            }
        }
        cursor.eat_whitespace();
        cursor.next_expect_char('i', cursor.pos())?;
        cursor.next_expect_char('n', cursor.pos())?;
        return Ok(MarkerOperator::NotIn);
    }
    MarkerOperator::from_str(operator).map_err(|_| Pep508Error {
        message: Pep508ErrorSource::String(format!(
            "Expected a valid marker operator (such as `>=` or `not in`), found `{operator}`"
        )),
        start,
        len,
        input: cursor.to_string(),
    })
}

/// Either a single or double quoted string or one of '`python_version`', '`python_full_version`',
/// '`os_name`', '`sys_platform`', '`platform_release`', '`platform_system`', '`platform_version`',
/// '`platform_machine`', '`platform_python_implementation`', '`implementation_name`',
/// '`implementation_version`', 'extra'
fn parse_marker_value<T: Pep508Url>(
    cursor: &mut Cursor,
    context: MarkerContext,
    reporter: &mut impl Reporter,
) -> Result<MarkerValue, Pep508Error<T>> {
    // > User supplied constants are always encoded as strings with either ' or " quote marks. Note
    // > that backslash escapes are not defined, but existing implementations do support them. They
    // > are not included in this specification because they add complexity and there is no observable
    // > need for them today. Similarly we do not define non-ASCII character support: all the runtime
    // > variables we are referencing are expected to be ASCII-only.
    match cursor.peek() {
        None => Err(Pep508Error {
            message: Pep508ErrorSource::String(
                "Expected marker value, found end of dependency specification".to_string(),
            ),
            start: cursor.pos(),
            len: 1,
            input: cursor.to_string(),
        }),
        // It can be a string ...
        Some((start_pos, quotation_mark @ ('"' | '\''))) => {
            cursor.next();
            let (start, len) = cursor.take_while(|c| c != quotation_mark);
            let value = ArcStr::from(cursor.slice(start, len));
            cursor.next_expect_char(quotation_mark, start_pos)?;
            Ok(MarkerValue::QuotedString(value))
        }
        // ... or it can be a keyword
        Some(_) => {
            let (start, len) = cursor.take_while(|char| {
                !char.is_whitespace() && !matches!(char, '>' | '=' | '<' | '!' | '~' | ')')
            });
            let key = cursor.slice(start, len);
            let value = MarkerValue::from_str(key)
                .map_err(|_| Pep508Error {
                    message: Pep508ErrorSource::String(format!(
                        "Expected a quoted string or a valid marker name, found `{key}`"
                    )),
                    start,
                    len,
                    input: cursor.to_string(),
                })
                .inspect(|value| match value {
                    MarkerValue::MarkerEnvString(MarkerValueString::OsNameDeprecated) => {
                        reporter.report(
                            MarkerWarningKind::DeprecatedMarkerName,
                            "os.name is deprecated in favor of os_name".to_string(),
                        );
                    }
                    MarkerValue::MarkerEnvString(MarkerValueString::PlatformMachineDeprecated) => {
                        reporter.report(
                            MarkerWarningKind::DeprecatedMarkerName,
                            "platform.machine is deprecated in favor of platform_machine".to_string(),
                        );
                    }
                    MarkerValue::MarkerEnvString(
                        MarkerValueString::PlatformPythonImplementationDeprecated,
                    ) => {
                        reporter.report(
                            MarkerWarningKind::DeprecatedMarkerName,
                            "platform.python_implementation is deprecated in favor of platform_python_implementation".to_string(),
                        );
                    }
                    MarkerValue::MarkerEnvString(
                        MarkerValueString::PythonImplementationDeprecated,
                    ) => {
                        reporter.report(
                            MarkerWarningKind::DeprecatedMarkerName,
                            "python_implementation is deprecated in favor of platform_python_implementation"
                                .to_string(),
                        );
                    }
                    MarkerValue::MarkerEnvString(MarkerValueString::PlatformVersionDeprecated) => {
                        reporter.report(
                            MarkerWarningKind::DeprecatedMarkerName,
                            "platform.version is deprecated in favor of platform_version"
                                .to_string(),
                        );
                    }
                    MarkerValue::MarkerEnvString(MarkerValueString::SysPlatformDeprecated) => {
                        reporter.report(
                            MarkerWarningKind::DeprecatedMarkerName,
                            "sys.platform is deprecated in favor of sys_platform".to_string(),
                        );
                    }
                    _ => {}
                })?;
            if value.is_variant() {
                let offset = match context {
                    MarkerContext::Dependency => return Ok(value),
                    MarkerContext::Environment => 0,
                    // Omit the URL, which may contain credentials.
                    MarkerContext::UnnamedRequirement { marker_start } => marker_start,
                };
                return Err(Pep508Error {
                    message: Pep508ErrorSource::String(format!(
                        "The marker `{key}` is only allowed in named dependency specifiers"
                    )),
                    input: cursor.to_string().split_off(offset),
                    start: start - offset,
                    len,
                });
            }
            Ok(value)
        }
    }
}

/// A reversed `~=` comparison expands to two bounds when building the tree.
pub(super) enum ParsedMarker {
    Expression(MarkerExpression),
    InvertedTildeEqual {
        key: MarkerValueVersion,
        version: Version,
    },
}

impl ParsedMarker {
    fn into_tree(self) -> MarkerTree {
        let (key, version) = match self {
            Self::Expression(expr) => return MarkerTree::expression(expr),
            Self::InvertedTildeEqual { key, version } => (key, version),
        };

        // Interpreter versions have no epoch, and compatible releases must share an epoch.
        if version.epoch() != 0 {
            return MarkerTree::FALSE;
        }

        // The interpreter supplies the specifier, so all but its last release segment
        // must match the candidate. Assume major.minor.micro for `implementation_version`,
        // as in packaging's rendering of sys.implementation.version.
        let prefix_len = match key {
            MarkerValueVersion::PythonVersion => 1,
            MarkerValueVersion::PythonFullVersion | MarkerValueVersion::ImplementationVersion => 2,
        };
        let prefix = Version::new(version.release().iter().take(prefix_len));
        let lower = MarkerTree::expression(MarkerExpression::Version {
            key,
            specifier: VersionSpecifier::greater_than_equal_version(prefix),
        });

        // The candidate must be at least the interpreter version. With release-only
        // bounds, a candidate like 3.12.1rc1 falls short of 3.12.1.
        let release = version.only_release();
        let upper = if version >= release {
            VersionSpecifier::less_than_equal_version(release)
        } else if key == MarkerValueVersion::ImplementationVersion
            && let [major, minor, patch] = *release.only_release_trimmed().release()
        {
            // The resolver retains prereleases in `implementation_version`, so
            // `<3.12.1` would admit 3.12.1rc2. Cap the range at the preceding
            // release instead. Trimming guarantees the patch is nonzero.
            VersionSpecifier::less_than_equal_version(Version::new([major, minor, patch - 1]))
        } else {
            VersionSpecifier::less_than_version(release)
        };
        lower.and(MarkerTree::expression(MarkerExpression::Version {
            key,
            specifier: upper,
        }))
    }
}

/// ```text
/// marker_var:l marker_op:o marker_var:r
/// ```
pub(super) fn parse_marker_key_op_value<T: Pep508Url>(
    cursor: &mut Cursor,
    context: MarkerContext,
    reporter: &mut impl Reporter,
) -> Result<Option<ParsedMarker>, Pep508Error<T>> {
    cursor.eat_whitespace();
    let start = cursor.pos();
    let l_value = parse_marker_value(cursor, context, reporter)?;
    let l_value_end = cursor.pos();
    cursor.eat_whitespace();
    // "not in" and "in" must be preceded by whitespace. We must already have matched a whitespace
    // when we're here because other `parse_marker_key` would have pulled the characters in and
    // errored
    let operator = parse_marker_operator(cursor)?;
    cursor.eat_whitespace();
    let r_value = parse_marker_value(cursor, context, reporter)?;
    let len = cursor.pos() - start;

    // Ignoring an invalid variant predicate would make a guarded dependency unconditional.
    let invalid_variant = |message: &str| Pep508Error {
        message: Pep508ErrorSource::String(message.to_string()),
        start,
        len,
        input: cursor.to_string(),
    };
    if (l_value.is_variant() && !matches!(r_value, MarkerValue::QuotedString(_)))
        || (r_value.is_variant() && !matches!(l_value, MarkerValue::QuotedString(_)))
    {
        return Err(invalid_variant(
            "Wheel variant markers must be compared with a quoted string",
        ));
    }
    let variant_label = MarkerValue::MarkerEnvString(MarkerValueString::VariantLabel);
    if (l_value == variant_label || r_value == variant_label)
        && !matches!(
            operator,
            MarkerOperator::Equal
                | MarkerOperator::NotEqual
                | MarkerOperator::In
                | MarkerOperator::NotIn
        )
    {
        return Err(invalid_variant(
            "The marker `variant_label` only supports `==`, `!=`, `in`, and `not in`",
        ));
    }

    // Convert a `<marker_value> <marker_op> <marker_value>` expression into its
    // typed equivalent.
    let expr = match l_value {
        // Either:
        // - `<version key> <version op> <quoted PEP 440 version>`
        // - `<version key> in <list of quoted PEP 440 versions>` and ("not in")
        MarkerValue::MarkerEnvVersion(key) => {
            let MarkerValue::QuotedString(value) = r_value else {
                reporter.report(
                    MarkerWarningKind::Pep440Error,
                    format!(
                        "Expected double quoted PEP 440 version to compare with {key},
                        found {r_value}, will be ignored"
                    ),
                );

                return Ok(None);
            };

            // Check for `in` and `not in` expressions
            if let Some(expr) = parse_version_in_expr(key, operator, &value, reporter) {
                return Ok(Some(ParsedMarker::Expression(expr)));
            }

            // Otherwise, it's a normal version expression
            parse_version_expr(key, operator, &value, reporter)
        }
        // The only sound choice for this is `<env key> <op> <string>`
        MarkerValue::MarkerEnvString(key) => {
            let value = match r_value {
                MarkerValue::Extra
                | MarkerValue::MarkerEnvVersion(_)
                | MarkerValue::MarkerEnvString(_)
                | MarkerValue::MarkerEnvList(_) => {
                    reporter.report(
                        MarkerWarningKind::MarkerMarkerComparison,
                        "Comparing two markers with each other doesn't make any sense,
                            will be ignored"
                            .to_string(),
                    );

                    return Ok(None);
                }
                MarkerValue::QuotedString(r_string) => r_string,
            };

            if operator == MarkerOperator::TildeEqual {
                reporter.report(
                    MarkerWarningKind::LexicographicComparison,
                    "Can't compare strings with `~=`, will be ignored".to_string(),
                );

                return Ok(None);
            }

            Some(MarkerExpression::String {
                key,
                operator,
                value,
            })
        }
        // `extras in "test"` or `dependency_groups not in "dev"` are invalid.
        MarkerValue::MarkerEnvList(key) => {
            return Err(Pep508Error {
                message: Pep508ErrorSource::String(format!(
                    "The marker {key} must be on the right hand side of the expression"
                )),
                start,
                len,
                input: cursor.to_string(),
            });
        }
        // `extra == '...'`
        MarkerValue::Extra => {
            let value = match r_value {
                MarkerValue::MarkerEnvVersion(_)
                | MarkerValue::MarkerEnvString(_)
                | MarkerValue::MarkerEnvList(_)
                | MarkerValue::Extra => {
                    reporter.report(
                        MarkerWarningKind::ExtraInvalidComparison,
                        "Comparing extra with something other than a quoted string is wrong,
                            will be ignored"
                            .to_string(),
                    );

                    return Ok(None);
                }
                MarkerValue::QuotedString(value) => value,
            };

            parse_extra_expr(operator, &value, reporter)
        }
        // This is either MarkerEnvVersion, MarkerEnvString, Extra (inverted), or Extras
        MarkerValue::QuotedString(l_string) => {
            match r_value {
                // The only sound choice for this is `<quoted PEP 440 version> <version op>` <version key>
                MarkerValue::MarkerEnvVersion(key) => {
                    return Ok(parse_inverted_version_expr(
                        &l_string, operator, key, reporter,
                    ));
                }
                // '...' == <env key>
                MarkerValue::MarkerEnvString(key) => {
                    if operator == MarkerOperator::TildeEqual {
                        reporter.report(
                            MarkerWarningKind::LexicographicComparison,
                            "Can't compare strings with `~=`, will be ignored".to_string(),
                        );

                        return Ok(None);
                    }

                    Some(MarkerExpression::String {
                        key,
                        // Invert the operator to normalize the expression order.
                        operator: operator.invert(),
                        value: l_string,
                    })
                }
                // `"test" in extras` or `"dev" in dependency_groups`
                MarkerValue::MarkerEnvList(key) => {
                    let operator =
                        ContainerOperator::from_marker_operator(operator).ok_or_else(|| {
                            Pep508Error {
                                message: Pep508ErrorSource::String(format!(
                                    "The operator {operator} is not supported with the marker {key}, only the `in` and `not in` operators are supported"
                                )),
                                start,
                                len,
                                input: cursor.to_string(),
                            }
                        })?;
                    let invalid_member = |message: String| Pep508Error {
                        message: Pep508ErrorSource::String(message),
                        start,
                        len: l_value_end - start,
                        input: cursor.to_string(),
                    };
                    let invalid_component =
                        |error: InvalidVariantComponent| invalid_member(error.to_string());
                    // PEP 825 ignores whitespace adjacent to the `::` separators.
                    let pair = match key {
                        MarkerValueList::VariantNamespaces => {
                            CanonicalMarkerListPair::VariantNamespace(
                                VariantNamespace::from_str(&l_string).map_err(invalid_component)?,
                            )
                        }
                        MarkerValueList::VariantFeatures => {
                            let Some((namespace, feature)) = l_string.split("::").collect_tuple()
                            else {
                                return Err(invalid_member(
                                    "Expected a variant feature in the form `namespace :: feature`"
                                        .to_string(),
                                ));
                            };
                            CanonicalMarkerListPair::VariantFeature(Arc::new((
                                VariantNamespace::from_str(namespace.trim_end())
                                    .map_err(invalid_component)?,
                                VariantFeature::from_str(feature.trim_start())
                                    .map_err(invalid_component)?,
                            )))
                        }
                        MarkerValueList::VariantProperties => {
                            let Some((namespace, feature, value)) =
                                l_string.split("::").collect_tuple()
                            else {
                                return Err(invalid_member(
                                    "Expected a variant property in the form \
                                     `namespace :: feature :: value`"
                                        .to_string(),
                                ));
                            };
                            CanonicalMarkerListPair::VariantProperty(Arc::new((
                                VariantNamespace::from_str(namespace.trim_end())
                                    .map_err(invalid_component)?,
                                VariantFeature::from_str(feature.trim())
                                    .map_err(invalid_component)?,
                                VariantValue::from_str(value.trim_start())
                                    .map_err(invalid_component)?,
                            )))
                        }
                        // `'...' in extras`
                        MarkerValueList::Extras => match ExtraName::from_str(&l_string) {
                            Ok(name) => CanonicalMarkerListPair::Extras(name),
                            Err(err) => {
                                reporter.report(
                                    MarkerWarningKind::ExtrasInvalidComparison,
                                    format!("Expected extra name (found `{l_string}`): {err}"),
                                );
                                CanonicalMarkerListPair::Arbitrary {
                                    key,
                                    value: l_string.to_string(),
                                }
                            }
                        },
                        // `'...' in dependency_groups`
                        MarkerValueList::DependencyGroups => {
                            match GroupName::from_str(&l_string) {
                                Ok(name) => CanonicalMarkerListPair::DependencyGroup(name),
                                Err(err) => {
                                    reporter.report(
                                    MarkerWarningKind::ExtrasInvalidComparison,
                                    format!("Expected dependency group name (found `{l_string}`): {err}"),
                                );
                                    CanonicalMarkerListPair::Arbitrary {
                                        key,
                                        value: l_string.to_string(),
                                    }
                                }
                            }
                        }
                    };

                    Some(MarkerExpression::List { pair, operator })
                }
                // `'...' == extra`
                MarkerValue::Extra => parse_extra_expr(operator, &l_string, reporter),
                // `'...' == '...'`, doesn't make much sense
                MarkerValue::QuotedString(_) => {
                    // Not even pypa/packaging 22.0 supports this
                    // https://github.com/pypa/packaging/issues/632
                    reporter.report(
                        MarkerWarningKind::StringStringComparison,
                        format!(
                            "Comparing two quoted strings with each other doesn't make sense:
                            '{l_string}' {operator} {r_value}, will be ignored"
                        ),
                    );

                    None
                }
            }
        }
    };

    Ok(expr.map(ParsedMarker::Expression))
}

/// Creates an instance of [`MarkerExpression::VersionIn`] with the given values.
///
/// Some important caveats apply here.
///
/// While the specification defines this operation as a substring search, for versions, we use a
/// version-aware match so we can perform algebra on the expressions. This means that some markers
/// will not be evaluated according to the specification, but these marker expressions are
/// relatively rare so the trade-off is acceptable.
///
/// The following limited expression is supported:
///
/// ```text
/// [not] in '<version> [additional versions]'
/// ```
///
/// where the version is PEP 440 compliant. Arbitrary whitespace is allowed between versions.
///
/// Returns `None` if the [`MarkerOperator`] is not relevant.
/// Reports a warning if an invalid version is encountered, and returns `None`.
fn parse_version_in_expr(
    key: MarkerValueVersion,
    operator: MarkerOperator,
    value: &str,
    reporter: &mut impl Reporter,
) -> Option<MarkerExpression> {
    let operator = ContainerOperator::from_marker_operator(operator)?;

    let mut cursor = Cursor::new(value);
    let mut versions = Vec::new();

    // Parse all of the values in the list as versions
    loop {
        // Allow arbitrary whitespace between versions
        cursor.eat_whitespace();

        let (start, len) = cursor.take_while(|c| !c.is_whitespace());
        if len == 0 {
            break;
        }

        let version = match Version::from_str(cursor.slice(start, len)) {
            Ok(version) => version,
            Err(err) => {
                reporter.report(
                    MarkerWarningKind::Pep440Error,
                    format!(
                        "Expected PEP 440 versions to compare with {key}, found {value},
                        will be ignored: {err}"
                    ),
                );

                return None;
            }
        };

        versions.push(version);
    }

    Some(MarkerExpression::VersionIn {
        key,
        versions,
        operator,
    })
}

/// Creates an instance of [`MarkerExpression::Version`] with the given values.
///
/// Reports a warning on failure, and returns `None`.
fn parse_version_expr(
    key: MarkerValueVersion,
    marker_operator: MarkerOperator,
    value: &str,
    reporter: &mut impl Reporter,
) -> Option<MarkerExpression> {
    let pattern = match value.parse::<VersionPattern>() {
        Ok(pattern) => pattern,
        Err(err) => {
            reporter.report(
                MarkerWarningKind::Pep440Error,
                format!(
                    "Expected PEP 440 version to compare with {key}, found {value},
                    will be ignored: {err}"
                ),
            );

            return None;
        }
    };

    let Some(operator) = marker_operator.to_pep440_operator() else {
        reporter.report(
            MarkerWarningKind::Pep440Error,
            format!(
                "Expected PEP 440 version operator to compare {key} with `{version}`,
                    found `{marker_operator}`, will be ignored",
                version = pattern.version()
            ),
        );

        return None;
    };

    let specifier = match VersionSpecifier::from_pattern(operator, pattern) {
        Ok(specifier) => specifier,
        Err(err) => {
            reporter.report(
                MarkerWarningKind::Pep440Error,
                format!("Invalid operator/version combination: {err}"),
            );
            return None;
        }
    };

    Some(MarkerExpression::Version { key, specifier })
}

/// Parses a version comparison with the version key on the right.
///
/// Reports a warning on failure, and returns `None`.
fn parse_inverted_version_expr(
    value: &str,
    marker_operator: MarkerOperator,
    key: MarkerValueVersion,
    reporter: &mut impl Reporter,
) -> Option<ParsedMarker> {
    // The left operand is a version, so it cannot contain a wildcard.
    let version = match value.parse::<Version>() {
        Ok(version) => version,
        Err(err) => {
            reporter.report(
                MarkerWarningKind::Pep440Error,
                format!(
                    "Expected PEP 440 version to compare with {key}, found {value},
                    will be ignored: {err}"
                ),
            );

            return None;
        }
    };

    if marker_operator == MarkerOperator::TildeEqual {
        return Some(ParsedMarker::InvertedTildeEqual { key, version });
    }

    let marker_operator = marker_operator.invert();
    let Some(operator) = marker_operator.to_pep440_operator() else {
        reporter.report(
            MarkerWarningKind::Pep440Error,
            format!(
                "Expected PEP 440 version operator to compare {key} with `{version}`,
                    found `{marker_operator}`, will be ignored"
            ),
        );

        return None;
    };

    let specifier = match VersionSpecifier::from_version(operator, version) {
        Ok(specifier) => specifier,
        Err(err) => {
            reporter.report(
                MarkerWarningKind::Pep440Error,
                format!("Invalid operator/version combination: {err}"),
            );
            return None;
        }
    };

    Some(ParsedMarker::Expression(MarkerExpression::Version {
        key,
        specifier,
    }))
}

/// Creates an instance of [`MarkerExpression::Extra`] with the given values, falling back to
/// [`MarkerExpression::Arbitrary`] on failure.
fn parse_extra_expr(
    operator: MarkerOperator,
    value: &str,
    reporter: &mut impl Reporter,
) -> Option<MarkerExpression> {
    let name = match ExtraName::from_str(value) {
        Ok(name) => MarkerValueExtra::Extra(name),
        Err(err) => {
            reporter.report(
                MarkerWarningKind::ExtraInvalidComparison,
                format!("Expected extra name (found `{value}`): {err}"),
            );
            MarkerValueExtra::Arbitrary(value.to_string())
        }
    };

    if let Some(operator) = ExtraOperator::from_marker_operator(operator) {
        return Some(MarkerExpression::Extra { operator, name });
    }

    reporter.report(
        MarkerWarningKind::ExtraInvalidComparison,
        "Comparing `extra` with any operator other than `==` or `!=` is wrong and will be ignored"
            .to_string(),
    );

    None
}

/// ```text
/// marker_expr   = marker_var:l marker_op:o marker_var:r -> (o, l, r)
///               | wsp* '(' marker:m wsp* ')' -> m
/// ```
fn parse_marker_expr<T: Pep508Url>(
    cursor: &mut Cursor,
    context: MarkerContext,
    reporter: &mut impl Reporter,
) -> Result<Option<MarkerTree>, Pep508Error<T>> {
    cursor.eat_whitespace();
    if let Some(start_pos) = cursor.eat_char('(') {
        let marker = parse_marker_or(cursor, context, reporter)?;
        cursor.next_expect_char(')', start_pos)?;
        Ok(marker)
    } else {
        Ok(parse_marker_key_op_value(cursor, context, reporter)?.map(ParsedMarker::into_tree))
    }
}

/// ```text
/// marker_and    = marker_expr:l wsp* 'and' marker_expr:r -> ('and', l, r)
///               | marker_expr:m -> m
/// ```
fn parse_marker_and<T: Pep508Url>(
    cursor: &mut Cursor,
    context: MarkerContext,
    reporter: &mut impl Reporter,
) -> Result<Option<MarkerTree>, Pep508Error<T>> {
    parse_marker_op(
        cursor,
        "and",
        MarkerTree::and,
        |cursor, reporter| parse_marker_expr(cursor, context, reporter),
        reporter,
    )
}

/// ```text
/// marker_or     = marker_and:l wsp* 'or' marker_and:r -> ('or', l, r)
///                   | marker_and:m -> m
/// ```
fn parse_marker_or<T: Pep508Url>(
    cursor: &mut Cursor,
    context: MarkerContext,
    reporter: &mut impl Reporter,
) -> Result<Option<MarkerTree>, Pep508Error<T>> {
    parse_marker_op(
        cursor,
        "or",
        MarkerTree::or,
        |cursor, reporter| parse_marker_and(cursor, context, reporter),
        reporter,
    )
}

/// Parses both `marker_and` and `marker_or`
fn parse_marker_op<T: Pep508Url, R: Reporter>(
    cursor: &mut Cursor,
    op: &str,
    apply: fn(MarkerTree, MarkerTree) -> MarkerTree,
    parse_inner: impl Fn(&mut Cursor, &mut R) -> Result<Option<MarkerTree>, Pep508Error<T>>,
    reporter: &mut R,
) -> Result<Option<MarkerTree>, Pep508Error<T>> {
    let first = parse_inner(cursor, reporter)?;
    cursor.eat_whitespace();
    let (start, len) = cursor.peek_while(|c| !c.is_whitespace() && c != '(');
    if cursor.slice(start, len) != op {
        return Ok(first);
    }

    let mut expressions = SmallVec::<[MarkerTree; 4]>::new();
    expressions.extend(first);
    loop {
        cursor.take_while(|c| !c.is_whitespace() && c != '(');
        expressions.extend(parse_inner(cursor, reporter)?);
        cursor.eat_whitespace();
        let (start, len) = cursor.peek_while(|c| !c.is_whitespace() && c != '(');
        if cursor.slice(start, len) != op {
            break;
        }
    }

    // Combining adjacent pairs avoids constructing every prefix of a growing diagram.
    while expressions.len() > 1 {
        let length = expressions.len();
        for (output, index) in (0..length).step_by(2).enumerate() {
            expressions[output] = if index + 1 < length {
                apply(expressions[index], expressions[index + 1])
            } else {
                expressions[index]
            };
            // All terms have been parsed, so constant results cannot hide errors or warnings.
            if (expressions[output].is_true() && op == "or")
                || (expressions[output].is_false() && op == "and")
            {
                return Ok(Some(expressions[output]));
            }
        }
        expressions.truncate(length.div_ceil(2));
    }
    Ok(expressions.first().copied())
}

/// Parse a standalone environment selector.
pub(crate) fn parse_markers_cursor<T: Pep508Url>(
    cursor: &mut Cursor,
    reporter: &mut impl Reporter,
) -> Result<Option<MarkerTree>, Pep508Error<T>> {
    parse_markers_cursor_with_context(cursor, MarkerContext::Environment, reporter)
}

/// ```text
/// marker        = marker_or^
/// ```
pub(crate) fn parse_markers_cursor_with_context<T: Pep508Url>(
    cursor: &mut Cursor,
    context: MarkerContext,
    reporter: &mut impl Reporter,
) -> Result<Option<MarkerTree>, Pep508Error<T>> {
    let marker = parse_marker_or(cursor, context, reporter)?;
    cursor.eat_whitespace();
    if let Some((pos, unexpected)) = cursor.next() {
        // If we're here, both parse_marker_or and parse_marker_and returned because the next
        // character was neither "and" nor "or"
        let input = cursor.to_string();
        return Err(Pep508Error {
            message: Pep508ErrorSource::String(format!(
                "Unexpected character '{unexpected}', expected 'and', 'or' or end of input"
            )),
            start: pos,
            len: input.len() - pos,
            input,
        });
    }

    Ok(marker)
}

/// Parses markers such as `python_version < '3.8'` or
/// `python_version == "3.10" and (sys_platform == "win32" or (os_name == "linux" and implementation_name == 'cpython'))`
pub(crate) fn parse_markers<T: Pep508Url>(
    markers: &str,
    reporter: &mut impl Reporter,
) -> Result<MarkerTree, Pep508Error<T>> {
    let mut chars = Cursor::new(markers);

    // If the tree consisted entirely of arbitrary expressions
    // that were ignored, it evaluates to true.
    parse_markers_cursor_with_context(&mut chars, MarkerContext::Dependency, reporter)
        .map(|result| result.unwrap_or(MarkerTree::TRUE))
}
