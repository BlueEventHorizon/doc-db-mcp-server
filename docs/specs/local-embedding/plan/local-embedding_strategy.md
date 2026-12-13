# local-embedding 実装戦略

対象: [APP-004](../requirements/APP-004_local_embedding_spec.md)（差分開発型）・[DES-004](../design/DES-004_local_inference_design.md)（差分開発型）・[GLS-001](../glossary/GLS-001_local_embedding_glossary.md)

## 前提: 既存実装の状態

突き合わせた既存実装は、2 層になっている。

- **コミット済み（`97ae08a`）**: OpenAI だけの実装。`rust/network.rs` の `OpenAi::new` が API キーを必須にし（PRE-01）、疎通を確かめずに起動する（DES-001 §10）
- **未コミットの試作（作業ツリー）**: `rust/config.rs`・`main.rs`・`network.rs`・`schema.sql`・`search.rs`・`server.rs`・`store.rs`・`tests.rs`・`tests/ambiguity.rs`・`tests/coverage3.rs`・`tests/spec.rs` の変更と、新規の `rust/tests/local.rs`。コメントが DES-004 の節を参照し、構造は DES-004 §3 のクラス定義（`Inference`・`Selection`・`Embedder`・`Reranker`・`LoopbackDns`・`model_identity`）と一致する

**本戦略は、試作を土台にする。** 試作は同じ設計から作られ、§3 の責務分割をすでに満たしており、作り直す理由がない。

- 試作はビルドでき、`cargo test` は 201 件すべて通る（2026-12-10 に確認）。`make spec-matrix-check` も通る
- 試作が変更した既存テスト（`tests/spec.rs`・`tests/ambiguity.rs`・`tests/coverage3.rs`）が、何をどう変えたかは読んでいない。フェーズ 1 の最初の検証点で確かめる

### 2026-12-13 時点の進み具合（本戦略の見直し）

以下の「既存実装との不一致」の表は、策定の時点（2026-12-10）の食い違いである。その後の状態は次のとおり（タスク単位の状態の正本は計画書）。

- **フェーズ 1・2 は完了**。試作は `3abaa64` でコミットされ、Rust の本体の表の各行は `8ff9617`〜`f5ba359` で是正された（S1e の接続先検査・OpenAI の原因の報告・`embed_documents` への分割の移動・旧名 `OpenAi` の削除・`activate_local` の廃止・待受の順序・`warnings` の先頭・テストの追加）。`doc-db.yaml.example` は `8ec9f32` で `provider` / `local` の節を加え、冒頭のコメントも CFG-401・CFG-403 に合わせた。3 つの script と `run_eval.py --provider` は作成済み。実物のローカル推論サーバーでの確認（フェーズ 1 の検証ポイント 5）は `a941dc9` で完了
- **フェーズ 2 の最後（利用者の測定の取り込み）が作業中**。2026-12-13 に、利用者の判断で TBD-401（必要なメモリ 32GB）・TBD-403（指紋の許容差 0.999）が確定し、ENV-403 がリリースの条件から外れた（APP-004・DES-004 §6.4・§6.9。作業ツリーで改訂済み・未コミット）。コード側の追随も作業ツリーにある（未コミット）: `check_local_env.py` の `REQUIRED_MEMORY_BYTES = 32 * 1024**3` と、その境界のテスト、`measure_fingerprint.py` の回数の要求を `local` だけにする変更、`store.rs` の `FINGERPRINT_MIN_SIMILARITY` のコメント（値 0.999 は変えない）、`tests/local.rs::fingerprint_tolerance_boundary_is_0_999`。これらをまとめてコミットし、`make test`・`make test-scripts` が緑であることを確かめた時点で、フェーズ 2 を閉じる
- **フェーズ 3 は未着手**。`Formula/doc-db.rb` は `test` がダミーの API キーで起動し、`caveats` の手順 2 が API キーを必須として案内したまま（いずれも食い違いの表のとおり）。`CHANGELOG.md` の `[Unreleased]` は空

## 既存実装との不一致

