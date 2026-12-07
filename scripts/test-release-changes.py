#!/usr/bin/env python3
"""Check release history and the manifest shared with the installed CLI."""

import json
import pathlib
import runpy
import tempfile
import unittest
from unittest.mock import Mock, patch


release = runpy.run_path(pathlib.Path(__file__).with_name("release-changes.py"))
VERSION = "99.0.0"
BOUNDARY = {"capability_id": "summary-boundary", "audience": "all", "summary": "a" * 200 + " "}


def boundary_manifest():
    declarations = release["validate_catalog"]([BOUNDARY])
    changes = release["release_changes"](declarations, VERSION, {})
    return release["manifest_bytes"]({
        "schema_version": 1, "version": VERSION, "artifacts": [],
        "capabilities": {"templates": [], "runtimes": [], "features": ["summary-boundary"]},
        "changes": changes,
    })


class ReleaseChangesTest(unittest.TestCase):
    def test_inherit_only_from_a_published_stable_manifest(self):
        def listed(tag, *, draft=False, prerelease=False, has_manifest=True):
            return {
                "tag_name": tag,
                "draft": draft,
                "prerelease": prerelease,
                "assets": [{"name": "manifest.json"}] if has_manifest else [],
            }

        pages = [
            [listed("v1.2.0", draft=True), listed("v1.2.0-rc.1", prerelease=True)],
            [listed("v1.1.0", draft=True), listed("v1.0.2", has_manifest=False), listed("v1.0.0")],
        ]
        previous = {
            "schema_version": 1,
            "version": "1.0.0",
            "capability_versions": {"existing": "0.9.0", "earlier-unannounced": "1.0.0"},
            "changes": [{"capability_id": "existing", "introduced_in": "0.9.0"}],
        }
        function = release["published_introductions"]
        github = Mock(side_effect=[pages, previous])
        with patch.dict(function.__globals__, github=github):
            history = function("example/trace-index", "1.2.0")
        self.assertEqual(github.call_args.args[:3], ("release", "download", "v1.0.0"))
        declarations = [
            {"capability_id": key, "audience": "all", "summary": "Find a session."}
            for key in ("existing", "first-published-now")
        ]
        changes = release["release_changes"](declarations, "1.2.0", history)
        self.assertEqual([entry["introduced_in"] for entry in changes], ["0.9.0", "1.2.0"])
        self.assertEqual(history["earlier-unannounced"], "1.0.0")

    def test_compiled_capability_versions_survive_late_announcements_and_removal(self):
        inventory = {"templates": ["late-notice", "new"], "runtimes": [], "features": []}
        history = {"late-notice": "0.9.0", "removed": "0.8.0"}
        entries = [
            {"capability_id": "late-notice", "audience": "all", "summary": "Use the feature."}
        ]
        versions = release["capability_versions"](entries, inventory, "1.1.0", history)
        self.assertEqual(versions, {"late-notice": "0.9.0", "new": "1.1.0", "removed": "0.8.0"})
        change = release["release_changes"](entries, "1.1.0", versions)[0]
        self.assertEqual(change["introduced_in"], "0.9.0")

    def test_old_published_manifest_can_precede_the_catalog(self):
        function = release["published_introductions"]
        pages = [[
            {"tag_name": "v0.8.0", "draft": False, "prerelease": False,
             "assets": [{"name": "manifest.json"}]},
        ]]
        previous = {"schema_version": 1, "version": "0.8.0", "artifacts": []}
        with patch.dict(function.__globals__, github=Mock(side_effect=[pages, previous])):
            self.assertEqual(function("example/trace-index", "0.9.0"), {})

    def test_summary_boundary_is_normalized_before_assembly(self):
        self.assertEqual(len(BOUNDARY["summary"]), 201)
        self.assertIn(b'"summary": "' + b'a' * 200 + b'"', boundary_manifest())
        oversized = {**BOUNDARY, "summary": "a" * 201}
        with self.assertRaisesRegex(ValueError, "at most 200 characters"):
            release["validate_catalog"]([oversized])

    def test_manifest_must_fit_the_client_download_limit(self):
        with self.assertRaisesRegex(ValueError, "exceeds 524288 bytes"):
            release["manifest_bytes"]({"summary": "a" * (512 * 1024)})

    def test_all_target_inventories_must_agree(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = pathlib.Path(temp)
            artifacts = [
                {"target": target, "archive": f"{target}.tar.gz"}
                for target in ("target-a", "target-b")
            ]
            manifest = {"version": VERSION, "artifacts": artifacts}
            inventory = {"templates": ["a", "b"], "runtimes": [], "features": []}
            report = {"data": {"schema_version": 1, "version": VERSION, "capabilities": inventory}}
            for artifact in artifacts:
                (directory / f"{artifact['archive']}.capabilities.json").write_text(json.dumps(report))
            assemble = release["assembled_inventory"]
            self.assertEqual(assemble(manifest, directory, required=True), inventory)
            inventory["templates"] = ["b"]
            second = directory / "target-b.tar.gz.capabilities.json"
            second.write_text(json.dumps(report))
            with self.assertRaisesRegex(ValueError, "inventories differ"):
                assemble(manifest, directory, required=True)
            second.unlink()
            with self.assertRaisesRegex(ValueError, "missing compiled capability reports for target-b"):
                assemble(manifest, directory, required=True)
            self.assertIsNone(assemble(manifest, directory, required=False))

    def test_declared_capabilities_and_runtime_scope_need_compiled_evidence(self):
        validate = release["verify_declarations"]
        inventory = {"templates": [], "runtimes": ["known-runtime"], "features": ["summary-boundary"]}
        validate([BOUNDARY], inventory)
        with self.assertRaisesRegex(ValueError, "release declaration is missing"):
            validate([{**BOUNDARY, "capability_id": "nonexistent"}], inventory)
        with self.assertRaisesRegex(ValueError, "missing from the compiled Runtime inventory"):
            validate([{**BOUNDARY, "audience": "runtime", "runtime": "unknown-runtime"}], inventory)


if __name__ == "__main__":
    unittest.main()
