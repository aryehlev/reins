package reins

import (
	"encoding/json"
	"fmt"
)

// The canonical chat shapes of model adapters (section 7.7, schema/model.schema.json). A
// controller sends a ChatRequest as the args of a model action and receives a ChatOutput as the
// value of the model event; a served Model receives the one and returns the other.

// Chat roles.
const (
	RoleUser      = "user"
	RoleAssistant = "assistant"
)

// Why a model stopped.
const (
	StopEnd          = "end"
	StopToolCalls    = "tool_calls"
	StopMaxTokens    = "max_tokens"
	StopStopSequence = "stop_sequence"
	StopRefusal      = "refusal"
)

// ChatRequest is the canonical args of a model action.
type ChatRequest struct {
	System      string                    `json:"system,omitempty"`
	Messages    []Message                 `json:"messages"`
	Tools       []ChatTool                `json:"tools,omitempty"`
	MaxTokens   int64                     `json:"max_tokens,omitempty"`
	Temperature *float64                  `json:"temperature,omitempty"`
	Stop        []string                  `json:"stop,omitempty"`
	Options     map[string]map[string]any `json:"options,omitempty"`
}

// Message is one message of a conversation. Content is a string or a list of blocks.
type Message struct {
	Role string `json:"role"`
	// Text is the content when it is a plain string.
	Text string `json:"-"`
	// Blocks is the content when it is a list of blocks; it takes precedence over Text.
	Blocks []ContentBlock `json:"-"`
	// Raw is provider-specific content, one member per provider name.
	Raw map[string]json.RawMessage `json:"-"`
}

// UserText is a user message with plain text.
func UserText(text string) Message { return Message{Role: RoleUser, Text: text} }

// AssistantText is an assistant message with plain text.
func AssistantText(text string) Message { return Message{Role: RoleAssistant, Text: text} }

// MarshalJSON writes content as a string or as blocks.
func (m Message) MarshalJSON() ([]byte, error) {
	members := map[string]any{"role": m.Role}
	if m.Blocks != nil {
		members["content"] = m.Blocks
	} else {
		members["content"] = m.Text
	}
	if len(m.Raw) > 0 {
		members["raw"] = m.Raw
	}
	return json.Marshal(members)
}

// UnmarshalJSON reads either form of content.
func (m *Message) UnmarshalJSON(data []byte) error {
	var decoded struct {
		Role    string                     `json:"role"`
		Content json.RawMessage            `json:"content"`
		Raw     map[string]json.RawMessage `json:"raw"`
	}
	if err := json.Unmarshal(data, &decoded); err != nil {
		return err
	}
	*m = Message{Role: decoded.Role, Raw: decoded.Raw}
	content := trimSpace(decoded.Content)
	switch {
	case len(content) == 0:
		return fmt.Errorf("reins: a message without content")
	case content[0] == '"':
		return json.Unmarshal(content, &m.Text)
	default:
		m.Blocks = []ContentBlock{}
		return json.Unmarshal(content, &m.Blocks)
	}
}

// Content block types.
const (
	BlockText       = "text"
	BlockToolUse    = "tool_use"
	BlockToolResult = "tool_result"
)

// ContentBlock is a text block, a tool call the model proposed in an earlier turn (tool_use),
// or the result of one (tool_result).
type ContentBlock struct {
	Type string `json:"type"`
	// Text of a text block.
	Text string `json:"text,omitempty"`
	// ID, Name and Input of a tool_use block.
	ID    string          `json:"id,omitempty"`
	Name  string          `json:"name,omitempty"`
	Input json.RawMessage `json:"input,omitempty"`
	// ToolUseID, Content and IsError of a tool_result block; Content is a string or a list of
	// text blocks.
	ToolUseID string          `json:"tool_use_id,omitempty"`
	Content   json.RawMessage `json:"content,omitempty"`
	IsError   bool            `json:"is_error,omitempty"`
}

// MarshalJSON writes the members of the block's type.
func (b ContentBlock) MarshalJSON() ([]byte, error) {
	switch b.Type {
	case BlockText:
		return json.Marshal(map[string]any{"type": b.Type, "text": b.Text})
	case BlockToolUse:
		input, err := object(b.Input, "the input of a tool_use block")
		if err != nil {
			return nil, err
		}
		return json.Marshal(map[string]any{"type": b.Type, "id": b.ID, "name": b.Name, "input": input})
	case BlockToolResult:
		members := map[string]any{"type": b.Type, "tool_use_id": b.ToolUseID}
		if b.Content == nil {
			members["content"] = ""
		} else {
			members["content"] = b.Content
		}
		if b.IsError {
			members["is_error"] = true
		}
		return json.Marshal(members)
	default:
		return nil, fmt.Errorf("reins: unknown content block type %q", b.Type)
	}
}

// TextBlock is a text block.
func TextBlock(text string) ContentBlock { return ContentBlock{Type: BlockText, Text: text} }

// ToolResultBlock is the result of a proposed tool call, as text.
func ToolResultBlock(toolUseID, text string, isError bool) ContentBlock {
	content, _ := json.Marshal(text)
	return ContentBlock{Type: BlockToolResult, ToolUseID: toolUseID, Content: content, IsError: isError}
}

// ChatTool is a tool the model may propose to call.
type ChatTool struct {
	Name        string `json:"name"`
	Description string `json:"description"`
	InputSchema any    `json:"input_schema"`
}

// ProposedCall is a tool call the model proposed. It is a proposal only: nothing runs until
// the controller issues its own tool action, and its name and arguments are untrusted.
type ProposedCall struct {
	ID   string          `json:"id"`
	Name string          `json:"name"`
	Args json.RawMessage `json:"args"`
}

// ChatOutput is the canonical value of a model event.
type ChatOutput struct {
	Text      string                     `json:"text"`
	ToolCalls []ProposedCall             `json:"tool_calls"`
	Stop      string                     `json:"stop"`
	Usage     ModelUsage                 `json:"usage"`
	Raw       map[string]json.RawMessage `json:"raw,omitempty"`
}

// MarshalJSON writes tool_calls as an array even when there are none.
func (o ChatOutput) MarshalJSON() ([]byte, error) {
	type plain ChatOutput
	copied := plain(o)
	if copied.ToolCalls == nil {
		copied.ToolCalls = []ProposedCall{}
	}
	return json.Marshal(copied)
}

// ChatDelta is the canonical delta of a model adapter.
type ChatDelta struct {
	Text     string         `json:"text,omitempty"`
	ToolCall *ToolCallDelta `json:"tool_call,omitempty"`
	Usage    *ModelUsage    `json:"usage,omitempty"`
}

// ToolCallDelta is an increment of one proposed tool call.
type ToolCallDelta struct {
	Index     int    `json:"index"`
	ID        string `json:"id,omitempty"`
	Name      string `json:"name,omitempty"`
	ArgsDelta string `json:"args_delta,omitempty"`
}
