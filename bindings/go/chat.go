package reins

import (
	"encoding/base64"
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
	// Structured asks for one JSON value that satisfies a schema, returned as
	// ChatOutput.Structured (chat feature structured, revision 1.4). It cannot be combined with
	// Tools.
	Structured *StructuredRequest `json:"structured,omitempty"`
}

// StructuredRequest is the answer a chat request with structured asks for (section 7.7,
// revision 1.4).
type StructuredRequest struct {
	// Name of the answer, for the provider.
	Name string `json:"name"`
	// Description of the answer, for the model.
	Description string `json:"description,omitempty"`
	// Schema is the JSON Schema the answer must satisfy: a map, a json.RawMessage, a boolean or
	// any value that encodes to an object. It must not reference resources outside itself.
	Schema any `json:"schema"`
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

// Content block types. Image and document blocks are revision 1.4 (chat features image and
// document).
const (
	BlockText       = "text"
	BlockToolUse    = "tool_use"
	BlockToolResult = "tool_result"
	BlockImage      = "image"
	BlockDocument   = "document"
)

// ContentBlock is a text block, a tool call the model proposed in an earlier turn (tool_use),
// the result of one (tool_result), an image or a document.
type ContentBlock struct {
	Type string `json:"type"`
	// Text of a text block.
	Text string `json:"text,omitempty"`
	// ID, Name and Input of a tool_use block.
	ID    string          `json:"id,omitempty"`
	Name  string          `json:"name,omitempty"`
	Input json.RawMessage `json:"input,omitempty"`
	// ToolUseID, Content and IsError of a tool_result block; Content is a string or a list of
	// text and image blocks (ToolResultParts builds the list, ResultParts reads it).
	ToolUseID string          `json:"tool_use_id,omitempty"`
	Content   json.RawMessage `json:"content,omitempty"`
	IsError   bool            `json:"is_error,omitempty"`
	// Source of an image or a document block.
	Source *MediaSource `json:"source,omitempty"`
	// Title of a document block, for the model.
	Title string `json:"title,omitempty"`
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
	case BlockImage, BlockDocument:
		if b.Source == nil {
			return nil, fmt.Errorf("reins: an %s block needs a source", b.Type)
		}
		members := map[string]any{"type": b.Type, "source": b.Source}
		if b.Type == BlockDocument && b.Title != "" {
			members["title"] = b.Title
		}
		return json.Marshal(members)
	default:
		return nil, fmt.Errorf("reins: unknown content block type %q", b.Type)
	}
}

// ResultParts reads the content of a tool_result block: the text when it is a string,
// otherwise its text and image blocks.
func (b ContentBlock) ResultParts() (string, []ContentBlock, error) {
	content := trimSpace(b.Content)
	switch {
	case len(content) == 0:
		return "", nil, nil
	case content[0] == '"':
		var text string
		err := json.Unmarshal(content, &text)
		return text, nil, err
	default:
		var blocks []ContentBlock
		if err := json.Unmarshal(content, &blocks); err != nil {
			return "", nil, err
		}
		return "", blocks, nil
	}
}

// Media source types (section 7.7, revision 1.4).
const (
	SourceBase64   = "base64"
	SourceArtifact = "artifact"
	SourceText     = "text"
)

// MediaSource is where the bytes of an image or a document block come from (section 7.7,
// revision 1.4): the bytes themselves (base64, with a media type the block restricts), an
// artifact of the run or of a descendant (artifact; the runtime replaces it with the bytes
// before the call, so a provider never sees it), or plain text (text, document blocks only).
type MediaSource struct {
	Type string `json:"type"`
	// MediaType of a base64 or a text source; text/plain for a text source.
	MediaType string `json:"media_type,omitempty"`
	// Data is the RFC 4648 base64 of the bytes (base64) or the text (text).
	Data string `json:"data,omitempty"`
	// Ref is the artifact of an artifact source, and Run its run; empty means the run of the
	// call.
	Ref string `json:"ref,omitempty"`
	Run string `json:"run,omitempty"`
}

