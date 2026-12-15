use std::borrow::Borrow;
use std::fmt::Display;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use rustc_hash::FxHashMap;

use uv_configuration::{Constraints, HashCheckingMode};
use uv_distribution_filename::WheelFilename;
use uv_distribution_types::{
    ArchiveHashOptions, BuiltDist, DistRef, DistributionMetadata, ExpectedHashes, HashOutput,
    IndexUrl, Name, Requirement, RequirementSource, Resolution, SourceDist, UnresolvedRequirement,
    VersionId, satisfies_require_hashes,
};
use uv_normalize::PackageName;
use uv_pep440::{Operator, Version};
use uv_pypi_types::{
    HashAlgorithm, HashDigest, HashDigests, HashError, Hashes, ResolverMarkerEnvironment,
};
use uv_redacted::SafeUrl;

/// Previously locked bytes. These can restrict an authorized requirement, but can
/// never supply the authorization required by `--require-build-hashes`.
#[derive(Debug, Default, Clone)]
pub struct LockedArtifacts(Arc<FxHashMap<VersionId, LockedPackage>>);

#[derive(Debug, Default, Clone)]
struct LockedPackage {
    digests: Vec<HashDigest>,
    // Each file points into the version's digests. The same release can be
    // present on several indexes in a universal lock.
    files: FxHashMap<IndexUrl, LockedFiles>,
}

#[derive(Debug, Default, Clone)]
struct LockedFiles {
    wheels: FxHashMap<WheelFilename, usize>,
    source: Option<usize>,
}

impl LockedArtifacts {
    /// Record an archive identified by a URL or path.
    pub fn insert(&mut self, id: VersionId, hashes: impl IntoIterator<Item = HashDigest>) {
        let package = Arc::make_mut(&mut self.0).entry(id).or_default();
        for digest in hashes {
            if !package.digests.contains(&digest) {
                package.digests.push(digest);
            }
        }
    }

    /// Record the digests for one registry release and the files they belong to.
    pub fn insert_registry(
        &mut self,
        name: &PackageName,
        version: &Version,
        index: &IndexUrl,
        wheels: impl IntoIterator<Item = (WheelFilename, HashDigest)>,
        source: Option<HashDigest>,
    ) {
        let mut wheels = wheels.into_iter().peekable();
        if source.is_none() && wheels.peek().is_none() {
            return;
        }
        let id = VersionId::from_registry(name.clone(), version.clone());
        let package = Arc::make_mut(&mut self.0).entry(id).or_default();
        let files = package.files.entry(index.clone()).or_default();
        for (filename, digest) in wheels {
            files.wheels.insert(filename, package.digests.len());
            package.digests.push(digest);
        }
        if let Some(digest) = source {
            files.source = Some(package.digests.len());
            package.digests.push(digest);
        }
    }
}

/// The two independent sets of acceptable hashes for a registry artifact.
/// Borrow them while ranking candidates and materialize checks only for a selected file.
#[derive(Debug, Clone, Copy, Default)]
pub struct ArtifactRequirements<'a> {
    declared: Option<&'a [HashDigest]>,
    locked: Option<&'a [HashDigest]>,
}

/// How well the advertised hashes establish compatibility, in increasing preference order.
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum HashComparison {
    Mismatched,
    Missing,
    Matched,
}

impl<'a> ArtifactRequirements<'a> {
    /// Each set accepts any one of its digests. Missing algorithms can only be
    /// checked after downloading the archive.
    pub fn compatibility(self, advertised: &[HashDigest]) -> HashComparison {
        let mut result = HashComparison::Matched;
        for allowed in [self.declared, self.locked].into_iter().flatten() {
            if allowed.iter().any(|hash| advertised.contains(hash)) {
                continue;
            }
            if allowed.iter().all(|hash| {
                advertised
                    .iter()
                    .any(|actual| actual.algorithm() == hash.algorithm())
            }) {
                return HashComparison::Mismatched;
            }
            result = HashComparison::Missing;
        }
        result
    }

    /// Verify the bytes against both the declared hashes and the locked artifact.
    pub fn verification(self) -> ExpectedHashes<'a> {
        let declared = self
            .declared
            .map_or_else(ExpectedHashes::none, ExpectedHashes::any);
        match self.locked {
            Some(locked) => declared.and(ExpectedHashes::locked(locked)),
            None => declared,
        }
    }
}

/// Hash collection and verification policies for a resolution.
///
/// Verification takes precedence for distributions with trusted hashes. The collection policy
/// applies to the remaining distributions.
#[derive(Debug, Default, Clone)]
pub struct HashStrategy {
    output: HashOutput,
    verification: HashVerification,
    locked: LockedArtifacts,
    scope: HashScope,
}

/// Runtime locks preserve the integrity of a pinned release across relocks.
/// For builds, use the public release as a fallback for a local version only
/// if the build has no independent hash for it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum HashScope {
    #[default]
    Runtime,
    Build,
}

/// The trusted hashes to enforce when retrieving distributions.
#[derive(Debug, Default, Clone)]
pub enum HashVerification {
    /// No resolution-wide hash verification policy is configured.
    #[default]
    Unspecified,
    /// Validate known hashes, without requiring hashes for other distributions.
    IfPresent(Arc<FxHashMap<VersionId, Vec<HashDigest>>>),
    /// Every distribution must have a matching trusted hash.
    Required(Arc<FxHashMap<VersionId, Vec<HashDigest>>>),
}

