# TASK-014 利用者の測定の手順（TBD-401・TBD-403・QLT-401 の材料）

実装戦略書 フェーズ 2 の検証ポイント 5。対応する要件: APP-004 ENV-403（主）・TBD-401・TBD-403・QLT-401・QLT-402。

- 測定は**利用者**が行う。ローカル推論サーバーの起動と停止も**利用者**が行う（AI は起動しない）
- 結果は `.temp/measure-local/results/` の下に、下の決まった名前で置く（`.gitignore` の `/.temp/` で追跡されない）
- 本番の `~/.doc-db/` は使わない（どの手順も触れない）
- API キーの値は、この手順書・コマンド行・結果のどこにも書かない。環境変数の名前だけを示す（SEC-403）
- この手順の結果から、オーケストレータが TBD-401・TBD-403 の確定の案を作り、APP-004・DES-004 の変更の案として示す。値を決めるのは利用者の承認である

## 0. 準備

すべてリポジトリのルートで実行する（`python3` が失敗する環境では `/opt/homebrew/bin/python3`）。

```bash
cd <リポジトリのルート>
mkdir -p .temp/measure-local/results
DIR=<モデルを置くディレクトリ。利用者が決める>
```

各コマンドは `{ …; echo "exit_code=$?"; } 2>&1 | tee <ファイル>` の形で実行し、画面に出しながら、出力と終了コードを記録する。
`summarize.py` は、この `exit_code=N` の行を読む（無ければ壊れた記録として扱う）。

順序の目安: (a) → §1 でサーバーを起動 → (b) local（起動し直して 3 回）→ (d) → サーバーを止める → (b) openai（時間をおいて 3 回。いつ行ってもよい）→ (c)（搭載メモリの少ない Mac）→ §5 まとめ。

| 手順       | ローカル推論サーバー                                                        | API キー               | 外部への通信                     | 所要時間の目安                                           |
| ---------- | --------------------------------------------------------------------------- | ---------------------- | -------------------------------- | -------------------------------------------------------- |
| (a)        | 不要                                                                        | 不要                   | Hugging Face Hub（この手順だけ） | 取得 数分〜数十分（約 2.5GB。回線による）、照合 1 分程度 |
| (b) local  | Embedding（8080）を起動し、実行ごとに起動し直す                             | 不要                   | なし（loopback だけ）            | 1 回 数分（ほとんどがサーバーの起動を待つ時間）          |
| (b) openai | 不要                                                                        | 要る（環境変数）       | OpenAI API（動作テストの文だけ） | 1 回 数十秒。間を 1 時間以上あける                       |
| (c)        | 起動しない（script が自分で起動・停止する。自分で起動したものは止めておく） | 不要                   | なし                             | 数分〜十数分（起動の待ちの上限は 600 秒）                |
| (d)        | Embedding（8080）と Rerank（8081）を起動しておく                            | 不要（子へも渡さない） | なし                             | 10〜30 分程度（コーパスの登録と 41 問 × 4 設定）         |

## 1. ローカル推論サーバーの起動と停止（利用者が行う。(b) local と (d) で使う）

`.temp/verify-local/PROCEDURE.md` §1 と同じコマンド。取得済みのディレクトリを `--model-id` に指定し、Hub を参照させない（PRP-05）。

```bash
# ターミナル 1: Embedding（cl-nagoya/ruri-v3-310m）
HF_HUB_OFFLINE=1 text-embeddings-router \
  --model-id "$DIR/models--cl-nagoya--ruri-v3-310m/snapshots/18b60fb8c2b9df296fb4212bb7d23ef94e579cd3" \
  --hostname 127.0.0.1 --port 8080

# ターミナル 2: Rerank（cl-nagoya/ruri-v3-reranker-310m）。(d) で使う
HF_HUB_OFFLINE=1 text-embeddings-router \
  --model-id "$DIR/models--cl-nagoya--ruri-v3-reranker-310m/snapshots/bb46934ee9ed09f850b9fcff17501b3ef7ddb2b3" \
  --hostname 127.0.0.1 --port 8081
```

応答を確かめる（両方 `200`）:

```bash
curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:8080/health
curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:8081/health
```

止めるときは、各ターミナルで Ctrl-C。

## (a) 準備の手順を実際の Hugging Face Hub に対して実行する（PRP-01〜04）

- 前提: ローカル推論サーバーは不要。API キーは不要
- 外部への通信: **Hugging Face Hub へ通信するのは、この手順だけ**（ファイルの一覧とハッシュの取得、ファイルの取得）
- 結果: `results/provision-download.log`・`results/provision-verify.log`

