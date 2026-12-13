#!/bin/sh
# Stand-in for the `tern` command, covering what reveil's Tern backend
# calls. Its "session daemon" is the directory $FAKE_TERN:
#
#   session            exists once the session was created
#   down               when present, every command fails as without a daemon
#   inspect-enter      holds a pane id: the next `inspect` takes a second,
#                      during which a human presses Enter in that pane
#   calls.log          one line per command received
#   panes/ID/argv      the pane's command, one word per line
#   panes/ID/exited    the command's exit status, once it ended
#   panes/ID/pid       written by fake-omp.sh
#   panes/ID/input     what `send` delivered, one line per call
#   panes/ID/tab       the tab the pane is in, when not a tab of its own
#
# A pane's command really runs, in the background, with TERN_PANE set.
# Three extra commands play what Tern or a human does on their own:
#
#   fake-restart       the daemon restarted: every pane's program is killed
#                      and its command runs again with `--restore x` added
#   fake-fork ID       omp's /fork: a new pane runs pane ID's command with
#                      `--fork x` added
#   fake-split ID      a human splits pane ID's tab: a new pane there runs
#                      a shell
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
fake-split)
	next_id
	mkdir -p "$state/panes/$id"
	cp "$state/panes/$1/cwd" "$state/panes/$id/cwd"
	echo "$1" >"$state/panes/$id/tab"
	# shellcheck disable=SC2016 # expanded by the pane's shell
	start "$id" /bin/sh -c 'echo $$ >"$FAKE_TERN/panes/$TERN_PANE/pid"; exec sleep 300'
	await "$state/panes/$id/pid"
	echo "$id"
	exit 0
	;;
esac

[ -e "$state/down" ] && fail "no Tern is running"

case $command in
inspect)
	if [ -e "$state/inspect-enter" ]; then
		echo "keys Enter" >>"$state/panes/$(cat "$state/inspect-enter")/input"
		rm "$state/inspect-enter"
		sleep 1
	fi
	panes=
	tabs=
	for pane in "$state"/panes/*/; do
		[ -e "$pane/argv" ] || continue
		id=$(basename "$pane")
		line=$(tr '\n' ' ' <"$pane/argv" | sed 's/\\/\\\\/g; s/"/\\"/g')
		exited=null
		[ -e "$pane/exited" ] && exited=$(cat "$pane/exited")
		session_file=null
		if [ -e "$pane/session-file" ]; then
			session_file="\"$(cat "$pane/session-file")\""
		fi
		args="[\"-c\",\"$line\"]"
		if [ -e "$pane/restore" ]; then
			args="[\"omp\",\"--restore\",\"$(cat "$pane/restore")\"]"
		fi
		panes="$panes${panes:+,}{\"pane\":$id,\"args\":$args,\"exited\":$exited,\"omp_session_file\":$session_file}"
		[ -e "$pane/tab" ] && continue
		blocks="{\"id\":$id}"
		for other in "$state"/panes/*/; do
			[ "$(cat "$other/tab" 2>/dev/null)" = "$id" ] && blocks="$blocks,{\"id\":$(basename "$other")}"
		done
		tabs="$tabs${tabs:+,}{\"id\":$id,\"blocks\":[$blocks]}"
	done
	sessions=
	[ -e "$state/session" ] && sessions="{\"name\":\"reveil\",\"tabs\":[$tabs]}"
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
focus)
	[ -e "$state/panes/$3/argv" ] || fail "no block is called \`$3\`"
	printf '%s\n' "$3" >"$state/focused"
	;;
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
