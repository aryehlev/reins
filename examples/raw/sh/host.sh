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
# writes itself). `ps` therefore shows neither the token nor the Authorization header.

set -uf # no pathname expansion: words split from JSON are never globbed

me=host.sh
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

say() { printf '%s: %s\n' "$me" "$*" >&2; }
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
	status=$(curl --silent --show-error --max-time "$max_time" --request "$_method" \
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

# call METHOD PATH [BODY_FILE]: api, repeated after transport failures. Every operation this script repeats
# is safe to repeat (section 10.3): reads, resolve (already_resolved) and start with a chosen run ID.
call() {
	_try=0
	while :; do
		api "$@"
		[ "$status" != 000 ] && return 0
		_try=$((_try + 1))
		[ "$_try" -lt "$attempts" ] || die 4 "$1 $2: no protocol answer after $_try attempts"
		sleep "$_try"
	done
}

error_code() { jq -r '.error.code // empty' "$tmp/body"; }
error_text() { jq -r '"\(.error.code): \(.error.message)"' "$tmp/body" 2>/dev/null || echo "HTTP $status"; }

# Section 11.7: Retry-After is a number of seconds before the next waiting request of this principal.
honour_retry_after() {
	_after=$(sed -n 's/^[Rr][Ee][Tt][Rr][Yy]-[Aa][Ff][Tt][Ee][Rr]:[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$tmp/headers" | head -n 1)
	[ -n "$_after" ] && sleep "$_after"
	return 0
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
	honour_retry_after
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
