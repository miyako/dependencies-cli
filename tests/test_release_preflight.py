import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from textwrap import dedent
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
from release_preflight import api_status, preflight, release_tag, validate_release_history


class ReleasePreflightTests(unittest.TestCase):
    def test_release_tag_comes_from_stable_package_version(self):
        self.assertEqual(release_tag("0.1.1"), "v0.1.1")
        for invalid in ("v0.1.1", "0.1", "0.1.1-rc.1", "01.1.1"):
            with self.subTest(version=invalid), self.assertRaises(ValueError):
                release_tag(invalid)

    def test_release_version_must_advance_tag_history(self):
        validate_release_history("0.1.2", ["v0.1.1"])
        validate_release_history("0.1.1", ["v0.1.1"])
        for version, tags in (("0.1.0", ["v0.1.1"]), ("0.1.1", ["0.1.1"])):
            with self.subTest(version=version, tags=tags), self.assertRaises(ValueError):
                validate_release_history(version, tags)

    def test_api_availability_requires_explicit_404(self):
        with patch(
            "release_preflight.subprocess.run",
            return_value=subprocess.CompletedProcess(
                ["gh"], 1, "HTTP/2 404\r\n\r\n{}", ""
            ),
        ):
            self.assertFalse(api_status("owner/repo", "git/ref/tags/v1.2.3"))

    def test_api_errors_are_not_treated_as_available(self):
        for code, returncode in ((401, 1), (500, 1), (200, 1), (404, 0)):
            with self.subTest(code=code, returncode=returncode), patch(
                "release_preflight.subprocess.run",
                return_value=subprocess.CompletedProcess(
                    ["gh"], returncode, f"HTTP/2 {code}\r\n\r\n{{}}", ""
                ),
            ), self.assertRaises(RuntimeError):
                api_status("owner/repo", "git/ref/tags/v1.2.3")

    def test_preflight_derives_tag_and_accepts_only_matching_existing_tag(self):
        revision = "a" * 40
        environment = {
            "GITHUB_EVENT_NAME": "workflow_dispatch",
            "GITHUB_REF": "refs/heads/main",
            "GITHUB_SHA": revision,
        }
        metadata = '{"packages":[{"name":"dependencies-cli","version":"0.1.1"}]}'

        def fake_run(arguments, **kwargs):
            if arguments[0] == "git":
                if arguments[1:3] == ["rev-parse", "HEAD"]:
                    output = revision
                elif arguments[1] == "status":
                    output = ""
                elif arguments[1:3] == ["tag", "--list"]:
                    output = "v0.1.1"
                elif arguments[1:3] == ["rev-parse", "refs/tags/v0.1.1^{commit}"]:
                    output = revision
                else:
                    output = ""
                return subprocess.CompletedProcess(arguments, 0, output, "")
            if arguments[0] == "cargo":
                return subprocess.CompletedProcess(arguments, 0, metadata, "")
            if arguments[0] == "gh":
                status = 200 if "git/ref/tags/" in arguments[-1] else 404
                return subprocess.CompletedProcess(
                    arguments, 0 if status == 200 else 1, f"HTTP/2 {status}\r\n\r\n{{}}", ""
                )
            raise AssertionError(arguments)

        with patch("release_preflight.subprocess.run", side_effect=fake_run):
            self.assertEqual(
                preflight(Path("."), "owner/repo", environment),
                {"tag": "v0.1.1", "version": "0.1.1", "sha": revision},
            )

    def test_build_workflow_has_no_tag_input_and_creates_tag_after_gates(self):
        workflow = (Path(__file__).resolve().parents[1] / ".github/workflows/release.yml").read_text(
            encoding="utf-8"
        )
        dispatch = workflow.split("permissions:", 1)[0]
        self.assertIn("name: Build", dispatch)
        self.assertIn("workflow_dispatch:", dispatch)
        self.assertNotIn("inputs:", dispatch)
        self.assertIn("python3 scripts/release_preflight.py", workflow)
        self.assertIn("needs: [version, package]", workflow)
        self.assertIn("gh api --method POST", workflow)

    def test_release_checks_both_architectures_before_and_after_packaging(self):
        workflow = (Path(__file__).resolve().parents[1] / ".github/workflows/release.yml").read_text(
            encoding="utf-8"
        )
        checks = [line.strip() for line in workflow.splitlines() if line.strip().startswith("lipo ")]
        self.assertEqual(
            checks,
            [
                f"lipo {path} -verify_arch {arch}"
                for path in ("package/dependencies-cli", "distributed/package/dependencies-cli")
                for arch in ("arm64", "x86_64")
            ],
        )

    def test_release_keychain_is_searchable_and_search_list_is_restored(self):
        workflow = (Path(__file__).resolve().parents[1] / ".github/workflows/release.yml").read_text(
            encoding="utf-8"
        )
        self.assertIn('security list-keychains -d user -s "${ORIGINAL_KEYCHAINS[@]}"', workflow)
        search_list = 'security list-keychains -d user -s "$KEYCHAIN" "${ORIGINAL_KEYCHAINS[@]}"'
        self.assertLess(workflow.index(search_list), workflow.index('IDENTITY=$(security find-identity'))
        self.assertLess(workflow.index(search_list), workflow.index("codesign --force"))

    @unittest.skipUnless(shutil.which("jq"), "jq is required for the release workflow")
    def test_release_ticket_must_cover_both_distributed_slices(self):
        workflow = (Path(__file__).resolve().parents[1] / ".github/workflows/release.yml").read_text(
            encoding="utf-8"
        )
        loop = "          for arch in arm64 x86_64; do\n" + workflow.split(
            "          for arch in arm64 x86_64; do\n", 1
        )[1].split("          done\n", 1)[0] + "          done\n"
        script = """\
set -euo pipefail
SECRET_DIR="$1"
codesign() {
  case "$3" in
    arm64) echo "CDHash=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" ;;
    x86_64) echo "CDHash=bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb" ;;
    *) return 1 ;;
  esac
}
""" + dedent(loop)
        tickets = [
            {"arch": "arm64", "cdhash": "a" * 40},
            {"arch": "x86_64", "cdhash": "b" * 40},
        ]
        cases = [
            ("Accepted", tickets, True),
            ("Invalid", tickets, False),
            ("Accepted", tickets[:1], False),
            ("Accepted", [tickets[0], {"arch": "x86_64", "cdhash": "c" * 40}], False),
            ("Accepted", None, False),
        ]
        with tempfile.TemporaryDirectory() as directory:
            for status, contents, expected in cases:
                with self.subTest(status=status, contents=contents):
                    (Path(directory) / "notary-log.json").write_text(
                        json.dumps({"status": status, "ticketContents": contents}), encoding="utf-8"
                    )
                    result = subprocess.run(
                        ["bash", "-c", script, "ticket-test", directory], capture_output=True
                    )
                    self.assertEqual(result.returncode == 0, expected, result.stderr)

    def test_ci_runs_on_feature_branch_pushes(self):
        workflow = (Path(__file__).resolve().parents[1] / ".github/workflows/build.yml").read_text(
            encoding="utf-8"
        )
        push_trigger = workflow.split("  pull_request:", 1)[0]
        self.assertIn('branches: ["**"]', push_trigger)


if __name__ == "__main__":
    unittest.main()
