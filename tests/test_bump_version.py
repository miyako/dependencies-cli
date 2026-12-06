import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
from bump_version import bump


class BumpVersionTests(unittest.TestCase):
    def test_increments_version_without_touching_other_manifest_sections(self):
        for increment, expected in (("patch", "1.2.4"), ("minor", "1.3.0"), ("major", "2.0.0")):
            with self.subTest(increment=increment), tempfile.TemporaryDirectory() as directory:
                root = Path(directory)
                manifest = '[package]\nname = "x"\nversion = "1.2.3"\nedition = "2021"\n\n[dependencies]\nexample = "2"\n'
                (root / "Cargo.toml").write_text(manifest, encoding="utf-8")
                (root / "CHANGELOG.md").write_text("# Changelog\n\n## [Unreleased]\n", encoding="utf-8")
                self.assertEqual(bump(root, "1.2.3", increment), expected)
                self.assertEqual((root / "Cargo.toml").read_text(encoding="utf-8"), manifest.replace('version = "1.2.3"', f'version = "{expected}"'))
                self.assertIn(f"## [{expected}]", (root / "CHANGELOG.md").read_text(encoding="utf-8"))

    def test_validation_failure_does_not_change_files(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            manifest = '[package]\nversion = "1.2.3"\n'
            changelog = "# Changelog\n\n## [1.2.4]\n"
            (root / "Cargo.toml").write_text(manifest, encoding="utf-8")
            (root / "CHANGELOG.md").write_text(changelog, encoding="utf-8")
            with self.assertRaises(ValueError):
                bump(root, "1.2.3", "patch")
            self.assertEqual((root / "Cargo.toml").read_text(encoding="utf-8"), manifest)
            self.assertEqual((root / "CHANGELOG.md").read_text(encoding="utf-8"), changelog)


class BumpWorkflowTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.remote = self.root / "remote.git"
        self.repo = self.root / "repo"
        self.repo.mkdir()
        self.git("init", "--bare", str(self.remote))
        self.git("init", "-b", "main")
        self.git("config", "user.name", "Test")
        self.git("config", "user.email", "test@example.invalid")
        self.git("remote", "add", "origin", str(self.remote))
        self.files = {
            "Cargo.toml": '[package]\nname = "x"\nversion = "1.2.3"\n',
            "Cargo.lock": 'version = "1.2.3"\n',
            "CHANGELOG.md": "# Changelog\n",
        }
        self.write_files(self.files)
        self.git("add", ".")
        self.git("commit", "-m", "Initial")
        self.git("push", "origin", "main")
        self.proposed = {name: text.replace("1.2.3", "1.2.4") for name, text in self.files.items()}
        self.proposed["CHANGELOG.md"] += "\n## [1.2.4]\n"
        self.bin = self.root / "bin"
        self.bin.mkdir()
        gh = self.bin / "gh"
        gh.write_text(
            "#!/bin/bash\nset -euo pipefail\n"
            "printf '%s\\n' \"$*\" >> \"$GH_CALLS\"\n"
            "if [[ \"$2\" == list ]]; then printf '%s\\n' \"$TEST_PRS\"; "
            "else echo https://example.invalid/pull/1; fi\n", encoding="utf-8"
        )
        gh.chmod(0o755)
        workflow = (Path(__file__).resolve().parents[1] / ".github/workflows/bump.yml").read_text(encoding="utf-8")
        block = workflow.split("      - name: Create reviewed bump pull request\n", 1)[1].split("        run: |\n", 1)[1]
        self.script = "\n".join(line[10:] for line in block.splitlines())

    def git(self, *args):
        return subprocess.run(["git", *args], cwd=self.repo, check=True, capture_output=True, text=True).stdout.strip()

    def write_files(self, files):
        for name, text in files.items():
            (self.repo / name).write_text(text, encoding="utf-8")

    def prepare_remote(self, extra=False):
        self.git("switch", "-c", "release/v1.2.4")
        self.write_files(self.proposed)
        if extra:
            (self.repo / "unrelated.txt").write_text("Unrelated change\n", encoding="utf-8")
        self.git("add", ".")
        self.git("commit", "-m", "Prepare")
        self.git("push", "origin", "release/v1.2.4")
        self.git("switch", "main")

    def run_workflow(self, prs=()):
        self.write_files(self.proposed)
        env = dict(os.environ, PATH=f"{self.bin}{os.pathsep}{os.environ['PATH']}",
                   GH_CALLS=str(self.root / "calls"), TEST_PRS=json.dumps(prs),
                   VERSION="1.2.4", DEFAULT_BRANCH="main")
        return subprocess.run(["bash", "-euo", "pipefail", "-c", self.script],
                              cwd=self.repo, env=env, capture_output=True, text=True)

    def test_fresh_bump_creates_branch_and_pr(self):
        result = self.run_workflow()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("pr create", (self.root / "calls").read_text())
        self.assertEqual(self.git("rev-parse", "HEAD"), self.git("rev-parse", "origin/release/v1.2.4"))

    def test_retry_preserves_existing_branch_and_creates_missing_pr(self):
        self.prepare_remote()
        original = self.git("rev-parse", "origin/release/v1.2.4")
        result = self.run_workflow()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(original, self.git("rev-parse", "origin/release/v1.2.4"))
        self.assertIn("pr create", (self.root / "calls").read_text())

    def test_retry_reuses_open_pr(self):
        self.prepare_remote()
        result = self.run_workflow([{"state": "OPEN", "url": "https://example.invalid/pull/1"}])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("pr create", (self.root / "calls").read_text())
        self.assertIn("https://example.invalid/pull/1", result.stdout)

    def test_retry_rejects_conflicting_branch(self):
        self.prepare_remote()
        self.proposed["Cargo.lock"] += "unexpected\n"
        original = self.git("rev-parse", "origin/release/v1.2.4")
        result = self.run_workflow()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("does not match", result.stderr)
        self.assertEqual(original, self.git("rev-parse", "origin/release/v1.2.4"))
        self.assertFalse((self.root / "calls").exists())

    def test_retry_rejects_unrelated_branch_changes(self):
        self.prepare_remote(extra=True)
        original = self.git("rev-parse", "origin/release/v1.2.4")
        result = self.run_workflow()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("does not match", result.stderr)
        self.assertEqual(original, self.git("rev-parse", "origin/release/v1.2.4"))
        self.assertFalse((self.root / "calls").exists())

    def test_retry_rejects_closed_pr(self):
        self.prepare_remote()
        result = self.run_workflow([{"state": "CLOSED", "url": "https://example.invalid/pull/1"}])
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("closed or merged", result.stderr)
        self.assertNotIn("pr create", (self.root / "calls").read_text())


if __name__ == "__main__":
    unittest.main()
