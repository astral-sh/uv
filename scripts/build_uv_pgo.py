"""Build uv with profile-guided optimization using pinned ecosystem projects."""

# /// script
# requires-python = ">=3.11"
# dependencies = []
# [tool.uv]
# no-build = true
# exclude-newer = "P7D"
# ///

from __future__ import annotations

import argparse
import base64
import hashlib
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from itertools import pairwise
from pathlib import Path
from zipfile import ZipFile

REPOSITORY_ROOT = Path(__file__).resolve().parent.parent
DEPENDENCY_EXCLUDE_NEWER = "2026-06-30T00:00:00Z"


@dataclass(frozen=True, slots=True)
class EcosystemProject:
    name: str
    python_version: str
    constraints: tuple[str, ...] = ()
    groups: tuple[str, ...] = ()
    additional_environments: tuple[str, ...] = ()
    exclude_dependencies: tuple[str, ...] = ()

    def __post_init__(self) -> None:
        if re.fullmatch(r"3\.\d+", self.python_version) is None:
            raise ValueError(
                f"{self.name} must specify a Python major.minor version, "
                f"got {self.python_version!r}"
            )

    @property
    def python_arguments(self) -> tuple[str, str]:
        current = f"{sys.version_info.major}.{sys.version_info.minor}"
        python = (
            sys.executable if self.python_version == current else self.python_version
        )
        return "--python", python

    @property
    def group_arguments(self) -> tuple[str, ...]:
        return tuple(
            argument for group in self.groups for argument in ("--group", group)
        )


