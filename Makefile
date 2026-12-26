# doc-db MCP サーバーのビルド・テスト・整合性検証エントリポイント。
# VERSION ファイルが canonical（DES-002 §4.1 / APP-002 VER-01）。
# Rust バイナリは VERSION をコンパイル時に読み込む。

SHELL := /bin/bash

# canonical version を VERSION から読み出す（改行除去）
VERSION := $(shell tr -d '\n' < VERSION)
BIN     := doc-db

.PHONY: build version test test-go clean verify verify-version verify-tag help show-config show-log server-status server-stop server-start server-restart test-scripts eval spec-matrix spec-matrix-check

help:
	@echo "doc-db build targets:"
	@echo "  make build            - Rust 版 $(BIN) ($(VERSION)) をビルド"
	@echo "  make version          - VERSION ファイルの値を表示"
	@echo "  make test             - cargo test --locked"
	@echo "  make test-go          - 移植前の Go 版の比較用テスト"
	@echo "  make test-scripts     - scripts/ の回帰テスト（doc_db_server.sh は実機の doc-db に触れない。spec_test_matrix.py、同梱 SKILL の manifest、準備の手順 provision_models.py は loopback の Hub の stub を相手にする。設定の既定のモデルと revision が準備の手順の表と一致すること（model_defaults_test.py）はファイルを読むだけで通信しない。動作環境の確認 check_local_env.py はローカル推論サーバーと端末のコマンドの stub を相手にする。指紋の揺れの測定 measure_fingerprint.py は loopback の Embedding の stub を相手にする。評価 run_eval.py は偽の doc-db を相手にする）"
	@echo "  make eval             - 検索品質の評価（make build の後。openai は API キー、EVAL_PROVIDER=local はローカル推論サーバー（TEI）と取得済みモデルが必要。QLT-02/03・APP-004 QLT-403。scripts/eval/）"
	@echo "  make spec-matrix      - 要件・設計とテストの対応表を生成して DES-001 §11.1 に書く（VER-02。書いたあとに dprint fmt）"
	@echo "  make spec-matrix-check - DES-001 §11.1 の対応表が、テストのコメントから生成した表と一致するか確かめる"
	@echo "  make verify           - verify-version + verify-tag を順に実行"
	@echo "  make verify-version   - CHANGELOG / .version-config.yaml / Formula tag の整合性検証"
	@echo "  make verify-tag       - main の第1親履歴とタグ時点のバージョン、Formula の固定 SHA を検証"
	@echo "  make show-config      - 解決済み設定 (log/db パス等) を表示（doc-db --show-config）"
	@echo "  make show-log         - 設定済みログファイルを tail -f で追跡"
	@echo "  make server-status    - 動いている doc-db とインストール済みの版を表示（macOS の LaunchAgent）"
	@echo "  make server-stop      - LaunchAgent の登録を外して doc-db を止める"
	@echo "  make server-start     - LaunchAgent を登録して doc-db を起動する"
	@echo "  make server-restart   - doc-db を再起動する（brew upgrade の後に新しい版で動かす）"
	@echo "  make clean            - ビルド成果物を削除"

build:
	cargo build --release --locked
	install -m 755 target/release/$(BIN) $(BIN)
	@echo "built: ./$(BIN) ($(VERSION))"

version:
	@echo "$(VERSION)"

test:
	cargo test --locked

test-go:
	go test ./...

test-scripts:
	@python3 scripts/bottles_test.py
	@bash scripts/doc_db_server_test.sh
	@python3 scripts/spec_test_matrix_test.py
	@python3 scripts/skill_manifest_test.py
	@python3 scripts/eval/run_eval_test.py
	@python3 scripts/local/provision_models_test.py
	@python3 scripts/local/model_defaults_test.py
	@python3 scripts/local/check_local_env_test.py
	@python3 scripts/local/measure_fingerprint_test.py
	@python3 scripts/eval/run_eval_test.py

# 検索品質の評価。このリポジトリの文書をコーパスにして、質問ごとの文書再現率を測る（scripts/eval/）。
# 既定の基準は APP-001 QLT-02（種類ごとの再現率 0.90 以上）と QLT-04（返却チャンク数の平均 30 以下）。
# 変えるときは EVAL_ARGS で渡す（例: make eval EVAL_ARGS="--min-recall 0.95 --top-n 20"）。
# provider は基準とは別の EVAL_PROVIDER で選ぶ（openai | local。既定 openai。APP-004 QLT-403）。
# 例: make eval EVAL_PROVIDER=local（基準の EVAL_ARGS はそのまま）。
EVAL_ARGS ?= --min-recall 0.90 --max-avg-chunks 30
EVAL_PROVIDER ?= openai
eval:
	@python3 scripts/eval/run_eval.py --binary ./$(BIN) --provider $(EVAL_PROVIDER) $(EVAL_ARGS)

# 要件・設計とテストの対応表（APP-001 VER-02）。テストのコメントに書いた要件 ID から生成する。
spec-matrix:
	@python3 scripts/spec_test_matrix.py --write

spec-matrix-check:
	@python3 scripts/spec_test_matrix.py --check

verify: verify-version verify-tag

verify-version:
	@bash scripts/verify_version_consistency.sh

verify-tag:
	@bash scripts/verify_release_tag.sh

show-config:
	@cargo run --locked --quiet -- --show-config

# log.path は "stdout"/"stderr" の特殊値もありうるため、その場合は tail できない
# 旨を案内する（config.log.path はサーバーが決めるため make 側でハードコードしない）。
show-log:
	@config_output=$$(cargo run --locked --quiet -- --show-config) || exit; \
	log_path=$$( printf '%s\n' "$$config_output" | sed -n 's/^log\.path:[[:space:]]*//p' ); \
	if [ -z "$$log_path" ]; then \
		echo "エラー: log.path を解決できませんでした。~/.doc-db/doc-db.yaml を確認してください"; \
		exit 1; \
	elif [ "$$log_path" = "stdout" ] || [ "$$log_path" = "stderr" ]; then \
		echo "log.path が \"$$log_path\" のためファイル tail はできません。"; \
		echo "doc-db をフォアグラウンド起動してそのまま端末を確認してください。"; \
		exit 1; \
	elif [ ! -f "$$log_path" ]; then \
		echo "ログファイルがまだ存在しません: $$log_path"; \
		echo "doc-db サーバーを起動すると自動的に作成されます: doc-db &"; \
		exit 1; \
	else \
		echo "tailing: $$log_path"; \
		tail -f "$$log_path"; \
	fi

# doc-db サーバー（macOS の LaunchAgent）の操作。詳細は scripts/doc_db_server.sh と
# docs/doc-db-mac-autostart.md。DOCDB_LAUNCH_LABEL / DOCDB_LAUNCH_PLIST / DOCDB_BIN で上書きできる。
server-status:
	@bash scripts/doc_db_server.sh status

server-stop:
	@bash scripts/doc_db_server.sh stop

server-start:
	@bash scripts/doc_db_server.sh start

server-restart:
	@bash scripts/doc_db_server.sh restart

clean:
	rm -f $(BIN)
