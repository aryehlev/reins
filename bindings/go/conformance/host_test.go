package conformance

// The host of the compatibility suite: the controllers, tools, models and policies that a scenario
// describes, served through the public package.

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"sort"
	"sync"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
)

// host serves what a scenario's "host" describes, through the reins package's Controller,
// Tool, Model and Policy, and records what each handler saw for the whole scenario.
type host struct {
	spec map[string]any

	mu       sync.Mutex
	changed  *sync.Cond
	calls    map[[2]string]*record
	problems []string
	// released are the holds a release step named (protocol replies with "hold").
	released map[string]chan struct{}
}

type record struct {
	invoked   int
	cancelled int
	requests  []any
	// events are the events of all the batches of an observer, in the order they arrived.
	events []any
}

func newHost(spec map[string]any) *host {
	h := &host{spec: spec, calls: map[[2]string]*record{}, released: map[string]chan struct{}{}}
	h.changed = sync.NewCond(&h.mu)
	return h
}

func (h *host) problem(format string, args ...any) {
	h.mu.Lock()
	defer h.mu.Unlock()
	h.problems = append(h.problems, fmt.Sprintf(format, args...))
}

func (h *host) firstProblem() error {
	h.mu.Lock()
	defer h.mu.Unlock()
	if len(h.problems) == 0 {
		return nil
	}
	return errors.New(h.problems[0])
}

// invoked counts a call and returns its index.
func (h *host) invoked(kind, name string, request any) int {
	h.mu.Lock()
	defer h.mu.Unlock()
	key := [2]string{kind, name}
	if h.calls[key] == nil {
		h.calls[key] = &record{}
	}
	h.calls[key].invoked++
	h.calls[key].requests = append(h.calls[key].requests, request)
	if kind == "observer" {
		batch, _ := request.(map[string]any)
		events, _ := batch["events"].([]any)
		h.calls[key].events = append(h.calls[key].events, events...)
	}
	h.changed.Broadcast()
	return h.calls[key].invoked - 1
}

// hold is the channel that a release step naming the hold closes.
func (h *host) hold(name string) chan struct{} {
	h.mu.Lock()
	defer h.mu.Unlock()
	if h.released[name] == nil {
		h.released[name] = make(chan struct{})
	}
	return h.released[name]
}

// release releases the hold: the replies waiting for it, and those that wait for it later, go
// ahead at once.
func (h *host) release(name string) {
	released := h.hold(name)
	h.mu.Lock()
	defer h.mu.Unlock()
	select {
	case <-released:
	default:
		close(released)
	}
}

func (h *host) cancelled(kind, name string) {
	h.mu.Lock()
	defer h.mu.Unlock()
	key := [2]string{kind, name}
	if h.calls[key] == nil {
		h.calls[key] = &record{}
	}
	h.calls[key].cancelled++
	h.changed.Broadcast()
}

func (h *host) view(kind, name string) any {
	current := h.calls[[2]string{kind, name}]
	if current == nil {
		current = &record{}
	}
	requests := current.requests
	if requests == nil {
		requests = []any{}
	}
	members := map[string]any{"invoked": current.invoked, "cancelled": current.cancelled, "requests": requests}
	if kind == "observer" {
		events := current.events
		if events == nil {
			events = []any{}
		}
		members["events"] = events
	}
	value, _ := toJSON(members)
	return value
}

// wait waits until the record of a handler matches expect.
func (h *host) wait(kind, name string, expect any, timeout time.Duration) (any, error) {
	deadline := time.Now().Add(timeout)
	timer := time.AfterFunc(timeout, func() {
		h.mu.Lock()
		h.changed.Broadcast()
		h.mu.Unlock()
	})
	defer timer.Stop()
	h.mu.Lock()
	defer h.mu.Unlock()
	for {
		view := h.view(kind, name)
		err := check(expect, view, true, "")
		if err == nil {
			return view, nil
		}
		if !time.Now().Before(deadline) {
			return nil, fmt.Errorf("the %s %s did not reach the expected calls within %s: %v", kind, name, timeout, err)
		}
		h.changed.Wait()
	}
}