# Train on existing ecosystem fixtures covering applications, workspaces,
# libraries, and packaging tools across their supported Python versions.
CORPUS_PROJECTS = (
    EcosystemProject(name="cibuildwheel", python_version="3.11"),
    EcosystemProject(name="cookiecutter", python_version="3.12"),
    EcosystemProject(name="flask", python_version="3.11"),
    EcosystemProject(name="httpx", python_version="3.12"),
    EcosystemProject(
        name="llm",
        python_version="3.12",
        constraints=("numpy==2.2.6",),
    ),
    EcosystemProject(name="openai-python", python_version="3.13"),
    EcosystemProject(
        name="poetry",
        python_version="3.11",
        constraints=("rapidfuzz==3.9.6",),
    ),
    EcosystemProject(name="pytest-cov", python_version="3.14"),
    EcosystemProject(
        name="sentry",
        python_version="3.13",
        additional_environments=("sys_platform == 'win32'",),
        exclude_dependencies=(
            "backports-zstd",
            "confluent-kafka",
            "emmett-core",
            "granian",
            "hf-xet",
            "psycopg2-binary",
            "python-rapidjson",
            "sentry-ophio",
            "sentry-options",
            "sentry-relay",
            "symbolic",
            "tiktoken",
            "vroomrs",
            "xmlsec",
        ),
    ),
    EcosystemProject(
        name="zulip",
        python_version="3.12",
        groups=("dev",),
        exclude_dependencies=(
            "argon2-cffi-bindings",
            "css-inline",
            "google-re2",
            "line-profiler",
            "psycopg2",
            "xmlsec",
            "zstd",
        ),
    ),
    EcosystemProject(
        name="pyx-workspace",
        python_version="3.14",
        groups=("dev",),
        exclude_dependencies=("greenlet",),
    ),
)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", help="Host-native Rust target triple")
    parser.add_argument(
        "--debug",
        action="store_true",
        help="Use debug builds to validate the complete PGO pipeline",
    )
    parser.add_argument(
        "--target-dir",
        type=Path,
        help="Cargo target directory (default: CARGO_TARGET_DIR or target/uv-pgo)",
    )
    parser.add_argument(
        "--profile-dir",
        type=Path,
        help="Raw profile directory (default: <target-dir>/profiles)",
    )
    parser.add_argument(
        "--llvm-profdata",
        type=Path,
        help="Override the active Rust toolchain's llvm-profdata executable",
    )
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--order-startup",
        action="store_true",
        help="Group startup functions in the final Linux, macOS or Windows MSVC release link. "
        "Trace the final binary on x86-64 or ARM64 glibc Linux when QEMU user mode is available.",
    )
    mode.add_argument(
        "--train-only",
        action="store_true",
        help="Only produce <target-dir>/uv.profdata for a subsequent release build",
    )
    mode.add_argument(
        "--prepare-corpus",
        action="store_true",
        help="Only prepare the pinned ecosystem training corpus",
    )
    args = parser.parse_args()
    if args.order_startup and args.debug:
        parser.error("--order-startup requires the final release build")

    target_dir = (
        args.target_dir
        or Path(
            os.environ.get("CARGO_TARGET_DIR", REPOSITORY_ROOT / "target" / "uv-pgo")
        )
    ).resolve()
    corpus_directory = target_dir / "corpus"
    profile_dir = (args.profile_dir or target_dir / "profiles").resolve()
    merged_profile = target_dir / "uv.profdata"

    environment = os.environ.copy()
    if args.prepare_corpus:
        prepare_corpus(corpus_directory)
        print(f"Prepared {len(CORPUS_PROJECTS)} ecosystem projects", flush=True)
        return

    host = rustc_host()
    target = args.target or host
    if target != host:
        parser.error(
            f"PGO training requires the host-native target {host}, got {target}"
        )
    if args.order_startup and not (
        "-linux-" in target or target.endswith(("-apple-darwin", "-pc-windows-msvc"))
    ):
        parser.error("--order-startup requires Linux, macOS or Windows (MSVC)")

    # Tracing the final binary also captures uninstrumented functions, including
    # the standard library. Elsewhere, collect first-use times during PGO.
    qemu = None
    if args.order_startup and target in (
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-linux-gnu",
    ):
        qemu = shutil.which(f"qemu-{target.partition('-')[0]}")
    temporal = args.order_startup and qemu is None
    if args.order_startup:
        method = f"final binary under {qemu}" if qemu else "LLVM temporal profiling"
        print(f"Ordering startup with {method}", flush=True)

    profiler = find_llvm_profdata(host, args.llvm_profdata)
    prepare_corpus(corpus_directory)
    print(f"Prepared {len(CORPUS_PROJECTS)} ecosystem projects", flush=True)

    profile_dir.mkdir(parents=True, exist_ok=True)
    for profile in profile_dir.glob("uv-*.profraw"):
        profile.unlink()

    environment["CARGO_INCREMENTAL"] = "0"
    if target.endswith("-apple-darwin"):
        for variable in ("CFLAGS", "CXXFLAGS"):
            environment[variable] = append_flags(
                environment.get(variable), "-fno-profile-generate -fno-profile-use"
            )
    if target.endswith("-pc-windows-msvc") and "+crt-static" not in environment.get(
        "RUSTFLAGS", ""
    ):
        environment["RUSTFLAGS"] = append_flags(
            environment.get("RUSTFLAGS"), "-C target-feature=+crt-static"
        )

    instrumented_target_dir = target_dir / "instrumented"
    instrumented_environment = environment | {
        "CARGO_TARGET_DIR": str(instrumented_target_dir),
        "RUSTFLAGS": append_flags(
            environment.get("RUSTFLAGS"), f"-Cprofile-generate={profile_dir}"
        ),
    }
    if not args.debug:
        # Thin LTO speeds up instrumentation; the profile-use build keeps fat LTO.
        instrumented_environment["RUSTFLAGS"] = append_flags(
            instrumented_environment["RUSTFLAGS"], "-Clto=thin -Cembed-bitcode=yes"
        )
    if temporal:
        # LLVM records a timestamp the first time each function runs.
        instrumented_environment["RUSTFLAGS"] = append_flags(
            instrumented_environment["RUSTFLAGS"],
            "-Cllvm-args=-pgo-temporal-instrumentation",
        )
    if args.order_startup and target.startswith("aarch64-") and "-linux-" in target:
        # GNU ld cannot resolve long-range calls in the instrumented binary.
        instrumented_environment["RUSTFLAGS"] = append_flags(
            instrumented_environment["RUSTFLAGS"], " ".join(linux_lld_flags(target))
        )
    profile = "debug" if args.debug else "release"
    print(f"Building instrumented {profile} uv and uvx", flush=True)
    launchers = ["uvx"]
    if target.endswith("-pc-windows-msvc"):
        launchers.append("uvw")
    build = cargo_command(target, ["uv", *launchers], debug=args.debug)
    run(build, environment=instrumented_environment)

    binary_directory = instrumented_target_dir / target / profile
    executable_suffix = ".exe" if "windows" in target else ""
    binary = binary_directory / f"uv{executable_suffix}"
    launcher = binary_directory / f"uvx{executable_suffix}"
    if not binary.is_file() or not launcher.is_file():
        raise RuntimeError(
            f"Instrumented uv or uvx binary missing from {binary_directory}"
        )

    profiles = train_uv(
        binary,
        launcher,
        corpus_directory,
        profile_dir,
        environment=instrumented_environment,
        temporal=temporal,
    )
    merge_profiles(profiler, profiles, merged_profile, environment=environment)
    if args.train_only:
        return

    optimized_environment = environment | {
        "CARGO_TARGET_DIR": str(target_dir),
        "RUSTFLAGS": append_flags(
            environment.get("RUSTFLAGS"), f"-Cprofile-use={merged_profile}"
        ),
    }
    print(f"Building profile-guided {profile} uv and uvx", flush=True)
    if args.order_startup:
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            prepare_startup_project(binary, directory)
            if qemu:
                if target.startswith("aarch64-"):
                    optimized_environment["RUSTFLAGS"] = append_flags(
                        optimized_environment["RUSTFLAGS"],
                        " ".join(linux_lld_flags(target)),
                    )
                optimized_environment["UV_PGO_QEMU"] = qemu
                optimized_environment["UV_PGO_PROJECT"] = str(directory)
                cargo_target = target.upper().replace("-", "_")
                optimized_environment[f"CARGO_TARGET_{cargo_target}_LINKER"] = str(
                    REPOSITORY_ROOT / "scripts" / "link_uv_startup.py"
                )
                run(build, environment=optimized_environment)
            else:
                names = startup_order(binary, profiler, directory)
                order = directory / "uv.order"
                link_map = directory / "uv.map"
                flags = startup_link_flags(target, names, order, link_map)
                # Only uv uses the order file. Keep the launcher links independent.
                run(
                    cargo_command(target, launchers),
                    environment=optimized_environment,
                )
                run(
                    cargo_command(target, ["uv"], rustc_args=flags),
                    environment=optimized_environment,
                )
                check_startup_layout(target, names, link_map)
    else:
        run(build, environment=optimized_environment)
    print(
        f"Profile-guided uv: {target_dir / target / profile / binary.name}", flush=True
    )


