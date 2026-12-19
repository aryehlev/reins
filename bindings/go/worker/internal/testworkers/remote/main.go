// Command remote is the Go remote worker of the conformance scenarios and the worker tests: it
// serves text.words over the runtime's HTTP endpoint (worker.ServeHTTP), with the endpoint, the
// token file and its name from REINS_URL, REINS_TOKEN_FILE and REINS_WORKER, and prints a line
// "ready" once the runtime accepted its announcement.
package main

import (
	"context"
	"fmt"
	"os"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/worker"
	"github.com/aryehlev/reins/bindings/go/worker/internal/testworkers/words"
)

func main() {
	err := worker.ServeHTTP(context.Background(), worker.HTTPOptions{
		Options: worker.Options{Name: "go-remote", Tools: []reins.Tool{words.Tool()}},
		Ready:   func() { fmt.Println("ready") },
	})
	if err != nil {
		fmt.Fprintln(os.Stderr, "remote:", err)
		os.Exit(1)
	}
}
