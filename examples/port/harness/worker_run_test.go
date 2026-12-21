package harness_test

import (
	"context"
	"os/exec"
	"path/filepath"
	"testing"
	"time"

	"github.com/aryehlev/reins/examples/port/internal/porttest"
)

// runScript calls the parity worker's run() on commands that leave a child behind which holds
// their output open for a minute: one that waits for it, and one that ends at once.
const runScript = `
import importlib.util, os, sys, time
spec = importlib.util.spec_from_file_location("parity_worker", sys.argv[1])
worker = importlib.util.module_from_spec(spec)
spec.loader.exec_module(worker)
CHILD = "import subprocess, sys; child = subprocess.Popen([sys.executable, '-I', '-c', 'import time; time.sleep(60)']); print('started', flush=True); "
for name, then, limit, want in (
    ("waits", "child.wait()", 5.0, (None, "timeout")),
    ("ends", "", 30.0, (0, None)),
):
    call = worker.Call("invoke", 60000)
    began = time.monotonic()
    code, out, err, reason = worker.run(call, [sys.executable, "-I", "-c", CHILD + then], os.path.dirname(sys.argv[1]), dict(os.environ), limit)
    took = time.monotonic() - began
    if (code, reason) != want or out.split() != [b"started"] or took > 20:
        sys.exit("%s: code %r, reason %r, output %r, errors %r after %.1f s" % (name, code, reason, out, err, took))
`

// TestTheWorkerEndsWhatAProgramLeftBehind checks on every platform that a program under test
// cannot hold the worker by leaving a child with its output: the time limit ends both, and a
// program that has ended is answered for at once.
func TestTheWorkerEndsWhatAProgramLeftBehind(t *testing.T) {
	worker, err := filepath.Abs(filepath.Join("..", "parity", "parity_worker.py"))
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 50*time.Second)
	defer cancel()
	command := exec.CommandContext(ctx, porttest.Need(t).Python, "-I", "-c", runScript, worker)
	// A child that is left holds this output as well.
	command.WaitDelay = time.Second
	if out, err := command.CombinedOutput(); err != nil {
		t.Fatalf("%v\n%s", err, out)
	}
}
