#!/usr/bin/env bash
# scripts/doc_db_server.sh の回帰テスト。launchctl の変更操作は実行しない（実機の doc-db に触れない）。
# 使い方: bash scripts/doc_db_server_test.sh（make test-scripts）

set -uo pipefail
cd "$(dirname "$0")/.."
SCRIPT=scripts/doc_db_server.sh
FAILED=0

check() { # check <説明> <条件が真なら 0>
	if [[ $2 -eq 0 ]]; then
		echo "ok    $1"
	else
		echo "FAIL  $1"
		FAILED=1
	fi
}

# 1. 待受のないポートで pid_on_port が失敗せず、空を返す。
#    （再起動の最中は待受が一瞬なくなる。ここで失敗すると、script が黙って終了する不具合になる）
out="$(bash -c 'source "$1"; x="$(pid_on_port 59999)"; echo "reached:[$x]"' _ "$SCRIPT" 2>&1)"
[[ $out == "reached:[]" ]]
check "待受のないポートで pid_on_port が失敗せず空を返す" $?

# 2. ERR trap: 想定外の失敗は、行番号つきのメッセージを出して終了する（黙って終了しない）。
out="$(bash -c 'source "$1"; false' _ "$SCRIPT" 2>&1)"
[[ $out == *"失敗しました"* ]]
check "想定外の失敗は、行番号つきのメッセージを出す" $?

# 3. 不明な引数は、終了コード 2 とメッセージ。
out="$(bash "$SCRIPT" status --x 2>&1)"
rc=$?
[[ $rc -eq 2 && $out == *"不明な引数"* ]]
check "不明な引数は終了コード 2" $?

# 4. 不明なコマンドは、使い方を出して終了コード 2。
bash "$SCRIPT" nothing >/dev/null 2>&1
[[ $? -eq 2 ]]
check "不明なコマンドは終了コード 2" $?

# 5. --dry-run は launchctl の変更操作を実行せず、コマンドだけを表示する。
out="$(DOCDB_LAUNCH_LABEL=com.local.doc-db-dryrun-test DOCDB_LAUNCH_PLIST="$PWD/scripts/doc_db_server.sh" bash "$SCRIPT" restart --dry-run 2>&1)"
[[ $out == *"[dry-run] launchctl bootstrap"* ]]
check "--dry-run は bootstrap のコマンドを表示するだけ（未登録のラベル）" $?

# ---- LaunchAgent の自動検出（Issue #15）。一時ディレクトリに偽の plist と偽の doc-db を作る。実機の LaunchAgent には触れない。
if ! command -v plutil >/dev/null 2>&1; then
	echo "skip  plutil がないため、自動検出のテストを省略（macOS 専用）"
	exit $FAILED
fi
TMP="$(mktemp -d)"
LISTENER_PID=""
cleanup() {
	[[ -z $LISTENER_PID ]] || kill "$LISTENER_PID" 2>/dev/null
	rm -rf "$TMP"
}
trap cleanup EXIT

make_plist() { # make_plist <ディレクトリ> <ファイル名> <ラベル> <ProgramArguments[0]>
	mkdir -p "$1"
	cat >"$1/$2" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>$3</string>
<key>ProgramArguments</key><array><string>$4</string></array>
<key>EnvironmentVariables</key><dict><key>OPENAI_API_DOCDB_KEY</key><string>SECRET-MUST-NOT-APPEAR</string></dict>
</dict></plist>
EOF
}

# 偽の doc-db（--show-config はポートだけ、--version は版だけを返す）。
mkdir -p "$TMP/bin"
cat >"$TMP/bin/doc-db" <<'EOF'
#!/usr/bin/env bash
case "${1:-}" in
--show-config) echo "server.port:     59997" ;;
--version) echo "0.0.0-test" ;;
esac
EOF
chmod +x "$TMP/bin/doc-db"
export DOCDB_BIN="$TMP/bin/doc-db"
unset DOCDB_LAUNCH_LABEL DOCDB_LAUNCH_PLIST