「既存実装」の列の（試作）は未コミットの試作を、（既存）はコミット済みのコードを指す。試作で設計どおりに実装済みのもの（設定の節・接頭辞・`model_identity` の照合・結果の `provider`・切り替えの警告・RR-405 の予備・`EMBEDDING_FAILED` の文言・`ApiStatus` の文言など）は、表に載せない。

### Rust の本体

| 既存実装                                                                                                                          | 新仕様との食い違い                                                                                                                                                                                                                                                                                                                                                                                                                   | 処置                                                                                                 |
| --------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------- |
| （試作）`network.rs` `select_with` の `openai` 経路（明示、または `auto` で合格）                                                 | `local.rerank_base_url` を明示して予備の cross-encoder を作るとき、起動時に接続先検査（M-7。名前を解決して全アドレスが loopback）を通す（DES-004 §4.1・§6.5）。試作は `config.rs` の `loopback_url_shape`（IP の literal だけを見る）しか通さず、名前を起動時に検査しない                                                                                                                                                            | 修正                                                                                                 |
| （試作）`network.rs` `select_local` の失敗の報告                                                                                  | `auto` で OpenAI が不合格の後に `local` も使えないとき、OpenAI の原因も並べて報告する（DES-004 §6.3）。試作は `local` の失敗の文脈だけを付け、OpenAI の原因はエラーに載らない（`reason` の文字列にだけ残る）                                                                                                                                                                                                                         | 修正                                                                                                 |
| （試作）`server.rs` の `embed_chunks` 相当（`input.chunks(batch_size)` で server が分割）                                         | 1 回の件数ずつに分ける（M-17）・失敗した batch の位置と原因を返す（M-12）のは推論窓口の `embed_documents` の責務。試作は分割を server が持ち、窓口のメソッド名も `embed`（設計は `embed_documents`）                                                                                                                                                                                                                                 | 修正（分割と失敗位置の返却を `Inference::embed_documents` へ移す。server は受け取って保存する）      |
| （試作）`network.rs` `pub type OpenAi = Inference;`・`server.rs` の `State.openai`・`Server::with_openai`                         | 旧名を残す別名。外部の呼び出し側は無い（Rust の crate 内だけ）。旧名が残ると、次の実装者が OpenAI 専用の窓口と読み違える（additive_development_spec §3.1）                                                                                                                                                                                                                                                                           | 削除（別名を消し、名前を `Inference` / `inference` に揃える）                                        |
| （試作）`config.rs` `Config::activate_local`                                                                                      | `local` を選んだとき、`embedding.*`（`openai` の値。CFG-403）と `server.db_path` を `local` の値で上書きする。M-19 は「選んだ provider と設定から DB のパスを決める」で、`openai` の値を書き換えることは求めていない。起動後のログ（`with_openai` の `embedding_model`）も `openai` の名前で `local` の値を出す                                                                                                                      | 修正（DB のパスと次元数を、選んだ provider から導いて `Store::open` に渡す。設定の値は書き換えない） |
| （試作）`main.rs` の起動の順序（`TcpListener::bind` を `Server::start` の前に行う）                                               | 待受は、provider の決定とモデルの識別子の照合の後に始める（DES-004 S1・§4.1・M-16）。試作は先に待受を始めるので、照合に失敗する起動でも一時的にポートが開く。待受が遅れると、`scripts/doc_db_server.sh` の 10 秒の待ちが足りなくなる                                                                                                                                                                                                 | 修正（順序を設計に合わせ、`doc_db_server.sh` の待ち時間を動作テストの最長より長くする）              |
| （試作）`server.rs` の `query` の `warnings`（切り替えの警告の後に `TouchKey failed` を先頭へ入れる）                             | 理由が `probe_failed` のとき、切り替えの警告を `warnings` の先頭に置く（DES-004 §6.6）。試作は、最終アクセス時刻の更新に失敗すると、その警告が先頭を取る                                                                                                                                                                                                                                                                             | 修正（切り替えの警告を最後に先頭へ入れる）                                                           |
| （試作）`server.rs` の `embed_texts` のコメント「100 件ずつ」・`store.rs` の `FINGERPRINT_MIN_SIMILARITY` のコメント              | 件数は provider ごと（M-17）。0.999 は測定に基づかない暫定の値（TBD-403）で、コメントは根拠があるように読める                                                                                                                                                                                                                                                                                                                        | 修正（コメントを事実に合わせる）                                                                     |
| （既存）`rust/tests/spec.rs::api_key_is_required_at_startup_with_the_documented_fallback` ほか、起動に API キーを前提とするテスト | PRE-01 は PRE-401 に置き換わった。`auto` ではキーが無くても `local` で起動する。試作がこのファイルを変更済みだが、内容は未確認                                                                                                                                                                                                                                                                                                       | 修正（PRE-401・PRV-04 の意味で確かめる形に。試作の変更を確認して足りなければ直す）                   |
| （既存）`tests/spec.rs` の設定の必須項目のテスト（`config_requires_every_section_except_log_and_trash` など）                     | CFG-03 の必須項目は CFG-401・CFG-403 で変わった（`embedding` / `rerank` の節と項目が省略可、`provider` / `local` は省略可）。試作の変更内容は未確認                                                                                                                                                                                                                                                                                  | 修正                                                                                                 |
| （既存）`tests/coverage3.rs` の子プロセスでの起動（GC-03 のログの順序）                                                           | 起動に[動作テスト]が入った。OpenAI の mock かローカル推論サーバーの stub が無いと、起動を中止する。試作が変更済みだが内容は未確認                                                                                                                                                                                                                                                                                                    | 修正（確認のみで済む可能性がある）                                                                   |
| （試作・未実装）テストの不足                                                                                                      | 試作の `tests/local.rs` に無い: S1e（`openai` で予備の接続先を明示し、名前が loopback 以外）・CFG-402（新しい節を書かない既存の設定ファイルで起動できる）・PDB-03（provider ごとの DB の中で DIF-02 が保たれる）・M-19 の同じパスの拒否・EMB-407 を既存の DB で記録・PRV-06 のログ（INFO / 切り替え時 WARN）・INS-402（`--show-config` が接続しない）・ERR-401（`local` で `EMBEDDING_FAILED` の識別子・`http_status` が変わらない） | 新規作成                                                                                             |