fn public_version(id: &VersionId) -> Option<VersionId> {
    let VersionId::NameVersion(name, version) = id else {
        return None;
    };
    version
        .is_local()
        .then(|| VersionId::from_registry(name.clone(), version.clone().without_local()))
}

impl HashStrategy {
    /// Collect declared hashes for resolution, computing missing hashes according to the policy.
    pub fn collect(output: HashOutput) -> Self {
        Self {
            output,
            ..Self::default()
        }
    }

    /// Collect direct archive hashes and check URL declarations, even on the first lock.
    pub fn for_lock(locked: LockedArtifacts) -> Self {
        Self {
            output: HashOutput::Direct,
            verification: HashVerification::IfPresent(Arc::default()),
            locked,
            scope: HashScope::Runtime,
        }
    }

    /// Validate hashes when present.
    pub fn verify(hashes: Arc<FxHashMap<VersionId, Vec<HashDigest>>>) -> Self {
        Self::default().with_verification(HashVerification::IfPresent(hashes))
    }

    /// Require a matching trusted hash for every distribution.
    fn require(hashes: Arc<FxHashMap<VersionId, Vec<HashDigest>>>) -> Self {
        Self::default().with_verification(HashVerification::Required(hashes))
    }

    /// Set verification independently of hash collection.
    #[must_use]
    fn with_verification(mut self, verification: HashVerification) -> Self {
        self.verification = verification;
        self
    }

    /// Check locked bytes independently of the caller's hash requirements.
    #[must_use]
    pub fn with_locked(mut self, locked: LockedArtifacts) -> Self {
        self.locked = locked;
        self
    }

    /// Return which hashes the resolution output needs.
    pub fn output(&self) -> HashOutput {
        self.output
    }

    /// Return the hash verification policy.
    pub fn verification(&self) -> &HashVerification {
        &self.verification
    }

    fn locked_package(&self, id: &VersionId) -> Option<&LockedPackage> {
        // A public pin such as `foo==1.0` can select `foo==1.0+local`, including
        // during a build with `match-runtime`. Only an explicit build hash can
        // independently authorize the local release.
        self.locked.0.get(id).or_else(|| {
            if self.scope == HashScope::Runtime || self.hashes_for_id(id).is_none() {
                public_version(id).and_then(|public| self.locked.0.get(&public))
            } else {
                None
            }
        })
    }

