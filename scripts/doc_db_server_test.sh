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

exit $FAILED
