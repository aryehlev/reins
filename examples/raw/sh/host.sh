#!/bin/sh
# A Reins host in POSIX shell and curl, written from protocol/README.md sections 8, 10.3, 10.4 and 11 alone.
#
# It starts a run over the HTTP binding, follows its durable events with long polls (section 8.4), answers every
# approval request with the decision given on the command line (section 8.7), fetches the result (section 8.10)
# and, if asked, the diff artifacts of the result (section 8.11). Its exit status is the outcome of the run.
#
#   REINS_TOKEN_FILE=/path/to/host.token sh host.sh --url http://127.0.0.1:8411 --start start.json
#
# jq is used to read and build JSON. Reading members out of arbitrary JSON with sed or awk is wrong on legal
# input (escaped quotes inside strings, member order, nesting, the same member name at several depths), and a
# host that misreads an approval request is worse than one that needs jq.
#
# The bearer token never appears on a command line: it is read from the file named by REINS_TOKEN_FILE, or from
# the variable REINS_TOKEN (which is then removed from the environment, so curl and jq do not inherit it), and
# handed to curl on its standard input as a config line (`--config -` with a here-document, which the shell
# writes itself). `ps` therefore shows neither the token nor the Authorization header. Nothing this script prints
# shows it either, even where a server quotes it back in an error message. curl reads no configuration file
# (`-q`): a ~/.curlrc with `--location-trusted` would otherwise send the token to wherever a redirect points.
#
# What a server answers is bounded: at most 16 MiB a body (section 11.7) and --max-time per exchange; a page of
# events must continue exactly where the last one ended (sections 8.4 and 8.13); a 500 marked retryable is sent
# again after its Retry-After, and a Retry-After longer than 600 s ends the script rather than leave it waiting.

set -uf # no pathname expansion: words split from JSON are never globbed

me=host.sh
token=
url=
start=
run=
decision=allow
wait_ms=30000
events_out=
diff_out=
attempts=6
chunk=1048576

usage() {
	cat >&2 <<'EOF'
usage: host.sh --url URL --start FILE [--run ID] [--decision allow|deny] [--wait-ms N]
               [--events-out FILE] [--diff-out FILE] [--chunk-bytes N] [--attempts N]

  --url URL          the runtime's HTTP endpoint, for example http://127.0.0.1:8411
  --start FILE       StartParams of the run (task and config) as JSON; --run sets or replaces its "run"
  --run ID           the run ID; chosen by this script when absent, so that start can be repeated safely
  --decision D       answer to every approval request: allow (default) or deny
  --wait-ms N        long-poll wait of each events read, 0 to 60000 (default 30000)
  --events-out FILE  append every durable event, one JSON object per line
  --diff-out FILE    write the diffs of the result (the artifacts in result.diffs) to FILE
  --chunk-bytes N    bytes asked for per artifact read, 1 to 1048576 (default 1048576)
  --attempts N       tries of each HTTP exchange before giving up on transport failures, 1 to 20 (default 6)

The bearer token comes from the file named by REINS_TOKEN_FILE, or from REINS_TOKEN; never from arguments.
Standard output: the result of the run as one JSON line. Standard error: progress.
Exit status: 0 completed, 1 failed, 3 cancelled, 2 usage or token error, 4 HTTP or protocol failure.
EOF
	exit 2
}

# Everything goes to standard error through here, with the token replaced wherever a server put it.
say() {
	_said="$me: $*"
	if [ -n "$token" ]; then
		while :; do
			case $_said in
			*"$token"*) _said="${_said%%"$token"*}[token]${_said#*"$token"}" ;;
			*) break ;;
			esac
		done
	fi
	printf '%s\n' "$_said" >&2
}
die() { _code=$1; shift; say "$*"; exit "$_code"; }

