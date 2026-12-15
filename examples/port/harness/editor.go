package harness

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"

	reins "github.com/aryehlev/reins/bindings/go"
)

// EditorProvider is the provider name this host serves the scripted editor under.
const EditorProvider = "port.scripted-editor"

// EditorReply is one answer of the scripted editor: a remark and the proposed files.
type EditorReply struct {
	Text  string
	Files []ProposedFile
}

// ScriptedEditor is a deterministic editor model that this host serves (a reins.Model): the
// n-th attempt of a run — n counted from the assistant turns of the request, so a run resumed in
// another process gets the same answers — receives the n-th reply, and later attempts the last
// one. It needs no network and no credentials. It answers in the canonical chat shapes, with a
// propose_port tool call, as a live model is asked to.
type ScriptedEditor struct {
	replies []EditorReply
}

// NewScriptedEditor is an editor with these replies, in order.
func NewScriptedEditor(replies ...EditorReply) *ScriptedEditor {
	return &ScriptedEditor{replies: append([]EditorReply(nil), replies...)}
}

// LoadEditorReplies reads the replies <dir>/<name>.rs: each proposes the file as the crate's
// rust/src/lib.rs.
func LoadEditorReplies(dir string, names ...string) ([]EditorReply, error) {
	var replies []EditorReply
	for _, name := range names {
		content, err := os.ReadFile(filepath.Join(dir, name+".rs"))
		if err != nil {
			return nil, fmt.Errorf("the editor reply %s: %w", name, err)
		}
		replies = append(replies, EditorReply{
			Text:  "Here is the port of the package (" + name + ").",
			Files: []ProposedFile{{Path: "rust/src/lib.rs", Content: string(content)}},
		})
	}
	return replies, nil
}

// Call answers one model call.
func (e *ScriptedEditor) Call(ctx context.Context, call reins.ModelCall, delta func(any)) (any, error) {
	request, err := call.Chat()
	if err != nil {
		return nil, &reins.Error{Code: reins.CodeValidationFailed, Message: "the scripted editor takes a canonical chat request",
			Data: map[string]any{"stage": "input", "reason": err.Error()}}
	}
	offered := false
	for _, tool := range request.Tools {
		offered = offered || tool.Name == ProposeTool
	}
	if !offered || len(e.replies) == 0 {
		return nil, &reins.Error{Code: reins.CodeModelFailed, Message: "the scripted editor answers only requests that offer " + ProposeTool}
	}
	attempt := 0
	for _, message := range request.Messages {
		if message.Role == reins.RoleAssistant {
			attempt++
		}
	}
	reply := e.replies[min(attempt, len(e.replies)-1)]
	args, err := json.Marshal(map[string]any{"files": reply.Files})
	if err != nil {
		return nil, err
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	delta(reins.ChatDelta{Text: reply.Text})
	return reins.ChatOutput{
		Text:      reply.Text,
		ToolCalls: []reins.ProposedCall{{ID: fmt.Sprintf("toolu_port_%d", attempt+1), Name: ProposeTool, Args: args}},
		Stop:      reins.StopToolCalls,
		// A deterministic estimate, four bytes a token, so that usage is the same in every process.
		Usage: reins.ModelUsage{InputTokens: int64(len(call.Args) / 4), OutputTokens: int64((len(args) + len(reply.Text)) / 4)},
	}, nil
}