### 配布・設定のサンプル・文書

| 既存実装                                       | 新仕様との食い違い                                                                                                                                                                                                                                                | 処置     |
| ---------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------- |
| （既存）`doc-db.yaml.example`                  | `provider` と `local` の節が無い（DES-004 §6.1・§6.9。既存の節は変えない）。冒頭のコメントの「原則として全項目必須」も CFG-401・CFG-403 と食い違う                                                                                                                | 修正     |
| （既存）`Formula/doc-db.rb` の `test`          | ダミーの API キーで起動する。試作の起動では、既定の `auto` が OpenAI の[動作テスト]に不合格 → `local` → 接続できず起動を中止し、test が落ちる。INS-403 は、Ruby の `TCPServer` で `/v1/embeddings` の stub（768 次元）を立て、`provider.select: local` で起動する | 修正     |
| （既存）`Formula/doc-db.rb` の `caveats`       | 手順 2 が OpenAI API キーを必須として案内する。INS-401 の項目（provider の決め方・キーは任意・準備の手順とローカル推論サーバーの起動・ENV-401 の動作環境）に置き換え、GUI-01〜04 の項目は残す                                                                     | 修正     |
| （既存）`README.md`                            | ENV-401 の動作環境（macOS・Apple Silicon、必要なメモリ）と、`local` の使い方が無い。必要なメモリの値は TBD-401 の確定後                                                                                                                                           | 修正     |
| （既存）`scripts/eval/run_eval.py`             | `--provider openai\|local` が無い。API キーを無条件に要求して子へ渡し、設定の `provider.select` を書かない（M-20・M-21）。試作の既定 `auto` では、キーの状態で provider が変わり、評価の対象が定まらない                                                          | 修正     |
| （なし）`scripts/local/provision_models.py`    | 準備の手順（PRP-01〜05。DES-004 §4.4・§6.9）                                                                                                                                                                                                                      | 新規作成 |
| （なし）`scripts/local/check_local_env.py`     | 動作環境の確認（ENV-402。DES-004 §4.5・§6.9）                                                                                                                                                                                                                     | 新規作成 |
| （なし）`scripts/local/measure_fingerprint.py` | 指紋の許容差の測定（TBD-403。DES-004 §6.9）                                                                                                                                                                                                                       | 新規作成 |
| （既存）`Makefile` の `test-scripts`           | 上の 3 つの script の回帰テストを含まない（既存の script はここで確かめている）                                                                                                                                                                                   | 修正     |
| （既存）`CHANGELOG.md` の `[Unreleased]`       | 起動の挙動の変化（[動作テスト]、`auto` の切り替え、API キーが任意になる）と、設定の追加が記録されていない                                                                                                                                                         | 修正     |

