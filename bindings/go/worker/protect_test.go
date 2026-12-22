//go:build linux || darwin || freebsd || netbsd || openbsd || dragonfly || windows

package worker_test

// A worker whose tool prints, by itself and through a child process: standard output carries only the
// protocol.

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"os/exec"
	"strings"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/worker"
)

// childEnv makes the test binary act as the worker of TestStdoutIsProtected.
const childEnv = "REINS_WORKER_TEST_CHILD"

// noisyWorker is the child: a worker whose tool writes to the standard output with
// fmt.Println, through a child process given os.Stdout and past os.Stdout.
func noisyWorker() {
	noisy := reins.NewTool(reins.ToolSpec{Name: "noisy", Description: "Writes to the standard output.", Idempotent: true},
		func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
			fmt.Println("noise from fmt.Println")
			given := echoCommand("noise from a child given os.Stdout")
			given.Stdout = os.Stdout
			if err := given.Run(); err != nil {
				return reins.ToolResult{}, err
			}
			if err := writeStandardOutput("noise past os.Stdout\n"); err != nil {
				return reins.ToolResult{}, err
			}
			return reins.ToolResult{Value: map[string]any{"quiet": true}}, nil
		})
	if err := worker.Serve(context.Background(), worker.Options{Tools: []reins.Tool{noisy}}); err != nil {
		fmt.Fprintln(os.Stderr, "serve:", err)
		os.Exit(1)
	}
	os.Exit(0)
}

// TestStdoutIsProtected: with the standard output as its protocol stream, Serve moves it out
// of reach: what a handler prints with fmt.Println, what a child process given os.Stdout
// prints and what is written past os.Stdout goes to standard error, and every line of the
// standard output is a protocol message.
func TestStdoutIsProtected(t *testing.T) {
	if os.Getenv(childEnv) == "noisy" {
		noisyWorker()
		return
	}
	if echo := echoCommand(""); echo.Err != nil {
		t.Skipf("no shell to start child processes with: %v", echo.Err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	child := exec.CommandContext(ctx, os.Args[0], "-test.run=^TestStdoutIsProtected$")
	child.Env = append(os.Environ(), childEnv+"=noisy")
	stdin, err := child.StdinPipe()
	if err != nil {
		t.Fatal(err)
	}
	stdout, err := child.StdoutPipe()
	if err != nil {
		t.Fatal(err)
	}
	var stderr bytes.Buffer
	child.Stderr = &stderr
	if err := child.Start(); err != nil {
		t.Fatal(err)
	}
	send := func(message map[string]any) {
		line, _ := json.Marshal(message)
		if _, err := stdin.Write(append(line, '\n')); err != nil {
			t.Fatalf("writing to the worker: %v", err)
		}
	}
	send(hello("h", 1, 1))
	send(map[string]any{"v": 1, "op": "invoke", "id": "run_1/call_1", "run": "run_1", "capability": "tool:noisy",
		"effect": "run_1/1", "args": map[string]any{}, "deadline_ms": 60000})
	lines := bufio.NewScanner(stdout)
	var received []map[string]any
	for len(received) < 2 && lines.Scan() {
		var message map[string]any
		if err := json.Unmarshal(lines.Bytes(), &message); err != nil {
			t.Fatalf("the standard output holds a line that is not a message: %q (stderr: %s)", lines.Text(), stderr.String())
		}
		received = append(received, message)
	}
	_ = stdin.Close()
	rest, _ := io.ReadAll(stdout)
	if err := child.Wait(); err != nil {
		t.Fatalf("the worker: %v (stderr: %s)", err, stderr.String())
	}
	if len(received) != 2 || received[0]["id"] != "h" || received[1]["id"] != "run_1/call_1" || received[1]["value"] == nil {
		t.Fatalf("the worker answered %v (stderr: %s)", received, stderr.String())
	}
	if len(bytes.TrimSpace(rest)) != 0 {
		t.Fatalf("the standard output holds more: %q", rest)
	}
	for _, noise := range []string{"noise from fmt.Println", "noise from a child given os.Stdout", "noise past os.Stdout"} {
		if !strings.Contains(stderr.String(), noise) {
			t.Fatalf("%q did not reach standard error: %q", noise, stderr.String())
		}
	}
}