func (h *host) section(name string) map[string]any {
	section, _ := h.spec[name].(map[string]any)
	return section
}

func sortedKeys(section map[string]any) []string {
	keys := make([]string, 0, len(section))
	for key := range section {
		keys = append(keys, key)
	}
	sort.Strings(keys)
	return keys
}

// kinds are the kinds of what a host serves, as deferred and a provide step name them.
var kinds = []string{"controllers", "tools", "models", "policies", "context_builders", "observers"}

// deferred reports whether host.deferred names the item of the kind.
func (h *host) deferred(kind, name string) bool {
	deferred, _ := h.spec["deferred"].(map[string]any)
	names, _ := deferred[kind].([]any)
	for _, item := range names {
		if item == name {
			return true
		}
	}
	return false
}

// declaring is a controller of the scenario that declares its capabilities.
type declaring struct {
	reins.Controller
	capabilities []string
}

func (d declaring) Capabilities() []string { return d.capabilities }

// featured is a model of the scenario that declares its chat features.
type featured struct {
	reins.Model
	features []reins.ChatFeature
}

func (f featured) Features() []reins.ChatFeature { return f.features }

func stringList(value any) []string {
	list, _ := value.([]any)
	names := make([]string, 0, len(list))
	for _, item := range list {
		name, _ := item.(string)
		names = append(names, name)
	}
	return names
}

// defaultCapabilities are those a host offers when the scenario lists none: all of version 1
// up to deadline; run_info and the host capabilities only when listed.
func defaultCapabilities() []string {
	offered := []string{}
	for _, name := range reins.AllCapabilities {
		if name != reins.CapRunInfo {
			offered = append(offered, name)
		}
	}
	return offered
}

// options are the reins.Options that serve the scenario's host, without the deferred items.
func (h *host) options() (reins.Options, error) {
	var opts reins.Options
	if list, ok := h.spec["capabilities"].([]any); ok {
		opts.Capabilities = stringList(list)
	} else {
		opts.Capabilities = defaultCapabilities()
	}
	handlers, err := h.handlers(func(kind, name string) bool { return !h.deferred(kind, name) })
	if err != nil {
		return opts, err
	}
	opts.Controllers, opts.Tools, opts.Models = handlers.Controllers, handlers.Tools, handlers.Models
	opts.Policies, opts.ContextBuilders, opts.Observers = handlers.Policies, handlers.ContextBuilders, handlers.Observers
	return opts, nil
}

