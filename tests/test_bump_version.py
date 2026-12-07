import os
import shutil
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
        (self.repo / "scripts").mkdir()
        shutil.copy(
            Path(__file__).resolve().parents[1] / "scripts" / "bump_version.py",
            self.repo / "scripts" / "bump_version.py",
        )
        self.bin = self.root / "bin"
        self.bin.mkdir()
        cargo = self.bin / "cargo"
        cargo.write_text(
            "#!/usr/bin/env python3\n"
            "import json, re, sys\n"
            "manifest = open('Cargo.toml', encoding='utf-8').read()\n"
            "version = re.search(r'(?m)^version = \"([^\"]+)\"', manifest).group(1)\n"
            "if sys.argv[1] == 'metadata':\n"
            "    print(json.dumps({'packages': [{'name': 'dependencies-cli', 'version': version}]}))\n"
            "elif sys.argv[1] == 'update':\n"
            "    lock = open('Cargo.lock', encoding='utf-8').read()\n"
            "    open('Cargo.lock', 'w', encoding='utf-8').write(re.sub(r'(?m)^version = \"[^\"]+\"', f'version = \"{version}\"', lock, count=1))\n", encoding="utf-8"
        )
        cargo.chmod(0o755)
        self.git("add", ".")
        self.git("commit", "-m", "Initial")
        self.git("push", "origin", "main")
        workflow = (Path(__file__).resolve().parents[1] / ".github/workflows/bump.yml").read_text(encoding="utf-8")
        block = workflow.split("      - name: Validate, bump and commit only version source metadata to the selected branch\n", 1)[1].split("        run: |\n", 1)[1]
        self.script = "\n".join(line[10:] for line in block.splitlines())

    def git(self, *args):
        return subprocess.run(["git", *args], cwd=self.repo, check=True, capture_output=True, text=True).stdout.strip()

    def write_files(self, files):
        for name, text in files.items():
            (self.repo / name).write_text(text, encoding="utf-8")

    def run_workflow(self, mode="patch"):
        env = dict(os.environ, PATH=f"{self.bin}{os.pathsep}{os.environ['PATH']}",
                   GITHUB_EVENT_NAME="workflow_dispatch", GITHUB_REF="refs/heads/main",
                   GITHUB_SHA=self.git("rev-parse", "HEAD"), MODE=mode)
        return subprocess.run(["bash", "-euo", "pipefail", "-c", self.script],
                              cwd=self.repo, env=env, capture_output=True, text=True)

    def test_bump_commits_directly_to_selected_branch(self):
        original = self.git("rev-parse", "HEAD")
        result = self.run_workflow()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.git("log", "-1", "--format=%s", "origin/main"), "Bump version to 1.2.4")
        self.assertEqual(self.git("log", "-1", "--format=%an", "origin/main"), "github-actions[bot]")
        self.assertIn('version = "1.2.4"', self.git("show", "origin/main:Cargo.toml"))
        self.assertIn('version = "1.2.4"', self.git("show", "origin/main:Cargo.lock"))
        self.assertIn("## [1.2.4]", self.git("show", "origin/main:CHANGELOG.md"))
        changed = self.git("diff", "--name-only", original, "origin/main").splitlines()
        self.assertEqual(sorted(changed), ["CHANGELOG.md", "Cargo.lock", "Cargo.toml"])

    def test_bump_rejects_moved_branch(self):
        original = self.git("rev-parse", "HEAD")
        self.git("commit", "--allow-empty", "-m", "Extra")
        self.git("push", "origin", "main")
        self.git("reset", "--hard", original)
        result = self.run_workflow()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("moved since dispatch", result.stderr)
        self.assertEqual(self.git("log", "-1", "--format=%s", "origin/main"), "Extra")

    def test_bump_rejects_dirty_checkout(self):
        (self.repo / "scratch.txt").write_text("Untracked\n", encoding="utf-8")
        result = self.run_workflow()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("clean", result.stderr)
        self.assertEqual(self.git("log", "-1", "--format=%s", "origin/main"), "Initial")

    def test_bump_rejects_invalid_mode(self):
        result = self.run_workflow(mode="patchx")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Invalid version increment", result.stderr)
        self.assertEqual(self.git("log", "-1", "--format=%s", "origin/main"), "Initial")

    def test_bump_rejects_already_prepared_version(self):
        (self.repo / "CHANGELOG.md").write_text("# Changelog\n\n## [1.2.4]\n", encoding="utf-8")
        self.git("commit", "-am", "Changelog")
        self.git("push", "origin", "main")
        result = self.run_workflow()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("changelog already contains", result.stderr)
        self.assertEqual(self.git("log", "-1", "--format=%s", "origin/main"), "Changelog")


if __name__ == "__main__":
    unittest.main()