# 6. doc-db の plist が 1 件なら、そのラベルを検出して使う（既定の com.local.doc-db ではない）。
make_plist "$TMP/one" "com.example.doc-db.plist" "com.example.doc-db" "/opt/homebrew/bin/doc-db"
make_plist "$TMP/one" "other.plist" "com.example.other" "/usr/bin/other"
out="$(DOCDB_LAUNCH_DIR="$TMP/one" bash "$SCRIPT" restart --dry-run 2>&1)"
[[ $out == *"検出した LaunchAgent: com.example.doc-db"* && $out == *"[dry-run] launchctl bootstrap"* && $out != *"com.local.doc-db"* ]]
check "doc-db の plist が 1 件なら、そのラベルを検出して使う" $?

# 7. plist の中身（API キーなど）は、出力に出ない。
[[ $out != *"SECRET-MUST-NOT-APPEAR"* ]]
check "plist の EnvironmentVariables（API キー）は読まない・表示しない" $?

# 8. 複数あれば、候補を表示して止まる（status は警告だけで続ける）。
make_plist "$TMP/two" "a.plist" "com.example.a" "/opt/homebrew/bin/doc-db"
make_plist "$TMP/two" "b.plist" "com.example.b" "/usr/local/bin/doc-db"
out="$(DOCDB_LAUNCH_DIR="$TMP/two" bash "$SCRIPT" restart --dry-run 2>&1)"
rc=$?
[[ $rc -eq 1 && $out == *"複数"* && $out == *"a.plist"* && $out == *"b.plist"* ]]
check "doc-db の plist が複数なら、候補を表示して止まる" $?
out="$(DOCDB_LAUNCH_DIR="$TMP/two" bash "$SCRIPT" status 2>&1)"
rc=$?
[[ $rc -eq 0 && $out == *"複数"* ]]
check "複数でも status は警告だけで続ける" $?

# 9. 1 件もなければ既定のラベルに戻り、plist がないことと、指定方法を知らせる。
make_plist "$TMP/none" "other.plist" "com.example.other" "/usr/bin/other"
out="$(DOCDB_LAUNCH_DIR="$TMP/none" bash "$SCRIPT" restart --dry-run 2>&1)"
rc=$?
[[ $rc -eq 1 && $out == *"plist がありません"* && $out == *"DOCDB_LAUNCH_LABEL"* ]]
check "見つからなければ、plist がないことと指定方法を知らせる" $?

# 10. 環境変数の指定は、検出より優先される。
out="$(DOCDB_LAUNCH_LABEL=com.example.explicit DOCDB_LAUNCH_DIR="$TMP/one" bash "$SCRIPT" restart --dry-run 2>&1)"
rc=$?
[[ $rc -eq 1 && $out == *"com.example.explicit.plist"* && $out != *"検出した"* ]]
check "DOCDB_LAUNCH_LABEL は、検出より優先される" $?

# 11. DOCDB_LAUNCH_PLIST だけの指定は、plist の Label を使う。
out="$(DOCDB_LAUNCH_PLIST="$TMP/one/com.example.doc-db.plist" bash "$SCRIPT" restart --dry-run 2>&1)"
[[ $out == *"[dry-run] launchctl bootstrap"* && $out == *"com.example.doc-db.plist"* ]]
check "DOCDB_LAUNCH_PLIST だけの指定は、plist のパスで操作する" $?

# 12. stop（未登録のラベルを明示。実機で登録済みのラベルに依存しない）: 未登録でも、設定のポートで doc-db が動いていれば、成功に見せず警告して失敗にする。
python3 -m http.server 59997 --bind 127.0.0.1 >/dev/null 2>&1 &
LISTENER_PID=$!
for _ in $(seq 1 25); do
	lsof -nP -iTCP:59997 -sTCP:LISTEN >/dev/null 2>&1 && break
	sleep 0.2
done
out="$(DOCDB_LAUNCH_LABEL=com.example.unregistered-test DOCDB_LAUNCH_DIR="$TMP/none" bash "$SCRIPT" stop --dry-run 2>&1)"
rc=$?
[[ $rc -eq 1 && $out == *"止めていません"* && $out == *"DOCDB_LAUNCH_LABEL"* ]]
check "stop: 未登録でもポートで動いていれば、警告して失敗にする" $?
kill "$LISTENER_PID" 2>/dev/null
wait "$LISTENER_PID" 2>/dev/null
LISTENER_PID=""

