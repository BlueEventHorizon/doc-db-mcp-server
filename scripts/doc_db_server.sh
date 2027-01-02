#!/usr/bin/env bash
# doc-db サーバー（macOS の LaunchAgent）の状態確認・停止・起動・再起動。
#
# 使い方: doc-db-ctl <status|stop|start|restart> [--dry-run]
#   （Homebrew では doc-db-ctl、リポジトリでは scripts/doc_db_server.sh）
#   status   動いているすべての doc-db プロセスと、インストール済みのバージョンを表示する
#   stop     LaunchAgent の登録を外して止める（KeepAlive により kill だけでは再起動されてしまうため）
#   start    LaunchAgent を登録して起動する
#   restart  止めて起動し直す（brew upgrade の後に、新しいバイナリで動かすために使う）
#   --dry-run  launchctl を実行せず、実行するコマンドだけを表示する
#
# LaunchAgent の決め方（上から順に採用する）:
#   1. 環境変数 DOCDB_LAUNCH_LABEL（plist は DOCDB_LAUNCH_PLIST、なければ <LaunchAgents>/<ラベル>.plist）
#   2. 環境変数 DOCDB_LAUNCH_PLIST だけ（ラベルは plist の Label から）
#   3. ~/Library/LaunchAgents の plist のうち、ProgramArguments[0] が doc-db のもの（1 件のときだけ。複数なら候補を表示して止まる）
#   4. 見つからなければ com.local.doc-db（常駐の手順書の例の名前）
#
# 環境変数:
#   DOCDB_LAUNCH_LABEL  LaunchAgent のラベル
#   DOCDB_LAUNCH_PLIST  plist のパス
#   DOCDB_LAUNCH_DIR    plist を探すディレクトリ（既定: ~/Library/LaunchAgents）
#   DOCDB_BIN           インストール済みの doc-db（既定: この command と同じディレクトリの doc-db、
#                       なければ /opt/homebrew/bin/doc-db）
#
# plist から取り出すのは Label、ProgramArguments[0]、StandardOutPath だけ
# （API キーを含む EnvironmentVariables などは読まない）。
# LaunchAgent が管理していない doc-db プロセスは、表示するだけで止めない（止める場合は kill <PID>）。

set -Eeuo pipefail
# 想定外の失敗を、黙って終了させない（どの行で失敗したかを必ず表示する）。
trap 'echo "エラー: $0 の ${LINENO} 行目で失敗しました（終了コード $?）" >&2' ERR

DEFAULT_LABEL="com.local.doc-db"
LAUNCH_DIR="${DOCDB_LAUNCH_DIR:-$HOME/Library/LaunchAgents}"
SELF_DIR="$(dirname "${BASH_SOURCE[0]}")"
# Homebrew では doc-db-ctl と doc-db が同じ bin に並ぶ（Intel の /usr/local でも同じ）。
DEFAULT_BIN="$SELF_DIR/doc-db"
[[ -f $DEFAULT_BIN && -x $DEFAULT_BIN ]] || DEFAULT_BIN="/opt/homebrew/bin/doc-db"
BIN="${DOCDB_BIN:-$DEFAULT_BIN}"
GUIDE_URL="https://github.com/BlueEventHorizon/doc-db-mcp-server/blob/main/docs/doc-db-mac-autostart.md"
LABEL=""
PLIST=""
DETECTED=0
AMBIGUOUS=0
CANDIDATES=""  # 検出した plist のパス（改行区切り。bash 3.2 でも動くよう、配列は使わない）
DOMAIN="gui/$(id -u)"
DRY_RUN=0
STARTUP_LOG=""
STARTUP_LOG_INODE=""
STARTUP_LOG_OFFSET=0
STARTUP_LOG_SIZE=0
STARTUP_LOG_SEEN=0

usage() {
	sed -n '2,/^[^#]/{/^#/p;}' "$0" | sed 's/^# \{0,1\}//'
}