def startup_environment(directory: Path) -> dict[str, str]:
    environment = {
        key: value
        for key, value in os.environ.items()
        if not key.startswith("UV_") and key not in ("VIRTUAL_ENV", "CONDA_PREFIX")
    }
    environment.update(
        UV_OFFLINE="1",
        UV_NO_CONFIG="1",
        UV_CACHE_DIR=str(directory / "cache"),
        UV_FIND_LINKS="wheels",
        UV_NO_BUILD="1",
        UV_PYTHON_DOWNLOADS="never",
    )
    return environment


def prepare_startup_project(binary: Path, directory: Path) -> None:
    """Sync an offline project whose wheels contain only distribution metadata."""
    # uv probes the project interpreter during a locked run. Python processes
    # .pth files on startup, so keep the PGO corpus wheels out of this environment.
    wheels = directory / "wheels"
    wheels.mkdir()
    for name, requirements in (
        ("client", "Requires-Dist: transport==1.0\n"),
        ("transport", 'Requires-Dist: certificates==1.0; python_version >= "3.11"\n'),
        ("certificates", ""),
    ):
        info = f"{name}-1.0.dist-info"
        with ZipFile(wheels / f"{name}-1.0-py3-none-any.whl", "w") as wheel:
            wheel.writestr(
                f"{info}/METADATA",
                f"Metadata-Version: 2.3\nName: {name}\nVersion: 1.0\n{requirements}",
            )
            wheel.writestr(
                f"{info}/WHEEL",
                "Wheel-Version: 1.0\nGenerator: build_uv_pgo\nRoot-Is-Purelib: true\nTag: py3-none-any\n",
            )
            records = []
            for path in wheel.namelist():
                data = wheel.read(path)
                digest = base64.urlsafe_b64encode(hashlib.sha256(data).digest())
                records.append(
                    f"{path},sha256={digest.decode().rstrip('=')},{len(data)}\n"
                )
            records.append(f"{info}/RECORD,,\n")
            wheel.writestr(f"{info}/RECORD", "".join(records))
    (directory / "pyproject.toml").write_text(
        '[project]\nname = "startup"\nversion = "1.0"\nrequires-python = ">=3.11"\n'
        'dependencies = ["client==1.0"]\n\n[tool.uv.workspace]\nmembers = []\n'
    )
    environment = startup_environment(directory)
    environment["LLVM_PROFILE_FILE"] = str(directory / "setup.profraw")
    subprocess.run(
        [binary, "sync", "--quiet", "--no-index", "--python", sys.executable],
        cwd=directory,
        env=environment,
        check=True,
        timeout=60,
    )


