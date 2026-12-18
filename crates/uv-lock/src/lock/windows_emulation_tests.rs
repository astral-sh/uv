use std::str::FromStr;

use test_case::test_case;
use uv_distribution_filename::WheelFilename;
use uv_distribution_types::RequiresPython;
use uv_pep440::VersionSpecifiers;
use uv_pep508::MarkerTree;
use uv_platform_tags::{Arch, Os, Platform, Tags, TagsOptions};
use uv_resolver_types::{ConflictMarker, UniversalMarker};

use super::is_wheel_unreachable_for_marker;

const WINDOWS_ARM: &str =
    "os_name == 'nt' and sys_platform == 'win32' and platform_machine == 'ARM64'";
const WIN_AMD64_WHEEL: &str = "example-1.0-py3-none-win_amd64.whl";
const UNKNOWN_PLATFORM_WHEEL: &str = "example-1.0-py3-none-unrecognized_platform.whl";

fn assert_reachability(
    filename: &str,
    marker: Option<&str>,
    requires_python: &str,
    platform: Option<Platform>,
    expected_unreachable: bool,
) {
    let filename = WheelFilename::from_str(filename).expect("valid wheel filename");
    let requires_python = RequiresPython::from_specifiers(
        VersionSpecifiers::from_str(requires_python).expect("valid version specifiers"),
    );
    let marker = marker.map_or(UniversalMarker::TRUE, |marker| {
        UniversalMarker::new(
            MarkerTree::from_str(marker).expect("valid marker"),
            ConflictMarker::TRUE,
        )
    });
    let tags = platform.map(|platform| {
        Tags::from_env(
            platform,
            (3, 13),
            "cpython",
            (3, 13),
            TagsOptions::default(),
        )
        .expect("valid explicit platform tags")
    });

    assert_eq!(
        is_wheel_unreachable_for_marker(&filename, &requires_python, &marker, tags.as_ref()),
        expected_unreachable,
        "{filename}",
    );
}

// An emulated interpreter needs the x64 wheel despite reporting the ARM64 host.
#[test_case(Some(WINDOWS_ARM), false; "windows_arm")]
// A marker without an operating system can still describe Windows ARM64.
#[test_case(Some("platform_machine == 'ARM64'"), false; "arm_without_os")]
// Environment constraints can use the lowercase ARM64 spelling.
#[test_case(Some("sys_platform == 'win32' and platform_machine == 'arm64'"), false; "arm64_lowercase")]
// The aarch64 alias must also identify Windows ARM64.
#[test_case(Some("sys_platform == 'win32' and platform_machine == 'aarch64'"), false; "aarch64_alias")]
// A Windows AMD64 environment can install a `win_amd64` wheel.
#[test_case(Some("sys_platform == 'win32' and platform_machine == 'AMD64'"), false; "windows_amd64")]
// An unconstrained marker cannot prove that a wheel is unreachable.
#[test_case(None, false; "unconstrained")]
// The Windows exception must not retain Windows wheels for Linux-only dependencies.
#[test_case(Some("sys_platform == 'linux' and platform_machine == 'aarch64'"), true; "linux_arm")]
// The Windows exception must not retain Windows wheels for macOS-only dependencies.
#[test_case(Some("sys_platform == 'darwin' and platform_machine == 'arm64'"), true; "macos_arm")]
// An impossible marker does not make a Windows wheel reachable.
#[test_case(Some("sys_platform == 'win32' and sys_platform == 'linux'"), true; "contradictory_os")]
fn win_amd64_marker_reachability(marker: Option<&str>, expected: bool) {
    assert_reachability(WIN_AMD64_WHEEL, marker, ">=3.8", None, expected);
}

