"""The raw HTTP integration under a hostile server: the Ruby remote worker (ruby/wire.rb) and sh/host.sh.

    cd examples && python3 -m pytest raw/test_raw_http_faults.py -q

A server written here, on raw sockets, answers what reins-runtime never would: bodies that break off, never end,
are far larger than a message, or come gzip-compressed unasked; wrong media types; redirects to another port;
500 with Retry-After; Retry-After values that would stop a client for years; pages of events that skip or repeat
one; leases whose renewals trickle, expire or are cancelled while the handler sleeps or never returns; Unicode
and replies larger than a message; and error messages that quote the client's own token. Standard library only,
offline; it skips when ruby, curl or jq is missing.
"""

from __future__ import annotations

import json
import os
import queue
import secrets
import shutil
import signal
import socket
import subprocess
import threading
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Callable, Union

import pytest

HERE = Path(__file__).resolve().parent
WIRE = HERE / "ruby" / "wire.rb"
HOST_SH = HERE / "sh" / "host.sh"

RUBY = shutil.which("ruby")
CURL = shutil.which("curl")
JQ = shutil.which("jq")
pytestmark = pytest.mark.skipif(not (RUBY and CURL and JQ), reason="needs ruby, curl and jq on PATH")

MAX_BODY = 16 * 1024 * 1024
FLOOD = 64 * 1024 * 1024  # what a flooding answer offers; a client that stops at MAX_BODY takes far less
REASONS = {200: "OK", 204: "No Content", 307: "Temporary Redirect", 401: "Unauthorized", 409: "Conflict",
           410: "Gone", 500: "Internal Server Error"}


@dataclass
class Request:
    method: str
    target: str
    headers: dict
    body: bytes
    at: float

    def json(self):
        return json.loads(self.body)


Writer = Callable[[socket.socket], None]
Answer = Union[bytes, Writer]


def answer(status: int, body: str | bytes = b"", *headers: str, content_type: str | None = "application/json") -> bytes:
    data = body.encode() if isinstance(body, str) else body
    head = [f"HTTP/1.1 {status} {REASONS.get(status, 'Status')}", "Connection: close"]
    if status != 204:
        head.append(f"Content-Length: {len(data)}")
        if content_type:
            head.append(f"Content-Type: {content_type}")
    head.extend(headers)
    return ("\r\n".join(head) + "\r\n\r\n").encode() + data


def error(status: int, code: str, message: str, *headers: str, **extra) -> bytes:
    return answer(status, json.dumps({"error": {"code": code, "message": message, **extra}}), *headers)


class Server:
    """An HTTP/1.1 server on raw sockets: one request per connection, answered by `handler`."""

    def __init__(self, handler: Callable[[Request], Answer]):
        self.handler = handler
        self.sock = socket.create_server(("127.0.0.1", 0))
        self.url = f"http://127.0.0.1:{self.sock.getsockname()[1]}"
        self.requests: list[Request] = []
        self.sent: dict[str, int] = {}
        self.lock = threading.Lock()
        self.arrived = threading.Condition(self.lock)
        threading.Thread(target=self._accept, daemon=True).start()

    def close(self) -> None:
        self.sock.close()

    def _accept(self) -> None:
        while True:
            try:
                conn, _ = self.sock.accept()
            except OSError:
                return
            threading.Thread(target=self._serve, args=(conn,), daemon=True).start()

    def _serve(self, conn: socket.socket) -> None:
        with conn:
            reader = conn.makefile("rb")
            line = reader.readline(65536)
            if not line:
                return
            method, target, _ = line.decode("latin-1").split(" ", 2)
            headers = {}
            while True:
                header = reader.readline(65536)
                if header in (b"\r\n", b"\n", b""):
                    break
                name, _, value = header.decode("latin-1").partition(":")
                headers[name.strip().lower()] = value.strip()
            body = reader.read(int(headers.get("content-length", "0")))
            request = Request(method, target, headers, body, time.monotonic())
            with self.arrived:
                self.requests.append(request)
                self.arrived.notify_all()
            reply = self.handler(request)
            try:
                if callable(reply):
                    reply(conn)
                else:
                    conn.sendall(reply)
            except OSError:
                pass

    def matching(self, prefix: str) -> list[Request]:
        with self.lock:
            return [r for r in self.requests if r.target.startswith(prefix)]

    def wait_for(self, prefix: str, count: int = 1, timeout: float = 30.0) -> list[Request]:
        deadline = time.monotonic() + timeout
        with self.arrived:
            while True:
                found = [r for r in self.requests if r.target.startswith(prefix)]
                if len(found) >= count or time.monotonic() >= deadline:
                    return found
                self.arrived.wait(max(deadline - time.monotonic(), 0.01))

    def flood(self, label: str, chunked: bool) -> Writer:
        """An answer that offers FLOOD bytes of body; records how many the client took before it hung up."""

        def write(conn: socket.socket) -> None:
            framing = "Transfer-Encoding: chunked" if chunked else f"Content-Length: {FLOOD}"
            conn.sendall(f"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{framing}\r\nConnection: close\r\n\r\n"
                         .encode())
            piece = b" " * 65536
            sent = 0
            try:
                while sent < FLOOD:
                    conn.sendall(b"10000\r\n" + piece + b"\r\n" if chunked else piece)
                    sent += len(piece)
                if chunked:
                    conn.sendall(b"0\r\n\r\n")
            except OSError:
                pass
            finally:
                with self.lock:
                    self.sent[label] = sent

        return write