# plist から 1 つのキーの値だけを取り出す（API キーを含む EnvironmentVariables などは読まない）。
plist_key() {
	plutil -extract "$2" raw -o - "$1" 2>/dev/null || true
}

# 操作する LaunchAgent（LABEL と PLIST）を決める。決め方は、ファイル先頭のコメントを参照。
resolve_agent() {
	if [[ -n ${DOCDB_LAUNCH_LABEL:-} ]]; then
		LABEL="$DOCDB_LAUNCH_LABEL"
		PLIST="${DOCDB_LAUNCH_PLIST:-$LAUNCH_DIR/$LABEL.plist}"
		return 0
	fi
	if [[ -n ${DOCDB_LAUNCH_PLIST:-} ]]; then
		PLIST="$DOCDB_LAUNCH_PLIST"
		LABEL="$(plist_key "$PLIST" Label)"
		[[ -n $LABEL ]] || LABEL="$DEFAULT_LABEL"
		return 0
	fi
	local count=0 f first=""
	if command -v plutil >/dev/null 2>&1; then
		for f in "$LAUNCH_DIR"/*.plist; do
			if [[ -f $f && "$(basename "$(plist_key "$f" ProgramArguments.0)")" == "$(basename "$BIN")" ]]; then
				count=$((count + 1))
				CANDIDATES="${CANDIDATES}${f}"$'\n'
				[[ -n $first ]] || first="$f"
			fi
		done
	fi
	if [[ $count -eq 1 ]]; then
		PLIST="$first"
		LABEL="$(plist_key "$PLIST" Label)"
		[[ -n $LABEL ]] || LABEL="$DEFAULT_LABEL"
		DETECTED=1
		return 0
	fi
	LABEL="$DEFAULT_LABEL"
	PLIST="$LAUNCH_DIR/$LABEL.plist"
	if [[ $count -gt 1 ]]; then
		AMBIGUOUS=1
	fi
}

# 検出した LaunchAgent と、複数候補の警告を表示する。status 以外で複数候補なら止まる。
report_agent() {
	if [[ $DETECTED -eq 1 ]]; then
		echo "検出した LaunchAgent: ${LABEL}（${PLIST}）"
	fi
	if [[ $AMBIGUOUS -eq 1 ]]; then
		echo "警告: doc-db の LaunchAgent が複数あります。DOCDB_LAUNCH_LABEL（または DOCDB_LAUNCH_PLIST）で指定してください:" >&2
		printf '%s' "$CANDIDATES" | while IFS= read -r line; do
			[[ -z $line ]] || echo "  $line" >&2
		done
		[[ $1 == status ]] || exit 1
	fi
}

# plist がなければ、原因に気付けるように、候補と指定方法を表示して止まる。
need_plist() {
	[[ -f $PLIST ]] && return 0
	echo "エラー: plist がありません: ${PLIST}" >&2
	local found
	found="$(ls "$LAUNCH_DIR" 2>/dev/null | grep -i 'doc-db' || true)"
	if [[ -n $found ]]; then
		echo "  ${LAUNCH_DIR} にある、doc-db らしいファイル:" >&2
		printf '%s\n' "$found" | while IFS= read -r line; do
			echo "    $line" >&2
		done
	fi
	echo "  別のラベルで登録している場合は、DOCDB_LAUNCH_LABEL（または DOCDB_LAUNCH_PLIST）で指定してください（${GUIDE_URL} を参照）" >&2
	exit 1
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

# 設定ファイルの動作テストの 1 回の制限時間（provider.probe_timeout_seconds）を返す（行が無い古い版では空）。
configured_probe_timeout() {
	[[ -x $BIN ]] || return 0
	"$BIN" --show-config 2>/dev/null | sed -n 's/^provider\.probe_timeout_seconds:[[:space:]]*//p' | head -n 1 || true
}