while [ $# -gt 0 ]; do
	case $1 in
	--url) [ $# -ge 2 ] || usage; url=$2; shift 2 ;;
	--start) [ $# -ge 2 ] || usage; start=$2; shift 2 ;;
	--run) [ $# -ge 2 ] || usage; run=$2; shift 2 ;;
	--decision) [ $# -ge 2 ] || usage; decision=$2; shift 2 ;;
	--wait-ms) [ $# -ge 2 ] || usage; wait_ms=$2; shift 2 ;;
	--events-out) [ $# -ge 2 ] || usage; events_out=$2; shift 2 ;;
	--diff-out) [ $# -ge 2 ] || usage; diff_out=$2; shift 2 ;;
	--attempts) [ $# -ge 2 ] || usage; attempts=$2; shift 2 ;;
	--chunk-bytes) [ $# -ge 2 ] || usage; chunk=$2; shift 2 ;;
	--token | --token=*) die 2 "a token is never taken from the command line; use REINS_TOKEN_FILE or REINS_TOKEN" ;;
	-h | --help) usage ;;
	*) say "unknown argument: $1"; usage ;;
	esac
done

[ -n "$url" ] && [ -n "$start" ] || usage
case $url in http://* | https://*) ;; *) die 2 "--url must be an http or https URL" ;; esac
url=${url%/}
case $decision in allow | deny) ;; *) die 2 "--decision is allow or deny" ;; esac
case $wait_ms in '' | *[!0-9]*) die 2 "--wait-ms is a number" ;; esac
[ "$wait_ms" -le 60000 ] || die 2 "--wait-ms is at most 60000"
case $attempts in '' | *[!0-9]*) die 2 "--attempts is a number" ;; esac
[ "$attempts" -ge 1 ] && [ "$attempts" -le 20 ] || die 2 "--attempts is 1 to 20"
case $chunk in '' | 0* | *[!0-9]*) die 2 "--chunk-bytes is a number from 1" ;; esac
[ "$chunk" -le 1048576 ] || die 2 "--chunk-bytes is at most 1048576"
command -v curl >/dev/null 2>&1 || die 2 "curl is required"
command -v jq >/dev/null 2>&1 || die 2 "jq is required"
[ -r "$start" ] || die 2 "cannot read $start"

# The token (section 11.2): b64token of RFC 6750, 32 to 1024 characters; a client MUST NOT send another.
if [ -n "${REINS_TOKEN_FILE:-}" ]; then
	token=$(cat "$REINS_TOKEN_FILE") || die 2 "cannot read the token file"
elif [ -n "${REINS_TOKEN:-}" ]; then
	token=$REINS_TOKEN
else
	die 2 "no token: set REINS_TOKEN_FILE (a file holding the token) or REINS_TOKEN"
