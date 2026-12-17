"""Homebrew Bottle の検証と反映。利用者の tap や Git の状態は変更しない。"""

import argparse
import hashlib
import json
import re
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
FORMULA = ROOT / "Formula/doc-db.rb"
REPO = "BlueEventHorizon/doc-db-mcp-server"
NAME = "blueeventhorizon/doc-db/doc-db"
PLATFORMS = ("arm64_tahoe", "arm64_sequoia")
ANCHOR = '  license "MIT"\n\n'
# clear で隣接する Formula のメソッドまで消さないよう、生成行だけに限定する。
BLOCK = re.compile(
    r"^  bottle do\n    root_url [^\n]+\n(?:    sha256 [^\n]+\n)+  end\n\n",
    re.MULTILINE,
)


def root_url(version):
    return f"https://github.com/{REPO}/releases/download/v{version}"


def without_bottles(formula):
    clean, count = BLOCK.subn("", formula)
    if count > 1 or re.search(r"^\s*bottle\s+do\b", clean, re.MULTILINE):
        raise ValueError("Formula の bottle ブロックの形式が不正です")
    return clean


def check(formula, version):
    if without_bottles(formula) == formula:
        return  # 未公開版・旧版はソースビルドのみ。
    block = BLOCK.search(formula).group()
    if f'    root_url "{root_url(version)}"\n' not in block:
        raise ValueError(
            "Bottle の対象版が異なります。bump 時は bottles.py clear を実行してください"
        )
    revision = re.search(r'^ +revision: +"([0-9a-f]{40})"$', formula, re.MULTILINE)
    if not revision or revision[1] == "0" * 40:
        raise ValueError("Formula の revision が未確定です")
    tags = re.findall(r' (arm64_\w+): +"[0-9a-f]{64}"$', block, re.MULTILINE)
    if sorted(tags) != sorted(PLATFORMS) or block.count("    sha256 ") != len(tags):
        raise ValueError("Bottle の対象 OS または SHA-256 が不正です")


def merged(formula, version, directory):
    if not re.fullmatch(r"\d+\.\d+\.\d+", version) or formula.count(ANCHOR) != 1:
        raise ValueError("VERSION または Formula の形式が不正です")
    url = root_url(version)
    lines = ["  bottle do", f'    root_url "{url}"']
    for platform in PLATFORMS:
        stem = f"doc-db-{version}.{platform}.bottle"
        metadata = json.loads((directory / f"{stem}.json").read_text())[NAME]
        bottle = metadata["bottle"]
        if (
            metadata["formula"]["pkg_version"] != version
            or bottle["root_url"] != url
            or bottle["rebuild"] != 0
            or list(bottle["tags"]) != [platform]
        ):
            raise ValueError(
                f"{stem}: バージョン、URL、rebuild または対象 OS が不一致です"
            )
        tag = bottle["tags"][platform]
        archive = directory / f"{stem}.tar.gz"
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        if tag["filename"] != archive.name or tag["sha256"] != digest:
            raise ValueError(f"{archive.name}: ファイル名または SHA-256 が不一致です")
        # Release の値を任意の Ruby コードとして展開しない。
        cellar = tag.get("cellar", bottle.get("cellar"))
        if cellar in ("any", "any_skip_relocation"):
            cellar_arg = f"cellar: :{cellar}, "
        elif cellar == "/opt/homebrew/Cellar":
            cellar_arg = ""  # Apple Silicon の既定値
        else:
            raise ValueError(f"{stem}: 未対応の cellar: {cellar!r}")
        lines.append(f'    sha256 {cellar_arg}{platform}: "{digest}"')
    block = "\n".join(lines) + "\n  end\n\n"
    clean = without_bottles(formula)
    result = clean.replace(ANCHOR, ANCHOR + block)
    check(result, version)
    if formula != clean and result != formula:
        raise ValueError("反映済みの Bottle は上書きできません")
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("check", help="Formula の旧版 Bottle の残留を検査")
    commands.add_parser("clear", help="バージョン更新時に旧版の Bottle を除去")
    merge = commands.add_parser("merge", help="両 OS の配布物を検証し Formula へ反映")
    merge.add_argument(
        "directory", nargs="?", type=Path, help="省略時は GitHub Release から取得"
    )
    args = parser.parse_args()
    version = (ROOT / "VERSION").read_text().strip()
    formula = FORMULA.read_text()
    if args.command == "check":
        check(formula, version)
        return
    if args.command == "clear":
        result = without_bottles(formula)
    else:
        subprocess.run(["make", "verify"], cwd=ROOT, check=True)
        if args.directory:
            result = merged(formula, version, args.directory)
        else:
            temp = ROOT / ".temp"
            temp.mkdir(exist_ok=True)
            with tempfile.TemporaryDirectory(dir=temp) as work:
                subprocess.run(
                    [
                        "gh",
                        "release",
                        "download",
                        f"v{version}",
                        "--repo",
                        REPO,
                        "--pattern",
                        f"doc-db-{version}.arm64_*.bottle.*",
                        "--dir",
                        work,
                    ],
                    check=True,
                )
                result = merged(formula, version, Path(work))
    if result != formula:
        FORMULA.write_text(result)
        print("更新: Formula/doc-db.rb")
    else:
        print("Formula/doc-db.rb に変更なし")


if __name__ == "__main__":
    try:
        main()
    except (
        OSError,
        ValueError,
        KeyError,
        TypeError,
        subprocess.CalledProcessError,
    ) as exc:
        sys.exit(f"ERROR: {exc}")
