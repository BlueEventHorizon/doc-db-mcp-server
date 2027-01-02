---
doc_link_id: dl-5ayeem
---

# APP-002 doc-db MCP Server インストール要件定義書 <!-- dl-txq2p9 -->

## 概要 <!-- dl-a1akrf -->

doc-db MCP Server を macOS ユーザーが Homebrew で簡単にインストールできるようにするための要件を定める。配布方法・整合性検証・登録ガイダンスを含む。

本要件は base 仕様（APP-001）の補完として独立した feature「install」を構成する。base の機能要件（FNC-001〜005）には影響しない。

## 前提条件 <!-- dl-tyfy5z -->

| ID     | 要件                                                                                                                     |
| ------ | ------------------------------------------------------------------------------------------------------------------------ |
| PRE-01 | 起動時は APP-001 の provider ごとの前提条件を満たすこと。OpenAI のキーやローカル TEI はインストール自体には不要とする。  |
| PRE-02 | インストール先 macOS が Homebrew 公式インストール済みであること（Apple Silicon = `/opt/homebrew`、Intel = `/usr/local`） |
| PRE-03 | macOS 13 (Ventura) 以上であること                                                                                        |
| PRE-04 | ソースビルド時のみツールチェーンを Homebrew で導入できること。Rust 版は Rust と CMake、公開済み Go 版は Go を使用する。  |

## 要件一覧 <!-- dl-a4df5w -->

### FNC-101 自家 tap 形式での配布 <!-- dl-1kppf2 -->

GitHub リポジトリそのものを Homebrew tap として使用できる形態で配布する（専用 `homebrew-*` リポジトリを別途用意しない）。

| ID     | 要件                                                                                                  |
| ------ | ----------------------------------------------------------------------------------------------------- |
| TAP-01 | リポジトリ直下の `Formula/` ディレクトリに Homebrew Formula ファイルを配置する                        |
| TAP-02 | ユーザーは `brew tap <owner>/<name> <https-url>` の明示 URL 形式でリポジトリを tap できる             |
| TAP-03 | tap 後は `brew install <owner>/<name>/doc-db` または短縮形 `brew install doc-db` でインストールできる |
| TAP-04 | アンインストールは `brew uninstall doc-db` および `brew untap <owner>/<name>` で完了する              |

### FNC-102 Formula の動作要件 <!-- dl-j3b2ah -->

ボトル配布（Homebrew Bottle）は doc-db 本体の配布方法であり、ローカル推論用の TEI やモデルは含めない。

| ID     | 要件                                                                                                                                                                                                                                               |
| ------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| FML-01 | `brew install` / `brew upgrade` では互換性のある Bottle を優先する。対応する Bottle がない場合はソースからビルドする。Rust 版は `fetch` で Cargo.lock に固定された依存関係を取得し、`install` の Cargo ビルドはオフラインで実行する。              |
| FML-02 | Formula は対象 git tag（例: `v0.1.0`、形式は VER-06 で確定）の commit を `url` + `tag` + `revision` で固定参照する。version bump 時は tag・revision を Formula 側でも更新する                                                                      |
| FML-03 | Formula は対象ソースのビルド依存と macOS バージョン依存（`depends_on macos: :ventura`）を宣言する。                                                                                                                                                |
| FML-04 | ビルド成果物は `doc-db` という名前のシングルバイナリとして `bin/` 配下にインストールされる                                                                                                                                                         |
| FML-05 | `caveats` で、設定ファイルの配置、provider の選択、OpenAI を使う場合のキー、ローカルを使う場合のモデル準備・TEI の起動・動作環境、Claude Code / Claude Desktop への MCP 登録を案内する。                                                           |
| FML-06 | `brew test` で CLI のバージョンと同梱 YAML を検証する。ローカル推論対応版は、テスト自身のループバック上の Embedding スタブと一時 DB を使い、MCP `initialize` でサーバー名とバージョンを照合する。API キーと実 TEI に依存しない。                   |
| FML-07 | Apple Silicon の macOS 15・26 向けに、固定 SHA のソースから Bottle を生成する。両環境で再インストールと FML-06 に成功した配布物を GitHub Release に添付する。両方の版・配布先・対象 OS・SHA-256 を照合して Formula に反映し、次版に持ち越さない。  |
| FML-08 | 利用者が登録した LaunchAgent の doc-db を状態確認・停止・起動・再起動する command `doc-db-ctl` を `bin/` 配下にインストールする。リポジトリの clone を必要としない。LaunchAgent の登録ファイルは同梱しない。`brew test` で使い方の表示を検証する。 |

