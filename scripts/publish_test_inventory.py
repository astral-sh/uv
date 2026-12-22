"""Compare the JUnit artifacts of a PR CI run and the revision it merged into."""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import urllib.parse
from collections.abc import Iterator
from pathlib import Path

from junit_inventory import MAX_ARCHIVE_BYTES, read_inventory, render

REPOSITORY = "astral-sh/uv"
REPOSITORY_ID = 699532645
CI = ".github/workflows/ci.yml"
TEST_WORKFLOW = f"{REPOSITORY}/.github/workflows/test.yml@"
CI_RUNS = "actions/workflows/ci.yml/runs"

# Keep the partitions together. Missing one can make a test look deleted even
# when it only moved to another partition.
REQUIRED = {
    "junit-results-linux": "test / cargo test on linux",
    **{
        f"junit-results-windows-{i}": f"test / cargo test on windows {i} of 3"
        for i in range(1, 4)
    },
}
MACOS = "junit-results-macos"
JOBS = {**REQUIRED, MACOS: "test / cargo test on macos"}


def api(endpoint: str) -> dict:
    return json.loads(
        subprocess.check_output(
            ["gh", "api", f"repos/{REPOSITORY}/{endpoint}"], timeout=60
        )
    )


def pages(endpoint: str, key: str) -> Iterator[dict]:
    separator = "&" if "?" in endpoint else "?"
    # Each job also includes all its steps. Large pages can time out on GitHub.
    size = 50 if key == "jobs" else 100
    for page in range(1, 11):
        items = api(f"{endpoint}{separator}per_page={size}&page={page}")[key]
        yield from items
        if len(items) < size:
            return
    raise ValueError("Too many pages of CI results.")


def download(artifact: dict) -> bytes:
    if artifact["size_in_bytes"] > MAX_ARCHIVE_BYTES:
        raise ValueError("The JUnit archive exceeds the download limit.")
    return subprocess.check_output(
        ["gh", "api", f"repos/{REPOSITORY}/actions/artifacts/{artifact['id']}/zip"],
        timeout=60,
    )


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


def pr_runs(sha: str) -> Iterator[dict]:
    return pages(f"{CI_RUNS}?event=pull_request&head_sha={sha}", "workflow_runs")


def current_pull(
    run_id: int, attempt: int, head_sha: str, *, publishing: bool = False
) -> dict | None:
    run = api(f"actions/runs/{run_id}")
    if (
        run["repository"]["id"] != REPOSITORY_ID
        or run["event"] != "pull_request"
        or run["path"] != CI
        or run["head_sha"] != head_sha
    ):
        raise ValueError("The source is not the requested uv pull request CI run.")
    revision = tested_merge(run)
    if (
        run["run_attempt"] != attempt
        or run["status"] != "completed"
        or run["conclusion"] != "success"
        or not run["head_repository"]
        or revision is None
    ):
        return None

    number, merge_sha = revision
    if publishing and any(
        other["run_number"] > run["run_number"]
        and other["conclusion"] == "success"
        and tested_merge(other) == revision
        for other in pr_runs(head_sha)
    ):
        return None
    pull = api(f"pulls/{number}")
    if (
        pull["state"] != "open"
        or pull["base"]["repo"]["id"] != REPOSITORY_ID
        or (pull["head"]["repo"] or {}).get("id") != run["head_repository"]["id"]
        or pull["head"]["ref"] != run["head_branch"]
        or pull["head"]["sha"] != head_sha
        or pull["merge_commit_sha"] != merge_sha
    ):
        return None
    return pull


def baseline_run(branch: str, sha: str) -> dict | None:
    def eligible(run: dict) -> bool:
        # Other jobs (e.g. publishing) can fail or still be running after the
        # test jobs finish. Verify the jobs that produced the reports below.
        return (
            run["repository"]["id"] == REPOSITORY_ID
            and run["path"] == CI
            and (
                run["status"] == "in_progress"
                or run["conclusion"] in {"success", "failure"}
            )
        )

    query = urllib.parse.urlencode({"branch": branch, "head_sha": sha})
    for run in pages(f"{CI_RUNS}?{query}", "workflow_runs"):
        if (
            eligible(run)
            and run["event"] in {"push", "workflow_dispatch"}
            and run["head_sha"] == sha
            and run["head_branch"] == branch
            and (run["head_repository"] or {}).get("id") == REPOSITORY_ID
        ):
            return run

    # In a stack the first parent can itself be a synthetic PR merge. GitHub
    # indexes that run under the parent PR's head, not the tested merge.
    parents = api(f"git/commits/{sha}")["parents"]
    if len(parents) == 2:
        for run in pr_runs(parents[1]["sha"]):
            if (
                eligible(run)
                and run["event"] == "pull_request"
                and run["head_sha"] == parents[1]["sha"]
                and (revision := tested_merge(run))
                and revision[1] == sha
            ):
                return run
    return None