# 起動の待ち時間（秒）。doc-db は、provider の決定・動作テスト・モデルの識別子の照合が通った後に待受を始める
# （DES-004 §4.1・M-16）ので、待ち時間は動作テストの最長より長くする。
# 動作テストは 1 回の制限時間 t（provider.probe_timeout_seconds。既定 10）で 3 回試し、間に 1 秒・2 秒待つ
# （DES-004 §6.3）。1 つの provider で最長 3t+3 秒、auto で OpenAI が不合格の後に local の動作テストが続くと
# その 2 倍の 6t+6 秒（既定で 66 秒）。これに DB を開く・照合するための余裕 STARTUP_MARGIN_SECONDS を足す（既定で 96 秒）。
STARTUP_MARGIN_SECONDS=30
listen_timeout_seconds() {
	local t tei=0 config
	t="$(configured_probe_timeout)"
	[[ $t =~ ^[0-9]+$ && $t -gt 0 ]] || t=10
	if [[ -x $BIN ]] && config="$("$BIN" --show-config 2>/dev/null)"; then
		if [[ $config == *"local.manage_tei: true"* && $config != *"provider.select: openai"* ]]; then
			tei="$(printf '%s\n' "$config" | sed -n 's/^local\.tei_startup_timeout_seconds:[[:space:]]*//p')"
			[[ $tei =~ ^[0-9]+$ ]] || tei=600
		fi
	fi
	echo $((6 * t + 6 + STARTUP_MARGIN_SECONDS + tei))
}

# 準備の script の場所。リポジトリでは scripts/local/、Homebrew では share/doc-db/ にある。
provision_script() {
	local path="$SELF_DIR/local/provision_models.py"
	[[ -f $path ]] || path="$SELF_DIR/../share/doc-db/provision_models.py"
	echo "$path"
}

# local の自動管理ではモデル保存先が無いと起動できない。再起動で既存プロセスを
# 止める前に確認する。auto は OpenAI で起動できる可能性があるため対象外。
check_models_dir() {
	local config dir
	[[ $DRY_RUN -eq 0 && -x $BIN ]] || return 0
	config="$("$BIN" --show-config 2>/dev/null)" || return 0
	config=$'\n'"$config"$'\n'
	[[ $config == *$'\n'"provider.select: local"$'\n'* && $config == *$'\n'"local.manage_tei: true"$'\n'* ]] || return 0
	dir="$(printf '%s\n' "$config" | sed -n 's/^local\.models_dir:[[:space:]]*//p')"
	[[ -n $dir && ! -d $dir ]] || return 0
	printf 'エラー: モデルの保存先がありません: %s\n' "$dir" >&2
	printf '起動時にダウンロードは行いません。先にモデルを取得してください:\n  python3 %q download %q\n' "$(provision_script)" "$dir" >&2
	return 1
}

# 起動操作前の標準出力ログの末尾を記録する。
begin_startup_progress() {
	[[ $DRY_RUN -eq 0 ]] || return 0
	STARTUP_LOG="$(plist_key "$PLIST" StandardOutPath)"
	STARTUP_LOG_INODE=""
	STARTUP_LOG_OFFSET=0
	STARTUP_LOG_SIZE=0
	STARTUP_LOG_SEEN=0
	if [[ -f $STARTUP_LOG ]]; then
		read -r STARTUP_LOG_INODE STARTUP_LOG_OFFSET < <(stat -f '%i %z' "$STARTUP_LOG" 2>/dev/null) || true
		STARTUP_LOG_SIZE=$STARTUP_LOG_OFFSET
	fi
}

