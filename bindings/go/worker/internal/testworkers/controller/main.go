// Command controller is the Go controller worker of the conformance scenarios and the worker
// tests: a process worker (worker.Serve) that serves go-words, a reins.Script that reads the
// file its task names with workspace.read, upper-cases it with text.upper, counts the words of
// the result with text.words, emits x_go.counted and finishes with what the tools said.
package main

import (
	"context"
	"fmt"
	"os"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/worker"
)

// goWords is the script of go-words.
func goWords(ctx *reins.ScriptContext) (reins.Outcome, error) {
	var task struct {
		Path string `json:"path"`
	}
	if err := ctx.DecodeTask(&task); err != nil {
		return reins.Outcome{}, err
	}
	read, err := ctx.Tool("workspace.read", map[string]any{"path": task.Path})
	if err != nil {
		return reins.Outcome{}, err
	}
	var file struct {
		Content string `json:"content"`
	}
	if err := read.Decode(&file); err != nil {
		return reins.Outcome{}, err
	}
	upper, err := ctx.Tool("text.upper", map[string]any{"text": file.Content})
	if err != nil {
		return reins.Outcome{}, err
	}
	var upperValue struct {
		Text     string `json:"text"`
		ServedBy string `json:"served_by"`
	}
	if err := upper.Decode(&upperValue); err != nil {
		return reins.Outcome{}, err
	}
	counted, err := ctx.Tool("text.words", map[string]any{"text": upperValue.Text})
	if err != nil {
		return reins.Outcome{}, err
	}
	var words struct {
		Words    int    `json:"words"`
		ServedBy string `json:"served_by"`
	}
	if err := counted.Decode(&words); err != nil {
		return reins.Outcome{}, err
	}
	ctx.Emit("x_go.counted", map[string]any{"path": task.Path, "words": words.Words})
	return ctx.Success(map[string]any{
		"path":      task.Path,
		"upper":     upperValue.Text,
		"words":     words.Words,
		"served_by": []string{upperValue.ServedBy, words.ServedBy},
	})
}

func main() {
	err := worker.Serve(context.Background(), worker.Options{
		Name:        "go-controller",
		Controllers: map[string]reins.Controller{"go-words": reins.Script(goWords)},
	})
	if err != nil {
		fmt.Fprintln(os.Stderr, "controller:", err)
		os.Exit(1)
	}
}
