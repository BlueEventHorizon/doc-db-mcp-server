# 引き継ぎ: local-embedding（Embedding と Rerank をローカル推論サーバーへ移す）

次にこの作業を続ける AI への引き継ぎの入口。2026-12-13 時点で更新（初版は 2026-12-12）。

> このファイルと `handoff/` は作業の引き継ぎのための一時の資料である。main へ merge する前に削除する（§7）。

## 1. 目的と決定済みの事項

- **背景**: doc-db の Embedding と Rerank は OpenAI API を使っていたが、その API キーの支払い元が近く使えなくなる。利用者の要求は「セキュアで高品質」
- **方針（決定済み）**: ローカルで動く Hugging Face Text Embeddings Inference（TEI 1.10.0、以下「ローカル推論サーバー」）を使う。OpenAI の経路も残す
  - Embedding: `cl-nagoya/ruri-v3-310m`、revision `18b60fb8c2b9df296fb4212bb7d23ef94e579cd3`、768 次元、接頭辞は検索の文 `検索クエリ: `・文書 `検索文書: `
  - Rerank: `cl-nagoya/ruri-v3-reranker-310m`、revision `bb46934ee9ed09f850b9fcff17501b3ef7ddb2b3`
  - OpenAI 側の Rerank は gpt-4o-mini のまま
  - `provider.select` は `openai` / `local` / `auto`
- **進め方**: forge の差分開発（feature `local-embedding`、branch `feature/local-embedding`）。start-implement → 利用者の測定 → `/forge:merge-specs` → リリース
- 現在の版: `VERSION` を見る（この時点は 0.5.3。リリースは Breaking のため minor の bump の予定）

## 2. 読む文書（正本）

| 文書                                                                                          | 内容                                                                                |
| --------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------- |
| [CLAUDE.md](CLAUDE.md)                                                                        | プロジェクトの規則・リリースの段階（フェーズ 0〜6）                                 |
| [APP-004 要件定義書](docs/specs/local-embedding/requirements/APP-004_local_embedding_spec.md) | この feature の要件。未決事項は無い（TBD-401・TBD-403 は 2026-12-13 に確定）        |
| [DES-004 設計書](docs/specs/local-embedding/design/DES-004_local_inference_design.md)         | 設計。§6.9（準備・動作環境・指紋）、§6.10（評価）、§5 の契約 M-01〜M-21             |
| [GLS-001 用語集](docs/specs/local-embedding/glossary/GLS-001_local_embedding_glossary.md)     | `[用語]` の定義。日常の意味で読まない                                               |
| [計画書](docs/specs/local-embedding/plan/local-embedding_plan.json)                           | タスクの状態。**状態は forge の script でだけ変える**（手で編集しない）             |
| [実装戦略書](docs/specs/local-embedding/plan/local-embedding_strategy.md)                     | フェーズ分割・リスク                                                                |
| 既存の仕様: [APP-001](docs/specs/base/requirements/) / [DES-001](docs/specs/base/design/)     | merge-specs で APP-004・DES-004 を反映する先                                        |
| [scripts/eval/BASELINE.md](scripts/eval/BASELINE.md)                                          | 評価の基準値。「コーパスの固定」節が現在の基準値（固定したコミット `1b20e33`）      |
| [scripts/local/](scripts/local/)                                                              | `provision_models.py`（取得と照合）・`check_local_env.py`・`measure_fingerprint.py` |
| [handoff/local-embedding/measure/PROCEDURE.md](handoff/local-embedding/measure/PROCEDURE.md)  | TASK-014 の測定の手順（(a)〜(d)、§5 のまとめ方）                                    |
| [handoff/local-embedding/verify/PROCEDURE.md](handoff/local-embedding/verify/PROCEDURE.md)    | TASK-008 の実物での確認の手順（完了済み。再実行するときに使う）                     |

## 3. 進み具合

計画書のタスク（2026-12-13 時点）:

| タスク             | 状態        | 内容                                                                                                                              |
| ------------------ | ----------- | --------------------------------------------------------------------------------------------------------------------------------- |
| TASK-001〜013, 020 | completed   | 実装・テスト・準備の script・評価の `--provider`・実物での確認（TASK-008）                                                        |
| TASK-014           | completed   | 測定条件・計画書・レビュー所見を反映（`a22577d`）                                                                                 |
| TASK-015           | in_progress | Formula を更新（`e4985bd`）。隔離 `brew install` と配置済み keg での試験本体は合格。`brew test` は Homebrew の gem 準備で未実行   |
| TASK-016           | pending     | README・常駐手順・設定コメントの変更はコミット済み（`54cb2d9`）。計画上は TASK-015 の完了待ち                                     |
| TASK-017           | pending     | エージェント向け文書はコミット済み（`4ef63e8`）。管理用クライアントだけに従来から専用コマンドがあり、8 本同一の受け入れ基準は未達 |
| TASK-018           | pending     | `[Unreleased]` と移行手順はコミット済み（`a3030c1`）。計画上は依存タスクの完了待ち                                                |
| TASK-019           | pending     | 自動検証を実施。実 TEI での評価の再実行待ち                                                                                       |

TASK-014 の決定の反映は `bda78ad`（`feat(local-embedding): 利用者が決めた必要なメモリ 32GB と指紋の許容差 0.999 を反映し、引き継ぎを更新する`）でコミットした。最新は `git log` で確かめる。

## 4. TASK-014: 測定の結果と残り

### 4.1 済んだ測定（結果は [handoff/local-embedding/measure/results/](handoff/local-embedding/measure/results/)）

| 手順  | 内容                                    | 結果                                                                                                                                  | 記録                                                                             |
| ----- | --------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------- |
| (a)   | 準備の手順を実際の Hub に対して実行     | 合格。空のディレクトリへ 2 モデルを取得（2.4GB）し、全ファイル一致。再実行で取得し直さない（10 ファイルすべて「一致」）               | `provision-download.log`・`provision-verify.log`・`provision-download-again.log` |
| (b-1) | local の指紋の揺れ（起動し直して 3 回） | 3 回 × 20 本、1770 組。コサイン類似度の最小値・平均とも 1.000000000000                                                                | `fingerprint.json`・`fingerprint-report.txt`・`fingerprint-measure.log`          |
| (b-2) | openai の指紋の揺れ                     | 1 回（2026-12-12 12:13 JST）。20 本、190 組で最小値 1.0。2・3 回目は利用者の判断で行わない                                            | 同上                                                                             |
| (d)   | local の検索品質（固定したコーパス）    | 合格。全体 0.97、長文 1.00、短い語 1.00、特殊な語 0.92、英語 0.97、返却チャンク数の平均 22.7（APP-004 QLT-401・QLT-402 の記録と一致） | `eval-local.md` / `.json` / `.log`                                               |
| (c)   | 搭載メモリの少ない Mac                  | 行わない（確かめる端末が無い。利用者の判断）                                                                                          | —                                                                                |

補足:

- `eval-local-1b20e33.*` は固定したコーパスへ直す前に、手作業で `1b20e33` を取り出して測った同じ値（経緯の記録）
- 作業ツリーの文書（33 件）で測ると全体 0.95 になった。これが評価のコーパスを固定した理由（`scripts/eval/BASELINE.md`「コーパスの固定」）
- メモリの測定値（64GB の Mac）: Embedding は待機中 17GB、起動の途中のピーク 53〜56GB。Rerank は待機中 2.6GB（APP-004 ENV-401 に記録済み）

### 4.2 利用者の決定（2026-12-13。forge:consult で 1 件ずつ決めた）

