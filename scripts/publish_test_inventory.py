# /// script
# requires-python = ">=3.10"
# dependencies = ["juwunit"]
#
# [tool.uv]
# no-build = true
# exclude-newer = "P7D"
# ///
"""Compare the JUnit artifacts of a PR CI run and the revision it merged into."""

from __future__ import annotations

import argparse
import html
import io
import json
import os
import re
import subprocess
import urllib.parse
import zipfile
from collections import defaultdict
from collections.abc import Iterable, Iterator
from pathlib import Path

from juwunit import Report

REPOSITORY = "astral-sh/uv"
REPOSITORY_ID = 699532645
CI = ".github/workflows/ci.yml"
TEST_WORKFLOW = f"{REPOSITORY}/.github/workflows/test.yml@"
CI_RUNS = "actions/workflows/ci.yml/runs"

MACOS = "junit-results-macos"
ARTIFACT_BY_JOB = {
    "test / cargo test on linux": "junit-results-linux",
    "test / cargo test on macos": MACOS,
    "test / cargo test on windows 1 of 3": "junit-results-windows-1",
    "test / cargo test on windows 2 of 3": "junit-results-windows-2",
    "test / cargo test on windows 3 of 3": "junit-results-windows-3",
}
# A missing partition can make a test look deleted when it only moved.
REQUIRED = set(ARTIFACT_BY_JOB.values()) - {MACOS}

MAX_ARCHIVE_BYTES = 4 * 1024 * 1024
MAX_XML_BYTES = 8 * 1024 * 1024
MAX_TOTAL_XML_BYTES = 32 * 1024 * 1024
MAX_DETAILS_BYTES = 52_000

TITLE = "## uv test inventory changes"
Inventory = set[tuple[str, str, str]]  # suite, class, test


def get_bytes(endpoint: str) -> bytes:
    return subprocess.check_output(
        ["gh", "api", f"repos/{REPOSITORY}/{endpoint}"], timeout=60
    )


def get_json(endpoint: str) -> dict:
    return json.loads(get_bytes(endpoint))


def pages(endpoint: str, key: str, **filters: str) -> Iterator[dict]:
    # Each job includes all its steps. Large pages can time out on GitHub.
    size = 50 if key == "jobs" else 100
    for page in range(1, 11):
        query = urllib.parse.urlencode({**filters, "per_page": size, "page": page})
        items = get_json(f"{endpoint}?{query}")[key]
        yield from items
        if len(items) < size:
            return
    raise ValueError("Too many pages of CI results.")


def tested_merge(run: dict) -> tuple[int, str] | None:
    # Fork runs can have an empty pull_requests array. The local reusable test
    # workflow records both the PR merge ref and the commit used by this run.
    tests = [
        entry
        for entry in run.get("referenced_workflows") or []
        if entry["path"].startswith(TEST_WORKFLOW)
    ]
    if len(tests) != 1:
        return None
    entry = tests[0]
    match = re.fullmatch(r"refs/pull/([1-9][0-9]*)/merge", entry.get("ref") or "")
    sha = entry["sha"]
    if (
        not match
        or not re.fullmatch("[0-9a-f]{40}", sha)
        or entry["path"] != TEST_WORKFLOW + sha
    ):
        return None
    return int(match[1]), sha


def ci_runs(sha: str, **filters: str) -> Iterator[dict]:
    # Other jobs can fail or still be running after the test jobs finish.
    # Verify the jobs that produced the reports separately.
    for run in pages(CI_RUNS, "workflow_runs", head_sha=sha, **filters):
        if (
            run["repository"]["id"] == REPOSITORY_ID
            and run["path"] == CI
            and run["head_sha"] == sha
            and (
                run["status"] == "in_progress"
                or run["conclusion"] in {"success", "failure"}
            )
        ):
            yield run


def current_revision(
    run: dict, attempt: int, head_sha: str, *, publishing: bool
) -> dict | None:
    if (
        run["repository"]["id"] != REPOSITORY_ID
        or run["event"] != "pull_request"
        or run["path"] != CI
        or run["head_sha"] != head_sha
    ):
        raise ValueError("The source is not the requested uv pull request CI run.")
    merge = tested_merge(run)
    if (
        run["run_attempt"] != attempt
        or run["status"] != "completed"
        or run["conclusion"] != "success"
        or not run["head_repository"]
        or merge is None
    ):
        return None

    number, merge_sha = merge
    if publishing and any(
        other["run_number"] > run["run_number"]
        and other["conclusion"] == "success"
        and tested_merge(other) == merge
        for other in ci_runs(head_sha, event="pull_request")
    ):
        return None
    pull = get_json(f"pulls/{number}")
    if (
        pull["state"] != "open"
        or pull["base"]["repo"]["id"] != REPOSITORY_ID
        or (pull["head"]["repo"] or {}).get("id") != run["head_repository"]["id"]
        or pull["head"]["ref"] != run["head_branch"]
        or pull["head"]["sha"] != head_sha
        or pull["merge_commit_sha"] != merge_sha
    ):
        return None
    return {"number": number, "merge_sha": merge_sha, "base_ref": pull["base"]["ref"]}


