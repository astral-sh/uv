use serde::Deserialize;

/// When to generate a PEP 740 publish attestation for each distribution.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum Attestations {
    /// Sign when using trusted publishing on PyPI or TestPyPI.
    #[default]
    Automatic,
    /// Require signing, including on other indexes. Fails without trusted publishing.
    Always,
    /// Do not generate attestations. Matching attestation files are still uploaded.
    Never,
}