| 事項                           | 決定                                                                                                                                                                                                      |
| ------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| TBD-401 必要なメモリ           | **32GB**。実測は 64GB の Mac だけ（待機中 Embedding 17GB・Rerank 2.6GB）で、それより少ない Mac では確かめていないことを併記する。起動の途中のピーク 53〜56GB はウォームアップの一時的な確保として含めない |
| ENV-403（小さい Mac での合格） | 確かめる端末が無いため、**リリースの条件にしない**。32GB の Mac での結果が得られたら ENV-401 を見直す                                                                                                     |
| TBD-403 指紋の許容差           | **0.999 で確定**（コードの値は変えない）。目的は取り違えの検出で、悪意の検出ではない。照合は起動時 1 回で、動作テストの結果を使うので追加の費用は無い                                                     |
| openai の指紋の 2・3 回目      | **行わない**。許容差は local の 3 回の測定で決めた                                                                                                                                                        |
| メモリを減らす起動の方法       | 効果を確かめていないため要件にしない                                                                                                                                                                      |

### 4.3 TASK-014 を閉じるまでの経緯

決定の反映は `bda78ad`、レビューと計画書の更新は `a22577d` でコミットし、TASK-014 を閉じた。以下は `bda78ad` で変更したもの:

- `docs/specs/local-embedding/requirements/APP-004_local_embedding_spec.md`: EMB-406・ENV-401・ENV-403・未確定事項（「なし」にし、2 つの確定を利用者の判断として記録）
- `docs/specs/local-embedding/design/DES-004_local_inference_design.md`: §6.4（確定の根拠・値の意味・照合の費用）、§6.9（(4) は 32GB、`measure_fingerprint.py` の記述）、M-11、§8（「なし」）
- `rust/store.rs`: `FINGERPRINT_MIN_SIMILARITY` のコメント（確定。別のチップでの揺れは測っていない）
- `rust/tests/local.rs`: `fingerprint_tolerance_boundary_is_0_999`（0.9995 で一致・0.9985 で中止）を追加
- `scripts/local/check_local_env.py`: `REQUIRED_MEMORY_BYTES = 32 * 1024**3`
- `scripts/local/check_local_env_test.py`: 偽の端末の既定を 64GB に、32GB ちょうどで合格・1 バイト不足で不合格・未設定で「未確定」のテスト
- `scripts/local/measure_fingerprint.py` と `_test.py`: 回数の注意は local だけ（openai には出さない）
- `docs/specs/local-embedding/plan/local-embedding_strategy.md`: 決定に合わせた注記と、plan-strategist が加えた「2026-12-13 時点の進み具合」の節（利用者の承認はまだ。下の 2）

確認済み: `cargo test --locked` 全件成功（234 件 + 境界のテスト）、`make test-scripts` 成功、`dprint check` 成功。

`bda78ad` の時点で残っていた作業（以下は履歴であり、再実行は不要）:

1. **TASK-014 のレビュー**（review_id `345e840e9ddd4517b12dcb2952c74d6a`、ラウンド 3 まで）
   - ラウンド 1〜3 の所見は直した。残りは「計画書（plan.json）が決定と食い違う」（TASK-014 の (b)(c) と受け入れ基準「(a)〜(d) の結果が記録されている」、TASK-019 の「ENV-403 の合格の記録」、要件の対応表の ENV-403 の題名）
   - 「プロジェクトのコーディング規約が無い」所見は対応しない（docs/rules/ が無いことによる。毎ラウンド出る）
   - レビューの保持物は `.temp/` にあり、新しい環境には無い。**新しい環境では新しいレビューを起動する**（`/forge:review --diff --auto`）
2. **計画書の更新**（`/forge:start-plan local-embedding` の更新モード。利用者が「更新する」と承認済み）
   - plan.json は手で編集できない（forge の規則）。正規の経路で、TASK-014 の (b) を「local 3 回・openai 1 回」、(c) を「行わない（利用者の判断）」、受け入れ基準をそれに合わせ、TASK-019 から ENV-403 をリリースの条件から外し、ENV-403 の題名を直す。タスクの状態は引き継ぐ
   - 済み: specs の索引の更新（版 6）と検索、rules の検索（0 件）、plan-strategist による戦略書の更新（Phase 3.3 の `check` は ok。戦略書に「2026-12-13 時点の進み具合」の節が加わった）
   - 次: **Phase 3.4（戦略書を利用者に示して承認を得る）** → Phase 4（候補 JSON → `write_plan.py`）→ Phase 5（`/forge:review --files <plan.json> --auto`）→ specs の索引の更新 → コミット
