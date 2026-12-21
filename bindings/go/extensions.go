package reins

import (
	"context"
	"encoding/json"
	"fmt"
	"slices"
	"time"

	"github.com/aryehlev/reins/bindings/go/internal/schema"
)

// The protocol additions of revision 1.4 for served extensions (protocol sections 3.3, 6.1,
// 7.7, 7.9, 8.15): run_info in the decide request, the chat features of model roles, the host
// operation provide with per-controller capability sets, and context builders and observers a
// host serves.

// CapRunInfo is the capability run_info (revision 1.4): the decide request carries run_info,
// the run as the runtime resolved it (DecideCall.RunInfo). It governs runs like the other
// optional capabilities.
const CapRunInfo = "run_info"

// CapProvide and CapArtifacts are each both a host and a worker capability (section 3.3,
// revision 1.4); the kind is the connection's. On a host connection, provide permits the host
// operation provide (Client.Provide) and artifacts the host operation put_artifact for an
// invoke in flight on the connection. For a worker, provide permits the members capabilities of
// a controller item, features of a model item, and context_builders and observers in what it
// provides; artifacts permits the worker requests artifact and put_artifact and the lease steps
// artifact_read and artifact_put. Neither ever governs a run, so Client.Capabilities leaves them
// out.
const (
	CapProvide   = "provide"
	CapArtifacts = "artifacts"
)

// ChatFeature is a feature of the canonical chat shapes that a model provider declares it
// supports (section 7.7, revision 1.4). The runtime never sends a model a request that uses a
// feature the model does not declare.
type ChatFeature string

// Chat features.
const (
	// FeatureStructured is the member structured of a chat request (ChatRequest.Structured).
	FeatureStructured ChatFeature = "structured"
	// FeatureImage is image blocks (ImageBlock).
	FeatureImage ChatFeature = "image"
	// FeatureDocument is document blocks (DocumentBlock).
	FeatureDocument ChatFeature = "document"
)

// RoleFeatures are the chat features of one model role: those every binding of the role
// supports, the primary and every fallback.
type RoleFeatures struct {
	Role     string        `json:"role"`
	Features []ChatFeature `json:"features"`
}

// MarshalJSON writes features as an array even when there are none.
func (r RoleFeatures) MarshalJSON() ([]byte, error) {
	type plain RoleFeatures
	copied := plain(r)
	if copied.Features == nil {
		copied.Features = []ChatFeature{}
	}
	return json.Marshal(copied)
}

// RunInfo is the member run_info of a decide request (capability run_info, section 6.1): the
// run as the runtime serving it resolved it. It is computed when the run becomes active and
// never stored, so a request sent again after a recovery may carry a different value; a script
// controller reads it and never journals it.
type RunInfo struct {
	// Tools are the run's tools as the runtime resolved them, in the order of RunConfig.Tools;
	// a tool the configuration names but the runtime could not resolve is absent.
	Tools []ToolSpec `json:"tools"`
	// Models has one entry per model role of RunConfig.Models, in the order of its members.
	Models []RoleFeatures `json:"models"`
	// Verify is RunConfig.Verify, when present.
	Verify *Verify `json:"verify,omitempty"`
	// Grants are RunConfig.Grants; empty when absent.
	Grants []string `json:"grants"`
	// Options are the options of the run's controller (ControllerSpec.Options), when present.
	Options json.RawMessage `json:"options,omitempty"`
}

// MarshalJSON writes tools, models and grants as arrays even when they are empty, and the tool
// specs with the members the wire requires.
func (r RunInfo) MarshalJSON() ([]byte, error) {
	type plain RunInfo
	copied := plain(r)
	copied.Tools = make([]ToolSpec, 0, len(r.Tools))
	for _, spec := range r.Tools {
		copied.Tools = append(copied.Tools, spec.normalized())
	}
	if copied.Models == nil {
		copied.Models = []RoleFeatures{}
	}
	if copied.Grants == nil {
		copied.Grants = []string{}
	}
	if len(copied.Options) == 0 {
		copied.Options = nil
	}
	return json.Marshal(copied)
}

