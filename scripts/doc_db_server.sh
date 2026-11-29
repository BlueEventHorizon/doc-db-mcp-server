#!/usr/bin/env bash
# doc-db サーバー（macOS の LaunchAgent）の状態確認・停止・起動・再起動。
#
# 使い方: scripts/doc_db_server.sh <status|stop|start|restart> [--dry-run]
#   status   動いているすべての doc-db プロセスと、インストール済みのバージョンを表示する
#   stop     LaunchAgent の登録を外して止める（KeepAlive により kill だけでは再起動されてしまうため）
#   start    LaunchAgent を登録して起動する
#   restart  止めて起動し直す（brew upgrade の後に、新しいバイナリで動かすために使う）
#   --dry-run  launchctl を実行せず、実行するコマンドだけを表示する
#
# 環境変数:
#   DOCDB_LAUNCH_LABEL  LaunchAgent のラベル（既定: com.local.doc-db）
#   DOCDB_LAUNCH_PLIST  plist のパス（既定: ~/Library/LaunchAgents/<ラベル>.plist）
#   DOCDB_BIN           インストール済みの doc-db（既定: /opt/homebrew/bin/doc-db）
#
# plist には API キーが含まれるため、この script は plist の中身を読まない（ラベルとパスだけを使う）。
# LaunchAgent が管理していない doc-db プロセスは、表示するだけで止めない（止める場合は kill <PID>）。

set -Eeuo pipefail
# 想定外の失敗を、黙って終了させない（どの行で失敗したかを必ず表示する）。
trap 'echo "エラー: scripts/doc_db_server.sh の ${LINENO} 行目で失敗しました（終了コード $?）" >&2' ERR

LABEL="${DOCDB_LAUNCH_LABEL:-com.local.doc-db}"
PLIST="${DOCDB_LAUNCH_PLIST:-$HOME/Library/LaunchAgents/$LABEL.plist}"
BIN="${DOCDB_BIN:-/opt/homebrew/bin/doc-db}"
DOMAIN="gui/$(id -u)"
DRY_RUN=0

usage() {
	sed -n '2,17p' "$0" | sed 's/^# \{0,1\}//'
}

run() {
	if [[ $DRY_RUN -eq 1 ]]; then
		echo "[dry-run] $*"
	else
		"$@"
	fi
}

# LaunchAgent が登録されているか（launchctl print が成功するか）。
registered() {
	launchctl print "$DOMAIN/$LABEL" >/dev/null 2>&1
}

# 設定ファイルの待受ポートを返す（--show-config は API キーを表示しない）。
configured_port() {
	[[ -x $BIN ]] || return 0
	"$BIN" --show-config 2>/dev/null | sed -n 's/^server\.port:[[:space:]]*//p' | head -n 1 || true
}

# 待受中の doc-db プロセスを "PID<TAB>ポート" で列挙する。
listening() {
	lsof -nP -iTCP -sTCP:LISTEN 2>/dev/null | awk 'tolower($1) ~ /^doc-db|^docdb/ { n = split($9, a, ":"); print $2 "\t" a[n] }' | sort -u || true
}

cmd_status() {
	local port
	port="$(configured_port)"
	if [[ -x $BIN ]]; then
		echo "インストール済み: $BIN (バージョン $("$BIN" --version 2>/dev/null || echo 不明))"
	else
		echo "インストール済み: $BIN が見つかりません"
	fi
	echo "設定のポート: ${port:-不明}"
	if registered; then
		echo "LaunchAgent: $LABEL は登録されています"
	else
		echo "LaunchAgent: $LABEL は登録されていません（plist: ${PLIST}）"
	fi
	local found=0 pid p
	while IFS=$'\t' read -r pid p; do
		[[ -n $pid ]] || continue
		found=1
		local started cmd note=""
		started="$(LC_ALL=C ps -o lstart= -p "$pid" 2>/dev/null | sed 's/^ *//')"
		cmd="$(ps -o command= -p "$pid" 2>/dev/null)"
		if [[ $cmd == "$BIN" && $p == "$port" ]]; then
			# BIN（シンボリックリンク）自身の更新時刻 = brew upgrade で入れ替えた時刻。起動より新しければ古い版のまま。
			local started_at installed_at
			started_at="$(LC_ALL=C date -j -f '%a %b %e %T %Y' "$started" +%s 2>/dev/null || echo 0)"
			installed_at="$(stat -f %m "$BIN" 2>/dev/null || echo 0)"
			if [[ $started_at -gt 0 && $installed_at -gt $started_at ]]; then
				note="  ← 起動後にインストールが更新されています。古い版のままです（restart が必要）"
			fi
		else
			note="  ← 管理外の可能性（設定のポート・実行ファイルと異なる。止めるなら kill ${pid}）"
		fi
		echo "プロセス: PID $pid / ポート $p / 起動 $started / $cmd$note"
	done < <(listening)
	[[ $found -eq 1 ]] || echo "プロセス: 待受中の doc-db はありません"
}

