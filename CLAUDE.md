# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## プロジェクト概要

Markdown ドキュメントの **ハイブリッド検索 MCP サーバー**（Rust / SQLite / Embedding + BM25 + 全文 GREP + Rerank）。推論には OpenAI またはローカル TEI を使う。
Streamable HTTP transport で MCP 2025-03 プロトコルを話す。単一バイナリで配布し、
Homebrew 自家 tap (`blueeventhorizon/doc-db`) からインストールする。

**canonical version は `VERSION` ファイル**。`CHANGELOG.md` の最新見出しがこれと一致する必要がある。
現バージョンは常に `cat VERSION` で確認する（会話中に古い値を口述しない）。

## よく使うコマンド

```bash
make build              # Cargo.lock に固定された依存関係で Rust バイナリをビルド
make test               # Rust 版の単体・MCP 統合テスト
make test-go            # Go 版を比較対象としてテスト
make verify             # verify-version + verify-tag を順に実行
make verify-version     # VERSION / CHANGELOG / .version-config.yaml / Formula tag の静的整合検証
make verify-tag         # main の第1親履歴、タグ時点の VERSION / Formula、固定 SHA を検証

go test -race ./...             # レース検出テスト
go test ./internal/mcp/ -run TestUpsert_DIF02_SameHashSkips -v   # 単一テスト実行
```

`dprint.jsonc` がプロジェクトルートにある。コミット前に `dprint fmt` を必ず走らせる
（未整形のまま commit すると他人の fmt commit で無関係 diff が混入する）。

## アーキテクチャの要点

### 二層検索 (PHIL-01)

本サーバーは「関連候補を **取りこぼしなく** 返す」に責任を持ち、
本文の最終判定は **上位 AI agent 側**に委ねる二層構成。

- **Layer 1（本サーバー）**: Embedding + BM25 + GREP を並列実行し **over-recall** な候補プールを返す
- **Layer 2（AI agent）**: `origin_signals` / `heading_path` / 本文で最終判定

LLM Rerank は **ranking 最適化オプション**であり、recall を広げる手段ではない (PHIL-02)。
検索結果の各 chunk には必ず `origin_signals: ["emb","lex","grep"]` が付き、どの signal で拾われたかが分かる (QRY-OUT-03)。

### レイヤー方向

上位のみが下位を参照する。循環依存なし。

```
rust/main.rs      CLI、MCP 待受、定期回収ワーカー
rust/server.rs    MCP ツールハンドラ（11 種）、KEY 単位の排他制御、同期ジョブ
rust/search.rs    3 signal 検索パイプライン（emb / lex / grep / rerank）
rust/network.rs   OpenAI / ローカル TEI、URL 取得、ローカルファイル読み取り
rust/tei.rs       ローカル TEI の子プロセスの起動と停止
rust/original.rs  `local_path` 文書の原本を、検索時に読む
rust/provider_cli.rs  `doc-db provider get/set`
rust/startup.rs   起動の進捗通知（接続先や認証情報を含まない固定メッセージ）
rust/chunker.rs   Markdown → 見出し境界チャンク分割
rust/store.rs     SQLite、WAL、差分登録・削除予約のトランザクション
rust/config.rs    YAML 設定ローダー（~/.doc-db/doc-db.yaml）
```

`cmd/docdb` と `internal` は互換性比較用の Go 実装。Rust の MCP 統合テストは `rust/tests.rs` にある。

### データモデルの中核概念

- **KEY**: インデックスの名前空間（例: `myrepo-specs` / `myrepo-rules`）。opaque な文字列
- **series**: 同一 KEY 内の複数バージョン識別子。**Git branch 名がそのまま入る想定**
- **path**: `upsert_documents` 時に指定する文書の識別子（相対パス）
- **record**: `(key, path, content_hash)` で 1 意。`series_keys` に紐づく series リストを持つ

### ハッシュベース dedup (DIF-02) — 不変条件

**同一 `key + path` で内容が SHA-256 一致するファイルは Embedding を再計算しない。**
既存 record の `series_keys` に新 series を追記して skip 扱いする。

このため同じ provider の DB で branch を切り替えて再 upsert しても、内容不変ならば Embedding を再実行しない。OpenAI を使う場合は API 課金も発生しない。
テストで常時検証されている:

- `internal/store/store_test.go::TestAppendAndCleanSeries_DIF02` — Store 層の series 追記 + 空 record 物理削除
- `internal/mcp/mcp_test.go::TestUpsert_DIF02_SameHashSkips` — MCP handler 層の skip + series_keys 両紐付き
- `internal/mcp/upsert_integration_test.go::TestUpsertIntegration_DIF02_DoesNotCallEmbedder` — Embedder spy で API 呼び出しゼロを保証

**この不変条件を壊す変更は必ずテストが落ちる**。逆に言えばこれらのテストは常に緑を保つ必要がある。

### 3 signal 検索モード

`query` ツールの `mode` パラメータ:

| mode                   | 用途                                                     |
| ---------------------- | -------------------------------------------------------- |
| `all`                  | **デフォルト (v0.1.5+)**。emb + lex + grep を並列実行    |
| `rerank`               | 3 signal 候補収集後、LLM または cross-encoder で再ランク |
| `emb` / `lex` / `grep` | 単独 signal                                              |
| `hybrid`               | legacy: emb + BM25 RRF 融合 (grep なし)                  |

デフォルトが `all` である背景は PHIL-01（recall 優先）。変更する際は要件書 APP-001 に立ち返る。

## 設定と起動

- **設定ファイル**: `~/.doc-db/doc-db.yaml`（固定パス、Rust 版では初回起動または `provider set` で未配置なら自動作成。不正な既存設定は fail-fast = CFG-01 / CFG-03）
- **推論**: `provider.select: openai | local | auto`（既定 `auto`）。起動時に決定し、`openai` では OpenAI API、`local` では取得済みモデル（既定 `~/.doc-db/models/`）から doc-db がローカル TEI の子プロセスを起動する。DB は provider ごとに分ける
- **API キー**: OpenAI を使う場合だけ `OPENAI_API_DOCDB_KEY`（未設定なら `OPENAI_API_KEY`）環境変数で渡す。YAML には書かない
- **サンプル**: `doc-db.yaml.example`（同梱、Formula が `share/doc-db/` にインストール）
- **db_path**: `~/` プレフィックスは v0.1.10+ で `$HOME` に展開される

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

## `.claude/skills/` の構成

このリポジトリには 9 つの SKILL がある。**doc-db を使う側** (`update-db-*` / `query-db-*` /
`delete-db-series` / `manage-db-indexes` / `build-doc-db` / `query-doc-db`) と
**doc-db を配布する側** (`setup-homebrew-formula`) が同居している。

doc-db を使う側の SKILL は **doc-db サーバの HTTP エンドポイント
(`http://localhost:<port>/mcp`) を Python stdlib のみで直接叩く**（v0.1.11+）。
Claude Code の MCP 登録は不要。他プロジェクトへディレクトリを rsync すれば単独で動く設計。

`build-doc-db` / `query-doc-db` は `.doc_structure.yaml` に依らない**汎用文書の格納・検索**
（KEY 固定 `generic-docs`・series 固定 `main` のプロジェクト横断グローバル格納庫）。
`sync_documents` の desired-state 特性で前回格納分が切り離されないよう、登録済み一覧を
`~/.doc-db/skill-manifests/<key>.<series>.<digest>.json` の manifest に永続化し、毎回 manifest 全体を同期する。

- **`docdb_client.py`**（8 SKILL に同梱。うち 7 本は同一で、`manage-db-indexes` はインデックス管理用コマンドも持つ）: MCP Streamable HTTP handshake を stdlib のみで実装。
  `sync`（v0.2.0+ 推奨）は desired-state 同期を 1 回投入 + `get_sync_status` ポーリングで進捗を
  stderr に表示（削除ファイルにも追従）。`upsert`（旧方式、削除非追従）は 30 件バッチで残置
- **`resolve_docs.py`** (5 SKILL に同一コピー): `.doc_structure.yaml` v3.0 を stdlib のみでパース。
  forge の `resolve_doc_structure.py::parse_config` 互換の行ベース YAML parser を内蔵

**依存**: Python 3.9+ stdlib のみ。**PyYAML など外部パッケージを追加しない**（プロジェクト方針）。

将来は forge に統合予定（現状は本プロジェクト内で自己完結）。

## 参照すべき仕様書

コード改変前に該当する設計書を必ず読む（recall 優先の設計思想があるため、要件と設計を跨いでいる）:

| 変更対象                                                | 参照                                                                            |
| ------------------------------------------------------- | ------------------------------------------------------------------------------- |
| MCP tool の入出力 / 3 signal の挙動                     | `docs/specs/base/design/DES-001`                                                |
| 要件レベルの ID (FNC / DIF / QRY / GRP / ALL / PHIL 等) | `docs/specs/base/requirements/APP-001`                                          |
| Homebrew Formula / インストール手順                     | `docs/specs/install/design/DES-002` / `docs/specs/install/requirements/APP-002` |
| AI agent から doc-db を使う実装ガイド                   | `docs/AI_INTEGRATION_GUIDE.md`                                                  |

## 避けるべきこと

- **`revision:` を手動更新し忘れる**: bump commit で 40 桁 0 に戻さないと、次リリース後に古い commit を指し続ける
- **PyYAML など外部 Python 依存の追加**: SKILL 群は stdlib のみで動く前提。Ruby / Go 側の依存追加は別議論
- **silent failure**: エラー catch 後の continue / 空値 fallback は必ず log + caller 伝播（feedback rule）
- **DIF-02 の不変条件を壊す変更**: 上記 3 テストが必ず落ちる。逆にこれらのテストを緑に保つよう実装する
- **`.doc_structure.yaml` を PyYAML で読む前提のコード**: forge の行ベース parser 互換の実装を維持する