def broken_off(conn: socket.socket) -> None:
    """A body that announces 200 bytes and ends after 20."""
    conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 200\r\nConnection: close\r\n\r\n"
                 b'{"events": [], "next"')


def trickle(seconds: float) -> Writer:
    """A chunked JSON body that sends one space every 0.2 s and never ends (or ends after `seconds`)."""

    def write(conn: socket.socket) -> None:
        conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n"
                     b"Connection: close\r\n\r\n")
        until = time.monotonic() + seconds
        try:
            while time.monotonic() < until:
                conn.sendall(b"1\r\n \r\n")
                time.sleep(0.2)
        except OSError:
            pass

    return write


def new_token() -> str:
    return secrets.token_urlsafe(32)


def write_secret(path: Path, text: str) -> Path:
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "w") as handle:
        handle.write(text + "\n")
    return path


def stop(proc: subprocess.Popen, grace: float = 40.0) -> int:
    """Stops a process this test started, by its PID: SIGTERM, then SIGKILL after `grace` seconds."""
    if proc.poll() is None:
        proc.send_signal(signal.SIGTERM)
        try:
            proc.wait(timeout=grace)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=10)
    return proc.returncode


def clean_env() -> dict:
    return {k: v for k, v in os.environ.items() if not k.startswith("REINS_")}


# ---------------------------------------------------------------------------------------------------------------
# The Ruby remote worker

FAULT_TOOLS = """# frozen_string_literal: true

require WIRE

# Tools that misbehave on purpose, served over the lease loop of wire.rb.
class FaultTools
  SCHEMA = { "type" => "object" }.freeze

  def info
    { "name" => "fault-tools", "version" => "0.1.0" }
  end

  def capabilities
    []
  end

  def provides
    tools = %w[slow stuck echo huge].map do |name|
      { "name" => name, "description" => "#{name}.", "input_schema" => SCHEMA, "effects" => [], "idempotent" => true }
    end
    { "tools" => tools }
  end

  def serves?(capability)
    capability.start_with?("tool:")
  end

  def invoke(request, _context)
    args = request["args"]
    case request["capability"]
    when "tool:slow"
      sleep(args["seconds"])
      { "value" => { "slept" => args["seconds"] } }
    when "tool:stuck"
      sleep # never returns
    when "tool:echo" then { "value" => args }
    when "tool:huge" then { "value" => "\\u20ac" * (6 << 20) } # 18 MiB of UTF-8
    end
  end
end

Reins::Wire.main(FaultTools.new, ARGV)
"""


class Worker:
    """The fault tools as remote worker `w` of `server`, with its token in a file and its stderr in another."""

    def __init__(self, tmp: Path, server: Server, token: str):
        script = tmp / "fault_tools.rb"
        script.write_text(FAULT_TOOLS.replace("require WIRE", f"require {json.dumps(str(WIRE))}"))
        token_file = write_secret(tmp / "worker.token", token)
        self.log_path = tmp / "worker.log"
        self.log = open(self.log_path, "wb")
        self.proc = subprocess.Popen(
            [RUBY, str(script), "--http", server.url, "--worker", "w", "--token-file", str(token_file)],
            stdin=subprocess.DEVNULL, stdout=self.log, stderr=self.log, env=clean_env())

    def stop(self) -> int:
        code = stop(self.proc)
        self.log.close()
        return code

    def text(self) -> str:
        return self.log_path.read_text(errors="replace")


