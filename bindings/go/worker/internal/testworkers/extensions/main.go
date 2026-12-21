// Command extensions is the extensions test worker of the Go worker package
// (conformance/README.md, "The extensions test worker"; protocol revision 1.4). The runtime
// starts it from a run's config.workers; the scenarios workers-run-info,
// workers-controller-capabilities, workers-context-builder and workers-artifacts play it.
//
// Its hello answer offers model, tool, finish, fail and run_info and the worker capabilities
// provide and artifacts. Every value it returns and every output it finishes with has
// served_by "go". It serves the controllers ext.run-info (declares no capabilities),
// ext.signals (declares input and signal) and ext.plain (declares input), the tools ext.capture
// and ext.parity, which put and read artifacts during their calls, and the context builder
// ext.context.
package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"sync"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/worker"
)

// sdk is the served_by of every value.
const sdk = "go"

// maxBaseline bounds what ext.parity reads of its baseline artifact.
const maxBaseline = 1 << 20

// kept is the text artifact ext.capture keeps to itself, per run: ext.parity reads it and must
// be refused.
var kept sync.Map

// runInfo finishes at its first decide request with the request's run_info.
var runInfo = reins.ControllerFunc(func(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
	var info any
	if call.RunInfo != nil {
		info = call.RunInfo
	}
	return reins.Decision{Action: reins.Finish(map[string]any{"run_info": info, "served_by": sdk})}, nil
})

// asker asks for input, then finishes with the response's value (and with the signals' inputs
// when signals is set). It declares its capabilities.
type asker struct {
	capabilities []string
	signals      bool
}

func (a asker) Capabilities() []string { return a.capabilities }

func (a asker) Decide(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
	if call.Event.Type == reins.EventTypeStart {
		return reins.Decision{Action: reins.AskInput("Steer?", nil)}, nil
	}
	output := map[string]any{"served_by": sdk}
	if a.signals {
		inputs := make([]json.RawMessage, 0, len(call.Signals))
		for _, signal := range call.Signals {
			inputs = append(inputs, signal.Input)
		}
		output["signals"] = inputs
	}
	var value any
	if err := call.Event.Decode(&value); err != nil {
		return reins.Decision{}, err
	}
	output["value"] = value
	return reins.Decision{Action: reins.Finish(output)}, nil
}

// code is the code of a protocol error, or "internal" for any other error.
func code(err error) string {
	var failure *reins.Error
	if errors.As(err, &failure) {
		return string(failure.Code)
	}
	return string(reins.CodeInternal)
}

var capture = reins.NewTool(reins.ToolSpec{
	Name:        "ext.capture",
	Description: "Puts its content as a json artifact and returns its reference.",
	InputSchema: map[string]any{
		"type":       "object",
		"properties": map[string]any{"content": map[string]any{"type": "string"}},
		"required":   []string{"content"},
	},
	Effects:    []string{},
	Idempotent: true,
}, func(ctx context.Context, call reins.ToolCall, _ func(any)) (reins.ToolResult, error) {
	var args struct {
		Content string `json:"content"`
	}
	if err := call.Decode(&args); err != nil {
		return reins.ToolResult{}, err
	}
	artifacts := reins.ArtifactsFrom(ctx)
	if artifacts == nil {
		return reins.ToolResult{}, fmt.Errorf("the call has no artifacts")
	}
	baseline, err := artifacts.Put(ctx, reins.ArtifactJSON, "application/json", []byte(args.Content))
	if err != nil {
		return reins.ToolResult{}, err
	}
	secret, err := artifacts.Put(ctx, reins.ArtifactText, "", []byte("not for parity"))
	if err != nil {
		return reins.ToolResult{}, err
	}
	kept.Store(call.Run, secret.Ref)
	// Sent as it is, so that the runtime refuses it: only the runtime creates diff artifacts.
	refused := "accepted"
	if _, err := artifacts.PutArtifact(ctx, reins.ArtifactPut{Kind: "diff", Content: "--- a\n+++ b\n"}); err != nil {
		refused = code(err)
	}
	return reins.ToolResult{Value: map[string]any{"ref": baseline.Ref, "diff_refused": refused, "served_by": sdk}}, nil
})

var parity = reins.NewTool(reins.ToolSpec{
	Name:        "ext.parity",
	Description: "Reads the baseline artifact it is given and the one ext.capture kept.",
	InputSchema: map[string]any{
		"type":       "object",
		"properties": map[string]any{"baseline": map[string]any{"type": "string"}},
		"required":   []string{"baseline"},
	},
	Effects:    []string{},
	Idempotent: true,
}, func(ctx context.Context, call reins.ToolCall, _ func(any)) (reins.ToolResult, error) {
	var args struct {
		Baseline string `json:"baseline"`
	}
	if err := call.Decode(&args); err != nil {
		return reins.ToolResult{}, err
	}
	artifacts := reins.ArtifactsFrom(ctx)
	if artifacts == nil {
		return reins.ToolResult{}, fmt.Errorf("the call has no artifacts")
	}
	content, _, err := artifacts.ReadAll(ctx, "", args.Baseline, maxBaseline)
	if err != nil {
		return reins.ToolResult{}, err
	}
	var baseline any
	if err := json.Unmarshal(content, &baseline); err != nil {
		return reins.ToolResult{}, err
	}
	ref, _ := kept.Load(call.Run)
	name, _ := ref.(string)
	if name == "" {
		name = "missing"
	}
	secret := "read"
	if _, err := artifacts.Read(ctx, "", name); err != nil {
		secret = code(err)
	}
	return reins.ToolResult{Value: map[string]any{"baseline": baseline, "secret": secret, "served_by": sdk}}, nil
})

// contextBuilder puts one message of context before the first message of the model action's
// args.
var contextBuilder = reins.ContextBuilderFunc(func(ctx context.Context, request reins.ContextRequest) (reins.ContextValue, error) {
	var args map[string]any
	if err := json.Unmarshal(request.Args, &args); err != nil {
		return reins.ContextValue{}, err
	}
	text := "Context from " + sdk + "."
	messages, _ := args["messages"].([]any)
	args["messages"] = append([]any{map[string]any{"role": "user", "content": text}}, messages...)
	return reins.ContextValue{
		Args:  args,
		Items: []reins.ContextItem{{Source: "worker", Ref: sdk, Bytes: int64(len(text)), Selected: true}},
	}, nil
})

func main() {
	err := worker.Serve(context.Background(), worker.Options{
		Name: "go-extensions",
		Controllers: map[string]reins.Controller{
			"ext.run-info": runInfo,
			"ext.signals":  asker{capabilities: []string{reins.CapInput, reins.CapSignal}, signals: true},
			"ext.plain":    asker{capabilities: []string{reins.CapInput}},
		},
		Tools:           []reins.Tool{capture, parity},
		ContextBuilders: map[string]reins.ContextBuilder{"ext.context": contextBuilder},
		Capabilities: []string{
			reins.CapModel, reins.CapTool, reins.CapFinish, reins.CapFail, reins.CapRunInfo,
			reins.CapProvide, reins.CapArtifacts,
		},
	})
	if err != nil {
		fmt.Fprintln(os.Stderr, "extensions:", err)
		os.Exit(1)
	}
}