### 既存と共存できてしまう変化（見落としやすいもの）

衝突として現れず、旧い前提のまま残りうるもの。各フェーズの検証点で、明示して確かめる。

- **起動が速いという前提**: 旧は疎通を確かめず即座に起動した。新は[動作テスト]（1 回の制限 10 秒 × 3 回 + 待ち 3 秒）を行い、`auto` の切り替えではさらに `local` の[動作テスト]が続く。起動を待つ側（Formula の `test` の 10 秒の待ち、`run_eval.py` の 30 秒の待ち、`tests/coverage3.rs` の子プロセス、LaunchAgent の `scripts/doc_db_server.sh`）の待ち時間が足りるかを確かめる
- **ネットワークの準備前の起動**: ログイン直後の LaunchAgent など、ネットワークが使えない時点で `auto` で起動すると、OpenAI が不合格になり `local` へ切り替わる（PRV-02 のとおりで、PRV-07 が警告する）。挙動としては要件どおりだが、旧では起こらなかった。README の常駐の案内（`docs/doc-db-mac-autostart.md` を含む）で、`openai` を明示する選択肢を案内するかを、フェーズ 3 で確かめる
- **`--show-config` の出力の行**: 旧の `embedding.model:` の行が `openai.model:` などに変わった（試作）。出力を読む側（`Makefile` の `show-log` は `log.path:` だけを読むので影響なし。`scripts/doc_db_server.sh` は `server.port:` と `provider.probe_timeout_seconds:` の行だけを読み、後者は `f5ba359` で待ち時間の算出に加えた）。フェーズ 3 で `--show-config` の行に依存する案内（README・常駐の案内）が新しい行名に合っているかを確かめる
- **`EMBEDDING_FAILED` の意味**: 識別子・`data.code`・`http_status` は変えず、文言だけが「選んだ provider から」に変わる（ERR-401）。doc-link など識別子で分岐する呼び出し側に影響しないことを、CMP-01 の互換テスト（DES-001 §11.1 の対応表で CMP-01 に対応づくテスト）が緑のままであることで確かめる
- **既存の DB への最初の起動**: `model_identity` の記録が無い既存の DB は、最初の起動で現在の識別子を記録する（EMB-407）。以後、設定の `embedding.model` を変えると起動を中止するようになる（旧は次元数が同じなら黙って起動した）

**方針**:

- Rust の本体は、試作を設計に合わせて直す。新規に作り直さない（構造が設計と一致しているため）。食い違いは、起動時の検査の抜け（S1e）・報告の抜け・責務の置き場所（分割・設定の書き換え）・旧名の残存で、いずれも局所的に直せる
- 配布物（Formula・設定のサンプル・README）は、試作の起動の挙動に追随していない。とくに Formula の `test` は、試作のままでは落ちる。Rust の本体と同じ版で出す
- 準備・環境確認・指紋の測定の 3 つの script は、受け皿が無いので新規に作る。これらはリリースの判断（計画の時点の見込みは ENV-403・TBD-401・TBD-403。ENV-403 は 2026-12-13 にリリースの条件から外した）の材料を作る道具なので、配布物より先に作る（後述のフェーズの順序）
- 旧仕様の文書（APP-001・APP-002・DES-001・DES-002）は書き換えない（additive_development_spec §3）。DES-001 §11.1 の対応表も同じ扱いにする（下記「要件とテストの対応」）

