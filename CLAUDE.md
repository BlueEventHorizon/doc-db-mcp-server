# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## プロジェクト概要

Markdown ドキュメントの **ハイブリッド検索 MCP サーバー**（Rust / SQLite / Embedding + BM25 + 全文 GREP + Rerank）。推論には OpenAI またはローカル TEI を使う。
Streamable HTTP transport で MCP 2025-03 プロトコルを話す。単一バイナリで配布し、
Homebrew 自家 tap (`blueeventhorizon/doc-db`) からインストールする。

**canonical version は `VERSION` ファイル**。`CHANGELOG.md` の最新見出しがこれと一致する必要がある。
現バージョンは常に `cat VERSION` で確認する（会話中に古い値を口述しない）。

## よく使うコマンド

ビルド・テスト・検証は `Makefile` の target を使う。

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

`query` の `mode` のデフォルトは `all`。`all` である背景は PHIL-01（recall 優先）。変更する際は要件書 APP-001 に立ち返る。

## 設定と起動

- **設定ファイル**: `~/.doc-db/doc-db.yaml`（固定パス、Rust 版では初回起動または `provider set` で未配置なら自動作成。不正な既存設定は fail-fast = CFG-01 / CFG-03）
- **推論**: `provider.select: openai | local | auto`（既定 `auto`）。起動時に決定し、`openai` では OpenAI API、`local` では取得済みモデル（既定 `~/.doc-db/models/`）から doc-db がローカル TEI の子プロセスを起動する。DB は provider ごとに分ける
- **API キー**: OpenAI を使う場合だけ `OPENAI_API_DOCDB_KEY`（未設定なら `OPENAI_API_KEY`）環境変数で渡す。YAML には書かない
- **サンプル**: `doc-db.yaml.example`（同梱、Formula が `share/doc-db/` にインストール）
- **db_path**: `~/` プレフィックスは v0.1.10+ で `$HOME` に展開される

## リリースワークフロー（毎バージョン必須）

手順は `release-doc-db` スキル（`.claude/skills/release-doc-db/SKILL.md`）にある。リリースに関わる作業（version bump、tag、Formula の `revision:` / Bottle）の前に必ず読む。**現在どの段階にいるかを常に把握し、次の段階を能動的に提案する**こと。

- `revision:` が未確定（40 桁の 0）の main は単独で push しない。タグと同時に `git push --atomic origin main vX.Y.Z` で公開する
- 公開済みの tag は付け替えない（`--amend` + `git tag -f` をしない）。Release の同名の添付は無断で差し替えない

## `.claude/skills/` の構成

このリポジトリには 10 の SKILL がある。**doc-db を使う側** (`update-db-*` / `query-db-*` /
`delete-db-series` / `manage-db-indexes` / `build-doc-db` / `query-doc-db`) と
**doc-db を配布する側** (`setup-homebrew-formula` / `release-doc-db`) が同居している。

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

<!-- FORGE_ONBOARDING_START hash=bd3609634614 -->

> このブロックは forge の onboarding スキルが生成する。手で編集しない（次回実行で上書きされる）。
> `${CLAUDE_PLUGIN_ROOT}` は forge プラグインの配置先を指すプレースホルダであり、この文脈では実パスに解決されない。実体を読むには onboarding スキルを起動する。
> forge はこのブロックの範囲だけ CLAUDE.md を利用している。ブロックの外側はプロジェクトの所有物。

## forge SSOT の定義

- SSOT とは「真理が単一」であることではなく、ある関心事について「変更と不整合を収束させる先が一意」であること。正本は絶対的な真理ではなく、反証されれば更新される循環の現在値である。

## forge 文書規範