// Tool is the spec of the run's tool with the name.
func (r *RunInfo) Tool(name string) (ToolSpec, bool) {
	if r == nil {
		return ToolSpec{}, false
	}
	for _, spec := range r.Tools {
		if spec.Name == name {
			return spec, true
		}
	}
	return ToolSpec{}, false
}

// HasTool reports whether the run has the tool.
func (r *RunInfo) HasTool(name string) bool {
	_, ok := r.Tool(name)
	return ok
}

// ToolNames are the names of the run's tools, in their order.
func (r *RunInfo) ToolNames() []string {
	if r == nil {
		return nil
	}
	names := make([]string, 0, len(r.Tools))
	for _, spec := range r.Tools {
		names = append(names, spec.Name)
	}
	return names
}

// Features are the chat features of the model role; nil when the run has no such role.
func (r *RunInfo) Features(role string) []ChatFeature {
	if r == nil {
		return nil
	}
	for _, entry := range r.Models {
		if entry.Role == role {
			if entry.Features == nil {
				return []ChatFeature{}
			}
			return entry.Features
		}
	}
	return nil
}

// Supports reports whether the model role supports the chat feature.
func (r *RunInfo) Supports(role string, feature ChatFeature) bool {
	return slices.Contains(r.Features(role), feature)
}

// VerifyRequire are the evidence names the verification gate requires; nil without a gate.
func (r *RunInfo) VerifyRequire() []string {
	if r == nil || r.Verify == nil {
		return nil
	}
	return r.Verify.Require
}

// DecodeOptions decodes the controller's options into v; absent options decode as null.
func (r *RunInfo) DecodeOptions(v any) error {
	if r == nil {
		return decodeRaw(nil, v)
	}
	return decodeRaw(r.Options, v)
}

// ProvidedController is a controller a host or a worker provides (section 7.2, revision 1.4):
// a NamedItem with the capabilities the controller handles. Capabilities need the host or
// worker capability provide. Nil Capabilities means the set of the connection or announcement;
// an empty, non-nil list means the base capabilities only.
type ProvidedController struct {
	Name         string
	Description  string
	Capabilities []string
}

// MarshalJSON writes capabilities when they are not nil, even when the list is empty.
func (p ProvidedController) MarshalJSON() ([]byte, error) {
	members := map[string]any{"name": p.Name}
	if p.Description != "" {
		members["description"] = p.Description
	}
	if p.Capabilities != nil {
		members["capabilities"] = p.Capabilities
	}
	return json.Marshal(members)
}

// UnmarshalJSON reads a controller item; capabilities absent stays nil.
func (p *ProvidedController) UnmarshalJSON(data []byte) error {
	var decoded struct {
		Name         string    `json:"name"`
		Description  string    `json:"description"`
		Capabilities *[]string `json:"capabilities"`
	}
	if err := json.Unmarshal(data, &decoded); err != nil {
		return err
	}
	*p = ProvidedController{Name: decoded.Name, Description: decoded.Description}
	if decoded.Capabilities != nil {
		p.Capabilities = *decoded.Capabilities
		if p.Capabilities == nil {
			p.Capabilities = []string{}
		}
	}
	return nil
}

// ProvidedModel is a model a host or a worker provides (section 7.7, revision 1.4): a
// NamedItem with the chat features the model supports, which need the host or worker capability
// provide. No features means none: the runtime never sends the model a request that uses one.
type ProvidedModel struct {
	Name        string        `json:"name"`
	Description string        `json:"description,omitempty"`
	Features    []ChatFeature `json:"features,omitempty"`
}

// FeatureDeclarer is implemented by served models that support chat features (section 7.7):
// Features is what a provide lists for the model.
type FeatureDeclarer interface {
	Features() []ChatFeature
}

// Provision is what a host adds with provide (HostProvision, section 8.15): an item whose kind
// and name the host already provides replaces it. Context builders and observers are served as
// the adapter capabilities context:<name> and observer:<name> (section 7.9).
type Provision struct {
	Controllers     []ProvidedController `json:"controllers,omitempty"`
	Tools           []ToolSpec           `json:"tools,omitempty"`
	Models          []ProvidedModel      `json:"models,omitempty"`
	Policies        []NamedItem          `json:"policies,omitempty"`
	ContextBuilders []NamedItem          `json:"context_builders,omitempty"`
	Observers       []NamedItem          `json:"observers,omitempty"`
}