def baseline_run(branch: str, sha: str) -> dict | None:
    for run in ci_runs(sha, branch=branch):
        if (
            run["event"] in {"push", "workflow_dispatch"}
            and run["head_branch"] == branch
            and (run["head_repository"] or {}).get("id") == REPOSITORY_ID
        ):
            return run

    # In a stack the first parent can itself be a synthetic PR merge. GitHub
    # indexes that run under the parent PR's head, not the tested merge.
    parents = get_json(f"git/commits/{sha}")["parents"]
    if len(parents) != 2:
        return None
    for run in ci_runs(parents[1]["sha"], event="pull_request"):
        merge = tested_merge(run)
        if run["event"] == "pull_request" and merge and merge[1] == sha:
            return run
    return None


def reports(run_id: int) -> dict[str, dict] | None:
    prefix = f"actions/runs/{run_id}"
    jobs = {
        ARTIFACT_BY_JOB[job["name"]]: job
        for job in pages(f"{prefix}/jobs", "jobs")
        if job["name"] in ARTIFACT_BY_JOB
    }
    # The CI plan skips the entire test workflow for documentation-only PRs.
    if all(job["conclusion"] == "skipped" for job in jobs.values()):
        return None
    results = {}
    for artifact in pages(f"{prefix}/artifacts", "artifacts"):
        name = artifact["name"]
        job = jobs.get(name)
        if not job or job["conclusion"] != "success" or artifact["expired"]:
            continue
        # A partial rerun can leave artifacts from earlier attempts under the
        # same run ID. Only accept a report uploaded during the matching job.
        if not job["started_at"] <= artifact["created_at"] <= job["completed_at"]:
            continue
        if name in results:
            raise ValueError("Ambiguous JUnit artifacts for one test job.")
        results[name] = artifact
    return results


def download(artifact: dict) -> zipfile.ZipFile:
    if artifact["size_in_bytes"] > MAX_ARCHIVE_BYTES:
        raise ValueError("The JUnit archive exceeds the download limit.")
    data = get_bytes(f"actions/artifacts/{artifact['id']}/zip")
    if len(data) > MAX_ARCHIVE_BYTES:
        raise ValueError("The JUnit archive exceeds the download limit.")
    return zipfile.ZipFile(io.BytesIO(data))


def junit_files(artifacts: Iterable[dict]) -> Iterator[bytes]:
    """Read bounded JUnit files from PR artifacts without extracting paths."""
    remaining = MAX_TOTAL_XML_BYTES
    for artifact in artifacts:
        with download(artifact) as archive:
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
                with archive.open(member) as file:
                    xml = file.read(limit + 1)
                if len(xml) != member.file_size:
                    raise ValueError("Incorrect JUnit file size.")
                remaining -= len(xml)
                yield xml
            if not seen:
                raise ValueError("Missing junit.xml in a JUnit archive.")


def read_inventory(artifacts: Iterable[dict]) -> Inventory:
    """Deduplicate test IDs across platforms and partitions."""
    inventory: Inventory = set()
    for xml in junit_files(artifacts):
        if b"<!DOCTYPE" in xml or b"<!ENTITY" in xml or b"\0" in xml:
            raise ValueError(
                "JUnit reports must not declare entities or document types."
            )
        tests = {
            (suite.name, case.classname or "", case.name)
            for suite in Report.from_xml(xml).test_suites
            if not suite.name.startswith("@setup-script:")
            for case in suite.test_cases
        }
        if not tests or any(not suite or not name for suite, _, name in tests):
            raise ValueError("Expected named JUnit suites and test cases.")
        inventory.update(tests)
    return inventory


def _single_line(name: str) -> str:
    # A newline in an XML attribute could close the diff fence or summary.
    return name if name.isprintable() else repr(name)[1:-1]


def by_suite(tests: Inventory) -> defaultdict[str, list[str]]:
    suites = defaultdict(list)
    for suite, classname, name in sorted(tests):
        key = f"{classname}::{name}" if classname else name
        suites[suite].append(_single_line(key))
    return suites


