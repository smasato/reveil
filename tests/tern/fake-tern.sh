#!/bin/sh
# Stand-in for the `tern` command, covering what reveil's Tern backend
# calls. Its "session daemon" is the directory $FAKE_TERN:
#
#   session            exists once the session was created
#   down               when present, every command fails as without a daemon
#   calls.log          one line per command received
#   panes/ID/argv      the pane's command, one word per line
#   panes/ID/exited    the command's exit status, once it ended
#   panes/ID/pid       written by fake-omp.sh
#   panes/ID/input     what `send` delivered, one line per call
#
# A pane's command really runs, in the background, with TERN_PANE set.
# Two extra commands play events a real Tern causes on its own:
#
#   fake-restart       the daemon restarted: every pane's program is killed
#                      and its command runs again with `--restore x` added
#   fake-fork ID       omp's /fork: a new pane runs pane ID's command with
#                      `--fork x` added
set -u
state=${FAKE_TERN:?}
command=$1
shift
echo "$command $*" >>"$state/calls.log"

fail() {
	echo "tern $command: $1" >&2
	exit 1
}

# start ID WORD...: run a pane's command in the background.
start() {
	id=$1
	shift
	pane="$state/panes/$id"
	mkdir -p "$pane"
	rm -f "$pane/exited" "$pane/pid"
	printf '%s\n' "$@" >"$pane/argv"
	(
		cd "$(cat "$pane/cwd")" || exit 1
		TERN_PANE=$id FAKE_TERN=$state "$@" >"$pane/output" 2>&1
		echo $? >"$pane/exited"
	) </dev/null >/dev/null 2>&1 &
}

# rerun FROM TO WORD...: run pane FROM's command in pane TO with WORD... added.
rerun() {
	from=$1
	to=$2
	shift 2
	added="$*"
	set --
	while IFS= read -r word; do
		set -- "$@" "$word"
	done <"$state/panes/$from/argv"
	# shellcheck disable=SC2086 # the added words are split on purpose
	set -- "$@" $added
	mkdir -p "$state/panes/$to"
	[ "$from" = "$to" ] || cp "$state/panes/$from/cwd" "$state/panes/$to/cwd"
	start "$to" "$@"
}

await() {
	while [ ! -e "$1" ]; do sleep 0.02; done
}

next_id() {
	id=$(($(cat "$state/next" 2>/dev/null || echo 100) + 1))
	echo "$id" >"$state/next"
}

case $command in
fake-restart)
	for pane in "$state"/panes/*/; do
		id=$(basename "$pane")
		[ -e "$pane/exited" ] || {
			await "$pane/pid"
			kill "$(cat "$pane/pid")"
			await "$pane/exited"
		}
		rerun "$id" "$id" --restore x
		await "$pane/exited"
	done
	exit 0
	;;
fake-fork)
	next_id
	rerun "$1" "$id" --fork x
	await "$state/panes/$id/exited"
	echo "$id"
	exit 0
	;;
esac

[ -e "$state/down" ] && fail "no Tern is running"

case $command in
inspect)
	sessions=
	[ -e "$state/session" ] && sessions='{"name":"reveil"}'
	panes=
	for pane in "$state"/panes/*/; do
		[ -e "$pane/argv" ] || continue
		line=$(tr '\n' ' ' <"$pane/argv" | sed 's/\\/\\\\/g; s/"/\\"/g')
		exited=null
		[ -e "$pane/exited" ] && exited=$(cat "$pane/exited")
		panes="$panes${panes:+,}{\"pane\":$(basename "$pane"),\"args\":[\"-c\",\"$line\"],\"exited\":$exited}"
	done
	echo "{\"sessions\":[$sessions],\"panes\":[$panes]}"
	;;
new)
	kind=$1
	shift 2
	cwd=.
	while [ "$1" != -- ]; do
		[ "$1" = --cwd ] && cwd=$2
		shift
	done
	shift
	case $kind in
	session)
		[ -e "$state/session" ] && fail "a session is already called \`reveil\`"
		: >"$state/session"
		;;
	tab) [ -e "$state/session" ] || fail "no session is called \`reveil\`" ;;
	esac
	next_id
	mkdir -p "$state/panes/$id"
	echo "$cwd" >"$state/panes/$id/cwd"
	start "$id" "$@"
	echo "{\"session\":1,\"tab\":$id,\"block\":$id}"
	;;
rename) ;;
send)
	pane="$state/panes/$3"
	[ -e "$pane/argv" ] && [ ! -e "$pane/exited" ] || fail "no block is called \`$3\`"
	echo "$4 $5" >>"$pane/input"
	;;
close)
	pane="$state/panes/$3"
	[ -e "$pane/argv" ] || fail "no block is called \`$3\`"
	[ -e "$pane/exited" ] || kill "$(cat "$pane/pid")" 2>/dev/null
	mkdir -p "$state/closed"
	mv "$pane" "$state/closed/$3"
	;;
*) fail "unknown command" ;;
esac