# 13. stop: 未登録で、動いている doc-db もなければ、何もせず成功する。
out="$(DOCDB_LAUNCH_LABEL=com.example.unregistered-test DOCDB_LAUNCH_DIR="$TMP/none" bash "$SCRIPT" stop --dry-run 2>&1)"
rc=$?
[[ $rc -eq 0 && $out == *"何もしません"* ]]
check "stop: 未登録で、動いている doc-db もなければ、何もしない" $?

# ---- 起動の待ち時間（DES-004 §4.1・§6.3・M-16）。doc-db は動作テストとモデルの識別子の照合の後に待受を始める。
# 14. 待ち時間は、動作テストの最長（auto で OpenAI が不合格の後に local が続く場合: 2 ×（3t + 3）秒）より長い。
#     設定に行が無い古い版（偽の doc-db は provider.probe_timeout_seconds を出さない）は、既定の t = 10（最長 66 秒）で決める。
limit="$(bash -c 'source "$1"; listen_timeout_seconds' _ "$SCRIPT" 2>&1)"
[[ $limit =~ ^[0-9]+$ && $limit -gt 66 ]]
check "待ち時間（${limit} 秒）が、既定の動作テストの最長（66 秒）より長い" $?
mkdir -p "$TMP/bin-probe"
cat >"$TMP/bin-probe/doc-db" <<'EOF'
#!/usr/bin/env bash
case "${1:-}" in
--show-config) printf 'server.port:     59995\nprovider.probe_timeout_seconds: 20\n' ;;
--version) echo "0.0.0-test" ;;
esac
if [[ ${1:-} == --show-config && ${TEST_MANAGED_TEI:-} == 1 ]]; then
	printf 'provider.select: %s\nlocal.manage_tei: true\nlocal.tei_startup_timeout_seconds: 120\n' "${TEST_PROVIDER:-auto}"
	if [[ -n ${TEST_MODELS_DIR:-} ]]; then
		printf 'local.models_dir: %s\n' "$TEST_MODELS_DIR"
	fi
fi
EOF
chmod +x "$TMP/bin-probe/doc-db"
limit="$(DOCDB_BIN="$TMP/bin-probe/doc-db" bash -c 'source "$1"; listen_timeout_seconds' _ "$SCRIPT" 2>&1)"
[[ $limit =~ ^[0-9]+$ && $limit -gt 126 ]]
check "待ち時間（${limit} 秒）が、設定の制限時間 20 秒での動作テストの最長（126 秒）より長い" $?
base_limit=$limit
limit="$(TEST_MANAGED_TEI=1 DOCDB_BIN="$TMP/bin-probe/doc-db" bash -c 'source "$1"; listen_timeout_seconds' _ "$SCRIPT")"
[[ $limit -eq $((base_limit + 120)) ]]
check "auto の待ち時間に TEI の準備時間を加える" $?
limit="$(TEST_MANAGED_TEI=1 TEST_PROVIDER=openai DOCDB_BIN="$TMP/bin-probe/doc-db" bash -c 'source "$1"; listen_timeout_seconds' _ "$SCRIPT")"
[[ $limit -eq $base_limit ]]
check "openai 明示時は TEI の準備時間を加えない" $?

# local のモデル保存先が無ければ、起動・再起動とも既存プロセスに触らず即座に失敗を返す。
for action in start restart; do
	out="$(TEST_MANAGED_TEI=1 TEST_PROVIDER=local TEST_MODELS_DIR="$TMP/no models" DOCDB_BIN="$TMP/bin-probe/doc-db" \
		bash -c 'source "$1"; action="$2"; registered() { [[ $action == restart ]]; }; run() { echo "unexpected launchctl"; return 1; }; main "$action"' _ "$SCRIPT" "$action" \
		2>&1)"
	rc=$?
	[[ $rc -eq 1 && $out == *"モデルの保存先がありません"* && $out == *"provision_models.py download"* && $out != *"unexpected launchctl"* && $out != *"待受の開始を待っています"* && $out != *"行目で失敗"* ]]
	check "$action: local のモデル保存先が無いときは待たずに取得方法を表示する" $?
done
for provider in auto openai; do
	TEST_MANAGED_TEI=1 TEST_PROVIDER="$provider" TEST_MODELS_DIR="$TMP/no models" DOCDB_BIN="$TMP/bin-probe/doc-db" \
		bash -c 'source "$1"; check_models_dir' _ "$SCRIPT"
	check "$provider: ローカルのモデル保存先がなくても起動を妨げない" $?
