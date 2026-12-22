"""Tests for selecting CI runs and publishing the inventory on the tested PR."""

import json
import os
import unittest
from unittest.mock import patch

import publish_test_inventory as publisher
from test_junit_inventory import archive

HEAD = "a" * 40
BASE = "b" * 40
MERGE = "c" * 40
PARENT_HEAD = "d" * 40
SUCCESS = {
    "started_at": "2026-12-22T16:38:34Z",
    "completed_at": "2026-12-22T16:42:02Z",
    "conclusion": "success",
}
UPLOAD = {"created_at": "2026-12-22T16:41:54Z", "expired": False}
REPO = {"id": publisher.REPOSITORY_ID}
TESTS = {
    "path": f"astral-sh/uv/.github/workflows/test.yml@{MERGE}",
    "ref": "refs/pull/42/merge",
    "sha": MERGE,
}
RUN = {
    "id": 200,
    "run_number": 30,
    "run_attempt": 2,
    "repository": REPO,
    "head_repository": {"id": 123},
    "event": "pull_request",
    "path": ".github/workflows/ci.yml",
    "head_sha": HEAD,
    "head_branch": "main",
    "status": "completed",
    "conclusion": "success",
    "pull_requests": [],
    "referenced_workflows": [TESTS],
}
PULL: dict = {
    "number": 42,
    "state": "open",
    "base": {"repo": REPO, "ref": "main", "sha": PARENT_HEAD},
    "head": {"repo": {"id": 123}, "ref": "main", "sha": HEAD},
    "merge_commit_sha": MERGE,
}
REPORT = {
    "pull_request": 42,
    "merge_sha": MERGE,
    "base_ref": "main",
    "body": "## uv test inventory changes\n\nNo tests were added or removed.",
}


@patch.object(publisher, "api")
class SourceTests(unittest.TestCase):
    def test_run_must_match_dispatch(self, api):
        for change in [
            {"head_sha": BASE},
            {"event": "workflow_dispatch"},
            {"path": ".github/workflows/other.yml"},
            {"repository": {"id": 999}},
        ]:
            api.return_value = RUN | change
            with self.subTest(change=change), self.assertRaises(ValueError):
                publisher.prepare(200, 2, HEAD)

    def test_skip_stale_or_ambiguous_run(self, api):
        for change in [
            {"run_attempt": 3},
            {"conclusion": "failure"},
            {"status": "in_progress"},
            {"referenced_workflows": []},
            {"referenced_workflows": [TESTS, TESTS]},
            {"referenced_workflows": [TESTS | {"ref": "refs/heads/main"}]},
            {"referenced_workflows": [TESTS | {"sha": HEAD}]},
        ]:
            api.side_effect = [RUN | change]
            with self.subTest(change=change):
                self.assertIsNone(publisher.prepare(200, 2, HEAD))

    def test_verify_merge_parents(self, api):
        commit = {"parents": [{"sha": BASE}, {"sha": PARENT_HEAD}]}
        api.side_effect = [RUN, PULL, commit]
        with self.assertRaises(ValueError):
            publisher.prepare(200, 2, HEAD)

    def test_fork_uses_actual_merge_base_and_matching_platforms(self, api):
        """The fork's branch is also named main. Only the push ran macOS."""
        push = RUN | {
            "id": 100,
            "event": "push",
            "head_sha": BASE,
            "head_repository": REPO,
            "conclusion": "failure",
        }
        jobs = [
            SUCCESS | {"name": f"test / cargo test on {name}"}
            for name in ["linux", "windows 1 of 3", "windows 2 of 3", "windows 3 of 3"]
        ]
        artifacts = [
            UPLOAD | {"name": f"junit-results-{name}"}
            for name in ["linux", "windows-1", "windows-2", "windows-3"]
        ]
        responses = {
            "actions/runs/200": RUN,
            "pulls/42": PULL,
            f"git/commits/{MERGE}": {"parents": [{"sha": BASE}, {"sha": HEAD}]},
            "actions/runs/200/jobs?per_page=50&page=1": {"jobs": jobs},
            "actions/runs/200/artifacts?per_page=100&page=1": {
                "artifacts": [a | {"current": True} for a in artifacts]
            },
            f"actions/workflows/ci.yml/runs?branch=main&head_sha={BASE}&per_page=100&page=1": {
                "workflow_runs": [RUN, push],
            },
            "actions/runs/100/jobs?per_page=50&page=1": {
                "jobs": [{"name": "publish", "conclusion": "failure"}] * 50,
            },
            "actions/runs/100/jobs?per_page=50&page=2": {
                "jobs": [
                    *jobs,
                    SUCCESS | {"name": "test / cargo test on macos"},
                ],
            },
            "actions/runs/100/artifacts?per_page=100&page=1": {
                "artifacts": [
                    *artifacts,
                    UPLOAD | {"name": "junit-results-macos"},
                ],
            },
        }

        def download(artifact):
            self.assertNotEqual(artifact["name"], "junit-results-macos")
            name = "added" if artifact.get("current") else "removed"
            xml = f'<testsuite name="uv"><testcase name="{name}"/></testsuite>'
            return archive({"ci/junit.xml": xml.encode()})

        api.side_effect = responses.__getitem__
        with patch.object(publisher, "download", side_effect=download) as fetch:
            report = publisher.prepare(200, 2, HEAD)
        assert report is not None
        self.assertEqual(report["pull_request"], 42)
        self.assertEqual(fetch.call_count, 8)
        self.assertIn("+ added\n- removed", report["body"])
        self.assertIn("actions/runs/100/attempts/2", report["body"])
        self.assertNotIn("macOS", report["body"])

    def test_stack_requires_exact_parent_merge(self, api):
        reference = TESTS | {
            "path": publisher.TEST_WORKFLOW + BASE,
            "ref": "refs/pull/41/merge",
            "sha": BASE,
        }
        parent = RUN | {
            "head_sha": PARENT_HEAD,
            "referenced_workflows": [reference],
            "status": "in_progress",
            "conclusion": None,
        }
        responses = {
            f"actions/workflows/ci.yml/runs?branch=stack%2Fparent&head_sha={BASE}&per_page=100&page=1": {
                "workflow_runs": [],
            },
            f"git/commits/{BASE}": {
                "parents": [{"sha": "e" * 40}, {"sha": PARENT_HEAD}]
            },
            f"actions/workflows/ci.yml/runs?event=pull_request&head_sha={PARENT_HEAD}&per_page=100&page=1": {
                "workflow_runs": [
                    parent | {"status": "completed", "conclusion": "cancelled"},
                    parent | {"referenced_workflows": [TESTS]},
                    parent,
                ],
            },
        }
        api.side_effect = responses.__getitem__
        self.assertEqual(publisher.baseline_run("stack/parent", BASE), parent)

    @patch.object(publisher, "download")
    @patch.object(publisher, "reports")
    @patch.object(publisher, "baseline_run")
    def test_missing_baseline_or_partition_cannot_report_removals(
        self, baseline_run, reports, download, api
    ):
        commit = {"parents": [{"sha": BASE}, {"sha": HEAD}]}
        complete = {name: {} for name in publisher.REQUIRED}
        partial = complete.copy()
        del partial["junit-results-windows-2"]
        for baseline in [None, {"id": 100, "run_attempt": 1}]:
            with self.subTest(baseline=baseline):
                api.side_effect = [RUN, PULL, commit]
                baseline_run.return_value = baseline
                reports.side_effect = [complete, partial]
                report = publisher.prepare(200, 2, HEAD)
                assert report is not None
                self.assertIn("Comparison unavailable", report["body"])
                download.assert_not_called()

    def test_skipped_test_workflow_has_no_report(self, api):
        api.side_effect = [
            RUN,
            PULL,
            {"parents": [{"sha": BASE}, {"sha": HEAD}]},
            {"jobs": [{"name": "test", "conclusion": "skipped"}]},
        ]
        self.assertIsNone(publisher.prepare(200, 2, HEAD))

    def test_only_accept_artifacts_from_latest_test_job(self, api):
        job = SUCCESS | {"name": "test / cargo test on linux"}
        new = UPLOAD | {"name": "junit-results-linux"}
        previous = new | {"created_at": "2026-12-22T16:30:00Z"}
        api.side_effect = [{"jobs": [job]}, {"artifacts": [new, previous]}]
        self.assertEqual(publisher.reports(100), {"junit-results-linux": new})

    def test_expired_and_interrupted_reports_are_ignored(self, api):
        jobs = {
            "jobs": [
                {
                    "name": publisher.JOBS["junit-results-linux"],
                    "conclusion": "success",
                },
                {
                    "name": publisher.JOBS["junit-results-windows-1"],
                    "conclusion": "failure",
                },
            ]
        }
        artifacts = {
            "artifacts": [
                {"name": "junit-results-linux", "expired": True},
                {"name": "junit-results-windows-1", "expired": False},
            ]
        }
        api.side_effect = [jobs, artifacts]
        self.assertEqual(publisher.reports(100), {})


