//! Like `wheel.rs`, but for installing wheels that have already been unzipped, rather than
//! reading from a zip file.

use std::path::{Path, PathBuf};
use std::str::FromStr;

use fs_err::File;
use tracing::{debug, instrument, trace};

use uv_distribution_filename::WheelFilename;
use uv_pep440::Version;
use uv_pypi_types::{DirectUrl, Metadata10};

use crate::data::WheelData;
use crate::linker::{InstallState, LinkMode, LinkPhase, WheelLinker};
use crate::record::{read_record, write_record};
use crate::script::EntryPoints;
use crate::wheel::{
    DistInfoName, LibKind, ValidatedWheel, WheelFile, find_dist_info, write_installer_metadata,
    write_script_entrypoints,
};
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

    // We're going step by step though
    // https://packaging.python.org/en/latest/specifications/binary-distribution-format/#installing-a-wheel-distribution-1-0-py32-none-any-whl
    // > 1.a Parse distribution-1.0.dist-info/WHEEL.
    // > 1.b Check that installer is compatible with Wheel-Version. Warn if minor version is greater, abort if major version is greater.
    // > 1.c If Root-Is-Purelib == ‘true’, unpack archive into purelib (site-packages).
    // > 1.d Else unpack archive into platlib (site-packages).
    let validated_wheel = ValidatedWheel::new(layout, wheel, &dist_info_name)?;
    let entry_points = EntryPoints::read(
        dist_info_path.join("entry_points.txt"),
        layout.python_version.1,
    )?;

    let mut record = read_record(File::open(dist_info_path.join("RECORD"))?)?;
    let mut linker = WheelLinker::new(&validated_wheel, filename, state, link_mode);

    trace!(?name, "Extracting wheel files");
    let data = if let Some(data_dir) = validated_wheel.data_dir() {
        // A startup hook can import modules from any directory mapped to site-packages.
        linker.link_root(site_packages, LinkPhase::Ordinary)?;
        let mut data = WheelData::new(
            layout,
            site_packages,
            &validated_wheel,
            data_dir,
            &mut record,
        );
        data.link_libraries(data_dir, &name, &mut linker, &mut record)?;
        data.link_metadata(&mut linker, &mut record)?;
        Some(data)
    } else {
        linker.link_root(site_packages, LinkPhase::All)?;
        None
    };
    trace!(?name, "Extracted wheel files");

    let installed = record.len();
    let finish = || -> Result<(), Error> {
        if entry_points.is_empty() {
            trace!(?name, "No entrypoints");
        } else {
            trace!(?name, "Writing entrypoints");

            fs_err::create_dir_all(&layout.scheme.scripts)?;
            write_script_entrypoints(
                layout,
                relocatable,
                site_packages,
                &entry_points,
                &mut record,
            )?;
        }

        if let Some(data) = data {
            data.install_remaining(&entry_points, relocatable, &mut linker, &mut record)?;
        }

        match installer_metadata {
            InstallerMetadata::Disabled => {}
            InstallerMetadata::Direct | InstallerMetadata::Transitive => {
                trace!(?name, "Writing installer metadata");
                write_installer_metadata(
                    site_packages,
                    &dist_info_name,
                    installer_metadata == InstallerMetadata::Direct,
                    direct_url,
                    cache_info,
                    build_info,
                    installer,
                    &mut record,
                )?;
            }
        }

        Ok(())
    };
    if let Err(err) = finish() {
        // A later script or data file can fail after we installed other launchers.
        // Include successful writes in the manifest without masking the install error.
        if validated_wheel.data_dir().is_some()
            && record.len() != installed
            && let Err(recovery) = write_record(site_packages, &dist_info_name, &mut record)
        {
            debug!("Failed to update RECORD after an installation error: {recovery}");
        }
        return Err(err);
    }

    trace!(?name, "Writing record");
    write_record(site_packages, &dist_info_name, &mut record)?;

    Ok(())
}
