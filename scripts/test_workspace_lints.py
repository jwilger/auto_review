"""Exercise the public lint gate with real Cargo workspace discovery."""

import pathlib
import shutil
import subprocess
import tempfile
import unittest


ROOT = pathlib.Path(__file__).resolve().parents[1]


class WorkspaceLintGateTests(unittest.TestCase):
    def check_workspace(self, opt_in):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            shutil.copy(ROOT / "Justfile", root / "Justfile")
            shutil.copytree(ROOT / "scripts", root / "scripts")
            (root / "Cargo.toml").write_text(
                '[workspace]\nmembers = ["member"]\nresolver = "2"\n'
                '[workspace.lints.rust]\nunsafe_code = "forbid"\n'
            )
            member = root / "member"
            (member / "src").mkdir(parents=True)
            (member / "src/lib.rs").write_text("pub fn example() {}\n")
            (member / "Cargo.toml").write_text(
                '[package]\nname = "lint-gate-fixture"\nversion = "0.1.0"\n'
                'edition = "2024"\n' + opt_in
            )
            subprocess.run(
                ["cargo", "generate-lockfile", "--offline"], cwd=root, check=True,
                capture_output=True, text=True,
            )
            return subprocess.run(
                ["just", "clippy"], cwd=root, capture_output=True, text=True,
            )

    def test_missing_lint_inheritance_names_manifest(self):
        result = self.check_workspace("")
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("member/Cargo.toml", result.stderr)
        self.assertIn("workspace = true", result.stderr)

    def test_inherited_lints_pass(self):
        result = self.check_workspace("[lints]\nworkspace = true\n")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