    /// Check the selected artifact, including the filename of a registry wheel.
    pub fn expected_for<'dist>(
        &self,
        distribution: impl Into<DistRef<'dist>>,
    ) -> ExpectedHashes<'_> {
        match distribution.into() {
            DistRef::Built(BuiltDist::Registry(dist)) => {
                let wheel = dist.best_wheel();
                self.requirements_for_wheel(&wheel.filename, &wheel.index)
                    .verification()
            }
            DistRef::Source(SourceDist::Registry(dist)) => self
                .requirements_for_sdist(&dist.name, &dist.version, &dist.index)
                .verification(),
            DistRef::Built(wheel) => {
                let expected = self.expected_for_id(|| wheel.version_id());
                // A direct wheel can also be constrained by a name and version.
                if self.scope == HashScope::Build
                    && let Some(hashes) = self.hashes_for_id(&VersionId::from_registry(
                        wheel.name().clone(),
                        wheel.version().clone(),
                    ))
                {
                    return expected.and(ExpectedHashes::any(hashes));
                }
                expected
            }
            DistRef::Source(source) => self.expected_for_source(source),
        }
    }

    /// Check a non-registry source archive identified by its URL or path.
    pub fn expected_for_source(&self, source: &impl DistributionMetadata) -> ExpectedHashes<'_> {
        self.expected_for_id(|| source.version_id())
    }

    /// Return the [`ArchiveHashOptions`] for retrieving the given distribution's metadata.
    pub fn hash_options_for_metadata<'dist>(
        &self,
        distribution: impl Into<DistRef<'dist>>,
    ) -> ArchiveHashOptions<'_> {
        ArchiveHashOptions {
            output: self.output,
            expected: self.expected_for(distribution),
        }
    }

    pub fn expected_for_url(&self, url: &SafeUrl) -> ExpectedHashes<'_> {
        self.expected_for_id(|| VersionId::from_url(url))
    }

    /// A direct archive in `uv.lock` can record only one digest. When a URL changes
    /// hash algorithms, verify both digests but write the current declaration.
    pub fn hashes_for_url_output(&self, url: &SafeUrl) -> HashDigests {
        if self.output == HashOutput::Direct
            && let Some(hashes) = self.hashes_for_id(&VersionId::from_url(url))
        {
            return HashDigests::from(hashes);
        }
        HashDigests::from(self.expected_for_url(url).digests())
    }

    /// Use the parsed wheel filename on both sides of the lockfile lookup.
    pub fn requirements_for_wheel(
        &self,
        filename: &WheelFilename,
        index: &IndexUrl,
    ) -> ArtifactRequirements<'_> {
        self.registry_requirements(&filename.name, &filename.version, index, |files| {
            files.wheels.get(filename).copied()
        })
    }

    /// A lock records at most one source archive per release and index.
    pub fn requirements_for_sdist(
        &self,
        name: &PackageName,
        version: &Version,
        index: &IndexUrl,
    ) -> ArtifactRequirements<'_> {
        self.registry_requirements(name, version, index, |files| files.source)
    }

    fn registry_requirements(
        &self,
        name: &PackageName,
        version: &Version,
        index: &IndexUrl,
        lookup: impl FnOnce(&LockedFiles) -> Option<usize>,
    ) -> ArtifactRequirements<'_> {
        if self.locked.0.is_empty() && matches!(self.verification, HashVerification::Unspecified) {
            return ArtifactRequirements::default();
        }
        let id = VersionId::from_registry(name.clone(), version.clone());
        let declared = self.declared_hashes(&id);
        let locked = self.locked_package(&id).map(|package| {
            // Only canonicalize on a miss. Lockfiles strip credentials, and the
            // current index URL can differ by a trailing slash.
            let files = package.files.get(index).or_else(|| {
                package
                    .files
                    .iter()
                    .find(|(locked, _)| locked.is_same_index(index))
                    .map(|(_, files)| files)
            });
            if let Some(i) = files.and_then(lookup) {
                std::slice::from_ref(&package.digests[i])
            } else {
                // A mirror or renamed file must still match this release.
                package.digests.as_slice()
            }
        });
        ArtifactRequirements { declared, locked }
    }

    fn expected_for_id(&self, id: impl FnOnce() -> VersionId) -> ExpectedHashes<'_> {
        if self.locked.0.is_empty() && matches!(self.verification, HashVerification::Unspecified) {
            return ExpectedHashes::none();
        }
        let id = id();
        let declared = self
            .declared_hashes(&id)
            .map_or_else(ExpectedHashes::none, ExpectedHashes::all);
        match self.locked_package(&id) {
            Some(package) => declared.and(ExpectedHashes::all(&package.digests)),
            None => declared,
        }
    }

    fn declared_hashes(&self, id: &VersionId) -> Option<&[HashDigest]> {
        match self.hashes_for_id(id) {
            None if matches!(self.verification, HashVerification::Required(_)) => Some(&[]),
            hashes => hashes,
        }
    }

    /// Look up supplied hashes, including public-version pins in verification mode.
    fn hashes_for_id(&self, id: &VersionId) -> Option<&[HashDigest]> {
        match &self.verification {
            HashVerification::Unspecified => None,
            HashVerification::Required(hashes) if self.scope == HashScope::Runtime => {
                hashes.get(id).map(Vec::as_slice)
            }
            HashVerification::IfPresent(hashes) | HashVerification::Required(hashes) => hashes
                .get(id)
                .or_else(|| public_version(id).and_then(|public| hashes.get(&public)))
                .map(Vec::as_slice),
        }
    }

    /// Returns `true` if the given registry-based package is allowed.
    pub fn allows_package(&self, name: &PackageName, version: &Version) -> bool {
        match &self.verification {
            HashVerification::Required(_) => self
                .hashes_for_id(&VersionId::from_registry(name.clone(), version.clone()))
                .is_some(),
            HashVerification::Unspecified | HashVerification::IfPresent(_) => true,
        }
    }

    /// Returns `true` if the given direct URL package is allowed.
    pub fn allows_url(&self, url: &SafeUrl) -> bool {
        match &self.verification {
            HashVerification::Required(hashes) => hashes.contains_key(&VersionId::from_url(url)),
            HashVerification::Unspecified | HashVerification::IfPresent(_) => true,
        }
    }

    /// Return a [`HashStrategy`] augmented with archive URL hashes discovered in additional
    /// requirements after the initial command-line parse.
    pub fn augment_with_requirements(
        mut self,
        requirements: impl Iterator<Item = impl Borrow<Requirement>>,
    ) -> Result<Self, HashStrategyError> {
        let secure_only = self.output == HashOutput::Direct
            || matches!(self.verification, HashVerification::Required(_));
        match &mut self.verification {
            HashVerification::Unspecified => {}
            HashVerification::IfPresent(existing) | HashVerification::Required(existing) => {
                if let Some(hashes) =
                    Self::augment_hashes(existing, &self.locked, requirements, secure_only)?
                {
                    *existing = Arc::new(hashes);
                }
            }
        }
        Ok(self)
    }

    /// Return a [`HashStrategy`] augmented with archive URL hashes discovered in distribution
    /// metadata.
    ///
    /// Required-hash verification is intentionally a closed set. In that mode, distribution
    /// untrusted metadata cannot authorize a requirement that was absent from the input hash set.
    /// Explicit requirements, such as `build-system.requires` and user-provided metadata, can still
    /// contribute hashes via [`Self::augment_with_requirements`].
    pub fn augment_with_metadata_requirements(
        self,
        requirements: impl Iterator<Item = impl Borrow<Requirement>>,
    ) -> Result<Self, HashStrategyError> {
        if matches!(&self.verification, HashVerification::Required(_)) {
            return Ok(self);
        }
        self.augment_with_requirements(requirements)
    }

    /// Collect hashes from [`UnresolvedRequirement`] entries and constraints.
    ///
    /// For duplicate registry pins and local files, the last nonempty hash list wins. Remote
    /// archive URLs combine hashes across algorithms and reject conflicting digests for the same
    /// algorithm. Registry pins accept any allowed digest; direct references must match all
    /// supplied digests. When requirements and constraints both supply hashes, registry pins
    /// permit only shared hashes; direct references must match hashes from both sources.
    ///
    /// When the environment is not given, this treats all marker expressions
    /// that reference the environment as true. In other words, it does
    /// environment independent expression evaluation. (Which in turn devolves
    /// to "only evaluate marker expressions that reference an extra name or a wheel variant.")
    pub fn from_requirements<'a>(
        requirements: impl Iterator<Item = (&'a UnresolvedRequirement, &'a [String])>,
        constraints: impl Iterator<Item = (&'a Requirement, &'a [String])>,
        marker_env: Option<&ResolverMarkerEnvironment>,
        mode: HashCheckingMode,
    ) -> Result<Self, HashStrategyError> {
        let mut constraint_hashes = FxHashMap::<VersionId, Vec<HashDigest>>::default();

        // First, index the constraints by name.
        for (requirement, digests) in constraints {
            if !requirement
                .evaluate_markers(marker_env.map(ResolverMarkerEnvironment::markers), &[])
            {
                continue;
            }

            // Every constraint must be a pinned version.
            let Some(id) = Self::pin(requirement) else {
                if mode.is_require() {
                    return Err(HashStrategyError::UnpinnedRequirement(
                        requirement.to_string(),
                        mode,
                    ));
                }
                continue;
            };

            let (digests, _) =
                parse_declared_hashes(digests, requirement.hashes(), requirement, mode)?;

            if digests.is_empty() {
                continue;
            }

            merge_hashes(&mut constraint_hashes, id, digests, requirement)?;
        }

        // For each requirement, map from hash identity to allowed hashes.
        let mut requirement_hashes = FxHashMap::<VersionId, Vec<HashDigest>>::default();
        for (requirement, digests) in requirements {
            if !requirement
                .evaluate_markers(marker_env.map(ResolverMarkerEnvironment::markers), &[])
            {
                continue;
            }

            // Every requirement must be either a pinned version or a direct URL.
            let id = match &requirement {
                UnresolvedRequirement::Named(requirement) => {
                    if let Some(id) = Self::pin(requirement) {
                        id
                    } else {
                        if mode.is_require() {
                            return Err(HashStrategyError::UnpinnedRequirement(
                                requirement.to_string(),
                                mode,
                            ));
                        }
                        continue;
                    }
                }
                UnresolvedRequirement::Unnamed(requirement) => {
                    // Direct URLs are always allowed.
                    VersionId::from_parsed_url(requirement.url.parsed_url.clone())
                }
            };

            let (digests, rejected_algorithm) =
                parse_declared_hashes(digests, requirement.hashes(), requirement, mode)?;

            let digests = if let Some(constraint) = constraint_hashes.get(&id) {
                // A hashless duplicate must not replace earlier requirement hashes with the
                // constraint's hashes.
                if digests.is_empty() && requirement_hashes.contains_key(&id) {
                    continue;
                }
                combine_constraint_hashes(&id, digests, constraint, requirement, mode)?
            } else {
                digests
            };

            // Under `--require-hashes`, every requirement needs a hash from the requirement or a
            // constraint.
            if digests.is_empty() {
                if mode.is_require() {
                    if let Some(algorithm) = rejected_algorithm {
                        return Err(HashStrategyError::InsecureHashAlgorithm(
                            requirement.to_string(),
                            algorithm,
                            mode,
                        ));
                    }
                    return Err(HashStrategyError::MissingHashes(
                        requirement.to_string(),
                        mode,
                    ));
                }
                continue;
            }

            merge_hashes(&mut requirement_hashes, id, digests, requirement)?;
        }

        // Requirements take precedence because each matching constraint is already applied.
        let hashes: FxHashMap<VersionId, Vec<HashDigest>> = constraint_hashes
            .into_iter()
            .chain(requirement_hashes)
            .collect();
        match mode {
            HashCheckingMode::Verify => Ok(Self::verify(Arc::new(hashes))),
            HashCheckingMode::Require => Ok(Self::require(Arc::new(hashes))),
        }
    }

    /// Collect hashes from [`Constraints`] using the same handling as regular constraints in
    /// [`Self::from_requirements`], preserving declaration order.
    pub fn from_constraints(
        constraints: &Constraints,
        marker_env: Option<&ResolverMarkerEnvironment>,
        mode: HashCheckingMode,
    ) -> Result<Self, HashStrategyError> {
        let mut strategy = Self::from_requirements(
            std::iter::empty(),
            constraints
                .specifications()
                .map(|entry| (&entry.requirement, entry.hashes.as_slice())),
            marker_env,
            mode,
        )?;
        strategy.scope = HashScope::Build;
        Ok(strategy)
    }

    /// Read the required hashes from a [`Resolution`].
    pub fn from_resolution(
        resolution: &Resolution,
        mode: HashCheckingMode,
    ) -> Result<Self, HashStrategyError> {
        let mut hashes = FxHashMap::<VersionId, Vec<HashDigest>>::default();

        for (dist, digests) in resolution.hashes() {
            if digests.is_empty() {
                // Under `--require-hashes`, every requirement must include a hash.
                if mode.is_require() {
                    return Err(HashStrategyError::MissingHashes(
                        dist.name().to_string(),
                        mode,
                    ));
                }
                continue;
            }
            hashes.insert(dist.version_id(), digests.to_vec());
        }

        match mode {
            HashCheckingMode::Verify => Ok(Self::verify(Arc::new(hashes))),
            HashCheckingMode::Require => Ok(Self::require(Arc::new(hashes))),
        }
    }

    /// Augment an existing set of hashes with archive URL hashes discovered in additional
    /// requirements.
    ///
    /// Archive URL requirements are keyed by a [`VersionId`] so that requirements that refer to
    /// the same underlying archive but differ only in hash fragments are merged onto the same
    /// digest set.
    ///
    /// Returns `Ok(None)` if no new hashes were added or updated.
    fn augment_hashes(
        existing: &FxHashMap<VersionId, Vec<HashDigest>>,
        locked: &LockedArtifacts,
        requirements: impl Iterator<Item = impl Borrow<Requirement>>,
        secure_only: bool,
    ) -> Result<Option<FxHashMap<VersionId, Vec<HashDigest>>>, HashStrategyError> {
        let mut hashes = None;

        for requirement in requirements {
            let requirement = requirement.borrow();
            // TODO(konsti): A contradiction folded during parsing has already lost its
            // variant marker. Decide how to handle hashes on all such declarations.
            if requirement.marker.resolve_dependency_variants().is_none() {
                continue;
            }
            let Some((id, digests)) = Self::requirement_hashes(requirement, secure_only)? else {
                continue;
            };
            // A URL fragment and a locked digest for the same algorithm must agree.
            // Keep the two sets separate so a lock never authorizes a build requirement.
            if let Some(package) = locked.0.get(&id) {
                for digest in &digests {
                    check_digest(&package.digests, digest, requirement)?;
                }
            }
            let current = hashes.as_ref().unwrap_or(existing);
            let current_digests = current.get(&id);
            let mut merged = current_digests.cloned().unwrap_or_default();
            merge_digests(&mut merged, &digests, requirement)?;

            if current_digests.map(Vec::as_slice) == Some(merged.as_slice()) {
                continue;
            }

            hashes
                .get_or_insert_with(|| existing.clone())
                .insert(id, merged);
        }

        Ok(hashes)
    }

    /// Check URL fragments before lock validation normalizes them away. A new
    /// algorithm requires a fresh resolution to verify both hashes against the bytes.
    pub fn matches_locked_hashes(&self, requirement: &Requirement) -> bool {
        if requirement.marker.resolve_dependency_variants().is_none() {
            return true;
        }
        match Self::requirement_hashes(requirement, true) {
            Ok(Some((id, hashes))) => {
                self.locked.0.get(&id).is_none_or(|package| {
                    hashes.iter().all(|digest| package.digests.contains(digest))
                })
            }
            Ok(None) => true,
            Err(_) => false,
        }
    }

    /// Extract the archive URL hash target and digests for a requirement, if any.
    fn requirement_hashes(
        requirement: &Requirement,
        secure_only: bool,
    ) -> Result<Option<(VersionId, Vec<HashDigest>)>, HashStrategyError> {
        let Some(hashes) = requirement.hashes()? else {
            return Ok(None);
        };
        let mut digests = HashDigests::from(hashes).to_vec();
        if secure_only {
            digests.retain(satisfies_require_hashes);
        }
        if digests.is_empty() {
            return Ok(None);
        }
        digests.sort_unstable();
        let Some(id) = Self::pin(requirement) else {
            return Ok(None);
        };
        Ok(Some((id, digests)))
    }

    /// Pin a [`Requirement`] to a [`VersionId`], if possible.
    fn pin(requirement: &Requirement) -> Option<VersionId> {
        match &requirement.source {
            RequirementSource::Registry { specifier, .. } => {
                // Must be a single specifier.
                let [specifier] = specifier.as_ref() else {
                    return None;
                };

                // Must be pinned to a specific version.
                let is_pinned =
                    matches!(specifier.operator(), Operator::Equal | Operator::ExactEqual);
                if !is_pinned {
                    return None;
                }

                Some(VersionId::from_registry(
                    requirement.name.clone(),
                    specifier.version().clone(),
                ))
            }
            RequirementSource::Url {
                location,
                subdirectory,
                ..
            } => Some(VersionId::from_archive(
                location.as_url().clone(),
                subdirectory.clone().map(Path::into_path_buf),
            )),
            RequirementSource::GitDirectory {
                git, subdirectory, ..
            } => Some(VersionId::from_git(git, subdirectory.as_deref())),
            RequirementSource::GitPath {
                git, install_path, ..
            } => Some(VersionId::from_git(git, Some(install_path))),
            RequirementSource::Path { install_path, .. } => {
                Some(VersionId::from_path(install_path))
            }
            RequirementSource::Directory { install_path, .. } => {
                Some(VersionId::from_directory(install_path))
            }
        }
    }
}