// Empty reports whether the provision adds nothing.
func (p Provision) Empty() bool {
	return len(p.Controllers) == 0 && len(p.Tools) == 0 && len(p.Models) == 0 &&
		len(p.Policies) == 0 && len(p.ContextBuilders) == 0 && len(p.Observers) == 0
}

// MarshalJSON writes the lists that are not empty, with the tool specs' required members.
func (p Provision) MarshalJSON() ([]byte, error) {
	type plain Provision
	copied := plain(p)
	if len(p.Tools) > 0 {
		copied.Tools = make([]ToolSpec, 0, len(p.Tools))
		for _, spec := range p.Tools {
			copied.Tools = append(copied.Tools, spec.normalized())
		}
	}
	return json.Marshal(copied)
}

// Withdrawal names what a host stops providing with provide (HostWithdrawal, section 8.15),
// per kind. A name the host does not provide is ignored.
type Withdrawal struct {
	Controllers     []string `json:"controllers,omitempty"`
	Tools           []string `json:"tools,omitempty"`
	Models          []string `json:"models,omitempty"`
	Policies        []string `json:"policies,omitempty"`
	ContextBuilders []string `json:"context_builders,omitempty"`
	Observers       []string `json:"observers,omitempty"`
}

// Empty reports whether the withdrawal names nothing.
func (w Withdrawal) Empty() bool {
	return len(w.Controllers) == 0 && len(w.Tools) == 0 && len(w.Models) == 0 &&
		len(w.Policies) == 0 && len(w.ContextBuilders) == 0 && len(w.Observers) == 0
}

// ProvidedNames are the names a host connection provides after a provide, per kind, each list
// sorted (ProvideResult).
type ProvidedNames struct {
	Controllers     []string `json:"controllers"`
	Tools           []string `json:"tools"`
	Models          []string `json:"models"`
	Policies        []string `json:"policies"`
	ContextBuilders []string `json:"context_builders"`
	Observers       []string `json:"observers"`
}

// provideParams are the params of provide: the provision and the withdrawal that are not
// empty. Both empty is an error: a provide changes something (ProvideParams has minProperties
// 1).
func provideParams(provision Provision, withdrawal Withdrawal) (map[string]any, error) {
	params := map[string]any{}
	if !provision.Empty() {
		params["provides"] = provision
	}
	if !withdrawal.Empty() {
		params["withdraw"] = withdrawal
	}
	if len(params) == 0 {
		return nil, &Error{Code: CodeInvalidMessage, Message: "a provide needs something to provide or to withdraw", Data: map[string]any{"path": ""}}
	}
	return params, nil
}

// Provide changes what this host serves on its connection (host operation provide, section
// 8.15, revision 1.4): provision adds or replaces items, withdrawal removes names. It answers
// what the connection provides afterwards. It needs the host capability provide (CapProvide);
// over HTTP there is no provide, a remote worker announces again instead. The request is
// checked against the protocol schema before it is sent, so an item that is not well-formed
// fails here with invalid_message.
//
// Provide only tells the runtime: the handlers of what it adds must be served by this client
// (Options), or the runtime's requests for them are answered not_found or
// unsupported_capability.
func (c *Client) Provide(ctx context.Context, provision Provision, withdrawal Withdrawal) (ProvidedNames, error) {
	params, err := provideParams(provision, withdrawal)
	if err != nil {
		return ProvidedNames{}, err
	}
	if c.http == nil {
		line, err := encodeLine(requestMessage{V: ProtocolVersion, ID: "h0", Op: "provide", Params: params})
		if err != nil {
			return ProvidedNames{}, err
		}
		if err := c.validator.ValidateJSON(schema.Def("host.schema.json", "ProvideRequest"), line); err != nil {
			return ProvidedNames{}, invalid(fmt.Errorf("the provide request does not validate: %w", err))
		}
	}
	var result struct {
		Provides ProvidedNames `json:"provides"`
	}
	if err := c.do(ctx, "provide", params, &result, nil); err != nil {
		return ProvidedNames{}, err
	}
	c.recordDeclared(provision.Controllers, withdrawal.Controllers)
	return result.Provides, nil
}