**依存により残す旧実装**: なし。旧の `OpenAi::new`（API キー必須で起動）に、本 feature の外から依存するものは無い。外部の呼び出し側（doc-link・同梱 SKILL）は MCP の契約だけに依存し、CMP-401 がそれを保つ。比較用の Go 実装はスコープ外で、触れない。

### 要件とテストの対応（利用者と合意済み、2026-12-10）

- **要件・テストの対応表（VER-02）の扱い**: `scripts/spec_test_matrix.py` は APP-001 だけを読み、表を DES-001 §11.1 に書く。要件表にない ID のうち、表の末尾に載せるのは `FNC-*` だけで、それ以外（APP-004 の `PRV-401` など）は表に現れない（同 script の 210〜213 行。試作の `tests/local.rs` は APP-004 の ID をすでに書いており、`make spec-matrix-check` は通る）。この feature の期間の、APP-004 の要件とテストの対応は、計画書に持つ。要件の追跡表（`requirements_traceability`・`design_traceability`）で要件とタスクを結び、各タスクの受け入れ基準に、確かめるテストを書く。テストのコメントには、既存の規約どおり APP-004 の要件 ID も書く（表には出ないが、マージの後に表へ入る）。`make spec-matrix`（書き込み）は実装の期間中に実行しない。DES-001 §11.1 の表は、仕様のマージ（`/forge:merge-specs`）で APP-004 の要件が APP-001 に入った後に作り直す

## アプローチ

**選択**: リスク駆動 ＋ ボトムアップ（試作の検証と是正を最初に置き、その上に測定の道具、最後に配布物を積む）

**根拠**:

- **最大の不確実性は、コードの外にある**。リリースの可否は、搭載メモリの少ない Mac での合格（ENV-403）・必要なメモリの値（TBD-401）・指紋の許容差（TBD-403）で決まる、と計画の時点では見込んだ（2026-12-13 の決定: TBD-401 は 32GB、TBD-403 は 0.999 で確定し、ENV-403 は確かめる端末が無いためリリースの条件から外した。いずれも利用者の判断。APP-004・DES-004 §6.4・§6.9）。どれも利用者の測定・評価が要り、測定の結果によっては、起動の方法（`--max-batch-tokens`）や許容差の変更が設計へ戻る。だから、測定の道具（`check_local_env.py`・`measure_fingerprint.py`・`provision_models.py`・`run_eval.py --provider`）を、配布物より先に作り、利用者が早く測れるようにする
- **実物のローカル推論サーバーとの適合は、テストの stub では確かめられない**。試作のテストは axum の stub を相手にしており、実物（Text Embeddings Inference 1.10.0）が、送る要求（`/v1/embeddings` の `encoding_format`、`/rerank` の `raw_scores: false`・`truncate: true`）を受け付け、想定の形で返すかは、stub では分からない。これをフェーズ 1 の検証点に置く
- **依存の向きは一方向で浅い**（DES-004 §3: 決め方係 → 埋め込み係・並べ替え係・接続先検査、照合係 → Store）。Rust の本体が先に固まらないと、script（doc-db を起動して測る `run_eval.py`）も Formula の `test`（doc-db を `local` で起動する）も確かめられない。だからボトムアップで本体から積む
- スケルトン先行は採らない。全層はすでに試作で通っており、早く通すことの価値は残っていない

## フェーズ

### フェーズ 1: Rust の本体を設計に合わせて固める

- **目標**: 試作を土台に、`cargo test` が緑で、起動（S1〜S1e）・登録と検索（S2〜S4a）・引数（S5）が DES-004 のとおりに動く。実物のローカル推論サーバーを相手に、`local` で登録と `mode=all` / `rerank` の検索が通る
- **スコープ**:
  - 「既存実装との不一致」の Rust の本体の表のすべて（DES-004 §3・§4.1〜§4.3・§5.2 の M-1〜M-9・M-12〜M-19、§6.1〜§6.8）
  - `doc-db.yaml.example` への `provider` / `local` の節の追加（DES-004 §6.1・§6.9。テストが `include_bytes!` でこのファイルを読むため、本体と同じフェーズで直す）