# 操作後に書かれた doc-db の起動通知だけを表示する。古い版やログ設定が無い場合は時間表示だけにする。
show_startup_progress() {
	local inode size phase
	[[ -f $STARTUP_LOG ]] || return 0
	read -r inode size < <(stat -f '%i %z' "$STARTUP_LOG" 2>/dev/null) || return 0
	if [[ $inode != "$STARTUP_LOG_INODE" || $size -lt $STARTUP_LOG_SIZE ]]; then
		STARTUP_LOG_INODE=$inode
		STARTUP_LOG_OFFSET=0
		STARTUP_LOG_SEEN=0
	elif [[ $size -eq $STARTUP_LOG_SIZE ]]; then
		return 0
	fi
	STARTUP_LOG_SIZE=$size
	while IFS= read -r phase; do
		printf '起動進捗: %s\n' "$phase"
		STARTUP_LOG_SEEN=$((STARTUP_LOG_SEEN + 1))
	done < <(tail -c "+$((STARTUP_LOG_OFFSET + 1))" "$STARTUP_LOG" 2>/dev/null |
		awk -v seen="$STARTUP_LOG_SEEN" 'BEGIN { prefix = "doc-db[startup] " } index($0, prefix) == 1 && ++n > seen { print substr($0, length(prefix) + 1) }')
}

# ポートの待受を待つ。old_pid を渡すと、それとは別のプロセスが待受するまで待つ（再起動の確認）。
wait_listening() {
	local port="$1" old_pid="${2:-}" pid limit started deadline next_update now
	local update_interval=5
	[[ $DRY_RUN -eq 1 ]] && return 0
	limit="$(listen_timeout_seconds)"
	echo "待受の開始を待っています（ポート ${port}、最長 ${limit} 秒。起動時の動作テストに時間がかかることがあります）"
	started=$SECONDS
	deadline=$((started + limit))
	next_update=$((started + update_interval))
	while [[ $SECONDS -lt $deadline ]]; do
		pid="$(pid_on_port "$port")"
		show_startup_progress
		if [[ -n $pid && $pid != "$old_pid" ]]; then
			echo "OK: ポート $port で待受中です（PID ${pid}）"
			return 0
		fi
		now=$SECONDS
		if [[ $now -ge $next_update && $now -lt $deadline ]]; then
			echo "待受確認中: $((now - started)) 秒経過（ポート ${port} はまだ待受していません）"
			next_update=$((now + update_interval))
		fi
		sleep 0.2
	done
	echo "エラー: ${limit} 秒待ってもポート $port で待受が始まりません。ログの出力先は ${BIN} --show-config の log.path で確認できます" >&2
	return 1
}

cmd_stop() {
	if registered; then
		run launchctl bootout "$DOMAIN/$LABEL"
		[[ $DRY_RUN -eq 1 ]] || echo "停止: $LABEL の登録を外しました"
		return 0
	fi
	# 未登録でも、設定のポートで doc-db が動いていれば、別のラベルで登録されている可能性がある。
	# 「何もしません」と成功に見せず、止まっていないことを知らせて失敗にする。
	local port pid=""
	port="$(configured_port)"
	[[ -z $port ]] || pid="$(pid_on_port "$port")"
	if [[ -n $pid ]]; then
		echo "警告: $LABEL は登録されていませんが、ポート $port で doc-db が動いています（PID ${pid}）。止めていません。" >&2
		echo "  別のラベルで登録されている可能性があります。$0 status で確認し、DOCDB_LAUNCH_LABEL で指定してください" >&2
		exit 1
	fi
	echo "停止: $LABEL は登録されておらず、動いている doc-db もありません（何もしません）"
}

cmd_start() {
	need_plist
	if registered; then
		echo "起動: $LABEL はすでに登録されています。再起動するなら restart を使ってください"
		return 0
	fi
	check_models_dir || exit 1
	begin_startup_progress
	run launchctl bootstrap "$DOMAIN" "$PLIST"
	wait_listening "$(configured_port)"
}

cmd_restart() {
	need_plist
	check_models_dir || exit 1
	local port old_pid
	port="$(configured_port)"
	old_pid="$(pid_on_port "$port")"
	begin_startup_progress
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
	status | stop | start | restart)
		resolve_agent
		report_agent "$action"
		;;
	esac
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