// recordDeclared records what the runtime took: the capabilities of the controllers provided
// (an item without capabilities replaces one with them), and the controllers withdrawn.
func (c *Client) recordDeclared(controllers []ProvidedController, withdrawn []string) {
	c.handlersMu.Lock()
	defer c.handlersMu.Unlock()
	for _, item := range controllers {
		if item.Capabilities != nil {
			c.declared[item.Name] = slices.Clone(item.Capabilities)
		} else {
			delete(c.declared, item.Name)
		}
	}
	for _, name := range withdrawn {
		delete(c.declared, name)
	}
}

// servedProvision is what a client serving these handlers provides that hello cannot carry
// (sections 7.2, 7.7, 7.9 and 8.15, revision 1.4): each controller that declares its
// capabilities (CapabilityDeclarer) with that list, each model that declares chat features
// (FeatureDeclarer) with them, and every context builder and observer. A host sends it with
// Provide after hello when the runtime listed provide; a worker lists the same items in what it
// provides. Each list is sorted by name, a name declared twice is listed once, and a declarer
// that returns nil handles the base capabilities only (an empty list). Descriptions come from
// Describer, as in hello.
func servedProvision(controllers map[string]Controller, models map[string]Model, builders map[string]ContextBuilder, observers map[string]Observer) Provision {
	var provision Provision
	for _, item := range namedItems(controllers) {
		declarer, ok := controllers[item.Name].(CapabilityDeclarer)
		if !ok {
			continue
		}
		provision.Controllers = append(provision.Controllers, ProvidedController{
			Name: item.Name, Description: item.Description, Capabilities: uniqueNames(declarer.Capabilities()),
		})
	}
	for _, item := range namedItems(models) {
		declarer, ok := models[item.Name].(FeatureDeclarer)
		if !ok {
			continue
		}
		features := uniqueNames(declarer.Features())
		if len(features) == 0 {
			continue // as hello lists it: no features
		}
		provision.Models = append(provision.Models, ProvidedModel{Name: item.Name, Description: item.Description, Features: features})
	}
	if items := namedItems(builders); len(items) > 0 {
		provision.ContextBuilders = items
	}
	if items := namedItems(observers); len(items) > 0 {
		provision.Observers = items
	}
	return provision
}

// uniqueNames is names without repeats, in the order of their first occurrence, and never nil.
func uniqueNames[T comparable](names []T) []T {
	unique := make([]T, 0, len(names))
	for _, name := range names {
		if !slices.Contains(unique, name) {
			unique = append(unique, name)
		}
	}
	return unique
}

// ContextBuilder assembles the context of model calls (section 7.9, revision 1.4): the runtime
// invokes it as the adapter capability context:<name> before each model call of a run whose
// configuration names it (RunConfig.Context.Builder). A host serves it with
// Options.ContextBuilders and lists it with Provide (host capability provide); a worker lists it
// in what it provides (worker capability provide). Assemble returns the model call's args,
// usually the ChatRequest with what the builder added, and the items it considered. A returned
// *Error is sent as it is; any other error is sent as internal. ctx ends as for tools.
type ContextBuilder interface {
	Assemble(ctx context.Context, request ContextRequest) (ContextValue, error)
}

// ContextBuilderFunc adapts a function to ContextBuilder.
type ContextBuilderFunc func(ctx context.Context, request ContextRequest) (ContextValue, error)

// Assemble calls f.
func (f ContextBuilderFunc) Assemble(ctx context.Context, request ContextRequest) (ContextValue, error) {
	return f(ctx, request)
}