@patch.dict(os.environ, PUBLISH_TOKEN="app-token")
@patch.object(publisher.subprocess, "run")
@patch.object(publisher, "api")
class PublishTests(unittest.TestCase):
    def test_put_clean_report_by_name_at_pr_head(self, api, write):
        api.side_effect = [RUN, {"workflow_runs": [RUN]}, PULL]
        publisher.publish(200, 2, HEAD, 42, REPORT)

        write.assert_called_once()
        command = write.call_args.args[0]
        self.assertEqual(command[command.index("--method") + 1], "PUT")
        self.assertIn(
            "repos/astral-sh/uv/pulls/42/artifacts/uv-test-inventory", command
        )
        self.assertEqual(write.call_args.kwargs["env"]["GH_TOKEN"], "app-token")
        self.assertEqual(
            json.loads(write.call_args.kwargs["input"]),
            {
                "body": REPORT["body"],
                "commit_oid": HEAD,
            },
        )

    def test_recheck_before_publishing(self, api, write):
        for change in [
            {"state": "closed"},
            {"head": PULL["head"] | {"sha": BASE}},
            {"head": PULL["head"] | {"repo": REPO}},
            {"merge_commit_sha": BASE},
            {"base": PULL["base"] | {"ref": "another-branch"}},
        ]:
            with self.subTest(change=change):
                api.side_effect = [RUN, {"workflow_runs": []}, PULL | change]
                publisher.publish(200, 2, HEAD, 42, REPORT)
                write.assert_not_called()

    def test_superseded_run_does_not_publish(self, api, write):
        newer = RUN | {"run_number": 31}
        api.side_effect = [RUN, {"workflow_runs": [newer]}]
        publisher.publish(200, 2, HEAD, 42, REPORT)
        write.assert_not_called()
