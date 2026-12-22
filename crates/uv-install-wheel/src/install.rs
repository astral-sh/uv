//! Like `wheel.rs`, but for installing wheels that have already been unzipped, rather than
//! reading from a zip file.

use std::path::{Path, PathBuf};
use std::str::FromStr;

use fs_err::File;
use tracing::{instrument, trace};

use uv_distribution_filename::WheelFilename;
use uv_fs::link::LinkPhase;
use uv_pep440::Version;
use uv_pypi_types::{DirectUrl, Metadata10};

use crate::linker::{InstallState, LinkMode, link_wheel_files};
use crate::record::{read_record, write_record};
use crate::script::EntryPoints;
use crate::wheel::{
    DistInfoName, LibKind, ValidatedWheel, WheelFile, find_dist_info, install_data,
    install_libraries, write_installer_metadata, write_script_entrypoints,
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

    // Startup hooks can import modules from .data/purelib or .data/platlib. Those modules
    // are only importable once install_libraries has moved them into site-packages.
    let link = |phase| {
        link_wheel_files(
            link_mode,
            site_packages,
            &validated_wheel,
            state,
            filename,
            phase,
        )
    };
    trace!(?name, "Extracting wheel files");
    if validated_wheel.has_library_data() {
        link(LinkPhase::Ordinary)?;
    } else {
        link(LinkPhase::All)?;
    }

    // Read the RECORD file.
    let mut record_file = File::open(dist_info_path.join("RECORD"))?;
    let mut record = read_record(&mut record_file)?;

    let data_dir = site_packages.join(dist_info_name.data_dir_name());
    if validated_wheel.has_library_data() {
        install_libraries(layout, site_packages, &data_dir, &mut record, || {
            link(LinkPhase::Deferred)
        })
        .and_then(|()| link(LinkPhase::Last))
        .inspect_err(|_| validated_wheel.remove_staged_data(&data_dir))?;

        // The wheel's RECORD still points into .data. Uninstall needs the relocated
        // paths even if creating a launcher or installing the remaining data fails.
        write_record(site_packages, &dist_info_name, &mut record)?;
    }
    trace!(?name, "Extracted wheel files");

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

    // 2.a Unpacked archive includes distribution-1.0.dist-info/ and (if there is data) distribution-1.0.data/.
    // 2.b Move each subtree of distribution-1.0.data/ onto its destination path. Each subdirectory of distribution-1.0.data/ is a key into a dict of destination directories, such as distribution-1.0.data/(purelib|platlib|headers|scripts|data). The initially supported paths are taken from distutils.command.install.
    if data_dir.is_dir() {
        install_data(
            layout,
            relocatable,
            site_packages,
            &data_dir,
            &name,
            &entry_points,
            &mut record,
        )?;
        // 2.c If applicable, update scripts starting with #!python to point to the correct interpreter.
        // Script are unsupported through data
        // 2.e Remove empty distribution-1.0.data directory.
        fs_err::remove_dir_all(data_dir)?;
    } else {
        trace!(?name, "No data");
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

    trace!(?name, "Writing record");
    write_record(site_packages, &dist_info_name, &mut record)?;

    Ok(())
}
