#!/bin/sh
# Stand-in for omp with reveil's launch extension loaded, run in a pane of
# fake-tern.sh. It reports to $REVEIL_LAUNCH_DIR/state.json as the extension
# does and reacts to what `tern send` delivered:
#
#   keys Enter    a loop starts ("working")
#   keys Escape   the loop ends aborted
#
# The test steers the rest through files in $FAKE_TERN:
#
#   omp-silent        present at start: never report (the extension is not loaded)
#   omp-approval      present when a loop starts: it then waits for an approval
#   panes/ID/finish   the loop ends normally
#   panes/ID/quit     omp exits
set -u
pane="$FAKE_TERN/panes/$TERN_PANE"
echo $$ >"$pane/pid"
echo "$*" >>"$FAKE_TERN/omp-starts.log"

sessions=
transcript=
while [ $# -gt 0 ]; do
	case $1 in
	--session-dir)
		sessions=$2
		shift
		;;
	--resume)
		transcript=$2
		shift
		;;
	esac
	shift
done
mkdir -p "$sessions"
if [ -z "$transcript" ]; then
	transcript="$sessions/conversation-$TERN_PANE.jsonl"
	: >"$transcript"
fi

seq=0
turns=0
# report PHASE STOP_REASON APPROVALS: the last two as JSON.
report() {
	[ -e "$FAKE_TERN/omp-silent" ] && return
	seq=$((seq + 1))
	# A fixed past time: a finished loop counts as settled at once.
	printf '{"launch_id":"%s","pid":%s,"seq":%s,"updated_at":"2026-01-01T00:00:00Z","phase":"%s","session_file":"%s","session_id":"s","turns":%s,"stop_reason":%s,"approvals":%s,"blocked":0,"moved":[],"resume_key":"key-%s"}' \
		"$REVEIL_LAUNCH_ID" $$ "$seq" "$1" "$transcript" "$turns" "$2" "$3" "$seq" >"$REVEIL_LAUNCH_DIR/state.json.tmp"
	mv "$REVEIL_LAUNCH_DIR/state.json.tmp" "$REVEIL_LAUNCH_DIR/state.json"
}

report idle null '[]'
while :; do
	for request in "$REVEIL_LAUNCH_DIR/resume-key-$seq-"*; do
		[ -f "$request" ] && [ ! -e "$pane/hold-resume" ] || continue
		mv "$request" "$pane/prompts"
		report working null '[]'
	done
	if [ -s "$pane/input" ]; then
		mv "$pane/input" "$pane/input.read"
		while IFS= read -r line; do
			case $line in
			"keys Enter")
				if [ -e "$FAKE_TERN/omp-unsendable" ]; then
					rm "$FAKE_TERN/omp-unsendable"
				else
					report working null '[]'
					[ -e "$FAKE_TERN/omp-approval" ] && report working null '["call-1"]'
				fi
				;;
			"keys Escape")
				turns=$((turns + 1))
				report idle '"aborted"' '[]'
				;;
			esac
		done <"$pane/input.read"
	fi
	if [ -e "$pane/finish" ]; then
		rm "$pane/finish"
		turns=$((turns + 1))
		report idle '"stop"' '[]'
	fi
	[ -e "$pane/quit" ] && exit 0
	sleep 0.02
done