/// Combine hashes for a requirement and an applicable constraint.
fn combine_constraint_hashes(
    id: &VersionId,
    mut digests: Vec<HashDigest>,
    constraint: &[HashDigest],
    requirement: impl Display,
    mode: HashCheckingMode,
) -> Result<Vec<HashDigest>, HashStrategyError> {
    if digests.is_empty() {
        // If there are _only_ hashes on the constraints, use them.
        return Ok(constraint.to_vec());
    }
    match id {
        VersionId::NameVersion(..) => {
            // If there are constraint and requirement hashes, take the intersection.
            digests.retain(|digest| constraint.contains(digest));
            if digests.is_empty() {
                return Err(HashStrategyError::NoIntersection(
                    requirement.to_string(),
                    mode,
                ));
            }
        }
        VersionId::ArchiveUrl { .. }
        | VersionId::Git { .. }
        | VersionId::Path(..)
        | VersionId::Directory(..)
        | VersionId::Unknown(..) => {
            merge_digests(&mut digests, constraint, requirement)?;
        }
    }
    Ok(digests)
}

/// Parse requirement-file hashes and combine them with any URL-fragment hashes.
fn parse_declared_hashes(
    hashes: &[String],
    fragment_hashes: Result<Option<Hashes>, HashError>,
    requirement: impl Display,
    mode: HashCheckingMode,
) -> Result<(Vec<HashDigest>, Option<HashAlgorithm>), HashStrategyError> {
    let mut digests = hashes
        .iter()
        .map(|digest| HashDigest::from_str(digest))
        .collect::<Result<Vec<_>, _>>()?;
    if let Some(fragment_hashes) = fragment_hashes? {
        merge_digests(
            &mut digests,
            HashDigests::from(fragment_hashes).iter(),
            requirement,
        )?;
    }
    let rejected = if mode.is_require() {
        let rejected = digests
            .iter()
            .find(|digest| !satisfies_require_hashes(digest))
            .map(HashDigest::algorithm);
        digests.retain(satisfies_require_hashes);
        rejected
    } else {
        None
    };
    Ok((digests, rejected))
}

