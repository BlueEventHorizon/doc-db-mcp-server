#!/usr/bin/env bash
# プロジェクト内のバージョン表記が整合していることを検証する（DES-002 §4.3 / APP-002 VER-08）。
#
# canonical: VERSION ファイルの内容（plain text、改行 trim）
#
# 検証項目:
#   - Cargo.toml と Cargo.lock の doc-db パッケージが canonical と一致
#   - CHANGELOG.md の最新リリースエントリ `## [X.Y.Z]` が canonical と一致 (VER-04)
#   - .version-config.yaml の version_file が "VERSION" を指す         (VER-05 前段)
#   - .version-config.yaml の tag_format が "v{version}"               (VER-06 前段)
#   - Formula/doc-db.rb の `tag:` が "v{canonical}" 形式で canonical と一致 (VER-06 後段)
#   - Bottle を反映済みなら URL が現行版を指し、対象 OS の SHA-256 が揃っている (FML-07)
#
# Formula/doc-db.rb の revision: は git tag 確定後にしか検証できないため、
# scripts/verify_release_tag.sh で別途検証する。
#
# 全て一致 → exit 0
# いずれか不一致 → 検出内容を stderr に列挙して exit 1
#
# 使用方法:
#   ./scripts/verify_version_consistency.sh

set -uo pipefail

repo_root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$repo_root" || exit 1

# canonical を抽出
if [ ! -f VERSION ]; then
  echo "ERROR: VERSION ファイルが見つかりません" >&2
  exit 1
fi
canonical=$(tr -d '\n' < VERSION)
if [ -z "$canonical" ]; then
  echo "ERROR: VERSION ファイルが空です" >&2
  exit 1
fi
echo "canonical (VERSION): $canonical"

errors=0

manifest_version=$(sed -n -E 's/^version = "([^"]+)"$/\1/p' Cargo.toml)
lockfile_version=$(awk '/^\[\[package\]\]$/ { docdb=0 } /^name = "doc-db"$/ { docdb=1 } docdb && /^version = / { gsub(/"/, "", $3); print $3; exit }' Cargo.lock)
if [ "$manifest_version" != "$canonical" ] || [ "$lockfile_version" != "$canonical" ]; then
  echo "ERROR: Cargo.toml ($manifest_version) または Cargo.lock ($lockfile_version) が canonical ($canonical) と不一致" >&2
  errors=$((errors + 1))
else
  echo "ok    Cargo.toml と Cargo.lock: $canonical"
fi

# --- VER-04: CHANGELOG.md の最新リリースエントリ
changelog_latest=$(grep -E '^## \[[0-9]+\.[0-9]+\.[0-9]+\]' CHANGELOG.md \
  | head -1 \
  | sed -E 's/^## \[([0-9]+\.[0-9]+\.[0-9]+)\].*/\1/')
if [ -z "$changelog_latest" ]; then
  echo "ERROR: CHANGELOG.md に [X.Y.Z] 形式のリリースエントリが見つかりません" >&2
  errors=$((errors + 1))
elif [ "$changelog_latest" != "$canonical" ]; then
  echo "ERROR: CHANGELOG.md 最新リリース [$changelog_latest] が canonical ($canonical) と不一致" >&2
  errors=$((errors + 1))
else
  echo "ok    CHANGELOG.md latest release: [$changelog_latest]"
fi

# --- VER-05: .version-config.yaml version_file
version_file=$(grep -E '^\s*version_file:' .version-config.yaml 2>/dev/null \
  | sed -E 's/.*version_file:[[:space:]]*"?([^"#[:space:]]+)"?.*/\1/' | head -1)
if [ "$version_file" != "VERSION" ]; then
  echo "ERROR: .version-config.yaml version_file は \"VERSION\" であるべき (got: '$version_file')" >&2
  errors=$((errors + 1))
else
  echo "ok    .version-config.yaml version_file: VERSION"
fi

# --- VER-06 前段: .version-config.yaml tag_format
tag_format=$(grep -E '^\s*tag_format:' .version-config.yaml 2>/dev/null \
  | sed -E 's/.*tag_format:[[:space:]]*"?([^"#[:space:]]+)"?.*/\1/' | head -1)
if [ "$tag_format" != "v{version}" ]; then
  echo "ERROR: .version-config.yaml tag_format は \"v{version}\" であるべき (got: '$tag_format')" >&2
  errors=$((errors + 1))
else
  echo "ok    .version-config.yaml tag_format: \"v{version}\""
fi

# --- VER-06 後段: Formula tag が v{canonical}
formula_path="Formula/doc-db.rb"
if [ ! -f "$formula_path" ]; then
  echo "ERROR: $formula_path が見つかりません" >&2
  errors=$((errors + 1))
else
  formula_tag=$(grep -E '^\s*tag:' "$formula_path" \
    | sed -E 's/.*"v?([^"]+)".*/\1/' | head -1)
  if [ -z "$formula_tag" ]; then
    echo "ERROR: $formula_path から tag: を抽出できません" >&2
    errors=$((errors + 1))
  elif [ "$formula_tag" != "$canonical" ]; then
    echo "ERROR: $formula_path tag (v$formula_tag) が canonical (v$canonical) と不一致" >&2
    errors=$((errors + 1))
  else
    echo "ok    $formula_path tag: v$formula_tag"
  fi
  if ! python3 scripts/bottles.py check; then
    errors=$((errors + 1))
  fi
fi

if [ "$errors" -eq 0 ]; then
  echo ""
  echo "✓ 全ての version 表記が canonical ($canonical) と整合している"
  exit 0
else
  echo "" >&2
  echo "✗ $errors 件の不整合を検出しました" >&2
  exit 1
fi