// MarshalJSON writes the members of the source's type.
func (m MediaSource) MarshalJSON() ([]byte, error) {
	switch m.Type {
	case SourceBase64:
		return json.Marshal(map[string]any{"type": m.Type, "media_type": m.MediaType, "data": m.Data})
	case SourceText:
		return json.Marshal(map[string]any{"type": m.Type, "media_type": "text/plain", "data": m.Data})
	case SourceArtifact:
		members := map[string]any{"type": m.Type, "ref": m.Ref}
		if m.Run != "" {
			members["run"] = m.Run
		}
		return json.Marshal(members)
	default:
		return nil, fmt.Errorf("reins: unknown media source type %q", m.Type)
	}
}

// Bytes are the bytes of a base64 or a text source. An artifact source has none here: the
// runtime resolves it before a model sees it.
func (m MediaSource) Bytes() ([]byte, error) {
	switch m.Type {
	case SourceBase64:
		return base64.StdEncoding.DecodeString(m.Data)
	case SourceText:
		return []byte(m.Data), nil
	default:
		return nil, fmt.Errorf("reins: a %s source carries no bytes", m.Type)
	}
}

// Base64Source is a source holding the bytes, with their media type.
func Base64Source(mediaType string, data []byte) MediaSource {
	return MediaSource{Type: SourceBase64, MediaType: mediaType, Data: base64.StdEncoding.EncodeToString(data)}
}

// ArtifactSource is a source naming an artifact of the run of the call.
func ArtifactSource(ref string) MediaSource {
	return MediaSource{Type: SourceArtifact, Ref: ref}
}

// ArtifactSourceIn is a source naming an artifact of the run, which must be the run of the call
// or one of its descendants.
func ArtifactSourceIn(run, ref string) MediaSource {
	return MediaSource{Type: SourceArtifact, Ref: ref, Run: run}
}

// TextSource is a plain-text source, for a document block.
func TextSource(text string) MediaSource {
	return MediaSource{Type: SourceText, MediaType: "text/plain", Data: text}
}

// ImageBlock is an image (chat feature image), in a user message or in the content of a
// tool_result block. The source is a base64 source of image/png, image/jpeg, image/gif or
// image/webp, or an artifact source.
func ImageBlock(source MediaSource) ContentBlock {
	return ContentBlock{Type: BlockImage, Source: &source}
}

// ImageFromBytes is an image block holding the bytes, with their media type.
func ImageFromBytes(mediaType string, data []byte) ContentBlock {
	return ImageBlock(Base64Source(mediaType, data))
}

// DocumentBlock is a document (chat feature document), in a user message: a base64 source of
// application/pdf or text/plain, a text source or an artifact source. An empty title means none.
func DocumentBlock(source MediaSource, title string) ContentBlock {
	return ContentBlock{Type: BlockDocument, Source: &source, Title: title}
}

// UserBlocks is a user message with blocks.
func UserBlocks(blocks ...ContentBlock) Message {
	return Message{Role: RoleUser, Blocks: append([]ContentBlock{}, blocks...)}
}

// ToolResultParts is the result of a proposed tool call as a list of text and image blocks.
func ToolResultParts(toolUseID string, isError bool, parts ...ContentBlock) (ContentBlock, error) {
	for _, part := range parts {
		if part.Type != BlockText && part.Type != BlockImage {
			return ContentBlock{}, fmt.Errorf("reins: the content of a tool_result block holds text and image blocks, not %q", part.Type)
		}
	}
	if parts == nil {
		parts = []ContentBlock{}
	}
	content, err := json.Marshal(parts)
	if err != nil {
		return ContentBlock{}, err
	}
	return ContentBlock{Type: BlockToolResult, ToolUseID: toolUseID, Content: content, IsError: isError}, nil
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
	// Structured is the answer of a request with structured: one JSON value that satisfies its
	// schema (revision 1.4). Nil when absent; a JSON null is kept as "null".
	Structured json.RawMessage `json:"structured,omitempty"`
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