### FNC-103 バージョン整合性 <!-- dl-jktpys -->

リリース時に Formula と他のバージョン参照箇所が乖離していないことを機械的に検証できる必要がある。

| ID     | 要件                                                                                                                                                     |
| ------ | -------------------------------------------------------------------------------------------------------------------------------------------------------- |
| VER-01 | プロジェクト内のバージョン正本（canonical）は `VERSION` ファイル（plain text）とする                                                                     |
| VER-02 | バイナリは `doc-db --version` でバージョン文字列を出力する。バージョン値はビルド時に VERSION ファイルから取得する。                                      |
| VER-03 | `--version` と `--help` は設定読み込み・API キー検査・推論の動作テスト・サーバー起動より先に処理して終了する。`--show-config` は設定を読むが接続しない。 |
| VER-04 | CHANGELOG.md の最新リリースエントリのバージョンは canonical と一致しなければならない                                                                     |
| VER-05 | `.version-config.yaml` の version_file は VERSION ファイルを指していなければならない                                                                     |
| VER-06 | リリースタグおよび Formula の `tag:` は `v{canonical}`（例: `v0.1.0`）形式で統一する。`.version-config.yaml` の `tag_format` は `v{version}` を維持する  |
| VER-07 | Formula の `revision:` フィールドの値は、`git tag v{version}` が指す commit の SHA と一致していなければならない                                          |
| VER-08 | VER-04 / VER-05 / VER-06（Formula `tag:`）は version bump 直後に検証可能であること（`scripts/verify_version_consistency.sh` 相当）                       |
| VER-09 | タグが main の第1親履歴上にあり、タグ時点の VERSION と Formula tag が一致することを確認する。配布前に VER-07 も検証する。                                |

### FNC-104 インストール後ガイダンス <!-- dl-rxr58p -->

| ID     | 要件                                                                                                                                                                                                                                                                                   |
| ------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| GUI-01 | インストール完了後、ユーザーが追加で行うべき作業（設定ファイル配置・環境変数設定・サーバー起動・MCP クライアント登録）が `brew install` 直後の caveats で表示されること                                                                                                                |
| GUI-02 | base 仕様（DES-001）が Streamable HTTP transport を採用しているため、caveats では「サーバーを別途起動した上で MCP クライアントに HTTP URL（`http://localhost:<port>/mcp`）として登録する」手順を示すこと。Claude Code 用には `claude mcp add --transport http doc-db <url>` を例示する |
| GUI-03 | Claude Desktop 用には HTTP transport の `url` フィールド形式の JSON 例を示すこと（subprocess の `command` 起動形式は使用しない）                                                                                                                                                       |
| GUI-04 | 設定ファイル `~/.doc-db/doc-db.yaml` のサンプルは Formula が `$(brew --prefix)/share/doc-db/doc-db.yaml.example` に配置し、caveats でホームへのコピー手順を示すこと                                                                                                                    |
| GUI-05 | サーバーを長時間起動するための方法（手動起動 / launchd 等）は本要件のスコープ外とし、README で補足する                                                                                                                                                                                 |

## エラーケース <!-- dl-e60mwr -->