3. 上の 2 つが済んだら: 最終確認 → `update_plan_status.py --to completed --task TASK-014` → コミット（変更の全体を 1 つ、または「値の反映」と「計画書の更新」の 2 つ）

### 4.4 測定の script を使える状態に戻す（測り直すときだけ）

`handoff/local-embedding/` の script は `.temp/` の下に置かれる前提で書かれている（`summarize.py` は自分の 2 つ上をリポジトリのルートとみなし、既定で `.temp/measure-local/results/` を読む）。`.temp/` は git の管理の外なので、使う前に写し戻す。

```bash
mkdir -p .temp
cp -R handoff/local-embedding/measure .temp/measure-local
cp -R handoff/local-embedding/verify .temp/verify-local
```

- 記録の中の `<REPO>`・`<HOME>` は、前の環境の絶対パスを伏せたもの
- 取得したモデル（2.4GB）は写していない。新しい環境で必要なら `python3 scripts/local/provision_models.py download "$DIR"`（Hub への通信。利用者の承認を得て実行）

## 5. 過去の測定を再現する場合の TEI 手動起動

**常駐のサービスは利用者が起動・停止する。AI は起動しない。完全なコマンドを示すだけにする。** `$DIR` は `provision_models.py download` の保存先。

```bash
# Embedding（port 8080）
HF_HUB_OFFLINE=1 text-embeddings-router \
  --model-id "$DIR/models--cl-nagoya--ruri-v3-310m/snapshots/18b60fb8c2b9df296fb4212bb7d23ef94e579cd3" \
  --hostname 127.0.0.1 --port 8080

# Rerank（port 8081）
HF_HUB_OFFLINE=1 text-embeddings-router \
  --model-id "$DIR/models--cl-nagoya--ruri-v3-reranker-310m/snapshots/bb46934ee9ed09f850b9fcff17501b3ef7ddb2b3" \
  --hostname 127.0.0.1 --port 8081
```

- `--model-id` には取得済みのディレクトリを渡し、Hub を参照させない（PRP-05）
- 指紋の測定（(b-1)）は、1 回ごとに Embedding を止めて起動し直す

## 6. TASK-014 のまとめ方

```bash
python3 .temp/measure-local/summarize.py        # 結果を集計し、TBD-401・TBD-403 の材料を出す
python3 .temp/measure-local/selfcheck_summarize.py   # summarize.py 自身の自己確認（測定ではない）
python3 scripts/local/measure_fingerprint.py report .temp/measure-local/results/fingerprint.json
```

詳細は [measure/PROCEDURE.md](handoff/local-embedding/measure/PROCEDURE.md) の §5。

## 7. リリースまでの残件

- 最初の Homebrew 試験は `homebrew/core` 取得後に Rust の依存解決で中断。続くオフライン試験では、試験用 tap・Git 方式の `file://` ソース・既存 Rust/CMake・隔離 Cargo キャッシュを使い、`brew install --build-from-source --skip-link --ignore-dependencies` が成功。配置済み keg で Formula の test ブロックを隔離 HOME で実行し MCP `initialize` に成功した。`brew test` コマンド自体は、本体の実行前に Homebrew 用の `rubocop-ast` 1.54.0 がキャッシュになく Bundler が終了。試験用 keg と tap は削除済み。最初の試行で取得した `homebrew/core` はそのまま残している。
- doc-db 本体が TEI を起動するようになった。既定のモデル保存先は `~/.doc-db/models/`。一時 HOME と `.temp/measure-local/models` の固定モデルで `scripts/local/smoke_managed_tei.py` を実行し、単独起動・同期・Rerank・停止を確認した。品質評価一式の再実行ではない。§5 の手動起動手順は過去の測定を再現する場合だけ使う。
- APP-001 / DES-001 と APP-002 / DES-002 の整合、設定テスト名の変更・対応表再生成は `2180b83`。APP-004 / DES-004 と用語集、計画一式の後始末および最終索引の更新は未完。評価スクリプトで起動ログを閉じる修正は `ccecbae`。

