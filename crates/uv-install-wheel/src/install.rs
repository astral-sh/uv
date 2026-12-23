//! Like `wheel.rs`, but for installing wheels that have already been unzipped, rather than
//! reading from a zip file.

use std::path::{Path, PathBuf};
use std::str::FromStr;

use fs_err::File;
use tracing::instrument;

use uv_distribution_filename::WheelFilename;
use uv_pep440::Version;
use uv_pypi_types::{DirectUrl, Metadata10};

use crate::linker::{InstallState, LinkMode, WheelLinker};
use crate::plan::InstallPlan;
use crate::record::{InstalledRecord, read_record};
use crate::script::EntryPoints;
use crate::wheel::{DistInfoName, LibKind, WheelFile, find_dist_info, write_installer_metadata};
use crate::{Error, FormatError, Layout};

/// The installer metadata to write for a wheel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallerMetadata {
    /// Skip writing installer metadata.
    Disabled,
    /// Write installer metadata including a `REQUESTED` marker.
    Direct,
    /// Write installer metadata and remove any existing `REQUESTED` marker.
    Transitive,
}

/// Return the path at which the wheel's `.dist-info` directory will be installed.
pub fn installed_dist_info_path(
    layout: &Layout,
    wheel: impl AsRef<Path>,
) -> Result<PathBuf, Error> {
    let (dist_info_name, site_packages) = wheel_destination(layout, wheel.as_ref())?;
    Ok(site_packages.join(dist_info_name.as_path()))
}

/// Return the wheel's `.dist-info` directory name and target `site-packages` directory.
fn wheel_destination<'layout>(
    layout: &'layout Layout,
    wheel: &Path,
) -> Result<(DistInfoName, &'layout Path), Error> {
    let dist_info_name = find_dist_info(wheel)?;
    let wheel_file_path = wheel.join(dist_info_name.as_path()).join("WHEEL");
    let wheel_text = fs_err::read_to_string(wheel_file_path)?;
    let site_packages = match WheelFile::parse(&wheel_text)?.lib_kind() {
        LibKind::Pure => &layout.scheme.purelib,
        LibKind::Plat => &layout.scheme.platlib,
    };
    Ok((dist_info_name, site_packages))
}

/// Install the given wheel to the given venv
///
/// The caller must ensure that the wheel is compatible to the environment.
///
/// <https://packaging.python.org/en/latest/specifications/binary-distribution-format/#installing-a-wheel-distribution-1-0-py32-none-any-whl>
///
/// Wheel 1.0: <https://www.python.org/dev/peps/pep-0427/>
#[instrument(skip_all, fields(wheel = %filename))]
pub fn install_wheel<Cache: serde::Serialize, Build: serde::Serialize>(
    layout: &Layout,
    relocatable: bool,
    wheel: impl AsRef<Path>,
    filename: &WheelFilename,
    direct_url: Option<&DirectUrl>,
    cache_info: Option<&Cache>,
    build_info: Option<&Build>,
    installer: Option<&str>,
    installer_metadata: InstallerMetadata,
    link_mode: Option<LinkMode>,
    state: &InstallState,
) -> Result<(), Error> {
    let wheel = wheel.as_ref();
    let (dist_info_name, site_packages) = wheel_destination(layout, wheel)?;
    let dist_info_path = wheel.join(dist_info_name.as_path());
    let metadata = fs_err::read(dist_info_path.join("METADATA"))?;
    let Metadata10 { name, version } = Metadata10::parse_pkg_info(&metadata)
        .map_err(|err| FormatError::InvalidMetadata(Box::new(err)))?;

    let version = Version::from_str(&version).map_err(FormatError::InvalidVersion)?;

    // Validate the wheel name and version.
    if !uv_flags::contains(uv_flags::EnvironmentFlags::SKIP_WHEEL_FILENAME_CHECK) {
        if name != filename.name {
            return Err(FormatError::MismatchedName(name, filename.name.clone()).into());
        }

        if version != filename.version && version != filename.version.clone().without_local() {
            return Err(FormatError::MismatchedVersion(version, filename.version.clone()).into());
        }
    }

    let entry_points = EntryPoints::read(
        dist_info_path.join("entry_points.txt"),
        layout.python_version.1,
    )?;
    let entry_points = entry_points.validate(layout, site_packages)?;

    let mut record = InstalledRecord::new(
        site_packages.join(dist_info_name.as_path()),
        read_record(File::open(dist_info_path.join("RECORD"))?)?,
    );
    let plan = InstallPlan::new(
        wheel,
        layout,
        site_packages,
        &dist_info_name,
        &name,
        &entry_points,
        &mut record,
    )?;
    plan.register(state, filename)?;
    let mut linker = WheelLinker::new(wheel, state, link_mode);
    let result = plan
        .install(&mut linker, relocatable, &mut record)
        .and_then(|()| match installer_metadata {
            InstallerMetadata::Disabled => Ok(()),
            InstallerMetadata::Direct | InstallerMetadata::Transitive => write_installer_metadata(
                site_packages,
                &dist_info_name,
                installer_metadata == InstallerMetadata::Direct,
                direct_url,
                cache_info,
                build_info,
                installer,
                &mut record.entries,
            ),
        });
    record.finish(result)
}
