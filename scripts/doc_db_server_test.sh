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

exit $FAILED
