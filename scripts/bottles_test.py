"""配布物の検査と Formula の更新を、実際の tap や Release に触れず確認する。"""

import hashlib
import json
import tempfile
import unittest
from pathlib import Path

import bottles


class BottlesTest(unittest.TestCase):
    def setUp(self):
        temp = bottles.ROOT / ".temp"
        temp.mkdir(exist_ok=True)
        work = tempfile.TemporaryDirectory(dir=temp)
        self.addCleanup(work.cleanup)
        self.work = Path(work.name)
        self.version = "1.2.3"
        self.formula = (
            'class DocDb < Formula\n  url "src",\n      revision: "'
            + "a" * 40
            + '"\n'
            + bottles.ANCHOR
            + "end\n"
        )
        for platform in bottles.PLATFORMS:
            self.asset(platform)

    def asset(self, platform, **overrides):
        stem = f"doc-db-{self.version}.{platform}.bottle"
        archive = self.work / f"{stem}.tar.gz"
        archive.write_bytes(platform.encode())
        bottle = {
            "root_url": bottles.root_url(self.version),
            "rebuild": 0,
            "cellar": "any_skip_relocation",
            "tags": {
                platform: {
                    "filename": archive.name,
                    "sha256": hashlib.sha256(archive.read_bytes()).hexdigest(),
                }
            },
            **overrides,
        }
        data = {
            bottles.NAME: {"formula": {"pkg_version": self.version}, "bottle": bottle}
        }
        (self.work / f"{stem}.json").write_text(json.dumps(data))

    def test_merge_check_and_clear(self):
        bottles.check(self.formula, self.version)
        self.asset("arm64_sequoia", cellar="/opt/homebrew/Cellar")
        result = bottles.merged(self.formula, self.version, self.work)
        self.assertIn("sha256 cellar: :any_skip_relocation, arm64_tahoe:", result)
        self.assertIn("sha256 arm64_sequoia:", result)
        self.assertEqual(bottles.merged(result, self.version, self.work), result)
        self.assertEqual(bottles.without_bottles(result), self.formula)
        with self.assertRaises(ValueError):
            bottles.check(result, "1.2.4")
        with self.assertRaises(ValueError):
            bottles.check(result.replace("a" * 40, "0" * 40), self.version)
        with self.assertRaises(ValueError):
            bottles.check(result.replace("arm64_tahoe", "arm64_sequoia"), self.version)

    def test_reject_wrong_release_or_platform(self):
        for change in (
            {"root_url": bottles.root_url("1.2.2")},
            {"tags": {"x86_64": {}}},
            {"rebuild": 1},
            {"cellar": "unknown"},
        ):
            with self.subTest(change=change), self.assertRaises(ValueError):
                self.asset("arm64_tahoe", **change)
                bottles.merged(self.formula, self.version, self.work)

    def test_reject_missing_or_corrupted_archive(self):
        archive = next(self.work.glob("*.tar.gz"))
        archive.write_bytes(b"broken")
        with self.assertRaisesRegex(ValueError, "SHA-256"):
            bottles.merged(self.formula, self.version, self.work)
        archive.unlink()
        with self.assertRaises(FileNotFoundError):
            bottles.merged(self.formula, self.version, self.work)

    def test_do_not_overwrite_or_remove_unexpected_code(self):
        result = bottles.merged(self.formula, self.version, self.work)
        self.asset("arm64_tahoe", cellar="any")
        with self.assertRaisesRegex(ValueError, "上書き"):
            bottles.merged(result, self.version, self.work)
        malformed = result.replace("  end\n\n", "  def install\n  end\n\n")
        with self.assertRaisesRegex(ValueError, "形式"):
            bottles.without_bottles(malformed)


if __name__ == "__main__":
    unittest.main()