done

# 15. server-start: 待受の開始が旧の上限（10 秒）より遅れても、途中経過を表示して成功を報告する。
#     偽の launchctl（print は未登録、bootstrap は 11 秒後に loopback で待受を始める）を PATH の先頭に置く。実機の launchctl は呼ばない。
mkdir -p "$TMP/fakebin"
printf 'doc-db[startup] 過去の通知\n' >"$TMP/launchd.out.log"
plutil -insert StandardOutPath -string "$TMP/launchd.out.log" "$TMP/one/com.example.doc-db.plist"
cat >"$TMP/fakebin/launchctl" <<EOF
#!/usr/bin/env bash
case "\${1:-}" in
print) exit 1 ;;
bootstrap)
	printf '%s\n' 'doc-db[startup] Embedding のモデルが応答しました' '未選別の通常ログ' >>"$TMP/launchd.out.log"
	(sleep 11; exec python3 -m http.server 59995 --bind 127.0.0.1) >/dev/null 2>&1 &
	echo \$! >"$TMP/delayed.pid"
	;;
*) exit 1 ;;
esac
EOF
chmod +x "$TMP/fakebin/launchctl"
started_at=$SECONDS
out="$(PATH="$TMP/fakebin:$PATH" DOCDB_BIN="$TMP/bin-probe/doc-db" DOCDB_LAUNCH_PLIST="$TMP/one/com.example.doc-db.plist" bash "$SCRIPT" start 2>&1)"
rc=$?
elapsed=$((SECONDS - started_at))
LISTENER_PID="$(cat "$TMP/delayed.pid" 2>/dev/null || true)"
[[ $rc -eq 0 && $out == *"待受の開始を待っています"* && $out == *"OK: ポート 59995 で待受中です"* && $elapsed -ge 10 ]]
check "server-start: 待受の開始が 10 秒より遅れても成功を報告する（${elapsed} 秒）" $?
[[ $out == *"待受の開始を待っています"*"待受確認中:"*"秒経過"*"待受確認中:"*"秒経過"*"OK: ポート 59995"* ]]
check "server-start: 待受が始まる前に経過時間を繰り返し表示する" $?
phase="起動進捗: Embedding のモデルが応答しました"
[[ $out == *"$phase"*"OK: ポート 59995"* && $out != *"$phase"*"$phase"* && $out != *"過去の通知"* && $out != *"未選別の通常ログ"* ]]
check "server-start: 今回の起動段階だけを一度表示し、過去の通知と通常ログを出さない" $?
[[ -z $LISTENER_PID ]] || { kill "$LISTENER_PID" 2>/dev/null; wait "$LISTENER_PID" 2>/dev/null; }
LISTENER_PID=""

# 16. Homebrew の配置（bin/doc-db-ctl、bin/doc-db、share/doc-db/）でも、使い方・既定の doc-db・準備の script の場所が成り立つ。
unset DOCDB_BIN
mkdir -p "$TMP/brew/bin" "$TMP/brew/share/doc-db"
cp "$SCRIPT" "$TMP/brew/bin/doc-db-ctl"
cp "$TMP/bin-probe/doc-db" "$TMP/brew/bin/doc-db"
: >"$TMP/brew/share/doc-db/provision_models.py"
out="$("$TMP/brew/bin/doc-db-ctl" --help 2>&1)"
rc=$?
[[ $rc -eq 0 && $out == *"使い方: doc-db-ctl"* ]]
check "doc-db-ctl --help は使い方を表示して成功する" $?
out="$(TEST_MANAGED_TEI=1 TEST_PROVIDER=local TEST_MODELS_DIR="$TMP/no-models" \
	bash -c 'source "$1"; echo "$BIN"; check_models_dir' _ "$TMP/brew/bin/doc-db-ctl" 2>&1)"
[[ $out == "$TMP/brew/bin/doc-db"$'\n'* && $out == *"python3 $TMP/brew/bin/../share/doc-db/provision_models.py download"* ]]
check "doc-db-ctl は同じ bin の doc-db と share の準備の script を使う" $?

exit $FAILED