def reports(run_id: int) -> dict[str, dict] | None:
    prefix = f"actions/runs/{run_id}"
    jobs = {
        job["name"]: job
        for job in pages(f"{prefix}/jobs", "jobs")
        if job["name"] in JOBS.values()
    }
    # The CI plan skips the entire test workflow for documentation-only PRs.
    if all(job["conclusion"] == "skipped" for job in jobs.values()):
        return None
    results = {}
    for artifact in pages(f"{prefix}/artifacts", "artifacts"):
        name = artifact["name"]
        if name not in JOBS or artifact["expired"]:
            continue
        job = jobs.get(JOBS[name])
        if not job or job["conclusion"] != "success":
            continue
        # A partial rerun can leave artifacts from earlier attempts under the
        # same run ID. Only accept a report uploaded during the matching job.
        if not job["started_at"] <= artifact["created_at"] <= job["completed_at"]:
            continue
        if name in results:
            raise ValueError("Ambiguous JUnit artifacts for one test job.")
        results[name] = artifact
    return results


def run_link(label: str, run_id: int, attempt: int, sha: str) -> str:
    url = f"https://github.com/{REPOSITORY}/actions/runs/{run_id}/attempts/{attempt}"
    return f"[{label} `{sha[:8]}`]({url})"


def prepare(run_id: int, attempt: int, head_sha: str) -> dict | None:
    pull = current_pull(run_id, attempt, head_sha)
    if pull is None:
        return None
    merge_sha = pull["merge_commit_sha"]
    parents = api(f"git/commits/{merge_sha}")["parents"]
    if len(parents) != 2 or parents[1]["sha"] != head_sha:
        raise ValueError("The tested commit does not merge the pull request head.")
    current = reports(run_id)
    if current is None:
        return None

    base_sha = parents[0]["sha"]
    branch = pull["base"]["ref"]
    baseline = baseline_run(branch, base_sha)
    links = [run_link("PR", run_id, attempt, head_sha)]
    base_label = f"Base ({urllib.parse.quote(branch)})"
    if baseline:
        before = reports(baseline["id"]) or {}
        links.append(
            run_link(base_label, baseline["id"], baseline["run_attempt"], base_sha)
        )
    else:
        before = {}
        links.append(
            f"[{base_label} {base_sha[:8]}](https://github.com/{REPOSITORY}/commit/{base_sha})"
        )

    shared = current.keys() & before.keys()
    if REQUIRED.keys() <= shared:
        platforms = "Linux, Windows, macOS" if MACOS in shared else "Linux, Windows"
        links.append(platforms)
        body = render(
            read_inventory(download(before[name]) for name in sorted(shared)),
            read_inventory(download(current[name]) for name in sorted(shared)),
        )
    else:
        reason = (
            "No CI run was found for the tested base revision."
            if not baseline
            else "One or more Linux or Windows reports are missing, expired, or from unsuccessful jobs."
        )
        body = f"## uv test inventory changes\n\nComparison unavailable. {reason}"
    return {
        "pull_request": pull["number"],
        "merge_sha": merge_sha,
        "base_ref": branch,
        "body": body + "\n\n" + " · ".join(links),
    }


def publish(
    run_id: int, attempt: int, head_sha: str, number: int, report: dict
) -> None:
    pull = current_pull(run_id, attempt, head_sha, publishing=True)
    if (
        pull is None
        or pull["number"] != number
        or report["pull_request"] != number
        or report["merge_sha"] != pull["merge_commit_sha"]
        or report["base_ref"] != pull["base"]["ref"]
    ):
        print("Skipping a stale test inventory report.")
        return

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
        input=json.dumps({"body": report["body"], "commit_oid": head_sha}),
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
    if args.command == "prepare":
        report = prepare(run_id, attempt, head_sha)
        with Path(os.environ["GITHUB_STEP_SUMMARY"]).open("a") as summary:
            print(
                report["body"] if report else "No current PR test run to compare.",
                file=summary,
            )
        if report:
            with Path(os.environ["GITHUB_OUTPUT"]).open("a") as output:
                print(f"pull-request={report['pull_request']}", file=output)
                print(f"report={json.dumps(report)}", file=output)
    else:
        publish(
            run_id,
            attempt,
            head_sha,
            int(os.environ["PULL_REQUEST"]),
            json.loads(os.environ["REPORT"]),
        )


if __name__ == "__main__":
    main()
