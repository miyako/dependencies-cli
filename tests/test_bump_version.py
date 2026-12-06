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


if __name__ == "__main__":
    unittest.main()