def hello_answer() -> bytes:
    return answer(200, json.dumps({"protocol": 1, "capabilities": ["model", "tool", "finish", "fail"]}))


def lease_answer(lease: str, call: str, tool: str, args: dict, expires_ms: int = 30000) -> bytes:
    request = {"v": 1, "op": "invoke", "id": call, "capability": f"tool:{tool}", "run": "r", "args": args,
               "deadline_ms": 60000}
    return answer(200, json.dumps({"lease": lease, "expires_in_ms": expires_ms, "request": request}))


def lease_of(target: str) -> str:
    return target.split("/leases/")[1].split("/")[0]


def test_ruby_worker_cuts_off_answers_that_break_or_never_end(tmp_path):
    token = new_token()
    polls: queue.Queue = queue.Queue()

    def handle(request: Request) -> Answer:
        if request.target.endswith("/hello"):
            return hello_answer()
        if request.target.endswith("/lease"):
            try:
                return polls.get_nowait()
            except queue.Empty:
                time.sleep(0.2)
                return answer(204)
        return answer(200, "{}")

    server = Server(handle)
    faults = {
        "broken off": broken_off,
        "not JSON": answer(200, "<html>busy</html>", content_type="text/html"),
        "gzip unasked": answer(200, b"\x1f\x8b\x08\x00 not gzip at all", "Content-Encoding: gzip"),
        "too long": server.flood("too long", chunked=False),
        "endless": server.flood("endless", chunked=True),
    }
    for fault in faults.values():
        polls.put(fault)
        polls.put(answer(204))  # a protocol answer between faults: the backoff starts again
    polls.put(lease_answer("l-after", "c-after", "echo", {"still": "serving"}))
    worker = Worker(tmp_path, server, token)
    try:
        replies = server.wait_for("/v1/workers/w/leases/l-after/reply", timeout=60)
        assert replies, f"no reply after the faults; the worker said:\n{worker.text()}"
        assert replies[0].json() == {"v": 1, "id": "c-after", "value": {"still": "serving"}}
        for label in ("too long", "endless"):
            assert server.sent[label] < FLOOD * 5 // 8, f"{label}: the worker read {server.sent[label]} bytes"
        assert worker.proc.poll() is None, worker.text()
        for request in server.requests:
            assert request.headers.get("accept-encoding", "identity") == "identity", request.headers
    finally:
        assert worker.stop() == 0, worker.text()
        server.close()
    assert token not in worker.text()


def test_ruby_worker_honours_retry_after_and_keeps_its_token(tmp_path):
    token = new_token()
    elsewhere = Server(lambda request: hello_answer())
    busy = error(500, "internal", "busy", "Retry-After: 2", retryable=True, data={"reason": "too_many_requests"})
    hellos = [busy]
    polls = [
        busy,
        answer(204, b"", "Retry-After: 99999999999999"),  # not a number of seconds the protocol allows: ignored
        error(307, "moved", "try elsewhere", f"Location: {elsewhere.url}/v1/workers/w/lease"),
        error(401, "unauthorized", f"the token Bearer {token} is not known", 'WWW-Authenticate: Bearer error="invalid_token"',
              data={"reason": "token_invalid", "token": token}),
    ]

    def handle(request: Request) -> Answer:
        if request.target.endswith("/hello"):
            return hellos.pop(0) if hellos else hello_answer()
        if request.target.endswith("/lease"):
            return polls.pop(0) if polls else answer(204)
        return answer(200, "{}")

    server = Server(handle)
    worker = Worker(tmp_path, server, token)
    try:
        assert worker.proc.wait(timeout=60) == 3, worker.text()  # the 401 stops it
        hello, lease = server.matching("/v1/workers/w/hello"), server.matching("/v1/workers/w/lease")
        assert len(hello) == 2 and hello[1].at - hello[0].at >= 1.9, [r.at for r in hello]
        assert len(lease) == 4 and lease[1].at - lease[0].at >= 1.9, [r.at for r in lease]
        assert elsewhere.requests == []
        assert all(r.headers["authorization"] == f"Bearer {token}" for r in server.requests)
    finally:
        worker.stop()
        server.close()
        elsewhere.close()
    text = worker.text()
    assert "lease refused (unauthorized" in text, text
    assert token not in text, text