fi
unset REINS_TOKEN
case $token in
'' | *[!A-Za-z0-9._~+/=-]* | *=[!=]*) die 2 "the token is not a b64token (RFC 6750)" ;;
esac
[ ${#token} -ge 32 ] && [ ${#token} -le 1024 ] || die 2 "the token is not 32 to 1024 characters long"

umask 077
tmp=$(mktemp -d) || die 4 "cannot make a temporary directory"
trap 'rm -rf "$tmp"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

max_time=$((wait_ms / 1000 + 30)) # longer than any wait (section 11.4)
max_body=16777216                 # section 11.7
max_retry_after=600

# api METHOD PATH [BODY_FILE]: one HTTP exchange. Sets $status (000 for a transport failure) and leaves the body
# in $tmp/body and the headers in $tmp/headers. A status that comes without a JSON body, other than 204, is not
# a protocol answer (section 11.3); it is reported as 000 too.
api() {
	_method=$1
	_path=$2
	_body=${3:-}
	if [ -n "$_body" ]; then
		set -- --data-binary "@$_body" --header 'Content-Type: application/json'
	else
		set --
	fi
	status=$(curl -q --silent --show-error --max-time "$max_time" --max-filesize "$max_body" --request "$_method" \
		--header 'Accept: application/json' --output "$tmp/body" --dump-header "$tmp/headers" \
		--write-out '%{http_code}' --config - "$@" "$url$_path" <<EOF
header = "Authorization: Bearer $token"
EOF
	) || status=000
	if [ "$status" != 000 ] && [ "$status" != 204 ] &&
		! grep -qi '^content-type:[[:space:]]*application/json' "$tmp/headers"; then
		say "$_method $_path: HTTP $status without a JSON body"
		status=000
	fi
}

error_code() { jq -r '.error.code // empty' "$tmp/body"; }
error_text() { jq -r '"\(.error.code): \(.error.message)"' "$tmp/body" 2>/dev/null || echo "HTTP $status"; }

# retry_after HEADERS WHAT: section 11.7, Retry-After is a number of seconds (at least 1) before the next such
# request of this principal. Sets $after to it, or to nothing when the answer has none or a value that is not a
# number of seconds. A wait longer than $max_retry_after is not waited out: the script gives up instead.
retry_after() {
	after=$(sed -n 's/^[Rr][Ee][Tt][Rr][Yy]-[Aa][Ff][Tt][Ee][Rr]:[[:space:]]*\([0-9][0-9]*\)[[:space:]]*$/\1/p' "$1" | head -n 1)
	[ -n "$after" ] || return 0
	after=${after#"${after%%[!0]*}"} # without leading zeros
	[ -n "$after" ] || after=1
	if [ ${#after} -gt 6 ] || [ "$after" -gt "$max_retry_after" ]; then
		die 4 "$2: the server asks to wait $after s before the next request, longer than $max_retry_after s"
	fi
	return 0
}

# call METHOD PATH [BODY_FILE]: api, repeated after transport failures, and after a 500 marked retryable (a
# limit of requests in flight, section 11.7) once its Retry-After has passed. Every operation this script
# repeats is safe to repeat (section 10.3): reads, resolve (already_resolved) and start with a chosen run ID.
call() {
	_try=0
	while :; do
		api "$@"
		if [ "$status" = 000 ]; then
			_why="no protocol answer"
		elif [ "$status" = 500 ] && [ "$(jq -r '.error.retryable // false' "$tmp/body" 2>/dev/null)" = true ]; then
			_why=$(error_text)
		else
			return 0
		fi
		_try=$((_try + 1))
		[ "$_try" -lt "$attempts" ] || die 4 "$1 $2: $_why after $_try attempts"
		after=
		[ "$status" = 000 ] || retry_after "$tmp/headers" "$1 $2"
		say "$1 $2: $_why; trying again"
		sleep "${after:-$_try}"
	done
}

# Path parameters are percent-encoded (section 11.3); jq's @uri keeps exactly A-Z a-z 0-9 - _ . ~.
encode() { jq -rn --arg v "$1" '$v | @uri'; }

if [ -z "$run" ]; then
	run="raw-sh-$(date +%Y%m%d%H%M%S)-$$"
fi
jq -c --arg run "$run" '.run = $run' "$start" >"$tmp/start.json" 2>/dev/null || die 2 "$start is not a JSON object"
run_path=$(encode "$run")

# start (section 8.3). A repeated start of the same run answers conflict/run_exists: the run is ours already.
call POST /v1/runs "$tmp/start.json"
case $status in
200) say "started $run ($(jq -r .status "$tmp/body"))" ;;
409)
	[ "$(jq -r '.error.data.reason // empty' "$tmp/body")" = run_exists ] || die 4 "start: $(error_text)"
	say "$run exists already; following it"
	;;
*) die 4 "start: HTTP $status $(error_text)" ;;
esac

# resolve REQUEST: answer one approval request (section 8.7); the identity is the token's principal.
resolve() {
	jq -n --arg d "$decision" '{response: {decision: $d, reason: "decided by host.sh"}}' >"$tmp/resolve.json"
	call POST "/v1/runs/$run_path/requests/$(encode "$1")/resolve" "$tmp/resolve.json"
	case $status:$(error_code) in
	200:*) say "resolved $1: $decision" ;;
	409:already_resolved) say "resolved $1 before: $decision stands" ;;
	409:request_not_pending) say "$1 is no longer pending ($(jq -r '.error.data.state' "$tmp/body"))" ;;
	*) die 4 "resolve $1: HTTP $status $(error_text)" ;;
	esac
}