// handlers are the handlers of the host's items that wanted selects, by kind.
func (h *host) handlers(wanted func(kind, name string) bool) (reins.Handlers, error) {
	var handlers reins.Handlers
	controllers := h.section("controllers")
	for _, name := range sortedKeys(controllers) {
		if !wanted("controllers", name) {
			continue
		}
		if handlers.Controllers == nil {
			handlers.Controllers = map[string]reins.Controller{}
		}
		spec := controllers[name].(map[string]any)
		controller := h.controller(name, spec)
		if capabilities, ok := spec["capabilities"]; ok {
			controller = declaring{Controller: controller, capabilities: stringList(capabilities)}
		}
		handlers.Controllers[name] = controller
	}
	tools := h.section("tools")
	for _, name := range sortedKeys(tools) {
		if !wanted("tools", name) {
			continue
		}
		spec := tools[name].(map[string]any)
		toolSpec := reins.ToolSpec{
			Name:        name,
			Description: fmt.Sprint(spec["description"]),
			InputSchema: json.RawMessage(mustJSON(spec["input_schema"])),
			Effects:     []string{},
		}
		if schema, ok := spec["output_schema"]; ok {
			toolSpec.OutputSchema = json.RawMessage(mustJSON(schema))
		}
		toolSpec.Effects = append(toolSpec.Effects, stringList(spec["effects"])...)
		toolSpec.Idempotent, _ = spec["idempotent"].(bool)
		if isolation, ok := spec["isolation"].(string); ok {
			toolSpec.Isolation = isolation
		}
		handlers.Tools = append(handlers.Tools, reins.NewTool(toolSpec, h.tool(name, spec)))
	}
	models := h.section("models")
	for _, name := range sortedKeys(models) {
		if !wanted("models", name) {
			continue
		}
		if handlers.Models == nil {
			handlers.Models = map[string]reins.Model{}
		}
		spec := models[name].(map[string]any)
		model := h.model(name, spec)
		if features, ok := spec["features"]; ok {
			declared := []reins.ChatFeature{}
			for _, feature := range stringList(features) {
				declared = append(declared, reins.ChatFeature(feature))
			}
			model = featured{Model: model, features: declared}
		}
		handlers.Models[name] = model
	}
	policies := h.section("policies")
	for _, name := range sortedKeys(policies) {
		if !wanted("policies", name) {
			continue
		}
		if handlers.Policies == nil {
			handlers.Policies = map[string]reins.Policy{}
		}
		handlers.Policies[name] = h.policy(name, policies[name].(map[string]any))
	}
	builders := h.section("context_builders")
	for _, name := range sortedKeys(builders) {
		if !wanted("context_builders", name) {
			continue
		}
		if handlers.ContextBuilders == nil {
			handlers.ContextBuilders = map[string]reins.ContextBuilder{}
		}
		handlers.ContextBuilders[name] = h.contextBuilder(name, builders[name].(map[string]any))
	}
	observers := h.section("observers")
	for _, name := range sortedKeys(observers) {
		if !wanted("observers", name) {
			continue
		}
		if handlers.Observers == nil {
			handlers.Observers = map[string]reins.Observer{}
		}
		handlers.Observers[name] = h.observer(name, observers[name].(map[string]any))
	}
	return handlers, nil
}

// named are the handlers of the items a provide step names, per kind; naming an item the host
// does not describe fails the step.
func (h *host) named(provides any) (reins.Handlers, error) {
	members, _ := provides.(map[string]any)
	wanted := map[[2]string]bool{}
	for _, kind := range kinds {
		for _, name := range stringList(members[kind]) {
			if _, ok := h.section(kind)[name]; !ok {
				return reins.Handlers{}, fmt.Errorf("the provide step names %s %q, which the host does not describe", kind, name)
			}
			wanted[[2]string{kind, name}] = true
		}
	}
	return h.handlers(func(kind, name string) bool { return wanted[[2]string{kind, name}] })
}

// hasProvideItems reports whether the host has what the provide that follows hello sends (a
// controller with capabilities, a model with features, a context builder or an observer), the
// deferred items included: over HTTP its remote worker then lists the worker capability provide.
func (h *host) hasProvideItems() bool {
	for _, name := range sortedKeys(h.section("controllers")) {
		if _, ok := h.section("controllers")[name].(map[string]any)["capabilities"]; ok {
			return true
		}
	}
	for _, name := range sortedKeys(h.section("models")) {
		if _, ok := h.section("models")[name].(map[string]any)["features"]; ok {
			return true
		}
	}
	return len(h.section("context_builders")) > 0 || len(h.section("observers")) > 0
}

// hasPuts reports whether a tool of the host puts artifacts.
func (h *host) hasPuts() bool {
	for _, name := range sortedKeys(h.section("tools")) {
		if _, ok := h.section("tools")[name].(map[string]any)["puts"]; ok {
			return true
		}
	}
	return false
}

func protocolError(value any) *reins.Error {
	failure := &reins.Error{}
	if err := json.Unmarshal(mustJSON(value), failure); err != nil {
		return &reins.Error{Code: reins.CodeInternal, Message: err.Error()}
	}
	return failure
}