- **検証ポイント**:
  1. **最初に（是正の前に）**: 試作が変更した既存テスト 3 ファイルの差分を読み、旧の要件のテストを消していないか（置き換え先の要件で確かめ直しているか）を確かめる。ここで落ちるものがあれば、是正の前に原因を確定させる
  2. DIF-02 の不変条件の 3 テスト（CLAUDE.md の列挙。Rust 版の対応は `tests/coverage.rs::identical_content_is_embedded_once_per_key_and_path` ほか）と、CMP-01 の互換テスト（DES-001 §11.1 の対応表で CMP-01 に対応づくもの）が緑。これに加え、PDB-03（`local` の DB の中で DIF-02）のテストが緑
  3. 不一致の表の「新規作成」のテストがすべて緑。とくに S1e（`openai` で予備の接続先の名前が loopback 以外 → 起動を中止）と、CFG-402（新しい節の無い設定で、従来どおり起動できる）
  4. `dprint fmt` の後に差分が出ない
  5. **実物での確認（利用者が実行。サーバーの起動は利用者が行う）**: 利用者が起動した Embedding と Rerank のローカル推論サーバーに対して、`provider.select: local` で doc-db を起動し、`sync_documents` → `query`（`mode=all` と `mode=rerank`）が成功し、`warnings` に Rerank の失敗が出ないこと。`provider.select: auto` で API キーを無効にして起動し、WARN のログと、検索の `warnings` の先頭に切り替えの警告が出ること

### フェーズ 2: 測定の道具（リリースの判断の材料を作る）

- **目標**: 利用者が、準備の手順でモデルを取得・照合し（PRP-01〜04）、自分の端末で動作環境を確かめ（ENV-402）、指紋の揺れを測り（TBD-403）、provider を指定して評価を再実行できる（QLT-403）
- **スコープ**:
  - `scripts/local/provision_models.py`（DES-004 §4.4・§6.9・M-10）
  - `scripts/local/check_local_env.py`（DES-004 §4.5・§6.9・M-11）
  - `scripts/local/measure_fingerprint.py`（DES-004 §6.9）
  - `scripts/eval/run_eval.py` の `--provider`（DES-004 §4.6・§6.10・M-20・M-21）
  - 上記の回帰テストと、`Makefile` の `test-scripts` への追加（いずれも Python の標準ライブラリだけ。PRP-04・プロジェクトの方針）
- **検証ポイント**:
  1. **最初の 1 本（`provision_models.py`）ができた時点で**: loopback に立てた Hub の stub を相手に、`verify` と `download` の両方で、ハッシュの一致・不一致・取得の失敗・一覧に無いファイル・一致するファイルを取得し直さないこと・一致しない `.part` を正式な名前で置かないことを、回帰テストで確かめる。続く 2 本を作る前に、この stub の作りを固める（3 本とも loopback の stub で確かめる形をそろえる）
  2. `check_local_env.py` は、ローカル推論サーバーの代わりに起動する stub で、合否の判定（DES-004 §6.9 の (1)〜(4)。(4) は必要なメモリ 32GB と比べ、値を未設定にしたときは「未確定」）・600 秒の打ち切り・2 つのサーバーを必ず止めることを確かめる。外部へ何も送らないこと（接続先が loopback だけ）を確かめる
  3. `run_eval.py --provider local` は API キーを求めず子へ渡さない、`--provider openai`（省略時）は従来どおり、終了コード 0・1・2 が保たれることを確かめる
  4. `make test-scripts` が緑
  5. **利用者の測定（フェーズ 3 の前提）**: (a) `provision_models.py download` / `verify` を実際の Hugging Face Hub に対して実行する。(b) `measure_fingerprint.py` を `local`（ローカル推論サーバーを起動し直して 3 回以上）と `openai`（API キーが使えるうちに、時間をおいて 3 回以上）で実行し、許容差を決める（TBD-403）。(c) 搭載メモリの少ない Mac（16GB か 32GB）で `check_local_env.py` を実行する（ENV-403・TBD-401）。(d) `run_eval.py --provider local` で QLT-401・QLT-402 を満たす（`openai` の値は物差しで、APP-004 QLT-401 の測定値を使う。評価セットを変えたときだけ、API キーが使える間に測り直す）。測定の結果は、DES-004 §6.4・§8 と APP-004 の TBD に反映する（設計の変更であり、本戦略の外。結果によっては起動の方法を変える設計の見直しになる）。**実施の結果（2026-12-13）**: (a)・(d) は合格。(b) は `local` を 3 回・`openai` を 1 回測り、どちらも最小値 1.0 で、0.999 で確定した（`openai` の 2・3 回目は利用者の判断で行わない）。(c) は確かめる端末が無く、行わない（利用者の判断で ENV-403 をリリースの条件から外し、必要なメモリは 32GB とした）

