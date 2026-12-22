"""Tests for the nextest inventory comparison."""

import io
import unittest
import zipfile
from unittest.mock import patch

import junit_inventory as inventory


def archive(members: dict[str, bytes]) -> bytes:
    contents = io.BytesIO()
    with zipfile.ZipFile(contents, "w", zipfile.ZIP_DEFLATED) as zipped:
        for name, value in members.items():
            zipped.writestr(name, value)
    return contents.getvalue()


class InventoryTests(unittest.TestCase):
    def test_deduplicates_test_ids_within_suite_across_reports(self):
        linux = b"""<testsuites>
          <testsuite name="@setup-script:hook"><testcase name="hook"/></testsuite>
          <testsuite name="suite"><testcase classname="module" name="same" />
            <testcase name="unqualified" /></testsuite>
          <testsuite name="suite"><testcase classname="other" name="same" /></testsuite>
        </testsuites>"""
        windows = b"""<testsuite name="suite">
          <testcase classname="module" name="same"><failure /></testcase>
          <testcase name="windows"><skipped /></testcase>
        </testsuite>"""
        self.assertEqual(
            inventory.read_inventory(
                [
                    archive({"ci-linux/junit.xml": linux}),
                    archive({"ci-windows/junit.xml": windows}),
                ]
            ),
            {
                "suite": {
                    ("module", "same"),
                    ("other", "same"),
                    ("", "unqualified"),
                    ("", "windows"),
                }
            },
        )

    def test_reads_multiple_reports_without_extracting_paths(self):
        data = archive(
            {
                "../../junit.xml": b'<testsuite name="a"><testcase name="test"/></testsuite>',
                "another/junit.xml": b'<testsuite name="b"><testcase name="test"/></testsuite>',
            }
        )
        self.assertEqual(
            inventory.read_inventory([data]), {"a": {("", "test")}, "b": {("", "test")}}
        )

    def test_rejects_invalid_or_missing_reports(self):
        for data in [
            b"invalid zip",
            archive({"other.xml": b""}),
            archive({"junit.xml": b"<testsuite"}),
            archive({"junit.xml": b"<other/>"}),
            archive({"junit.xml": b"<testsuites/>"}),
            archive({"junit.xml": b'<testsuite name="suite"><testcase/></testsuite>'}),
        ]:
            with self.subTest(data=data), self.assertRaises(ValueError):
                inventory.read_inventory([data])

    def test_rejects_entity_declarations(self):
        document = """<!DOCTYPE testsuite [<!ENTITY injected "text">]>
        <testsuite name="suite"><testcase name="&injected;"/></testsuite>"""
        for encoding in ["utf-8", "utf-16", "utf-16-le", "utf-16-be"]:
            with self.subTest(encoding=encoding), self.assertRaises(ValueError):
                inventory.read_inventory(
                    [archive({"junit.xml": document.encode(encoding)})]
                )

    def test_size_limits(self):
        xml = b'<testsuite name="suite"><testcase name="test"/></testsuite>'
        data = archive({"junit.xml": xml})
        with patch.object(inventory, "MAX_ARCHIVE_BYTES", len(data) - 1):
            self.assertRaises(ValueError, inventory.read_inventory, [data])
        with patch.object(inventory, "MAX_XML_BYTES", len(xml) - 1):
            self.assertRaises(ValueError, inventory.read_inventory, [data])
        with patch.object(inventory, "MAX_TOTAL_XML_BYTES", 2 * len(xml) - 1):
            self.assertRaises(ValueError, inventory.read_inventory, [data, data])

    def test_no_changes(self):
        tests = {"suite": {("", "same")}}
        self.assertEqual(
            inventory.render(tests, tests),
            "## uv test inventory changes\n\nNo tests were added or removed.",
        )

    def test_counts_changes_and_keeps_artifact_text_inside_code(self):
        self.assertEqual(
            inventory.render(
                {"<suite>": {("", "removed"), ("", "same")}},
                {
                    "<suite>": {
                        ("module", "new"),
                        ("", "same"),
                        ("", "\n```\n[link](url)"),
                    }
                },
            ),
            r"""## uv test inventory changes

- Added tests: **2**
- Removed tests: **1**
- Changed suites: **1**

<details>
<summary><code>&lt;suite&gt;</code>: +2 / -1</summary>

```diff
+ \n```\n[link](url)
+ module::new
- removed
```

</details>""",
        )

    def test_truncation_keeps_counts_and_closes_details(self):
        with patch.object(inventory, "MAX_DETAILS_BYTES", 200):
            body = inventory.render(
                {"first": {("", "old")}}, {"last": {("", "é" * 30)}}
            )
        self.assertIn("Added tests: **1**", body)
        self.assertIn("Removed tests: **1**", body)
        self.assertIn("Changed suites: **2**", body)
        self.assertIn("truncated", body)
        self.assertEqual(body.count("<details>"), 1)
        self.assertEqual(body.count("</details>"), 1)