/// Merge repeated hashes for a requirement or constraint into the hash map.
fn merge_hashes(
    hashes: &mut FxHashMap<VersionId, Vec<HashDigest>>,
    id: VersionId,
    incoming: Vec<HashDigest>,
    requirement: impl Display,
) -> Result<(), HashStrategyError> {
    if incoming.is_empty() {
        return Ok(());
    }

    if !matches!(&id, VersionId::ArchiveUrl { .. }) {
        hashes.insert(id, incoming);
        return Ok(());
    }

    if let Some(existing) = hashes.get_mut(&id) {
        return merge_digests(existing, &incoming, requirement);
    }

    let mut merged = Vec::new();
    merge_digests(&mut merged, &incoming, requirement)?;
    hashes.insert(id, merged);
    Ok(())
}

/// Merge `incoming` digests into `existing`.
///
/// Exact duplicates are ignored. Digests for different algorithms are accumulated. If the
/// same algorithm appears with two different values, returns
/// [`HashStrategyError::ConflictingArchiveUrlHashes`].
fn merge_digests<'a>(
    existing: &mut Vec<HashDigest>,
    incoming: impl IntoIterator<Item = &'a HashDigest>,
    requirement: impl Display,
) -> Result<(), HashStrategyError> {
    for digest in incoming {
        if !check_digest(existing, digest, &requirement)? {
            existing.push(digest.clone());
        }
    }
    existing.sort_unstable();

    Ok(())
}