// decideContext is the decide request as the binding delivered it, in wire form.
func decideContext(call reins.DecideCall) (map[string]any, error) {
	members := map[string]any{"id": call.ID, "run": call.Run}
	if call.Controller != "" {
		members["controller"] = call.Controller
	}
	var err error
	if members["input"], err = decodeJSON(call.Input); err != nil {
		return nil, err
	}
	if members["state"], err = decodeJSON(call.State); err != nil {
		return nil, err
	}
	if members["event"], err = toJSON(call.Event); err != nil {
		return nil, err
	}
	if call.Signals != nil {
		if members["signals"], err = toJSON(call.Signals); err != nil {
			return nil, err
		}
	}
	if call.Budget != nil {
		if members["budget"], err = toJSON(call.Budget); err != nil {
			return nil, err
		}
	}
	if call.DeadlineMS > 0 {
		members["deadline_ms"] = json.Number(fmt.Sprint(call.DeadlineMS))
	}
	if call.RunInfo != nil {
		if members["run_info"], err = toJSON(call.RunInfo); err != nil {
			return nil, err
		}
	}
	return members, nil
}

func (h *host) controller(name string, spec map[string]any) reins.Controller {
	decisions, _ := spec["decisions"].([]any)
	return reins.ControllerFunc(func(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
		request, err := decideContext(call)
		if err != nil {
			h.problem("the decide request of %s: %v", name, err)
			return reins.Decision{}, &reins.Error{Code: reins.CodeInternal, Message: err.Error()}
		}
		h.invoked("controller", name, request)
		state, _ := request["state"].(map[string]any)
		step := int64(0)
		if value, ok := state["step"]; ok {
			step, _ = asInt(value)
		}
		if step < 0 || step >= int64(len(decisions)) {
			h.problem("the controller %s has no decision %d; the request was %s", name, step, short(request))
			return reins.Decision{}, &reins.Error{Code: reins.CodeInternal, Message: fmt.Sprintf("the scenario has no decision %d", step)}
		}
		decision := decisions[step].(map[string]any)
		if expect, ok := decision["expect"]; ok {
			if err := check(expect, request, true, ""); err != nil {
				h.problem("decide request %d of %s does not match: %v", step, name, err)
				return reins.Decision{}, &reins.Error{Code: reins.CodeInternal, Message: "unexpected decide request: " + err.Error()}
			}
		}
		if failure, ok := decision["error"]; ok {
			return reins.Decision{}, protocolError(failure)
		}
		next := map[string]any{"step": step + 1}
		if extra, ok := decision["state"].(map[string]any); ok {
			for key, value := range extra {
				next[key] = value
			}
		}
		action, err := expand(decision["action"], nil, request)
		if err != nil {
			h.problem("decision %d of %s: %v", step, name, err)
			return reins.Decision{}, &reins.Error{Code: reins.CodeInternal, Message: err.Error()}
		}
		var reply reins.Decision
		reply.State = next
		if err := json.Unmarshal(mustJSON(action), &reply.Action); err != nil {
			h.problem("decision %d of %s: the binding cannot express the action %s: %v", step, name, short(action), err)
			return reins.Decision{}, &reins.Error{Code: reins.CodeInternal, Message: err.Error()}
		}
		if emit, ok := decision["emit"]; ok {
			expanded, err := expand(emit, nil, request)
			if err == nil {
				err = json.Unmarshal(mustJSON(expanded), &reply.Emit)
			}
			if err != nil {
				h.problem("decision %d of %s: emit: %v", step, name, err)
				return reins.Decision{}, &reins.Error{Code: reins.CodeInternal, Message: err.Error()}
			}
		}
		return reply, nil
	})
}

// reply picks the reply for the index-th invocation.
func pickReply(spec map[string]any, index int) map[string]any {
	replies, _ := spec["replies"].([]any)
	if index >= len(replies) {
		index = len(replies) - 1
	}
	reply, _ := replies[index].(map[string]any)
	return reply
}