- 文書内に「改定履歴」「変更履歴」等の履歴セクションを置かない。履歴は CHANGELOG と git 履歴が持ち、設計判断の変更は ADR に記録する
- 「関連文書」等のリンク集セクションを置かない。必要でない参照は書かない。書かなければ本文が理解・検証できない参照だけを、リファレンスリンクで書く（本文に `[表示名][ラベル]`、文書末尾に定義 `[ラベル]: 相対パス`）。インラインリンク（`[表示名](相対パス)`）は使わない
- 設計書が実現する要件は、リンクにせず、要件定義書の要件の節の文書検索の識別子を、設計書の本文に直接書く（要件と設計の対応を数える印であり、読むための参照ではない）。設計の本文が要件の中身に依拠するときは、別にリファレンスリンクで書く
- すべての文書（一時の計画書・実装戦略書を除く）に、文書検索の識別子（DLID）を付ける（frontmatter の `doc_link_id` と、すべての見出しの行末）。文書は、文書の ID（名前）ではなく DLID で特定する。文書の ID の接頭辞は必須（要件定義書・用語集は `REQ`、設計書は `DES`、ADR は `ADR`）
- 仕様書の連鎖（要件・設計・計画）は DLIDリンク（節の識別子だけを本文に書く指し方）で持つ。守らせるルール文書はリファレンスリンクで参照する（ルール文書は上位の文書であり、仕様書を参照しない）。それ以外の仕様書は、意味検索（`query-db-specs`）と DLIDリンクで見つけ、管理する。方針の全文は forge の文書の管理規範（`document_management_spec.md`）が持つ
- 要件（What）と設計（How）の境界は「ユーザーマニュアルに書く内容か」で判定する。ただし決定済みの「設計」「実装」は要件として記載されることもある。
- 設計中に要件定義書に無い必要が判明したら設計を止める。要件へ戻す場合も、戻せず設計書に書く場合も、ユーザーの承認を得る。後者は承認を ADR に記録し、設計書の当該節からリンクする
- 未確定の定量値を推測して書かない（TBD とする）。責務分割・境界・依存方向などの構造品質を数値目標に翻訳しない
- 実装・設計・命名を変えて文書と乖離が生じたら、同じ変更の中で文書も直す
- ADR に仕様・ルールの本文を写さない（真実源が 2 つになる）。ADR を根拠に提案を見送るときは、棄却理由の前提が今も成立するかを確かめ、根拠にした ADR の決定の節の識別子（DLID）を添える
- 新規の文書 ID（REQ- / DES- / ADR- 等）を手動で採番しない（採番スキルを使う。並行ブランチでの ID 衝突を防ぐ）
- 差分開発型と判定した文書には、一時マーカー（frontmatter の `feature_type: temporary-feature`）を付ける。判定は要件定義書・設計書それぞれで行い、両方に付くとは限らない（要件定義書が差分開発型なら設計書にも付く。要件定義書が差分でなくても、設計が既存の設計書を変えるなら設計書だけに付く）

## forge 実装規範 [MANDATORY]