/// Return whether this digest is already present, rejecting a conflicting value.
fn check_digest(
    existing: &[HashDigest],
    digest: &HashDigest,
    requirement: impl Display,
) -> Result<bool, HashStrategyError> {
    match existing
        .iter()
        .find(|candidate| candidate.algorithm() == digest.algorithm())
    {
        Some(candidate) if candidate == digest => Ok(true),
        Some(conflict) => Err(HashStrategyError::ConflictingArchiveUrlHashes(
            requirement.to_string(),
            conflict.clone(),
            digest.clone(),
        )),
        None => Ok(false),
    }
}

#[derive(thiserror::Error, Debug)]
pub enum HashStrategyError {
    #[error(transparent)]
    Hash(#[from] HashError),
    #[error("Conflicting archive URL hashes for `{0}`: `{1}` conflicts with `{2}`")]
    ConflictingArchiveUrlHashes(String, HashDigest, HashDigest),
    #[error(
        "In `{1}` mode, all requirements must have their versions pinned with `==`, but found: {0}"
    )]
    UnpinnedRequirement(String, HashCheckingMode),
    #[error(
        "`{1}` hashes are insecure and cannot be used with `{2}` but no other hashes are available for: {0}"
    )]
    InsecureHashAlgorithm(String, HashAlgorithm, HashCheckingMode),
    #[error("In `{1}` mode, all requirements must have a hash, but none were provided for: {0}")]
    MissingHashes(String, HashCheckingMode),
    #[error(
        "In `{1}` mode, all requirements must have a hash, but there were no overlapping hashes between the requirements and constraints for: {0}"
    )]
    NoIntersection(String, HashCheckingMode),
}

#[cfg(test)]
mod tests {
    use std::slice;
    use std::str::FromStr;
    use std::sync::Arc;

    use rustc_hash::FxHashMap;
    use uv_configuration::HashCheckingMode;
    use uv_distribution_filename::DistExtension;
    use uv_distribution_types::{
        ExpectedHashes, HashOutput, Requirement, RequirementScope, RequirementSource,
        UnresolvedRequirement, VersionId,
    };
    use uv_normalize::PackageName;
    use uv_pep440::Version;
    use uv_pypi_types::HashDigest;
    use uv_redacted::SafeUrl;
    use uv_redacted::policy::Raw;