def startup_order(binary: Path, profiler: Path, directory: Path) -> list[str]:
    """Keep the short version path first, then add functions from a locked run."""
    environment = startup_environment(directory)
    # Clap handles --version with process::exit, which skips the LLVM profile
    # flush on Windows. The self version subcommand returns through main.
    version = ["self", "version"] if binary.suffix == ".exe" else ["--version"]
    names = {}
    for label, args in (
        ("version", version),
        ("run", ["run", "--locked", "--no-index", "--", "python", "--version"]),
    ):
        profile = directory / f"{label}.profraw"
        environment["LLVM_PROFILE_FILE"] = str(profile)
        subprocess.run(
            [binary, *args],
            cwd=directory,
            env=environment,
            check=True,
            stdout=subprocess.DEVNULL,
            timeout=120,
        )
        output = subprocess.check_output([profiler, "order", profile], encoding="utf-8")
        before = len(names)
        # llvm-profdata emits comments naming the source of local symbols.
        for name in output.splitlines():
            if name and not name.startswith("#"):
                names[name] = None
        if len(names) == before:
            raise RuntimeError(f"No new startup symbols for uv {label}")
    return list(names)


def linux_lld_flags(target: str) -> list[str]:
    # Keep the platform C driver for the sysroot, CRT and system libraries.
    lld = rustc_sysroot() / "lib" / "rustlib" / target / "bin" / "gcc-ld"
    return [f"-Clink-arg=-B{lld}", "-Clink-arg=-fuse-ld=lld"]


def startup_link_flags(
    target: str, names: list[str], order: Path, link_map: Path
) -> list[str]:
    """Pass the order and map only to the uv binary's final link."""
    darwin = target.endswith("-apple-darwin")
    prefix = "_" if darwin else ""
    order.write_text("".join(f"{prefix}{name}\n" for name in names), encoding="utf-8")
    if darwin:
        return [
            "-Clinker=rust-lld",
            "-Clinker-flavor=ld64.lld",
            "-Clink-arg=-order_file",
            f"-Clink-arg={order}",
            "-Clink-arg=-map",
            f"-Clink-arg={link_map}",
        ]
    if target.endswith("-pc-windows-msvc"):
        return [
            "-Clinker=rust-lld",
            "-Clinker-flavor=lld-link",
            # /order sorts within each COFF subsection. PGO would split the
            # functions across .text, .text$hot and .text$unlikely.
            "-Cllvm-args=-profile-guided-section-prefix=false",
            f"-Clink-arg=/order:@{order}",
            f"-Clink-arg=/map:{link_map}",
            "-Clink-arg=/ignore:4037",
        ]
    return [
        *linux_lld_flags(target),
        "-Clink-arg=-Xlinker",
        f"-Clink-arg=--symbol-ordering-file={order}",
        "-Clink-arg=-Wl,--no-warn-symbol-ordering,--no-demangle",
        "-Clink-arg=-Xlinker",
        f"-Clink-arg=--Map={link_map}",
    ]


def check_startup_layout(target: str, names: list[str], link_map: Path) -> None:
    """Check the final addresses. LTO can inline or remove training symbols."""
    darwin = target.endswith("-apple-darwin")
    windows = target.endswith("-pc-windows-msvc")
    prefix = "_" if darwin or target == "i686-pc-windows-msvc" else ""
    wanted = {prefix + name for name in names}
    addresses = {}
    with link_map.open(encoding="utf-8", errors="replace") as lines:
        for line in lines:
            fields = line.split()
            if windows:
                # MSVC-style maps list section:offset, symbol, and virtual address.
                if len(fields) < 3 or ":" not in fields[0]:
                    continue
                name, address = fields[1:3]
            else:
                # ELF and Mach-O maps put the address first and the symbol last.
                if len(fields) < 4:
                    continue
                address, name = fields[0], fields[-1]
            if name in wanted and re.fullmatch(r"(?:0x)?[0-9a-fA-F]+", address):
                addresses.setdefault(name, int(address, 16))
    matched = [addresses[prefix + name] for name in names if prefix + name in addresses]
    increasing = sum(a < b for a, b in pairwise(matched))
    print(
        f"Startup layout: {len(matched)}/{len(names)} symbols matched, "
        f"{increasing} adjacent pairs in order",
        flush=True,
    )
    # Require at least half the names to survive the switch from ThinLTO to fat LTO.
    # Aliases and identical code folding can give adjacent names the same address.
    if len(matched) < max(2, len(names) / 2) or increasing < 0.9 * (len(matched) - 1):
        raise RuntimeError("uv startup order did not take effect")