```bash
{ python3 scripts/local/provision_models.py download "$DIR"; echo "exit_code=$?"; } 2>&1 \
  | tee .temp/measure-local/results/provision-download.log

{ python3 scripts/local/provision_models.py verify "$DIR"; echo "exit_code=$?"; } 2>&1 \
  | tee .temp/measure-local/results/provision-verify.log
```

- 期待: どちらも最後に `すべてのファイルが一致しました。` と `exit_code=0`
- `download` をもう一度実行すると、一致するファイルは取得し直さない（`一致:` の行だけが出る。PRP-02 の確認。任意）
- 終了コード: 0 = すべて一致、1 = 無い・一致しない・取得に失敗・一覧に無いファイルがある、2 = 使い方の誤り

## (b) 指紋の揺れを測る（TBD-403）

結果: `results/fingerprint.json`（local と openai の両方を、この 1 つのファイルに追記する）と `results/fingerprint-report.txt`。

### (b-1) local: ローカル推論サーバーを起動し直して 3 回以上

- 前提: §1 の Embedding のサーバー（port 8080）が応答している。Rerank は不要。API キーは不要
- 外部への通信: なし（接続先は loopback だけ）
- 1 回ごとに、Embedding のサーバーを Ctrl-C で止め、§1 のコマンドで起動し直し、`/health` が `200` になってから実行する

```bash
{ python3 scripts/local/measure_fingerprint.py measure --provider local \
    .temp/measure-local/results/fingerprint.json; echo "exit_code=$?"; } 2>&1 \
  | tee -a .temp/measure-local/results/fingerprint-measure.log
```

- 1 回で、動作テストの文を 20 回 Embedding して記録する。出力の「この provider の N 回目の実行」が 3 以上になるまで、起動し直して繰り返す

### (b-2) openai: API キーが使えるうちに、時間をおいて 3 回以上

- 前提: API キーが、環境変数 `OPENAI_API_DOCDB_KEY`（未設定か空なら `OPENAI_API_KEY`）に設定済みであること。値をコマンド行に書かない・表示しない（script もキーの値を出さない）。ローカル推論サーバーは不要
- 外部への通信: OpenAI API（`https://api.openai.com/v1/embeddings`）。送るのは、doc-db が起動のたびに送っている動作テストの文だけ
- 実行の間を、1 時間以上（できれば別の日・時間帯にも）あける

```bash
{ python3 scripts/local/measure_fingerprint.py measure --provider openai \
    .temp/measure-local/results/fingerprint.json; echo "exit_code=$?"; } 2>&1 \
  | tee -a .temp/measure-local/results/fingerprint-measure.log
```

### (b-3) report

```bash
python3 scripts/local/measure_fingerprint.py report .temp/measure-local/results/fingerprint.json \
  | tee .temp/measure-local/results/fingerprint-report.txt
```

- 終了コード（measure・report とも）: 0 = 成功、1 = 失敗（原因は標準エラー。失敗した measure は記録を書かない）、2 = 使い方の誤り
- 実行の数が 3 未満の provider には、report が注意を出す

## (c) 搭載メモリの少ない Mac で動作環境を確かめる（ENV-403・TBD-401）

- 対象: 搭載メモリが 16GB か 32GB の Mac（ENV-403）。64GB の Mac の値は ENV-401 に既にある（Embedding 待機中 17GB・起動の途中のピーク 53〜56GB、Rerank 待機中 2.6GB）
- 前提:
  - その Mac に、このリポジトリ（同じ commit）と `text-embeddings-router`（PATH にあること）がある
  - その Mac で (a) を実行するか、`$DIR` を丸ごと写してある（`provision_models.py verify "$DIR"` で照合できる）
  - **§1 で自分で起動したローカル推論サーバーは止めておく**（script が空いた loopback の port で 2 つを自分で起動・停止する。別に動いていると、メモリの逼迫の測定が歪む）。メモリを多く使うアプリも閉じておく
  - API キーは不要
- 外部への通信: なし（script は 127.0.0.1 だけに接続し、サーバーを `HF_HUB_OFFLINE=1` で起動する）
- 結果: `results/check_local_env.json`（合否と測定値）、`results/check_local_env.mac.txt`（Mac の機種の識別子）、`results/check_local_env.log`（画面の出力）