    use super::{HashComparison, HashScope, HashStrategy, HashVerification, LockedArtifacts};

    fn requirement(url: &str) -> Requirement {
        Requirement {
            name: "anyio".parse().unwrap(),
            extras: Box::default(),
            groups: Box::default(),
            marker: "python_version >= '3.8'".parse().unwrap(),
            source: RequirementSource::Url {
                location: url
                    .split_once('#')
                    .map_or(url, |(location, _)| location)
                    .parse::<SafeUrl>()
                    .unwrap()
                    .with_policy(Raw),
                subdirectory: None,
                ext: DistExtension::Wheel,
                url: url.parse().unwrap(),
            },
            scope: RequirementScope::Global,
            origin: None,
        }
    }

    #[test]
    fn from_requirements_merges_direct_url_hashes_across_fragments() {
        let first = UnresolvedRequirement::Named(requirement(
            "https://files.pythonhosted.org/packages/36/55/ad4de788d84a630656ece71059665e01ca793c04294c463fd84132f40fe6/anyio-4.0.0-py3-none-any.whl#sha256=CFDB2B588B9FC25EDE96D8DB56ED50848B0B649DCA3DD1DF0B11F683BB9E0B5F",
        ));
        let second = UnresolvedRequirement::Named(requirement(
            "https://files.pythonhosted.org/packages/36/55/ad4de788d84a630656ece71059665e01ca793c04294c463fd84132f40fe6/anyio-4.0.0-py3-none-any.whl#sha512=f30761c1e8725b49c498273b90dba4b05c0fd157811994c806183062cb6647e773364ce45f0e1ff0b10e32fe6d0232ea5ad39476ccf37109d6b49603a09c11c2",
        ));

        let hasher = HashStrategy::from_requirements(
            [(&first, &[][..]), (&second, &[][..])].into_iter(),
            std::iter::empty(),
            None,
            HashCheckingMode::Require,
        )
        .unwrap();

        let mut expected = vec![
            HashDigest::from_str(
                "sha256:cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f",
            )
            .unwrap(),
            HashDigest::from_str(
                "sha512:f30761c1e8725b49c498273b90dba4b05c0fd157811994c806183062cb6647e773364ce45f0e1ff0b10e32fe6d0232ea5ad39476ccf37109d6b49603a09c11c2",
            )
            .unwrap(),
        ];
        expected.sort_unstable();

        for requirement in [&first, &second] {
            let UnresolvedRequirement::Named(requirement) = requirement else {
                panic!("expected named requirement");
            };
            let RequirementSource::Url { url, .. } = &requirement.source else {
                panic!("expected direct URL requirement");
            };
            assert_eq!(
                hasher.expected_for_url(url),
                ExpectedHashes::all(expected.as_slice())
            );
        }
    }

    #[test]
    fn inactive_variant_dependency_cannot_authorize_url() -> Result<(), Box<dyn std::error::Error>>
    {
        let url = "https://example.com/anyio-4.0.0-py3-none-any.whl";
        let digest = "cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f";
        let mut dependency = requirement(&format!("{url}#sha256={digest}"));
        dependency.marker = "variant_label == 'gpu'".parse()?;
        let hasher = HashStrategy::require(Arc::default())
            .augment_with_requirements(std::iter::once(&dependency))?;
        assert!(!hasher.allows_url(&url.parse()?));
        Ok(())
    }

    #[test]
    fn collecting_hashes_preserves_expected_hashes() -> Result<(), Box<dyn std::error::Error>> {
        let url: SafeUrl = "https://example.com/anyio-4.0.0.tar.gz".parse()?;
        let unknown_url: SafeUrl = "https://example.com/anyio-4.1.0.tar.gz".parse()?;
        let name: PackageName = "anyio".parse()?;
        let index = "https://example.com/simple/".parse()?;
        let version: Version = "4.0.0".parse()?;
        let unknown_version: Version = "4.1.0".parse()?;
        let digest = HashDigest::from_str(
            "sha256:cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f",
        )?;
        let hashes = FxHashMap::from_iter([
            (VersionId::from_url(&url), vec![digest.clone()]),
            (
                VersionId::from_registry(name.clone(), version.clone()),
                vec![digest.clone()],
            ),
        ]);
        let strategy = HashStrategy::collect(HashOutput::All)
            .with_verification(HashVerification::IfPresent(Arc::new(hashes)));

        assert_eq!(
            strategy.expected_for_url(&url),
            ExpectedHashes::all(slice::from_ref(&digest))
        );
        for fragment in [
            "#subdirectory=.",
            "#subdirectory=./",
            "#subdirectory=",
            "#subdirectory=nested/..",
        ] {
            let root_url = format!("{url}{fragment}").parse()?;
            assert_eq!(
                strategy.expected_for_url(&root_url),
                ExpectedHashes::all(slice::from_ref(&digest))
            );
        }
        assert_eq!(
            strategy.expected_for_url(&unknown_url),
            ExpectedHashes::none()
        );
        assert_eq!(strategy.output(), HashOutput::All);
        assert_eq!(
            strategy
                .requirements_for_sdist(&name, &version, &index)
                .verification(),
            ExpectedHashes::any(slice::from_ref(&digest))
        );
        assert_eq!(
            strategy
                .requirements_for_sdist(&name, &unknown_version, &index)
                .verification(),
            ExpectedHashes::none()
        );

        Ok(())
    }