def train_uv(
    binary: Path,
    launcher: Path,
    corpus_directory: Path,
    profile_directory: Path,
    *,
    environment: dict[str, str],
    temporal: bool = False,
) -> list[Path]:
    labels = run_workloads(
        binary,
        launcher,
        corpus_directory,
        environment,
        profile_dir=profile_directory,
        temporal=temporal,
    )
    profiles = sorted(profile_directory.glob("uv-*.profraw"))
    groups = labels if temporal else {profile_group(label) for label in labels}
    for group in groups:
        workload_profiles = list(profile_directory.glob(f"uv-{group}-*.profraw"))
        if not workload_profiles or any(
            profile.stat().st_size == 0 for profile in workload_profiles
        ):
            raise RuntimeError(f"No complete uv profiling data for workload {group!r}")
    if not profiles:
        raise RuntimeError(f"No uv profiling data found in {profile_directory}")
    print(f"Profiled {len(labels)} uv ecosystem workloads", flush=True)
    return profiles


def merge_profiles(
    profiler: Path,
    profiles: list[Path],
    destination: Path,
    *,
    environment: dict[str, str],
) -> None:
    profile_size = sum(profile.stat().st_size for profile in profiles)
    with tempfile.NamedTemporaryFile(
        dir=destination.parent, prefix="uv-", suffix=".profdata", delete=False
    ) as temporary_file:
        temporary_profile = Path(temporary_file.name)
    try:
        run(
            [
                str(profiler),
                "merge",
                "--output",
                str(temporary_profile),
                *map(str, profiles),
            ],
            environment=environment,
        )
        temporary_profile.replace(destination)
    finally:
        temporary_profile.unlink(missing_ok=True)

    print(
        f"Merged {len(profiles)} PGO profiles ({profile_size:,} bytes): {destination}",
        flush=True,
    )


def prepare_corpus(corpus_directory: Path) -> None:
    corpus_directory.mkdir(parents=True, exist_ok=True)

    for project in CORPUS_PROJECTS:
        source = (
            REPOSITORY_ROOT / "test" / "ecosystem" / project.name / "pyproject.toml"
        )
        if not source.is_file():
            raise RuntimeError(f"Real project manifest not found: {source}")

        destination = corpus_directory / project.name
        shutil.rmtree(destination, ignore_errors=True)
        shutil.copytree(
            source.parent,
            destination,
            ignore=shutil.ignore_patterns(".venv", "installed", "uv.lock"),
        )

        if project.additional_environments or project.exclude_dependencies:
            manifest = destination / "pyproject.toml"
            content = manifest.read_text()
            if project.additional_environments:
                content = extend_project_environments(project, content)
            if project.exclude_dependencies:
                dependencies = ", ".join(
                    f'"{dependency}"' for dependency in project.exclude_dependencies
                )
                setting = f"exclude-dependencies = [{dependencies}]\n"
                if "[tool.uv]\n" in content:
                    content = content.replace("[tool.uv]\n", f"[tool.uv]\n{setting}", 1)
                else:
                    content += f"\n[tool.uv]\n{setting}"
            manifest.write_text(content)


def extend_project_environments(project: EcosystemProject, content: str) -> str:
    lines = content.splitlines(keepends=True)
    in_uv_table = False

    for index, line in enumerate(lines):
        if section := re.match(r"^\s*\[([^]]+)\]\s*(?:#.*)?$", line):
            in_uv_table = section.group(1).strip() == "tool.uv"
            continue
        if not in_uv_table:
            continue
        if match := re.match(r"^\s*environments\s*=\s*\[", line):
            additions = "".join(
                f'\n    "{environment}",'
                for environment in project.additional_environments
            )
            lines[index] = f"{line[: match.end()]}{additions}{line[match.end() :]}"
            return "".join(lines)

    raise RuntimeError(
        f"Project manifest for {project.name!r} has no [tool.uv].environments setting"
    )


