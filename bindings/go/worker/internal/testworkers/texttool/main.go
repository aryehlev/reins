// Command texttool is the Go tool worker of the conformance scenarios and the worker tests: a
// process worker (worker.Serve) that serves text.words.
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
	err := worker.Serve(context.Background(), worker.Options{Name: "go-texttool", Tools: []reins.Tool{words.Tool()}})
	if err != nil {
		fmt.Fprintln(os.Stderr, "texttool:", err)
		os.Exit(1)
	}
}