### フェーズ 3: 配布物とリリースの前の確認

- **目標**: `brew test` が API キーにもローカル推論サーバーにも依存せず通り（INS-403）、caveats と README が INS-401・ENV-401 のとおりに案内し、リリースの条件（QLT-401 と、TBD-401・TBD-403 の確定）がそろう（ENV-403 はリリースの条件にしない。APP-004）
- **スコープ**:
  - `Formula/doc-db.rb` の `test`（INS-403。DES-002 §7.1 の 2 つの確認を残す）と `caveats`（INS-401。GUI-01〜04 の項目を残す）（DES-004 §6.9）
  - `README.md` の動作環境・`local` の使い方（ENV-401。必要なメモリは 32GB で、利用者の判断の値。64GB の Mac だけで実測し、それより少ない Mac では確かめていないことを併記する）。常駐の案内（`docs/doc-db-mac-autostart.md`）が「既存と共存できてしまう変化」の起動の変化に追随しているかの確認
  - `doc-db.yaml.example` のコメント（フェーズ 1 で節と冒頭のコメントを直し済み。README・caveats と案内の言い回しがそろっているかの見直しだけが残る）
  - `CHANGELOG.md` の `[Unreleased]`。記録すること: 起動の挙動の変化（[動作テスト]・`auto` の切り替え・API キーが任意）、設定の追加（`provider` / `local`）、`local` の DB が別のファイルになること、既存の DB に最初の起動で[モデルの識別子]が記録され以後 `embedding.model` を変えると起動を中止すること（EMB-407）、検索結果の `provider` の追加（CMP-401）、準備・環境確認・測定の script と `run_eval.py --provider`
  - `CLAUDE.md`・`docs/AI_INTEGRATION_GUIDE.md`・同梱 SKILL（`.claude/skills/*`）の、OpenAI を前提にした記述（API キーを必須とする説明・課金の理由づけ）を、provider の選択に合わせる（利用者が承認済みの範囲。`docdb_client.py` の 8 つのコピーは同じ内容に保つ）。旧仕様の要件定義書・設計書（APP-001・APP-002・DES-001・DES-002）は、これらと違って書き換えない（additive_development_spec §3。merge で扱う）
  - 確定した値の反映は、フェーズ 2 の最後で済む（上記「2026-12-13 時点の進み具合」）。`rerank.model` の既定は、RR-401 で現行の `gpt-4o-mini` のまま変えないと決まったので、反映するものは無い
- **検証ポイント**:
  1. url を作業ツリーの commit に向けた検証用の Formula（`.temp/` に置き、commit しない）で `brew install --build-from-source` と `brew test` が通る（本物の Formula は tag が v0.5.3 のままで、新しい設定を受け付けない版をビルドするため）。`test` が、OpenAI へもローカル推論サーバーへも接続しない（stub だけ）ことを確かめる
  2. `make verify-version` が全 ok（版の更新は、本 feature の外のリリースの手順で行う）
  3. `make test`・`make test-scripts`・`make eval`（`--provider local`）がすべて合格
  4. リリースの条件の確認: QLT-401 を `local` で満たした記録（`openai` の物差しは APP-004 の測定値）、TBD-401・TBD-403 が APP-004・DES-004 で確定していること。1 つでも欠ければリリースしない（APP-004 QLT-401）。ENV-403 は、32GB の Mac で確かめていないことを記録の場所とともに報告する（リリースの条件ではない。APP-004 ENV-403）

