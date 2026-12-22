// Worker is a program that serves a tool to a Reins runtime: the tool "syntax", which parses every Go file of
// the project. The runtime starts it, once for each run that uses it, and talks to it over its standard input
// and output:
//
//	go build -o checks ./examples/worker   # in bindings/go; on Windows, -o checks.exe
//
// A run gets its tool with tools.Worker("checks", reins.Worker{Command: []string{path}}, "syntax").
package main

import (
	"context"
	"go/parser"
	"go/token"
	"io/fs"
	"log"
	"os"
	"path"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/worker"
)

var syntax = reins.NewTool(reins.ToolSpec{
	Name:        "syntax",
	Description: "Parse every Go file.",
	Effects:     []string{reins.EffectFSRead},
	Idempotent:  true,
}, func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
	project := os.DirFS(call.Workspace.Root)
	errors := []string{}
	err := fs.WalkDir(project, ".", func(name string, entry fs.DirEntry, err error) error {
		if err != nil || entry.IsDir() || path.Ext(name) != ".go" {
			return err
		}
		text, err := fs.ReadFile(project, name)
		if err != nil {
			return err
		}
		if _, err := parser.ParseFile(token.NewFileSet(), name, text, 0); err != nil {
			errors = append(errors, err.Error())
		}
		return nil
	})
	return reins.ToolResult{
		Value:    map[string]any{"errors": errors},
		Evidence: []reins.Evidence{{Name: "syntax", Passed: len(errors) == 0}},
	}, err
})

func main() {
	err := worker.Serve(context.Background(), worker.Options{Name: "checks", Tools: []reins.Tool{syntax}})
	if err != nil {
		log.Fatal(err)
	}
}