- 読まずに書き始めない。必読文書・検索でヒットした文書は、見出しや部分読みで済ませず本文を読む。調査は「該当なし」も記録し、未調査と区別できるようにする
- 推測で埋めない。仕様・設計に無い値を空想（類似からのコピー・「よくある値」）で実装しない。重要な仕様が未定義なら実装を止めて報告する
- 依って立つ文書（要件定義書・設計書・計画書・ルール）どうしの矛盾や誤りに気づいたら、実装・設計・計画・レビューのどの作業でも、他の何より先に止めて報告する。どちらを正とするかは利用者が決める。気づいたまま先へ進めない
- 実装で同じ役割のものを並べない。作る前に既存資産を探し、使えるものは使う。合わないものは直すか置き換える（整合のための削除は必要な労力である）。兄弟機能で確立されたパターンを壊さない。スコープ境界や影響範囲の狭さを口実に、同種の実装を並列に新設しない
- 設計は既存の実装に合わせず、要件から組み立てる。既存の実装をどう修正・削除・統合・分割するかは、設計ではなく実装戦略書が決める
- 複数箇所から参照される共用部品を、1 箇所の都合のために書き換えない
- 差分 feature を使うかは、要件定義書・設計書が定める意味が変わるかで判定する。意味を変えるなら差分 feature を使い、実装期間中は旧仕様ファイルを書き換えず、新規ファイルへ切り出す。意味の変更を「バグ修正」と呼んで、この手続きを飛ばさない
- 不具合（意味の正しい仕様に、実装や文書の記述が食い違っている状態）は差分開発にせず、原本を直接直す。文書の記述を書き換えても、意味が変わらなければ不具合の修正である
- 修正の検証は変更を反映した実体で行う。変更前の状態で得た結果を根拠に「直った」と判断しない。改名・語彙改訂・大規模な書き換えの後は、改名した識別子だけでなくその別名・形式の呼び名も検索し、検索語と範囲を残してから完了とする
- 「理論上あり得る」だけを根拠にした防御実装・投機的対策を積み増さない。この抑止を適用してよいのは投機的な防御の類型だけであり、判定に迷う指摘は通常どおり修正対象として扱う。ただし重篤な実害（データ損失・情報漏洩・破壊的操作）の指摘は、通常の運用で起きる経路を示せ、かつ再実行・再生成・履歴で戻せないときだけ、この抑止の対象外とする。この 2 点を判定できないときは、実害の種類だけを根拠に修正対象とせず、見送りか起票とする
- エラーを握りつぶさない。回復の手段があれば回復し、無ければ停止して利用者へ報告する。失敗した結果を空の結果や既定値で代えて先へ進めない
- Bash で `cd` しない。作業ディレクトリが以降のツール実行に残り、相対パスを取る script が誤ったルートを基準に動くため。パスは絶対パスで渡し、git は `git -C <パス>` を使う

## forge 機密情報 [MANDATORY]

- 認証情報・秘密鍵・資格情報を含む接続文字列・実在する個人の情報・内部ネットワーク情報をリポジトリに含めない
- commit された秘密は削除しても漏洩として扱う。修正は該当する秘密の失効・再発行を伴う
- 例示に実在の値を一部改変したものを使わない（公式の例示値・明白なプレースホルダを使う）。混入かどうか判断に迷う値は混入として扱う

## forge プロジェクト文書

- プロジェクトルール文書の参照には `query-db-rules` SKILL を使う
- プロジェクトルール文書の更新後には `update-db-rules` SKILL を使う
- プロジェクト仕様の参照には `query-db-specs` SKILL を使う
- プロジェクト仕様の更新後には `update-db-specs` SKILL を使う

## forge 重要規約

- **実装・文書改編に着手する前に `/forge:query-forge-rules`・`/forge:query-db-rules` で関連する原則・ルールを特定して読む**（スキル経由の作業は各スキルの調査 Phase がこれを担う。会話直の作業でも省略しない）
- **ルールはルール文書管理**: コンテキスト肥大化防止のため、CLAUDE.md にルールを詰め込まないことを推奨する
- **一般の作業で CHANGELOG.md・version 関連ファイルを編集しない**。リリースコミットでまとめて更新（`/forge:update-version` を使う）
- **作業ディレクトリ等の消えるべき一時物は `.gitignore` に入れない**。残存が `git status` に untracked として出ることで異常を検知できる
- セマンティック検索とは、字句の一致ではなく意味に基づいて文書を選ぶ検索であり、実現手段（ベクトル類似度か LLM による読解か）は問わない
- query-db-xxx SKILL はセマンティック検索であり、ワード一致検索（grep）ではない。**取りこぼしを出さないこと（false negative 厳禁）を規約として検索する**ため、意味的に近い文書を広く拾って返す。最終的に何を読むかは、何を求めて検索したかを知っている検索の実行主体が判断する
- **forge plugin の script は、対応する SKILL.md が明示的に「直接呼び出す」と指示しているもの以外は直接実行しない**

<!-- FORGE_ONBOARDING_END -->