def test_ruby_worker_leases_under_slow_late_trickling_stuck_unicode_and_huge_handlers(tmp_path):
    token = new_token()
    unicode = "é € 😀   \u0000 \"quoted\" \\ " + "ü" * 70000
    renewals = {
        "l-slow": lambda: answer(200, '{"expires_in_ms":1000}'),
        "l-late": lambda: error(410, "lease_expired", "the lease is over", data={"reason": "expired"}),
        "l-trickle": lambda: trickle(10),
        "l-stuck": lambda: error(409, "cancelled", "run r was cancelled", data={"lease": "l-stuck"}),
    }
    polls = [
        lease_answer("l-unicode", "c-unicode", "echo", {"text": unicode}),
        lease_answer("l-huge", "c-huge", "huge", {}),
        lease_answer("l-slow", "c-slow", "slow", {"seconds": 2.5}, expires_ms=1000),
        lease_answer("l-late", "c-late", "slow", {"seconds": 2}, expires_ms=1000),
        lease_answer("l-trickle", "c-trickle", "slow", {"seconds": 3}, expires_ms=1500),
        lease_answer("l-stuck", "c-stuck", "stuck", {}, expires_ms=1000),
        lease_answer("l-after", "c-after", "echo", {"still": "serving"}),
    ]

    def handle(request: Request) -> Answer:
        if request.target.endswith("/hello"):
            return hello_answer()
        if request.target.endswith("/lease"):
            if polls:
                return polls.pop(0)
            time.sleep(0.2)
            return answer(204)
        if request.target.endswith("/renew"):
            return renewals[lease_of(request.target)]()
        return answer(200, "{}")

    server = Server(handle)
    worker = Worker(tmp_path, server, token)
    try:
        after = server.wait_for("/v1/workers/w/leases/l-after/reply", timeout=45)
        assert after, f"a stuck handler kept the only lease slot; the worker said:\n{worker.text()}"
        replies = {lease_of(r.target): r for r in server.matching("/v1/workers/w/leases/") if r.target.endswith("/reply")}
        renews = [lease_of(r.target) for r in server.matching("/v1/workers/w/leases/") if r.target.endswith("/renew")]

        assert replies["l-unicode"].json() == {"v": 1, "id": "c-unicode", "value": {"text": unicode}}
        huge = replies["l-huge"]
        assert len(huge.body) < MAX_BODY
        assert huge.json()["error"]["code"] == "internal", huge.body[:300]
        assert replies["l-slow"].json() == {"v": 1, "id": "c-slow", "value": {"slept": 2.5}}
        assert renews.count("l-slow") >= 3, renews
        # A lease that is over (410 on renew; renewals that never answered before it expired; 409 cancelled) gets
        # no reply: whatever the handler returns later is too late.
        for lease in ("l-late", "l-trickle", "l-stuck"):
            assert lease not in replies, f"{lease} was answered after it ended; the worker said:\n{worker.text()}"
        assert renews.count("l-trickle") >= 1
    finally:
        assert worker.stop() == 0, worker.text()
        server.close()
    text = worker.text()
    assert "request c-stuck: not replying (cancelled); its handler has not returned" in text, text
    assert "request c-trickle: not replying (lease_expired)" in text, text
    assert token not in text


def test_ruby_worker_renews_a_tiny_lease_at_most_ten_times_a_second(tmp_path):
    """A runtime that answers every renewal with expires_in_ms 1 does not make the worker renew in a tight loop:
    renewals are at least 0.1 s apart, and the handler still replies."""
    token = new_token()
    polls = [lease_answer("l-tiny", "c-tiny", "slow", {"seconds": 1}, expires_ms=1)]

    def handle(request: Request) -> Answer:
        if request.target.endswith("/hello"):
            return hello_answer()
        if request.target.endswith("/lease"):
            if polls:
                return polls.pop(0)
            time.sleep(0.2)
            return answer(204)
        if request.target.endswith("/renew"):
            return answer(200, '{"expires_in_ms":1}')
        return answer(200, "{}")

    server = Server(handle)
    worker = Worker(tmp_path, server, token)
    try:
        assert server.wait_for("/v1/workers/w/leases/l-tiny/reply", timeout=30), worker.text()
        renewals = sum(1 for r in server.matching("/v1/workers/w/leases/l-tiny/") if r.target.endswith("/renew"))
        assert 2 <= renewals <= 20, f"{renewals} renewals in a second"
    finally:
        assert worker.stop() == 0, worker.text()
        server.close()
    assert token not in worker.text()


