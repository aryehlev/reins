// Package words is the tool of the Go test workers: text.words, served by the process worker
// texttool and by the remote worker remote, so that both transports run the same tool code.
package words

import (
	"context"
	"fmt"
	"strings"

	reins "github.com/aryehlev/reins/bindings/go"
)

// Tool is text.words: {"text"} to {"words", "served_by": "go"}, with the passing evidence
// "words" whose summary is "<n> words".
func Tool() reins.Tool {
	return reins.NewTool(reins.ToolSpec{
		Name:        "text.words",
		Description: "Count the words of a text.",
		Effects:     []string{},
		Idempotent:  true,
		InputSchema: map[string]any{
			"type":                 "object",
			"properties":           map[string]any{"text": map[string]any{"type": "string"}},
			"required":             []any{"text"},
			"additionalProperties": false,
		},
	}, func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
		var args struct {
			Text string `json:"text"`
		}
		if err := call.Decode(&args); err != nil {
			return reins.ToolResult{}, err
		}
		count := len(strings.Fields(args.Text))
		return reins.ToolResult{
			Value:    map[string]any{"words": count, "served_by": "go"},
			Evidence: []reins.Evidence{{Name: "words", Passed: true, Summary: fmt.Sprintf("%d words", count)}},
		}, nil
	})
}