# Follow the durable events with long polls (sections 8.4 and 11.4), from the cursor 0.
cursor=0
while :; do
	call GET "/v1/runs/$run_path/events?after=$cursor&wait_ms=$wait_ms"
	[ "$status" = 200 ] || die 4 "events: HTTP $status $(error_text)"
	cp "$tmp/body" "$tmp/page"
	cp "$tmp/headers" "$tmp/page-headers" # resolve below replaces $tmp/headers
	# Durable events have no gaps (section 8.13) and a page starts right after the cursor (section 8.4): a page
	# that skipped or repeated one would lose or double an approval request.
	jq -e --argjson after "$cursor" '[.events[].seq] as $seqs
		| $seqs == [range($after + 1; $after + 1 + ($seqs | length))] and .next == $after + ($seqs | length)' \
		"$tmp/page" >/dev/null 2>&1 ||
		die 4 "events: the page after $cursor does not continue it (skipped or repeated durable events)"
	jq -c '.events[]' "$tmp/page" >"$tmp/events" || die 4 "events: the page is not an EventsResult"
	while IFS= read -r event; do
		[ -n "$events_out" ] && printf '%s\n' "$event" >>"$events_out"
		set -- $(printf '%s' "$event" | jq -r '[.seq, .type, (.tool // .name // "")] | map(tostring) | join(" ")')
		say "event ${1:-?} ${2:-?} ${3:-}"
		# Unknown types are skipped (section 8.13); approval requests are answered.
		if [ "${2:-}" = approval.requested ]; then
			request=$(printf '%s' "$event" | jq -r '.id')
			say "approval $request: tool $(printf '%s' "$event" | jq -c '{tool, args_hash, effects, paths, workspace_revision}')"
			resolve "$request"
		fi
	done <"$tmp/events"
	cursor=$(jq -r '.next' "$tmp/page")
	[ "$(jq -r '.done' "$tmp/page")" = true ] && break
	retry_after "$tmp/page-headers" events
	[ -z "$after" ] || sleep "$after"
done

# The result (section 8.10).
call GET "/v1/runs/$run_path/result"
[ "$status" = 200 ] || die 4 "result: HTTP $status $(error_text)"
cp "$tmp/body" "$tmp/result"
outcome=$(jq -r '.status' "$tmp/result")

# Diffs stay behind artifact references (section 5.4); read each one in chunks until eof (section 8.11). Each
# chunk is decoded as its own `encoding` says: a text artifact may come back as base64 where a chunk is not
# valid UTF-8 on its own.
if [ -n "$diff_out" ]; then
	: >"$diff_out"
	jq -r '.diffs[].ref' "$tmp/result" >"$tmp/refs"
	while IFS= read -r ref; do
		offset=0
		while :; do
			call GET "/v1/runs/$run_path/artifacts/$(encode "$ref")?offset=$offset&limit=$chunk"
			[ "$status" = 200 ] || die 4 "artifact $ref: HTTP $status $(error_text)"
			case $(jq -r '.encoding' "$tmp/body") in
			utf8) jq -j '.content' "$tmp/body" >>"$diff_out" ;;
			base64) jq -r '.content' "$tmp/body" | base64 -d >>"$diff_out" || die 4 "artifact $ref: bad base64" ;;
			*) die 4 "artifact $ref: unknown encoding" ;;
			esac
			offset=$(jq -r '.next' "$tmp/body")
			[ "$(jq -r '.eof' "$tmp/body")" = true ] && break
		done
	done <"$tmp/refs"
fi

jq -c . "$tmp/result"
case $outcome in
completed) exit 0 ;;
failed) say "the run failed: $(jq -r '"\(.error.code): \(.error.message)"' "$tmp/result")"; exit 1 ;;
cancelled) exit 3 ;;
*) die 4 "the run ended in an unexpected status: $outcome" ;;
esac