# ---------------------------------------------------------------------------------------------------------------
# sh/host.sh

RUN = "r1"
RESULT = json.dumps({"run": RUN, "status": "completed", "diffs": [], "evidence": [], "pending": [],
                     "usage": {"steps": 1, "input_tokens": 0, "output_tokens": 0, "cost_usd": 0, "elapsed_ms": 1}})


def event(seq: int, kind: str = "test.note", **extra) -> dict:
    return {"type": kind, "run": RUN, "seq": seq, **extra}


def page(events: list[dict], nxt: int, done: bool = False, *headers: str) -> bytes:
    return answer(200, json.dumps({"events": events, "next": nxt, "status": "completed" if done else "running",
                                   "done": done}), *headers)


class FakeRuntime:
    """The host operations host.sh uses; each path answers from its own list, then with its last answer."""

    def __init__(self, answers: dict[str, list[Answer]]):
        self.answers = answers
        self.server = Server(self.handle)

    def handle(self, request: Request) -> Answer:
        path = request.target.split("?")[0]
        key = f"{request.method} {path}"
        if request.method == "GET" and path.endswith("/events"):
            key += "?after=" + request.target.split("after=")[1].split("&")[0]
        queue_ = self.answers.get(key)
        if not queue_:
            return error(404, "not_found", f"nothing for {key}")
        return queue_.pop(0) if len(queue_) > 1 else queue_[0]


def run_host(runtime: FakeRuntime, token: str, tmp: Path, *extra: str, env_extra: dict | None = None,
             timeout: float = 60) -> tuple[int, str, str]:
    start = tmp / "start.json"
    start.write_text(json.dumps({"task": {"kind": "fault-test"}}))
    env = dict(clean_env(), REINS_TOKEN_FILE=str(write_secret(tmp / f"host-{secrets.token_hex(4)}.token", token)),
               **(env_extra or {}))
    proc = subprocess.Popen(["sh", str(HOST_SH), "--url", runtime.server.url, "--start", str(start), "--run", RUN,
                             "--wait-ms", "1000", *extra],
                            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env,
                            start_new_session=True)
    try:
        out, err = proc.communicate(timeout=timeout)
    except subprocess.TimeoutExpired:
        os.killpg(proc.pid, signal.SIGKILL)  # host.sh and the curl or sleep it waits on: all started here
        out, err = proc.communicate(timeout=10)
        pytest.fail(f"host.sh still running after {timeout} s; it said:\n{err.decode(errors='replace')}")
    return proc.returncode, out.decode(errors="replace"), err.decode(errors="replace")


def test_host_sh_retries_honours_retry_after_and_resumes_after_broken_answers(tmp_path):
    token = new_token()
    busy = error(500, "internal", "busy", "Retry-After: 2", retryable=True, data={"reason": "too_many_requests"})
    approval = event(3, "approval.requested", id="q1", tool="file.write", args_hash="h", effects=[], paths=[],
                     workspace_revision="w")
    runtime = FakeRuntime({
        "POST /v1/runs": [busy, answer(200, json.dumps({"run": RUN, "status": "running"}))],
        f"GET /v1/runs/{RUN}/events?after=0": [broken_off, page([event(1), event(2)], 2)],
        f"GET /v1/runs/{RUN}/events?after=2": [page([approval], 3, False, "Retry-After: 2")],
        f"POST /v1/runs/{RUN}/requests/q1/resolve": [answer(200, json.dumps({"request": "q1"}))],
        f"GET /v1/runs/{RUN}/events?after=3": [page([event(4, "run.completed")], 4, True)],
        f"GET /v1/runs/{RUN}/result": [answer(200, RESULT)],
    })
    try:
        code, out, err = run_host(runtime, token, tmp_path)
        assert code == 0, err
        assert json.loads(out)["status"] == "completed"
        starts = runtime.server.matching("/v1/runs")
        starts = [r for r in starts if r.method == "POST" and r.target == "/v1/runs"]
        assert len(starts) == 2 and starts[1].at - starts[0].at >= 1.9, err
        reads = {r.target.split("after=")[1].split("&")[0]: r for r in runtime.server.requests if "/events?" in r.target}
        # The Retry-After came with the page; the resolve in between had none and changes nothing.
        assert reads["3"].at - reads["2"].at >= 1.9, err
        resolve = runtime.server.matching(f"/v1/runs/{RUN}/requests/q1/resolve")
        assert [r.json()["response"]["decision"] for r in resolve] == ["allow"]
        assert all(r.headers["authorization"] == f"Bearer {token}" for r in runtime.server.requests)
        assert token not in err + out
    finally:
        runtime.server.close()