def run_workloads(
    binary: Path,
    launcher: Path,
    corpus_directory: Path,
    environment: dict[str, str],
    profile_dir: Path | None = None,
    *,
    temporal: bool = False,
) -> tuple[str, ...]:
    if not binary.is_file():
        raise RuntimeError(f"uv binary not found: {binary}")

    training_environment = environment.copy()
    # Training creates lockfiles for the corpus independently of CI's locked mode.
    training_environment.pop("UV_LOCKED", None)
    training_environment.pop("UV_OFFLINE", None)
    training_environment.update(
        {
            "UV_CACHE_DIR": str(corpus_directory / "cache"),
            "UV_EXCLUDE_NEWER": DEPENDENCY_EXCLUDE_NEWER,
            "UV_NO_PROGRESS": "1",
            "UV_PYTHON_INSTALL_DIR": str(corpus_directory / "python"),
            "UV_PYTHON_DOWNLOADS": "never",
        }
    )
    labels = prepare_pythons(binary, training_environment, profile_dir)
    commands: list[tuple[str, list[str]]] = []

    for project in CORPUS_PROJECTS:
        project_directory = corpus_directory / project.name
        command = [
            str(binary),
            "pip",
            "compile",
            str(project_directory / "pyproject.toml"),
            "--project",
            str(project_directory),
            *project.group_arguments,
            *project.python_arguments,
            "--no-build",
            "--quiet",
            "--output-file",
            str(project_directory / "requirements.txt"),
        ]
        commands.extend(
            (
                (f"resolve-cold-{project.name}", command),
                (f"resolve-warm-{project.name}", command),
            )
        )

    for project in CORPUS_PROJECTS:
        project_directory = corpus_directory / project.name
        constraints = [
            argument
            for constraint in project.constraints
            for argument in ("--upgrade-package", constraint)
        ]
        universal_command = [
            str(binary),
            "pip",
            "compile",
            str(project_directory / "pyproject.toml"),
            "--project",
            str(project_directory),
            *project.group_arguments,
            *project.python_arguments,
            "--universal",
            "--no-build",
            "--quiet",
            "--output-file",
            str(project_directory / "universal-requirements.txt"),
        ]
        commands.extend(
            (
                (f"universal-cold-{project.name}", universal_command),
                (f"universal-warm-{project.name}", universal_command),
                (
                    f"lock-{project.name}",
                    [
                        str(binary),
                        "lock",
                        "--project",
                        str(project_directory),
                        *project.python_arguments,
                        *constraints,
                        "--no-build",
                        "--quiet",
                    ],
                ),
                (
                    f"export-{project.name}",
                    [
                        str(binary),
                        "export",
                        "--project",
                        str(project_directory),
                        *project.python_arguments,
                        *project.group_arguments,
                        "--frozen",
                        "--no-emit-workspace",
                        "--no-hashes",
                        "--quiet",
                        "--output-file",
                        str(project_directory / "exported-requirements.txt"),
                    ],
                ),
                (
                    f"install-{project.name}",
                    [
                        str(binary),
                        "pip",
                        "install",
                        "--project",
                        str(project_directory),
                        *project.python_arguments,
                        "--target",
                        str(project_directory / "installed"),
                        "--requirements",
                        str(project_directory / "exported-requirements.txt"),
                        "--no-build",
                        "--quiet",
                    ],
                ),
                (
                    f"sync-{project.name}",
                    [
                        str(binary),
                        "sync",
                        "--project",
                        str(project_directory),
                        "--frozen",
                        *project.python_arguments,
                        *project.group_arguments,
                        "--no-install-workspace",
                        "--no-build",
                        "--quiet",
                    ],
                ),
            )
        )

    # The Windows trampoline calls process::exit, bypassing LLVM's profile flush.
    if launcher.is_file() and launcher.suffix != ".exe":
        commands.append(("launcher", [str(launcher), "--version"]))

    for label, command in commands:
        workload_environment = training_environment.copy()
        group = profile_group(label)
        if label != group:
            project = label.removeprefix(f"{group}-")
            cache_directory = corpus_directory / "cache"
            if group.startswith("universal-"):
                cache_directory /= "universal"
            workload_environment["UV_CACHE_DIR"] = str(cache_directory / project)
        if profile_dir is not None:
            # Temporal profiles cannot merge counters in place with LLVM's %m.
            pattern = f"uv-{label}-%p.profraw" if temporal else f"uv-{group}-%m.profraw"
            workload_environment["LLVM_PROFILE_FILE"] = str(profile_dir / pattern)
        print(f"Training uv workload: {label}", flush=True)
        run(command, environment=workload_environment)

    return (*labels, *(label for label, _ in commands))