## リスクと対策

| リスク                                                                                                                                                                        | 影響度 | 対策（どのフェーズで潰すか）                                                                                                                                                                                                                                                                                                                                    |
| ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 試作の既存テストの変更が、旧の要件の確認を黙って消している（置き換えではなく削除）                                                                                            | 高     | フェーズ 1 の検証ポイント 1 で、3 ファイルの差分を読み、置き換え先の要件（PRE-401・CFG-401・CFG-403 など）で確かめ直していることを確認する                                                                                                                                                                                                                      |
| 搭載メモリの少ない Mac で ENV-403 に合格しない（Embedding のサーバーの起動のピークが 53〜56GB の測定がある）                                                                  | 高     | フェーズ 2 で `check_local_env.py` と `provision_models.py` を先に作り、利用者が早く測れるようにする。不合格なら、`--max-batch-tokens` などの起動の方法を、設計の見直しとして検討する（TBD-401）。**結果**: 確かめる端末が無く、必要なメモリを 32GB とし、ENV-403 をリリースの条件から外した（利用者の判断）。32GB の Mac での結果が得られたら ENV-401 を見直す |
| 実物のローカル推論サーバーが、送る要求の形（`encoding_format`・`raw_scores`・`truncate`）を受け付けない、または応答の形が違う                                                 | 高     | フェーズ 1 の検証ポイント 5 で、実物を相手に確かめる（stub のテストでは分からない）                                                                                                                                                                                                                                                                             |
| 指紋の許容差 0.999 が、同じモデルの揺れで起動を中止させる（計画の時点では測定に基づかない値だった）                                                                           | 中     | フェーズ 2 の `measure_fingerprint.py` で測り、フェーズ 3 で値を反映する。**結果**: 同じモデルの類似度は起動し直しても 1.0 で、0.999 で確定した（DES-004 §6.4）                                                                                                                                                                                                 |
| Formula の `test` が、試作の起動の挙動（`auto` の[動作テスト]）で落ちる                                                                                                       | 中     | フェーズ 3 で INS-403 の stub に置き換える。リリースは Rust の本体と同じ版で行う（片方だけを出さない）                                                                                                                                                                                                                                                          |
| 起動が遅くなり、起動を待つ側（Formula の 10 秒、`run_eval.py` の 30 秒、LaunchAgent）が先に諦める                                                                             | 中     | フェーズ 1 でテストの子プロセス、フェーズ 2 で `run_eval.py`、フェーズ 3 で Formula と常駐の案内の待ち時間を、それぞれ確かめる                                                                                                                                                                                                                                  |
| `openai` の DB と `local` の DB の取り違え（provider ごとに DB を分ける PDB-01 が崩れ、次元数の違うベクトルが混ざる）                                                         | 中     | フェーズ 1 で `activate_local` の設定の書き換えをやめ、DB のパスと次元数を選んだ provider から導く。M-19 の同じパスの拒否と、PDB-03 のテストを足す                                                                                                                                                                                                              |
| 要件・テストの対応が、実装の期間中に DES-001 §11.1 の表に現れない                                                                                                             | 低     | 「要件とテストの対応」のとおり、対応は計画書に持つ。表はマージの後に作り直す                                                                                                                                                                                                                                                                                    |
| 実装の作業場所: additive_development_spec §3.2 は、本流から隔離した作業コピーでの実装を求める。試作は、このリポジトリの作業ツリー（`feature/local-embedding` ブランチ）にある | 低     | 本流（`main`・`develop`）ではないブランチなので、隔離の要件は満たしていると判断する。同じ作業ツリーで別の作業（リリースの手順など）を行う場合は、worktree に分ける                                                                                                                                                                                              |
