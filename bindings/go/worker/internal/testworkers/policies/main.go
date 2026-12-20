// Command policies is the Go policy worker of the worker tests (protocol sections 7.8 and 11.6,
// revision 1.4). It serves two policies: review, which allows every tool but denies erase and
// defers ask to a person, and slow, which never answers. Over pipes it is a process worker
// (worker.Serve); when REINS_URL is set it is a remote worker (worker.ServeHTTP) and prints a
// line "ready" once the runtime accepted its announcements.
//
// Its one argument is a directory where it records what happened: a line per query in
// <policy>.log, and for each query of slow that ended a line in slow.ended, "cancelled" (the
// runtime cancelled it) or "deadline" (its deadline passed first).
package main

import (
	"context"
	"errors"
	"fmt"
	"os"
	"path/filepath"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/worker"
)

func main() {
	if len(os.Args) != 2 {
		fmt.Fprintln(os.Stderr, "policies: usage: policies <directory>")
		os.Exit(2)
	}
	dir := os.Args[1]
	policies := map[string]reins.Policy{
		"review": reins.PolicyFunc(func(ctx context.Context, query reins.PolicyQuery) (reins.PolicyDecision, error) {
			record(dir, "review.log", query.Tool+"\n")
			switch query.Tool {
			case "erase":
				return reins.PolicyDeny("erasing needs a person"), nil
			case "ask":
				return reins.PolicyDefer("a person decides", 0), nil
			}
			return reins.PolicyAllow("reviewed"), nil
		}),
		"slow": reins.PolicyFunc(func(ctx context.Context, query reins.PolicyQuery) (reins.PolicyDecision, error) {
			record(dir, "slow.log", query.Tool+"\n")
			<-ctx.Done()
			if errors.Is(ctx.Err(), context.DeadlineExceeded) {
				record(dir, "slow.ended", "deadline\n")
			} else {
				record(dir, "slow.ended", "cancelled\n")
			}
			return reins.PolicyDecision{}, ctx.Err()
		}),
	}
	opts := worker.Options{Name: "go-policies", Policies: policies}
	var err error
	if os.Getenv(worker.URLEnv) != "" {
		err = worker.ServeHTTP(context.Background(), worker.HTTPOptions{Options: opts, Ready: func() { fmt.Println("ready") }})
	} else {
		err = worker.Serve(context.Background(), opts)
	}
	if err != nil {
		fmt.Fprintln(os.Stderr, "policies:", err)
		os.Exit(1)
	}
}

// record appends a line to a file of the directory.
func record(dir, name, line string) {
	file, err := os.OpenFile(filepath.Join(dir, name), os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o600)
	if err != nil {
		fmt.Fprintln(os.Stderr, "policies:", err)
		return
	}
	defer file.Close()
	if _, err := file.WriteString(line); err != nil {
		fmt.Fprintln(os.Stderr, "policies:", err)
	}
}