def render(baseline: Inventory, current: Inventory) -> str:
    if baseline == current:
        return f"{TITLE}\n\nNo tests were added or removed."

    added = current - baseline
    removed = baseline - current
    added_by_suite = by_suite(added)
    removed_by_suite = by_suite(removed)
    suites = added_by_suite.keys() | removed_by_suite.keys()
    summary = (
        f"{TITLE}\n\n"
        f"- Added tests: **{len(added)}**\n"
        f"- Removed tests: **{len(removed)}**\n"
        f"- Changed suites: **{len(suites)}**"
    )
    blocks = [summary]
    remaining = MAX_DETAILS_BYTES
    for suite in sorted(suites):
        name = html.escape(_single_line(suite))
        plus = added_by_suite[suite]
        minus = removed_by_suite[suite]
        block = "\n".join(
            [
                "<details>",
                f"<summary><code>{name}</code>: +{len(plus)} / -{len(minus)}</summary>",
                "",
                "```diff",
                *(f"+ {test}" for test in plus),
                *(f"- {test}" for test in minus),
                "```",
                "",
                "</details>",
            ]
        )
        # The workflow passes the report as JSON in an environment variable.
        remaining -= len(json.dumps(block + "\n\n"))
        if remaining < 0:
            blocks.append(
                "_Suite details were truncated. The totals include all tests._"
            )
            break
        blocks.append(block)
    return "\n\n".join(blocks)


def revision_link(label: str, run: dict | None, sha: str) -> str:
    repo = f"https://github.com/{REPOSITORY}"
    if run is None:
        return f"[{label} {sha[:8]}]({repo}/commit/{sha})"
    url = f"{repo}/actions/runs/{run['id']}/attempts/{run['run_attempt']}"
    return f"[{label} `{sha[:8]}`]({url})"


def prepare(run: dict, revision: dict) -> str | None:
    current = reports(run["id"])
    if current is None:
        return None

    parents = get_json(f"git/commits/{revision['merge_sha']}")["parents"]
    if len(parents) != 2 or parents[1]["sha"] != run["head_sha"]:
        raise ValueError("The tested commit does not merge the pull request head.")
    base_sha = parents[0]["sha"]
    branch = revision["base_ref"]
    baseline = baseline_run(branch, base_sha)
    pr_link = revision_link("PR", run, run["head_sha"])
    base_link = revision_link(
        f"Base ({urllib.parse.quote(branch)})", baseline, base_sha
    )
    links = f"{pr_link} · {base_link}"
    if baseline is None:
        reason = "No CI run was found for the tested base revision."
        return f"{TITLE}\n\nComparison unavailable. {reason}\n\n{links}"

    before = reports(baseline["id"]) or {}
    shared = current.keys() & before.keys()
    if not REQUIRED <= shared:
        reason = "One or more Linux or Windows reports are missing, expired, or from unsuccessful jobs."
        return f"{TITLE}\n\nComparison unavailable. {reason}\n\n{links}"

    platforms = "Linux, Windows, macOS" if MACOS in shared else "Linux, Windows"
    names = sorted(shared)
    body = render(
        read_inventory(before[name] for name in names),
        read_inventory(current[name] for name in names),
    )
    return f"{body}\n\n{links} · {platforms}"


def publish(number: int, head_sha: str, body: str) -> None:
    subprocess.run(
        [
            "gh",
            "api",
            "--method",
            "PUT",
            "-H",
            "X-GitHub-Api-Version: 2026-03-10",
            f"repos/{REPOSITORY}/pulls/{number}/artifacts/uv-test-inventory",
            "--input",
            "-",
            "--silent",
        ],
        env={**os.environ, "GH_TOKEN": os.environ["PUBLISH_TOKEN"]},
        input=json.dumps({"body": body, "commit_oid": head_sha}),
        text=True,
        check=True,
        timeout=60,
    )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=["prepare", "publish"])
    args = parser.parse_args()
    run_id = int(os.environ["RUN_ID"])
    attempt = int(os.environ["RUN_ATTEMPT"])
    head_sha = os.environ["HEAD_SHA"]
    if (
        os.environ["GITHUB_REPOSITORY"] != REPOSITORY
        or os.environ["GITHUB_REF"] != "refs/heads/main"
        or run_id <= 0
        or attempt <= 0
        or not re.fullmatch("[0-9a-f]{40}", head_sha)
    ):
        parser.error("Invalid repository, ref, run ID, attempt, or head SHA.")
    run = get_json(f"actions/runs/{run_id}")
    revision = current_revision(
        run, attempt, head_sha, publishing=args.command == "publish"
    )
    if args.command == "publish":
        report = json.loads(os.environ["REPORT"])
        if revision is None or report["revision"] != revision:
            print("Skipping a stale test inventory report.")
            return
        publish(revision["number"], head_sha, report["body"])
        return

    body = prepare(run, revision) if revision else None
    with Path(os.environ["GITHUB_STEP_SUMMARY"]).open("a") as summary:
        print(body or "No current PR test run to compare.", file=summary)
    if revision and body:
        report = {"revision": revision, "body": body}
        with Path(os.environ["GITHUB_OUTPUT"]).open("a") as output:
            print(f"pull-request={revision['number']}", file=output)
            print(f"report={json.dumps(report)}", file=output)


if __name__ == "__main__":
    main()