```bash
sysctl -n hw.model > .temp/measure-local/results/check_local_env.mac.txt

{ python3 scripts/local/check_local_env.py run "$DIR" \
    .temp/measure-local/results/check_local_env.json; echo "exit_code=$?"; } 2>&1 \
  | tee .temp/measure-local/results/check_local_env.log
```

- 搭載メモリ・チップ・macOS・ローカル推論サーバーの版は、結果の JSON の `host` に記録される。`check_local_env.mac.txt` には、どの Mac か分かるよう、機種の識別子（例 `Mac14,2`）を残す。必要なら、同じファイルに機種名（例「MacBook Air M2 16GB」）を 1 行で書き足してよい
- 結果の (4) は、必要なメモリが未確定（TBD-401）の間「未確定」と出る。今は (1)〜(3) で合否が決まる
- 終了コード: 0 = 合格、1 = 不合格、2 = 使い方の誤り、3 = 判定できない（打ち切り・測れない項目がある）、4 = 結果のファイルを書けない、130 = 中断された（サーバーは止めてから終える）
- 測った Mac が別の端末なら、`results/` の 3 つのファイルを、まとめを作る端末の `.temp/measure-local/results/` に写す
- 複数の Mac で測るときは、2 台目以降を `check_local_env-<名前>.json`・`check_local_env-<名前>.mac.txt` とする（例 `check_local_env-32gb.json`）。`summarize.py` は `check_local_env*.json` をすべて読む

## (d) provider local で評価する（QLT-401・QLT-402・QLT-403）

- 前提: §1 の 2 つ（Embedding 8080・Rerank 8081）が応答している（評価の設定は既定の接続先を使う）。API キーは不要（`--provider local` は子の doc-db へもキーを渡さない）
- 外部への通信: なし
- `openai` は測り直さない。比べる物差しは APP-004 QLT-401・QLT-402 の測定値を使う（評価セットを変えたときだけ、API キーが使える間に測り直す）
- 結果: `results/eval-local.md`（表）、`results/eval-local.json`（質問ごとの結果）、`results/eval-local.log`（画面の出力と終了コード）

```bash
make build

{ python3 scripts/eval/run_eval.py --binary ./doc-db --provider local \
    --min-recall 0.90 --max-avg-chunks 30 \
    --markdown .temp/measure-local/results/eval-local.md \
    --json .temp/measure-local/results/eval-local.json \
    --label "$(git rev-parse --short HEAD)"; echo "exit_code=$?"; } 2>&1 \
  | tee .temp/measure-local/results/eval-local.log
```

- 一時の HOME・DB・設定で doc-db を起動し、評価が終わると止めて消す（利用者の `~/.doc-db` に触れない）
- 終了コード: 0 = 基準を満たした、1 = 基準を下回った、2 = 実行できなかった（ローカル推論サーバーに接続できない・コーパスが欠ける等。原因は標準エラー）
- 終わったら、§1 の 2 つのサーバーを止めてよい

## 5. まとめと、オーケストレータへ伝えること

結果をまとめる（読むだけ。外部へ何も送らない）:

```bash
python3 .temp/measure-local/summarize.py > .temp/measure-local/results/summary.md; echo "exit_code=$?"
```

- 欠けている結果は「未測定」と出る（終了コード 0）。結果のファイルが壊れていれば、原因を標準エラーに出して終了コード 2
- `summary.md` は材料と候補を並べるだけで、許容差や必要なメモリの値を決めない

オーケストレータへ伝えること:

1. どの手順まで済んだか: (a) download・verify / (b) local の回数・openai の回数 / (c) 測った Mac（機種と搭載メモリ） / (d)。済んでいない手順と、その理由（例: API キーがもう使えない）
2. 結果の置き場: `.temp/measure-local/results/`（`summary.md` を作ったかどうか）
3. 気づいたこと（任意）: 失敗した実行・途中で止めた実行・測定の条件の違い（(c) で閉じられなかったアプリ、(b) local で起動し直さずに測った回など）

## 付録: summarize.py の自己確認（測定ではない）

`python3 .temp/measure-local/selfcheck_summarize.py` は、偽の結果（measure_fingerprint.py を loopback の stub に向けて実行した記録、check_local_env.py を stub のコマンドで実行した結果、run_eval.py の `run_queries` を偽のクライアントで実行した結果）を一時ディレクトリに作り、summarize.py が全項目を出すこと・欠けたら「未測定」と出すこと・壊れたら終了コード 2 になることを確かめる。外部へは何も送らず、API キーの環境変数も読まない。