def test_host_sh_refuses_pages_that_skip_or_repeat_events_and_waits_that_never_end(tmp_path):
    token = new_token()
    started = answer(200, json.dumps({"run": RUN, "status": "running"}))
    done = page([], 3, True)
    cases = {
        "a skipped event": {f"GET /v1/runs/{RUN}/events?after=0": [page([event(1), event(3)], 3)]},
        "a repeated event": {f"GET /v1/runs/{RUN}/events?after=0": [page([event(1), event(2)], 2)],
                             f"GET /v1/runs/{RUN}/events?after=2": [page([event(2), event(3)], 3)]},
        "a next that skips": {f"GET /v1/runs/{RUN}/events?after=0": [page([event(1)], 5)]},
        "a Retry-After of years": {f"GET /v1/runs/{RUN}/events?after=0": [page([], 0, False, "Retry-After: 99999999")]},
    }
    for name, answers in cases.items():
        runtime = FakeRuntime({"POST /v1/runs": [started], f"GET /v1/runs/{RUN}/events?after=3": [done],
                               f"GET /v1/runs/{RUN}/result": [answer(200, RESULT)], **answers})
        try:
            began = time.monotonic()
            code, out, err = run_host(runtime, token, tmp_path, timeout=30)
            assert code == 4, f"{name}: exit {code}\n{err}"
            assert time.monotonic() - began < 20, name
            assert "does not continue it" in err or "asks to wait 99999999 s" in err, f"{name}: {err}"
        finally:
            runtime.server.close()


def test_host_sh_bounds_bodies_follows_no_redirect_and_never_shows_its_token(tmp_path):
    token = new_token()
    elsewhere = Server(lambda request: answer(200, json.dumps({"run": RUN, "status": "running"})))
    started = answer(200, json.dumps({"run": RUN, "status": "running"}))

    # A body far larger than a message, with and without a length: curl stops at 16 MiB, twice, then gives up.
    for chunked in (False, True):
        runtime = FakeRuntime({"POST /v1/runs": [started]})
        label = f"events chunked={chunked}"
        runtime.answers[f"GET /v1/runs/{RUN}/events?after=0"] = [runtime.server.flood(label, chunked)]
        try:
            code, _, err = run_host(runtime, token, tmp_path, "--attempts", "2")
            assert code == 4, err
            assert runtime.server.sent[label] < FLOOD * 5 // 8, f"{label}: host.sh read {runtime.server.sent[label]} bytes"
        finally:
            runtime.server.close()

    # A redirect to another port is not followed, also when a curl configuration file says to follow redirects
    # and to send credentials along.
    curl_home = tmp_path / "curl-home"
    curl_home.mkdir()
    (curl_home / ".curlrc").write_text("location-trusted\n")
    moved = error(307, "moved", "elsewhere", f"Location: {elsewhere.url}/v1/runs")
    for env_extra in ({}, {"CURL_HOME": str(curl_home)}):
        runtime = FakeRuntime({"POST /v1/runs": [moved]})
        try:
            code, _, err = run_host(runtime, token, tmp_path, env_extra=env_extra)
            assert code == 4 and "HTTP 307" in err, err
        finally:
            runtime.server.close()
    assert elsewhere.requests == [], [r.headers for r in elsewhere.requests]
    elsewhere.close()

    # A server that quotes the token back does not get it printed.
    runtime = FakeRuntime({"POST /v1/runs": [error(401, "unauthorized", f"the token {token} is not known",
                                                   data={"token": token})]})
    try:
        code, out, err = run_host(runtime, token, tmp_path)
        assert code == 4 and "unauthorized: the token [token] is not known" in err, err
        assert token not in out + err
    finally:
        runtime.server.close()