| 条件                                                    | 動作                                                                                                                                 |
| ------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------ |
| `brew install` 時に macOS バージョンが PRE-03 未満      | Formula の `depends_on macos: :ventura` により Homebrew が install を拒否する                                                        |
| Formula の `revision` と git tag の commit SHA が不一致 | `brew install` がエラーメッセージ「`<version>` tag should be `<X>` but is actually `<Y>`」で失敗する。リリース前に VER-06 検証で防ぐ |
| Go toolchain が未導入                                   | Formula の `depends_on "go" => :build` により Homebrew が自動的に Go を導入する                                                      |
| `~/.doc-db/doc-db.yaml` 未配置の状態で `doc-db` を起動  | Rust 版は base 仕様（DES-001 §9 CFG-01）に従い、既定設定を作成して起動処理を続ける。推論の準備は別途必要                             |

## 外部依存 <!-- dl-5w4f3e -->

| ID          | 依存先                                                                |
| ----------- | --------------------------------------------------------------------- |
| INST-EXT-01 | Homebrew（macOS パッケージマネージャー）                              |
| INST-EXT-02 | Rust 版のビルドには Rust と CMake、公開済み Go 版には Go を使用する。 |
| INST-EXT-03 | git（Formula の `url` 参照に必要。Homebrew 同梱）                     |

## 非機能要件 <!-- dl-xvga9f -->

| ID          | 要件                                                                                                                                                          |
| ----------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| INST-NFR-01 | 初回 `brew install` 完了までの所要時間は通常のネットワーク環境で 3 分以内を目標とする（Go toolchain 取得済みの場合、`go build` 本体は数十秒で完了する見込み） |
| INST-NFR-02 | アップデートは `brew upgrade doc-db` で完結すること（追加手順を必要としない）                                                                                 |
| INST-NFR-03 | リポジトリの Formula は `brew audit --strict --new Formula/doc-db.rb` がパスする標準的な形式に従うこと                                                        |

## スコープ外（後回し） <!-- dl-4reetf -->

- 公式 homebrew-core への submission
- Intel Mac 向けの Bottle 生成（ソースビルドは維持）
- Linuxbrew 対応
- 公式の専用 tap リポジトリ（`homebrew-doc-db`）の分離
- Docker イメージ配布
- systemd / launchd 自動起動ユニットの同梱

## 未確定事項 <!-- dl-23na1z -->

| ID              | 内容                                                                                                                                                                                                                                                                                                       | 期限         |
| --------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------ |
| ~~INST-TBD-01~~ | ~~tap オーナー名~~ → **確定: `BlueEventHorizon`**（実リポジトリ URL `github.com/BlueEventHorizon/doc-db-mcp-server` に合わせる。tap 名は `blueeventhorizon/doc-db`）。go.mod の module path は `github.com/k2moons/doc-db-mcp-server` だが、これは Go module の internal namespace であり tap 命名とは独立 | **確定**     |
| INST-TBD-02     | `--version` 以外の test 項目を追加するか（例: `doc-db --check-config` のような設定ファイル検証サブコマンド）                                                                                                                                                                                               | 設計書で検討 |

## 変更履歴 <!-- dl-z5zmkz -->

| 日付       | 変更者  | 内容                                                                                                                                                                                                                                                                                                               |
| ---------- | ------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| 2026-06-25 | k2moons | 初版作成（Swift-Selena プロジェクトの Homebrew インストール仕組みを参考）                                                                                                                                                                                                                                          |
| 2026-06-25 | k2moons | レビュー対応: VER-02 を ldflags 方式に確定（Go embed 制約）・VER-03 で `--version` 早期終了を要件化・VER-06 で tag 形式を `v{version}` に統一・GUI-02/03 を HTTP transport 登録形式に修正・GUI-04 で yaml.example の Formula 同梱を明文化                                                                          |
| 2026-06-26 | k2moons | レビュー対応: VER-03 `--version` 早期終了を `cmd/docdb/main.go` で実装（`make build` 経由で ldflags 値が注入されることを検証済み）。FNC-101〜104 のうち Formula・yaml.example・verify スクリプト本体は未実装のため、READMEを「現状/設計済み・未実装」表記に変更し設計と実装の乖離を明示（DES-002 §9 実装状況参照） |
| 2026-12-17 | AI      | PRE-04・FML-01・FML-07: Apple Silicon 向け Bottle 配布とソースビルドへのフォールバックを規定。                                                                                                                                                                                                                     |