def prepare_pythons(
    binary: Path,
    environment: dict[str, str],
    profile_dir: Path | None,
) -> tuple[str, ...]:
    current = f"{sys.version_info.major}.{sys.version_info.minor}"
    versions = sorted(
        {project.python_version for project in CORPUS_PROJECTS} - {current}
    )
    if not versions:
        return ()

    install_environment = environment.copy()
    install_environment.pop("UV_PYTHON_DOWNLOADS", None)
    if profile_dir is not None:
        install_environment["LLVM_PROFILE_FILE"] = str(
            profile_dir / "uv-python-install-%m.profraw"
        )

    print(f"Preparing training Python versions: {', '.join(versions)}", flush=True)
    run(
        [str(binary), "python", "install", "--no-bin", "--no-registry", *versions],
        environment=install_environment,
    )
    return ("python-install",)


def profile_group(label: str) -> str:
    for group in (
        "resolve-cold",
        "resolve-warm",
        "universal-cold",
        "universal-warm",
        "lock",
        "export",
        "install",
        "sync",
    ):
        if label.startswith(f"{group}-"):
            return group
    return label


def cargo_command(
    target: str,
    binaries: list[str],
    *,
    debug: bool = False,
    rustc_args: list[str] | None = None,
) -> list[str]:
    windows = target.endswith("-pc-windows-msvc")
    return [
        os.environ.get("CARGO", "cargo"),
        "rustc" if rustc_args else "build",
        "--package",
        "uv",
        *(arg for binary in binaries for arg in ("--bin", binary)),
        *(() if debug else ("--release",)),
        "--locked",
        "--features",
        "self-update,windows-gui-bin" if windows else "self-update",
        "--target",
        target,
        *(["--", *rustc_args] if rustc_args else ()),
    ]


def rustc_host() -> str:
    version = subprocess.run(
        ["rustc", "--version", "--verbose"],
        cwd=REPOSITORY_ROOT,
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    for line in version.splitlines():
        if line.startswith("host: "):
            return line.removeprefix("host: ")
    raise RuntimeError("Could not determine the active Rust compiler's host target")


def rustc_sysroot() -> Path:
    sysroot = subprocess.run(
        ["rustc", "--print", "sysroot"],
        cwd=REPOSITORY_ROOT,
        check=True,
        capture_output=True,
        text=True,
    ).stdout.strip()
    return Path(sysroot)


def find_llvm_profdata(host: str, override: Path | None) -> Path:
    if override is not None:
        profiler = override.resolve()
    else:
        binary = "llvm-profdata.exe" if "windows" in host else "llvm-profdata"
        profiler = rustc_sysroot() / "lib" / "rustlib" / host / "bin" / binary

    if not profiler.is_file() or not os.access(profiler, os.X_OK):
        raise RuntimeError(
            f"llvm-profdata not found at {profiler}; install llvm-tools-preview"
        )
    return profiler


def append_flags(existing: str | None, additional: str) -> str:
    return " ".join(flag for flag in (existing, additional) if flag)


def run(
    command: list[str],
    *,
    environment: dict[str, str],
    allowed_exit_codes: tuple[int, ...] = (0,),
) -> None:
    logged_arguments = 16
    displayed_command = shlex.join(command[:logged_arguments])
    if len(command) > logged_arguments:
        displayed_command += (
            f" ... ({len(command) - logged_arguments} arguments omitted)"
        )
    print(f"> {displayed_command}", flush=True)
    completed = subprocess.run(
        command, cwd=REPOSITORY_ROOT, env=environment, check=False
    )
    if completed.returncode not in allowed_exit_codes:
        raise subprocess.CalledProcessError(completed.returncode, command)


if __name__ == "__main__":
    main()