// answer plays a reply: progress items, then before (a tool's puts), then a value, an error, or
// blocking until cancelled; a reply with a hold waits for its release before its value or error.
func (h *host) answer(ctx context.Context, kind, name string, reply map[string]any, request any, progress func(any), before func() error) (any, []reins.Evidence, error) {
	deltas, _ := reply["progress"].([]any)
	for _, delta := range deltas {
		expanded, err := expand(delta, nil, request)
		if err != nil {
			h.problem("%s %s: %v", kind, name, err)
			continue
		}
		progress(json.RawMessage(mustJSON(expanded)))
	}
	if before != nil {
		if err := before(); err != nil {
			return nil, nil, err
		}
	}
	if _, ok := reply["block"]; ok {
		limit := time.NewTimer(60 * time.Second)
		defer limit.Stop()
		select {
		case <-ctx.Done():
			if errors.Is(ctx.Err(), context.Canceled) {
				h.cancelled(kind, name)
				return nil, nil, &reins.Error{Code: reins.CodeCancelled, Message: kind + " " + name + " was cancelled"}
			}
			return nil, nil, &reins.Error{Code: reins.CodeDeadlineExceeded, Message: kind + " " + name + " reached its deadline"}
		case <-limit.C:
			return nil, nil, &reins.Error{Code: reins.CodeDeadlineExceeded, Message: kind + " " + name + " was not cancelled"}
		}
	}
	if hold, ok := reply["hold"].(string); ok {
		select {
		case <-h.hold(hold):
		case <-ctx.Done():
			if errors.Is(ctx.Err(), context.Canceled) {
				h.cancelled(kind, name)
				return nil, nil, &reins.Error{Code: reins.CodeCancelled, Message: kind + " " + name + " was cancelled"}
			}
			return nil, nil, &reins.Error{Code: reins.CodeDeadlineExceeded, Message: kind + " " + name + " reached its deadline"}
		}
	}
	if failure, ok := reply["error"]; ok {
		return nil, nil, protocolError(failure)
	}
	value, err := expand(reply["value"], nil, request)
	if err != nil {
		h.problem("%s %s: %v", kind, name, err)
		return nil, nil, &reins.Error{Code: reins.CodeInternal, Message: err.Error()}
	}
	var evidence []reins.Evidence
	if items, ok := reply["evidence"]; ok {
		if err := json.Unmarshal(mustJSON(items), &evidence); err != nil {
			return nil, nil, &reins.Error{Code: reins.CodeInternal, Message: err.Error()}
		}
	}
	return json.RawMessage(mustJSON(value)), evidence, nil
}

func (h *host) tool(name string, spec map[string]any) reins.ToolFunc {
	puts, hasPuts := spec["puts"].([]any)
	return func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
		args, err := decodeJSON(call.Args)
		if err != nil {
			return reins.ToolResult{}, err
		}
		request := map[string]any{"args": args}
		if call.Workspace != nil {
			if request["workspace"], err = toJSON(call.Workspace); err != nil {
				return reins.ToolResult{}, err
			}
		}
		index := h.invoked("tool", name, request)
		var before func() error
		if hasPuts {
			before = func() error { return h.put(ctx, name, puts, request) }
		}
		value, evidence, err := h.answer(ctx, "tool", name, pickReply(spec, index), request, progress, before)
		if err != nil {
			return reins.ToolResult{}, err
		}
		return reins.ToolResult{Value: value, Evidence: evidence}, nil
	}
}

func (h *host) model(name string, spec map[string]any) reins.Model {
	return reins.ModelFunc(func(ctx context.Context, call reins.ModelCall, delta func(any)) (any, error) {
		args, err := decodeJSON(call.Args)
		if err != nil {
			return nil, err
		}
		request := map[string]any{"args": args}
		index := h.invoked("model", name, request)
		value, _, err := h.answer(ctx, "model", name, pickReply(spec, index), request, delta, nil)
		return value, err
	})
}