// Concrete x64 tags confirm that the emulated interpreter can install the wheel.
#[test_case(WIN_AMD64_WHEEL, Platform::new(Os::Windows, Arch::X86_64), false; "explicit_x64_tags")]
// Native ARM64 tags reject an x64 wheel before the marker exception applies.
#[test_case(WIN_AMD64_WHEEL, Platform::new(Os::Windows, Arch::Aarch64), true; "explicit_arm64_tags")]
// Concrete Linux tags reject a Windows wheel before the marker exception applies.
#[test_case(
    WIN_AMD64_WHEEL,
    Platform::new(Os::Manylinux { major: 2, minor: 17 }, Arch::X86_64),
    true;
    "explicit_linux_tags"
)]
// Unknown platform tags cannot bypass a concrete compatibility check.
#[test_case(
    UNKNOWN_PLATFORM_WHEEL,
    Platform::new(Os::Windows, Arch::X86_64),
    true;
    "unknown_only_concrete_tags"
)]
fn explicit_tags_take_precedence(filename: &str, platform: Platform, expected: bool) {
    assert_reachability(
        filename,
        Some(WINDOWS_ARM),
        ">=3.8",
        Some(platform),
        expected,
    );
}

// The architecture exception must not retain a wheel for an excluded Python version.
#[test_case("example-1.0-cp310-cp310-win_amd64.whl", true; "requires_python_rejection")]
// An older stable-ABI wheel remains usable by a newer supported Python version.
#[test_case("example-1.0-cp39-abi3-win_amd64.whl", false; "stable_abi_control")]
fn requires_python_takes_precedence(filename: &str, expected: bool) {
    assert_reachability(filename, Some(WINDOWS_ARM), ">=3.13", None, expected);
}

// An unknown tag must not obscure a reachable Windows x64 tag.
#[test_case("example-1.0-py3-none-unrecognized_platform.win_amd64.whl"; "unknown_plus_x64")]
// A wheel remains reachable when it also advertises the same architecture on Linux.
#[test_case("example-1.0-py3-none-win_amd64.manylinux_2_17_x86_64.whl"; "compressed_cross_os_x64")]
// A wheel can advertise both Windows architectures.
#[test_case("example-1.0-py3-none-win_amd64.win_arm64.whl"; "compressed_windows_arches")]
// An ARM tag for another operating system must not hide the Windows x64 tag.
#[test_case("example-1.0-py3-none-win_amd64.manylinux_2_17_aarch64.whl"; "compressed_cross_os_arches")]
// A universal tag remains usable when combined with a specific Windows tag.
#[test_case("example-1.0-py3-none-win_amd64.any.whl"; "compressed_any")]
fn mixed_platform_tags(filename: &str) {
    assert_reachability(filename, Some(WINDOWS_ARM), ">=3.8", None, false);
}

// A Windows ARM64 environment can install a native `win_arm64` wheel.
#[test_case("example-1.0-py3-none-win_arm64.whl", Some(WINDOWS_ARM), false; "native_arm64")]
// A 32-bit Windows environment can install a `win32` wheel.
#[test_case(
    "example-1.0-py3-none-win32.whl",
    Some("sys_platform == 'win32' and platform_machine == 'x86'"),
    false;
    "native_win32"
)]
// Universal wheels are reachable on every platform.
#[test_case("example-1.0-py3-none-any.whl", Some(WINDOWS_ARM), false; "universal_platform")]
// Without concrete tags, an unknown platform cannot safely be ruled out.
#[test_case(UNKNOWN_PLATFORM_WHEEL, Some(WINDOWS_ARM), false; "unknown_only")]
// Windows emulation support must not make Linux x64 wheels usable on Linux ARM.
#[test_case(
    "example-1.0-py3-none-manylinux_2_17_x86_64.whl",
    Some("sys_platform == 'linux' and platform_machine == 'aarch64'"),
    true;
    "linux_x64_wheel_on_arm"
)]
fn unaffected_platform_wheels(filename: &str, marker: Option<&str>, expected: bool) {
    assert_reachability(filename, marker, ">=3.8", None, expected);
}
