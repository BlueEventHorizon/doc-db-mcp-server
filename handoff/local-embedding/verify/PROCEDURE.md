# TASK-008 実物のローカル推論サーバーでの登録と検索の確認の手順

実装戦略書 フェーズ 1 の検証ポイント 5。対応する要件: APP-004 EMB-402（主）・EMB-403・RR-401・PRV-02・PRV-07・EXT-402・PRP-05。

- ローカル推論サーバーの起動と停止は**利用者**が行う（AI は起動しない）
- 本番の `~/.doc-db/` は使わない。一時の HOME は `.temp/verify-local/home-A`・`home-B`（実行のたびに作り直す）
- このディレクトリは `.gitignore` の `/.temp/` で追跡されない

## 1. 利用者が行うこと: ローカル推論サーバーを 2 つ起動する

`<DIR>` は、準備の手順（`scripts/local/provision_models.py download <DIR>`）で取得したディレクトリ。
取得済みのディレクトリを `--model-id` に指定して起動する（Hugging Face Hub を参照しない。PRP-05。
外部へ通信しないことの確認は Phase 0 の V10 で済んでいるので、ここでは繰り返さない）。

```bash
DIR=<準備の手順で取得したディレクトリ>

# （任意）取得済みのファイルのハッシュを照合する
python3 scripts/local/provision_models.py verify "$DIR"

# ターミナル 1: Embedding（cl-nagoya/ruri-v3-310m）
HF_HUB_OFFLINE=1 text-embeddings-router \
  --model-id "$DIR/models--cl-nagoya--ruri-v3-310m/snapshots/18b60fb8c2b9df296fb4212bb7d23ef94e579cd3" \
  --hostname 127.0.0.1 --port 8080

# ターミナル 2: Rerank（cl-nagoya/ruri-v3-reranker-310m）
HF_HUB_OFFLINE=1 text-embeddings-router \
  --model-id "$DIR/models--cl-nagoya--ruri-v3-reranker-310m/snapshots/bb46934ee9ed09f850b9fcff17501b3ef7ddb2b3" \
  --hostname 127.0.0.1 --port 8081
```

両方が応答することを確かめてから、オーケストレータに「起動した」と伝える。

```bash
curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:8080/health   # 200
curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:8081/health   # 200
```

## 2. オーケストレータが実行すること

リポジトリのルートで実行する。

```bash
cargo build --locked
python3 .temp/verify-local/run_verify.py
# 接続先・バイナリを変えるとき:
#   python3 .temp/verify-local/run_verify.py --binary target/debug/doc-db \
#     --embed-url http://127.0.0.1:8080 --rerank-url http://127.0.0.1:8081 \
#     --out .temp/verify-local/result.json
# 片方だけ: --scenario A / --scenario B
```

- 結果: `.temp/verify-local/result.json`（標準出力にも要約）。sync の進捗は標準エラーに出る
- 終了コード: 0 = 両方合格、1 = どれか不合格、2 = 実行できない（バイナリが無い・ローカル推論サーバーに接続できない・設定を読めない・中断）
- doc-db の待受を待つ上限は 150 秒（`--startup-timeout`。動作テストの最長 66 秒より長い）。doc-db の子プロセスは、例外・SIGTERM・SIGHUP・Ctrl-C のときも止める
- API キーの値は表示・記録しない。呼び出し元の環境変数（API キー・プロキシ）は doc-db に引き継がない

### シナリオ A: `provider.select: local`

- 子プロセスに `OPENAI_API_DOCDB_KEY`・`OPENAI_API_KEY` を渡さない
- `docs/specs/local-embedding/` の Markdown 4 件（`plan/tasks/` を除く）を `sync_documents`（KEY `verify-local`・series `verify`）で登録し、完了を待つ
- `query` を `mode=all` で 3 件、`mode=rerank` で 3 件（日本語）
- 記録: sync の結果（status・processed・skipped・failed・errors・document_errors）、各 query の成否・件数・`provider`・上位 5 件の path と origin_signals・warnings の全体、ログの末尾
- 合否: sync が `done` で失敗 0・document_errors なし、全 query が成功して結果が 1 件以上・`provider` が `local`、`mode=rerank` の warnings に `rerank ` で始まる文（`rerank failed`・`rerank dropped_ids`）が無く、先頭の結果に Rerank の点（0〜1）が付いている

### シナリオ B: `provider.select: auto`（API キーを無効にする）

- `OPENAI_API_DOCDB_KEY` にダミーの値を渡し、`HTTPS_PROXY`・`https_proxy`・`HTTP_PROXY`・`http_proxy`・`ALL_PROXY`・`all_proxy` を、何も待受していない loopback の port に向ける。`NO_PROXY`・`no_proxy` は渡さない
  - OpenAI のクライアント（`rust/network.rs` の `openai_client`）は `no_proxy()` を呼ばない reqwest の既定の作りで、環境変数のプロキシを使う。要求はプロキシへの接続で失敗し、本物の OpenAI へは出ない
  - ローカル推論サーバーへのクライアント（`local_client`）は `no_proxy()` なので、プロキシを通らない（SEC-402）
- 2 件を登録してから `query`（`mode=all`）を 1 件行う
- 記録: ログの WARN の行、query の warnings・`provider`
- 合否: ログに WARN の「provider を決めました」と `reason="probe_failed: ..."` の行がある。query の `warnings[0]` が `provider switched to local at startup` で始まる。`provider` が `local`

## 3. 確かめること（受け入れ基準）

- シナリオ A が合格（`provider.select: local` で sync と `mode=all`・`mode=rerank` が成功し、warnings に Rerank の失敗が無い）
- シナリオ B が合格（WARN の切り替えのログと、`warnings[0]` の切り替えの警告）
- `result.json` の各シナリオの `home`・`server_db_path`・`local_db_path`・`log_path` が `~/.doc-db/` ではない（`home_and_db_are_not_user_doc_db: true`）
- 実物で初めて分かること: TEI 1.10.0 が `/v1/embeddings` の `encoding_format: "float"`、`/rerank` の `raw_scores: false`・`truncate: true` を受け付けること（失敗すれば sync か rerank の warnings に出る）

## 4. 止め方

- run_verify.py は終わるときに doc-db を止める。途中で止めるときは Ctrl-C（doc-db も止める）
- ローカル推論サーバーは、利用者が各ターミナルで Ctrl-C で止める
- 一時の HOME（`.temp/verify-local/home-A`・`home-B`・`selfcheck/`）は消してよい（次の実行でも作り直す）

## 付録: stub での自己確認（実物での確認ではない）

`python3 .temp/verify-local/selfcheck_with_stub.py` は、`stub_inference.py`（loopback で `/health`・`/v1/embeddings`・`/rerank` に答える）を相手に run_verify.py を通す。結果は `.temp/verify-local/selfcheck/stub-result.json`。script の配線の確認用で、実物の適合は確かめない。
