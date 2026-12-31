---
name: release-doc-db
description: >-
  doc-db のリリース手順（フェーズ 0〜7: version bump、main への merge、tag、Formula revision の確定、
  push、develop への同期、Homebrew Bottle の配布）と、現在の段階の判定方法。
  リリース作業、Formula の revision / Bottle の変更、リリースの状態確認のときに使う。
---

# release-doc-db

## リリースワークフロー（毎バージョン必須）

Formula の `revision:` は git tag 確定後にしか正しい SHA を書けないので、bump と SHA 固定を別 commit にする。
Bottle はビルド後にもう一度 Formula へ反映する。**現在どの段階にいるかを常に把握し、次の段階を能動的に提案する**こと。

### フェーズ 0: develop ブランチで bump 準備

`/forge:update-version <patch|minor|major>` で以下を自動更新:

- `VERSION`
- `CHANGELOG.md`（`[Unreleased]` セクションを新版へ昇格 + 新規 `[Unreleased]` を追加）
- `Formula/doc-db.rb` の `tag:`

**手動**: `cargo update --workspace --offline` で Cargo.lock のパッケージバージョンを同期する。
`python3 scripts/bottles.py clear` で旧版の `bottle do` ブロックを削除する。
Formula の `revision:` を `"0000000000000000000000000000000000000000"` にリセット
（`sync_files` は SHA を扱えないため）。

検証: `make verify-version` が全 ok になるまで進まない。

### フェーズ 1: bump commit（develop）

```bash
/anvil:commit    # または手動:
git add VERSION CHANGELOG.md Formula/doc-db.rb Cargo.toml Cargo.lock .version-config.yaml README.md
git commit -m "chore: bump version to X.Y.Z"
git push
```

### フェーズ 2: main へ merge

```bash
git checkout main
git merge develop --no-ff -m "Merge develop: vX.Y.Z <一言概要>"
```

`revision:` が未確定の main は単独で push しない。フェーズ 5 でタグと同時に公開する。

### フェーズ 3: git tag を main に打つ

```bash
git checkout main
git tag vX.Y.Z                             # main HEAD (= merge commit) に tag
tag_commit=$(git rev-parse "vX.Y.Z^{commit}")
echo "tag_commit: $tag_commit"
bash scripts/verify_release_tag.sh --tag-only
```

### フェーズ 4: Formula revision を実 SHA に確定（main）

```bash
# Formula/doc-db.rb の revision: を $tag_commit に書き換える
# (Edit ツールで "0000...0000" → $tag_commit)

git add Formula/doc-db.rb
git commit -m "chore(release): Formula revision を vX.Y.Z tag commit に確定

tag vX.Y.Z → $tag_commit
verify_release_tag.sh: VER-07 OK"

make verify-tag   # main の第1親履歴、タグ時点の VERSION / Formula と固定 SHA を検証
```

### フェーズ 5: 全部 push

```bash
git push --atomic origin main vX.Y.Z
```

タグ push で `.github/workflows/bottle.yml` が起動する。`main` の固定 SHA を検証し、Apple Silicon の macOS 15・26 で Bottle をビルド、再インストール、`brew test` する。両方成功すると GitHub Release に `.tar.gz` と `.json` を各 2 件添付する。Release がなければ下書きを作成する。既存の添付は上書きしない。

### フェーズ 6: main から develop へ戻す

```bash
git checkout develop
git merge main --ff-only    # main の chore(release) commit を develop に取り込む
git push
```

これをしないと develop の Formula に古い revision (`0000...0`) が残り続け、次リリースの
`verify-version` は通るが view 上のノイズになる。

### フェーズ 7: Bottle を配布する

1. `Homebrew bottles` の成功と添付 4 件を確認し、リリースノートを整えて下書きを公開する。失敗時は固定 SHA と CI ログを確認する。再実行は `workflow_dispatch` に `vX.Y.Z` を渡す。同名の添付が既にあるときは無断で差し替えない。
2. 同期済みの develop から作業ブランチを作り、`python3 scripts/bottles.py merge` を実行する。`gh` で現行版の添付を取得・照合し、この作業ツリーの `Formula/doc-db.rb` だけを更新する。
3. `git diff -- Formula/doc-db.rb` と `make verify` を確認し、通常のレビュー経由で develop → main に反映する。`tag:`・`revision:` と既存タグは変えない。main の Formula を develop にも同期する。
4. Homebrew CI で配布済み Bottle の `brew install --force-bottle` と `brew test` の成功を確認する。反映前や対象外の環境ではソースビルドになる。

### 現状を判定する目印

- Formula `revision:` が `"0000...0000"` → **フェーズ 1〜3 の途中**（bump 済みだが tag 未確定）
- Formula `revision:` が実 SHA + `verify-tag` pass → ソース版の固定済み。Bottle はフェーズ 7 まで確認する
- develop に main の chore(release) commit が反映されていない → **フェーズ 6 が未実施**

詳細な背景と回避すべきパターン（`--amend` + `git tag -f` など）: `.claude/skills/setup-homebrew-formula/references/release_workflow.md`
