"""Records every line that crosses a worker's pipes, without changing a byte.

    python3 pipe_tap.py LOG -- PROGRAM ARGS...

The runtime starts this script as the worker command; it starts PROGRAM, copies the runtime's lines to
PROGRAM's standard input and PROGRAM's lines to its own standard output, and appends each line to LOG with a
one-byte prefix: `>` for runtime to worker, `<` for worker to runtime. Lines are split on LF only (section 2.1)
and kept as bytes, so test_raw.py can check what really crossed the pipe. A last line without its LF is logged
with a second prefix byte `~`, so that it cannot pass for a complete line. Standard error is passed through.
"""

import subprocess
import sys
import threading


def main() -> int:
    if len(sys.argv) < 4 or sys.argv[2] != "--":
        sys.stderr.write("usage: pipe_tap.py LOG -- PROGRAM ARGS...\n")
        return 2
    log = open(sys.argv[1], "ab", buffering=0)
    lock = threading.Lock()
    child = subprocess.Popen(sys.argv[3:], stdin=subprocess.PIPE, stdout=subprocess.PIPE)

    def record(prefix: bytes, line: bytes) -> None:
        with lock:
            if line.endswith(b"\n"):
                log.write(prefix + line)
            else:
                log.write(prefix + b"~" + line + b"\n")

    def runtime_to_worker() -> None:
        try:
            for line in sys.stdin.buffer:
                record(b">", line)
                child.stdin.write(line)
                child.stdin.flush()
        except (BrokenPipeError, ValueError):
            pass
        finally:
            try:
                child.stdin.close()
            except (BrokenPipeError, ValueError):
                pass

    def worker_to_runtime() -> None:
        out = sys.stdout.buffer
        for line in child.stdout:
            record(b"<", line)
            try:
                out.write(line)
                out.flush()
            except BrokenPipeError:
                break

    reader = threading.Thread(target=runtime_to_worker, daemon=True)
    reader.start()
    writer = threading.Thread(target=worker_to_runtime)
    writer.start()
    code = child.wait()
    writer.join()
    return code


if __name__ == "__main__":
    sys.exit(main())