# ポートで待受中のプロセスの PID を返す（なければ空）。
# 待受がないと lsof は終了コード 1 を返す。再起動の最中は待受が一瞬なくなるので、失敗扱いにしない
# （set -e と pipefail のもとで、黙って script が終了する不具合になっていた）。
pid_on_port() {
	lsof -nP -t -iTCP:"$1" -sTCP:LISTEN 2>/dev/null | head -n 1 || true
}

# ポートの待受を待つ。old_pid を渡すと、それとは別のプロセスが待受するまで待つ（再起動の確認）。
wait_listening() {
	local port="$1" old_pid="${2:-}" i pid
	[[ $DRY_RUN -eq 1 ]] && return 0
	for i in $(seq 1 50); do
		pid="$(pid_on_port "$port")"
		if [[ -n $pid && $pid != "$old_pid" ]]; then
			echo "OK: ポート $port で待受中です（PID ${pid}）"
			return 0
		fi
		sleep 0.2
	done
	echo "エラー: 10 秒待ってもポート $port で待受が始まりません。ログ: make show-log" >&2
	return 1
}

cmd_stop() {
	if registered; then
		run launchctl bootout "$DOMAIN/$LABEL"
		[[ $DRY_RUN -eq 1 ]] || echo "停止: $LABEL の登録を外しました"
	else
		echo "停止: $LABEL は登録されていません（何もしません）"
	fi
}

cmd_start() {
	[[ -f $PLIST ]] || { echo "エラー: plist がありません: ${PLIST}（docs/doc-db-mac-autostart.md を参照）" >&2; exit 1; }
	if registered; then
		echo "起動: $LABEL はすでに登録されています。再起動するなら restart を使ってください"
		return 0
	fi
	run launchctl bootstrap "$DOMAIN" "$PLIST"
	wait_listening "$(configured_port)"
}

cmd_restart() {
	[[ -f $PLIST ]] || { echo "エラー: plist がありません: ${PLIST}（docs/doc-db-mac-autostart.md を参照）" >&2; exit 1; }
	local port old_pid
	port="$(configured_port)"
	old_pid="$(pid_on_port "$port")"
	if registered; then
		# kickstart -k: 動いているプロセスを止めて、すぐ起動し直す（plist は読み直されない）。
		run launchctl kickstart -k "$DOMAIN/$LABEL"
	else
		run launchctl bootstrap "$DOMAIN" "$PLIST"
	fi
	wait_listening "$port" "$old_pid"
}

main() {
	local action="${1:-}"
	shift || true
	for arg in "$@"; do
		case "$arg" in
		--dry-run) DRY_RUN=1 ;;
		*) echo "不明な引数: $arg" >&2; usage >&2; exit 2 ;;
		esac
	done
	case "$action" in
	status) cmd_status ;;
	stop) cmd_stop ;;
	start) cmd_start ;;
	restart) cmd_restart ;;
	-h | --help | help) usage ;;
	*) usage >&2; exit 2 ;;
	esac
}

# source されたとき（テスト）は実行しない。
if [[ ${BASH_SOURCE[0]} == "$0" ]]; then
	main "$@"
fi