// ContextRequest is one invoke of a served context builder: the model action to assemble the
// context for (ContextArgs).
type ContextRequest struct {
	// ID of the invoke request: unique per attempt.
	ID string `json:"-"`
	// Run the model call belongs to.
	Run string `json:"-"`
	// Effect is the effect of the model action the context is for.
	Effect string `json:"-"`
	// Builder is the name the host serves the builder under.
	Builder string `json:"-"`
	// Options are the run's RunConfig.Context.Options.
	Options json.RawMessage `json:"-"`
	// Workspace is the run's default workspace with at most the grant fs.read; nil when the run
	// may not read it. A builder never writes.
	Workspace *WorkspaceHandle `json:"-"`
	// Deadline is when the runtime stops waiting for the reply: what remains of the model call's.
	Deadline time.Time `json:"-"`
	// Role is the model role of the action.
	Role string `json:"role"`
	// Args are the model action's args, usually a ChatRequest.
	Args json.RawMessage `json:"args"`
	// MaxTokens and MaxBytes are RunConfig.Context.MaxTokens and MaxBytes; 0 when absent.
	MaxTokens int64 `json:"max_tokens,omitempty"`
	MaxBytes  int64 `json:"max_bytes,omitempty"`
}

// Chat decodes the args as the canonical ChatRequest.
func (r ContextRequest) Chat() (ChatRequest, error) {
	var request ChatRequest
	err := decodeRaw(r.Args, &request)
	return request, err
}

// ContextValue is what a context builder returns (section 7.9): the assembled args of the
// model call, which must stay a ChatRequest when they were one, and the items the builder
// considered, as the event context.assembled reports them.
type ContextValue struct {
	// Args are the assembled args: a JSON object (a ChatRequest, a map, a json.RawMessage, ...).
	Args any `json:"args"`
	// Items are what the builder put into the context, or dropped.
	Items []ContextItem `json:"items"`
	// Tokens is the estimated size of the assembled context; nil when unknown.
	Tokens *int64 `json:"tokens,omitempty"`
}

// MarshalJSON writes args as an object and items as an array even when there are none.
func (v ContextValue) MarshalJSON() ([]byte, error) {
	args, err := object(v.Args, "the args of a context value")
	if err != nil {
		return nil, err
	}
	items := v.Items
	if items == nil {
		items = []ContextItem{}
	}
	members := map[string]any{"args": args, "items": items}
	if v.Tokens != nil {
		members["tokens"] = *v.Tokens
	}
	return json.Marshal(members)
}

// UnmarshalJSON reads a context value; args stay a json.RawMessage.
func (v *ContextValue) UnmarshalJSON(data []byte) error {
	var decoded struct {
		Args   json.RawMessage `json:"args"`
		Items  []ContextItem   `json:"items"`
		Tokens *int64          `json:"tokens"`
	}
	if err := json.Unmarshal(data, &decoded); err != nil {
		return err
	}
	*v = ContextValue{Items: decoded.Items, Tokens: decoded.Tokens}
	if decoded.Args != nil {
		v.Args = decoded.Args
	}
	return nil
}

// Observer receives the committed, redacted events of the runs whose configuration names it
// (section 7.9, revision 1.4), in batches, oldest first: the runtime invokes it as the adapter
// capability observer:<name>. dropped counts the events of the run dropped since the previous
// batch because the runtime's queue was full (0 for none). An observer cannot change a run; an
// error is logged by the runtime and the batch is not sent again. A host serves it with
// Options.Observers and lists it with Provide.
type Observer interface {
	Observe(ctx context.Context, batch ObserverBatch) error
}

// ObserverFunc adapts a function to Observer.
type ObserverFunc func(ctx context.Context, batch ObserverBatch) error

// Observe calls f.
func (f ObserverFunc) Observe(ctx context.Context, batch ObserverBatch) error {
	return f(ctx, batch)
}

// ObserverBatch is one invoke of a served observer (ObserverArgs).
type ObserverBatch struct {
	// ID of the invoke request.
	ID string `json:"-"`
	// Run the events belong to.
	Run string `json:"-"`
	// Observer is the name the host serves the observer under.
	Observer string `json:"-"`
	// Deadline is when the runtime stops waiting for the reply.
	Deadline time.Time `json:"-"`
	// Events of the run, oldest first; never empty.
	Events []Event `json:"events"`
	// Dropped counts the events of the run dropped since the previous batch; 0 for none.
	Dropped int64 `json:"dropped,omitempty"`
}