    #[test]
    fn required_hashes_take_precedence_over_collection() -> Result<(), Box<dyn std::error::Error>> {
        let url: SafeUrl = "https://example.com/anyio-4.0.0.tar.gz".parse()?;
        let name: PackageName = "anyio".parse()?;
        let index = "https://example.com/simple/".parse()?;
        let version: Version = "4.0.0".parse()?;
        let strategy = HashStrategy::collect(HashOutput::All)
            .with_verification(HashVerification::Required(Arc::default()));

        assert_eq!(strategy.expected_for_url(&url), ExpectedHashes::all(&[]));
        assert_eq!(strategy.output(), HashOutput::All);
        assert_eq!(
            strategy
                .requirements_for_sdist(&name, &version, &index)
                .verification(),
            ExpectedHashes::any(&[])
        );
        assert!(!strategy.allows_url(&url));
        assert!(!strategy.allows_package(&name, &version));

        let digest = HashDigest::from_str(
            "sha256:cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f",
        )?;
        let mut locked = LockedArtifacts::default();
        locked.insert(VersionId::from_url(&url), [digest.clone()]);
        locked.insert(
            VersionId::from_registry(name.clone(), version.clone()),
            [digest.clone()],
        );
        let strategy = strategy.with_locked(locked);
        assert!(!strategy.allows_url(&url));
        assert!(!strategy.allows_package(&name, &version));
        assert!(
            !strategy
                .expected_for_url(&url)
                .matches(slice::from_ref(&digest))
        );
        assert!(
            !strategy
                .requirements_for_sdist(&name, &version, &index)
                .verification()
                .matches(&[digest])
        );
        Ok(())
    }

    #[test]
    fn md5_cannot_supply_a_lock_or_required_build_hash() -> Result<(), Box<dyn std::error::Error>> {
        let url =
            "https://example.com/anyio-4.0.0-py3-none-any.whl#md5=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let dependency = requirement(url);
        let url = url.parse()?;
        let lock = HashStrategy::for_lock(LockedArtifacts::default())
            .augment_with_requirements(std::iter::once(&dependency))?;
        assert!(lock.expected_for_url(&url).is_empty());
        let required = HashStrategy::require(Arc::default())
            .augment_with_requirements(std::iter::once(&dependency))?;
        assert!(!required.allows_url(&url));
        Ok(())
    }

    #[test]
    fn locked_artifacts_restrict_exact_versions() -> Result<(), Box<dyn std::error::Error>> {
        let name: PackageName = "anyio".parse()?;
        let index = "https://example.com/simple/".parse()?;
        let version: Version = "4.0.0".parse()?;
        let local: Version = "4.0.0+local".parse()?;
        let digest = HashDigest::from_str(
            "sha256:cfdb2b588b9fc25ede96d8db56ed50848b0b649dca3dd1df0b11f683bb9e0b5f",
        )?;
        let sha512 = HashDigest::from_str(
            "sha512:f30761c1e8725b49c498273b90dba4b05c0fd157811994c806183062cb6647e773364ce45f0e1ff0b10e32fe6d0232ea5ad39476ccf37109d6b49603a09c11c2",
        )?;
        let id = VersionId::from_registry(name.clone(), version.clone());
        let mut locked = LockedArtifacts::default();
        locked.insert(id.clone(), [digest.clone()]);
        let mut strategy =
            HashStrategy::verify(Arc::new(FxHashMap::from_iter([(id, vec![sha512.clone()])])))
                .with_locked(locked);
        assert!(
            !strategy
                .requirements_for_sdist(&name, &local, &index)
                .verification()
                .matches(slice::from_ref(&sha512))
        );
        strategy.scope = HashScope::Build;
        let without_build_hash = strategy
            .clone()
            .with_verification(HashVerification::Unspecified);
        let local_hashes = without_build_hash
            .requirements_for_sdist(&name, &local, &index)
            .verification();
        assert!(local_hashes.matches(slice::from_ref(&digest)));
        assert!(!local_hashes.matches(slice::from_ref(&sha512)));

        let requirements = strategy.requirements_for_sdist(&name, &version, &index);
        // A SHA-256 from the index cannot settle a SHA-512 constraint.
        assert_eq!(
            requirements.compatibility(slice::from_ref(&digest)),
            HashComparison::Missing
        );
        assert_eq!(
            requirements.compatibility(slice::from_ref(&sha512)),
            HashComparison::Missing
        );
        assert_eq!(
            requirements.compatibility(&[digest.clone(), sha512.clone()]),
            HashComparison::Matched
        );
        let expected = requirements.verification();
        assert!(!expected.matches(slice::from_ref(&digest)));
        assert!(!expected.matches(slice::from_ref(&sha512)));
        assert!(expected.matches(&[digest, sha512.clone()]));
        assert!(
            strategy
                .requirements_for_sdist(&name, &local, &index)
                .verification()
                .matches(&[sha512])
        );
        Ok(())
    }
}