1. TASK-015〜019 を `/forge:start-implement local-embedding` で順に行う（計画書の依存のとおり。TASK-019 でリリースの前の条件を確かめ、`make eval EVAL_PROVIDER=local` を回す）
   - 利用者の指示: README・CHANGELOG など、やっていないことは全部、急いで行う。推奨案で進める
   - TASK-015 の調査済みの事実:
     - いまの Formula の `test` は、ダミーの API キーで起動している。新しい実装（`auto` で動作テスト）では失敗する見込みなので、必ず直す
     - 準備の script `provision_models.py` を Formula は配布していない。`share/doc-db` に同梱して caveats から案内し、DES-004 §6.9 にもそう書き足す予定
     - caveats の必要なメモリは 32GB。64GB の Mac だけで実測したことを併記する（README と同じ値にする。TASK-016 の受け入れ基準）
   - `make eval EVAL_PROVIDER=local` はローカル推論サーバーが要る。利用者に起動してもらう（§5）
2. `/forge:merge-specs docs/specs/base local-embedding` で APP-004・DES-004 を APP-001・DES-001 へ反映する
   - あわせて、テスト `config_requires_every_section_except_log_and_trash` を、DES-001 の対応表と一緒に改名する（残件）
3. 計画書・実装戦略書・`plan/tasks/` を残すか破棄するかを、利用者に確かめる（3 つは一緒に扱う）
4. **このファイルと `handoff/` を削除する**（main へ入れない）
5. リリース（CLAUDE.md のフェーズ 0〜6。Breaking のため minor の bump。CHANGELOG の `### Breaking` に移行の手順）

## 8. 利用者との作業の約束（前の環境で確立したもの）

- コミットは事前に承認済み。止まらずに進める。**push・merge・PR・tag は、その都度承認を得る**（ただし引き継ぎに要る push は、要ることを自分から言う）
- 外部への通信（OpenAI・Hugging Face Hub）は、実行の前に承認を得る。script が外部へ通信するかは、実行の前にソースで確かめる
- API キーなどの秘密は AI が直接読まない。script に読ませる
- 本番の `~/.doc-db/` に触れない。一時のファイルは `.temp/` か scratchpad
- 常駐サービスは利用者が起動する。コマンドは省略せず完全に示す（「前回のもの」で済ませない）。パスなどは自分で探す
- 各手順の**目的**を説明する。自分で実行できることを利用者に頼まない
- 正しいと確信できる設計書・要件定義書の修正は進めてよい
- 起こりえない経路（狭いタイミング窓など）に時間を使わない。稀でも必ず起こるものは直す
- レビューで「docs/rules/ が無い」だけの所見は、未対応として記録し、聞かずに進む
- 返答は日本語で簡潔に。問いには最初の 1 文で答える。確かめていないことを確かめたように言わない
- **利用者に判断を求める論点が複数あるときは、`/forge:consult` を使い、一覧を示して 1 件ずつ進める**（まとめて何問も書かない）
- 決まらないことを理由に止まり続けない。仮でも決めて進める（利用者の言葉:「わかんないからできないって言ったら、永久にループに回る」）
- Python は標準ライブラリだけ（PyYAML などを足さない）。コミットの前に `dprint fmt`。DIF-02 の不変条件のテストを緑に保つ

## 9. forge の操作の要点

- タスクの状態: `update_plan_status.py --plan-path docs/specs/local-embedding/plan/local-embedding_plan.json --to <状態> --task <ID>`（forge の start-implement の scripts）
- レビュー: `/forge:review`。所見・評価は `body_resolve_findings.py` / `body_resolve_evaluations.py` が返す JSON を読む。次のラウンドが 5 以上になるときは止まって利用者に相談する
- reviewer・evaluator・executor の完了は通知で待つ（`ScheduleWakeup` で待たない）
