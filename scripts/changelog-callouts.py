# /// script
# requires-python = ">=3.12"
# [tool.uv]
# no-build = true
# exclude-newer = "P7D"
# ///

"""Find callouts in a generated changelog and request review of the drafted paragraphs."""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
from pathlib import Path

CALLOUT_QUERY = """
query($endCursor: String) {
  repository(owner: "astral-sh", name: "uv") {
    pullRequests(labels: ["callout"], states: MERGED, first: 100, after: $endCursor) {
      nodes { url }
      pageInfo { endCursor hasNextPage }
    }
  }
}
"""


def gh_api(*args: str) -> str:
    return subprocess.check_output(["gh", "api", *args], text=True)


def collect(release: str) -> list[str]:
    labeled = gh_api(
        "graphql",
        "--paginate",
        f"--raw-field=query={CALLOUT_QUERY}",
        "--jq",
        ".data.repository.pullRequests.nodes[].url",
    )
    # Rooster puts the source PR link at the end of each generated bullet.
    entries = [line for line in release.split("\n") if line.startswith("- ")]
    return [
        url
        for url in sorted(set(labeled.splitlines()))
        if any(entry.endswith(f"]({url}))") for entry in entries)
    ]


def review_comments(release: str, first_line: int, urls: list[str]) -> dict[int, str]:
    references = {url: f"astral-sh/uv#{url.rsplit('/', 1)[1]}" for url in urls}
    comments = {}
    missing = set(references.values())
    for number, line in enumerate(release.split("\n"), first_line):
        if line.startswith(("### ", "- ")):
            break
        sources = [ref for url, ref in references.items() if f"]({url})" in line]
        if sources:
            missing.difference_update(sources)
            comments[number] = (
                f"Please review this draft callout for {', '.join(sources)} before release."
            )
    if missing:
        # Flag an omitted callout on the release heading so the maintainer can add it.
        comments[first_line] = (
            f"Please include a callout for {', '.join(sorted(missing))} after the release date."
        )
    return comments


def publish(pull_request: int, comments: dict[int, str]) -> None:
    endpoint = f"repos/astral-sh/uv/pulls/{pull_request}"
    commit = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    if gh_api(endpoint, "--jq", ".head.sha").strip() != commit:
        raise SystemExit(
            "The release pull request head changed before posting callouts."
        )

    # A rerun may update a release PR that already has comments on its callouts.
    pages = json.loads(gh_api(f"{endpoint}/comments", "--paginate", "--slurp"))
    existing = {
        (comment["line"], comment["body"])
        for page in pages
        for comment in page
        if comment["path"] == "CHANGELOG.md"
    }
    for line, body in comments.items():
        if (line, body) in existing:
            continue
        gh_api(
            f"{endpoint}/comments",
            f"--raw-field=commit_id={commit}",
            "--raw-field=path=CHANGELOG.md",
            "--raw-field=side=RIGHT",
            f"--field=line={line}",
            f"--raw-field=body={body}",
        )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("collect", help="List labeled source PR URLs in the release")
    commands.add_parser("publish", help="Comment on the callouts").add_argument(
        "pull_request", type=int
    )
    args = parser.parse_args()

    changelog = Path("CHANGELOG.md").read_text(encoding="utf-8")
    preamble, release, _ = changelog.split("\n## ", maxsplit=2)
    if args.command == "collect":
        for url in collect(release):
            print(url)
    else:
        urls = sys.stdin.read().splitlines()
        comments = review_comments(release, preamble.count("\n") + 2, urls)
        if comments:
            publish(args.pull_request, comments)


if __name__ == "__main__":
    main()
