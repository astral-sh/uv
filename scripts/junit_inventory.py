"""Compare test names across matching nextest JUnit artifacts."""

from __future__ import annotations

import html
import io
import json
import xml.etree.ElementTree as ET
import zipfile
import zlib
from collections.abc import Iterable

MAX_ARCHIVE_BYTES = 4 * 1024 * 1024
MAX_XML_BYTES = 8 * 1024 * 1024
MAX_TOTAL_XML_BYTES = 32 * 1024 * 1024
MAX_DETAILS_BYTES = 52_000

Inventory = dict[str, set[tuple[str, str]]]


def _add_report(inventory: Inventory, contents: bytes) -> None:
    # Decode before checking for declarations so a UTF-16 document can't hide them.
    document = contents.decode("utf-8")
    if "<!DOCTYPE" in document or "<!ENTITY" in document or "\0" in document:
        raise ValueError("JUnit reports must not declare entities or document types.")
    root = ET.fromstring(document)
    if root.tag not in {"testsuites", "testsuite"}:
        raise ValueError("Expected a JUnit test suite.")

    found = False
    for suite in root.iter("testsuite"):
        if not (name := suite.get("name")):
            raise ValueError("Missing JUnit suite name.")
        # Nextest also emits setup hooks as synthetic test suites.
        if name.startswith("@setup-script:"):
            continue
        tests = inventory.setdefault(name, set())
        for case in suite.findall("testcase"):
            if not (test := case.get("name")):
                raise ValueError("Missing JUnit test name.")
            tests.add((case.get("classname", ""), test))
            found = True
    if not found:
        raise ValueError("The JUnit report contains no test cases.")


def read_inventory(archives: Iterable[bytes]) -> Inventory:
    """Merge repeated suites and deduplicate tests across platforms and partitions."""
    result: Inventory = {}
    remaining = MAX_TOTAL_XML_BYTES
    for data in archives:
        if len(data) > MAX_ARCHIVE_BYTES:
            raise ValueError("The JUnit archive exceeds the download limit.")
        try:
            with zipfile.ZipFile(io.BytesIO(data)) as archive:
                seen = set()
                for member in archive.infolist():
                    if member.filename.rpartition("/")[2] != "junit.xml":
                        continue
                    if member.filename in seen:
                        raise ValueError("Duplicate JUnit report in one archive.")
                    seen.add(member.filename)
                    if (
                        member.compress_type
                        not in {zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED}
                        or member.flag_bits & 1
                    ):
                        raise ValueError("Unsupported JUnit archive format.")
                    limit = min(remaining, MAX_XML_BYTES)
                    if member.file_size > limit:
                        raise ValueError(
                            "JUnit reports exceed the uncompressed size limit."
                        )
                    # Never extract a path supplied by the pull request.
                    with archive.open(member) as file:
                        contents = file.read(limit + 1)
                    if len(contents) > limit:
                        raise ValueError(
                            "JUnit reports exceed the uncompressed size limit."
                        )
                    remaining -= len(contents)
                    _add_report(result, contents)
                if not seen:
                    raise ValueError("Missing junit.xml in a JUnit archive.")
        except (zipfile.BadZipFile, zlib.error, EOFError, ET.ParseError) as error:
            raise ValueError("Invalid JUnit archive or XML.") from error
    if not result:
        raise ValueError("No JUnit archives to compare.")
    return result


def _single_line(name: str) -> str:
    # A newline in an XML attribute could close the diff fence or summary.
    return name if name.isprintable() else repr(name)[1:-1]


def render(baseline: Inventory, current: Inventory) -> str:
    """Render totals and a stable, per-suite diff for the pull request."""
    title = "## uv test inventory changes"
    changes = []
    for suite in sorted(baseline.keys() | current.keys()):
        before = baseline.get(suite, set())
        after = current.get(suite, set())
        if before != after:
            changes.append((suite, sorted(after - before), sorted(before - after)))
    if not changes:
        return f"{title}\n\nNo tests were added or removed."

    summary = (
        f"{title}\n\n"
        f"- Added tests: **{sum(len(added) for _, added, _ in changes)}**\n"
        f"- Removed tests: **{sum(len(removed) for _, _, removed in changes)}**\n"
        f"- Changed suites: **{len(changes)}**"
    )
    blocks = [summary]
    remaining = MAX_DETAILS_BYTES
    for suite, added, removed in changes:
        lines = [
            "<details>",
            (
                f"<summary><code>{html.escape(_single_line(suite))}</code>: "
                f"+{len(added)} / -{len(removed)}</summary>"
            ),
            "",
            "```diff",
        ]
        for sign, tests in (("+", added), ("-", removed)):
            for classname, name in tests:
                key = f"{classname}::{name}" if classname else name
                lines.append(f"{sign} {_single_line(key)}")
        lines.extend(["```", "", "</details>"])
        block = "\n".join(lines)
        # The workflow passes the report as JSON in an environment variable.
        remaining -= len(json.dumps(block + "\n\n"))
        if remaining < 0:
            blocks.append(
                "_Suite details were truncated. The totals include all tests._"
            )
            break
        blocks.append(block)
    return "\n\n".join(blocks)