// put creates a tool's puts during its call, in order, and adds their ArtifactRefs to the view
// of the invocation; a put that fails is a problem, and the tool replies with its error.
func (h *host) put(ctx context.Context, name string, puts []any, request map[string]any) error {
	artifacts := reins.ArtifactsFrom(ctx)
	refs := []any{}
	defer func() {
		h.mu.Lock()
		request["puts"] = refs
		h.changed.Broadcast()
		h.mu.Unlock()
	}()
	for index, item := range puts {
		var put reins.ArtifactPut
		if err := json.Unmarshal(mustJSON(item), &put); err != nil {
			h.problem("tool %s: put %d: the binding cannot express it: %v", name, index, err)
			return &reins.Error{Code: reins.CodeInternal, Message: err.Error()}
		}
		if artifacts == nil {
			h.problem("tool %s: the call has no artifacts", name)
			return &reins.Error{Code: reins.CodeInternal, Message: "the call has no artifacts"}
		}
		ref, err := artifacts.PutArtifact(ctx, put)
		if err != nil {
			h.problem("tool %s: put %d failed: %v", name, index, err)
			return err
		}
		value, err := toJSON(ref)
		if err != nil {
			return err
		}
		refs = append(refs, value)
	}
	return nil
}

// contextBuilder serves a context builder of the scenario: its view is {args, options?,
// workspace?} and its reply's value is the ContextValue.
func (h *host) contextBuilder(name string, spec map[string]any) reins.ContextBuilder {
	return reins.ContextBuilderFunc(func(ctx context.Context, request reins.ContextRequest) (reins.ContextValue, error) {
		args, err := toJSON(request)
		if err != nil {
			return reins.ContextValue{}, err
		}
		view := map[string]any{"args": args}
		if len(request.Options) > 0 {
			if view["options"], err = decodeJSON(request.Options); err != nil {
				return reins.ContextValue{}, err
			}
		}
		if request.Workspace != nil {
			if view["workspace"], err = toJSON(request.Workspace); err != nil {
				return reins.ContextValue{}, err
			}
		}
		index := h.invoked("context_builder", name, view)
		value, _, err := h.answer(ctx, "context_builder", name, pickReply(spec, index), view, func(any) {}, nil)
		if err != nil {
			return reins.ContextValue{}, err
		}
		var assembled reins.ContextValue
		if err := json.Unmarshal(value.(json.RawMessage), &assembled); err != nil {
			h.problem("context builder %s: the binding cannot express the value: %v", name, err)
			return reins.ContextValue{}, &reins.Error{Code: reins.CodeInternal, Message: err.Error()}
		}
		return assembled, nil
	})
}

// observer serves an observer of the scenario: its view is the batch, and without replies it
// answers every batch with {}.
func (h *host) observer(name string, spec map[string]any) reins.Observer {
	return reins.ObserverFunc(func(ctx context.Context, batch reins.ObserverBatch) error {
		view, err := toJSON(batch)
		if err != nil {
			return err
		}
		index := h.invoked("observer", name, view)
		if replies, _ := spec["replies"].([]any); len(replies) == 0 {
			return nil
		}
		_, _, err = h.answer(ctx, "observer", name, pickReply(spec, index), view, func(any) {}, nil)
		return err
	})
}

func (h *host) policy(name string, spec map[string]any) reins.Policy {
	rules, _ := spec["rules"].([]any)
	return reins.PolicyFunc(func(ctx context.Context, query reins.PolicyQuery) (reins.PolicyDecision, error) {
		request, err := toJSON(query)
		if err != nil {
			return reins.PolicyDecision{}, err
		}
		h.invoked("policy", name, request)
		for _, item := range rules {
			rule := item.(map[string]any)
			if when, ok := rule["when"]; ok && check(when, request, true, "") != nil {
				continue
			}
			if _, ok := rule["block"]; ok {
				// A rule with block never answers: it waits for the runtime's cancel (counted)
				// or for the query's deadline, as a block reply of a tool does.
				_, _, err := h.answer(ctx, "policy", name, map[string]any{"block": true}, request, func(any) {}, nil)
				return reins.PolicyDecision{}, err
			}
			decision := reins.PolicyDecision{Decision: fmt.Sprint(rule["decision"])}
			if reason, ok := rule["reason"].(string); ok {
				decision.Reason = reason
			}
			if deadline, ok := rule["deadline_ms"]; ok {
				decision.DeadlineMS, _ = asInt(deadline)
			}
			return decision, nil
		}
		return reins.PolicyDeny("no rule of the scenario's policy matches"), nil
	})
}
