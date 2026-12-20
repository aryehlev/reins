package conformance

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
	value, _ := toJSON(map[string]any{"invoked": current.invoked, "cancelled": current.cancelled, "requests": requests})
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

// options are the reins.Options that serve the scenario's host.
func (h *host) options() (reins.Options, error) {
	var opts reins.Options
	if list, ok := h.spec["capabilities"].([]any); ok {
		opts.Capabilities = []string{}
		for _, item := range list {
			name, _ := item.(string)
			opts.Capabilities = append(opts.Capabilities, name)
		}
	} else {
		opts.Capabilities = append([]string(nil), reins.AllCapabilities...)
	}
	controllers := h.section("controllers")
	if len(controllers) > 0 {
		opts.Controllers = map[string]reins.Controller{}
		for _, name := range sortedKeys(controllers) {
			opts.Controllers[name] = h.controller(name, controllers[name].(map[string]any))
		}
	}
	tools := h.section("tools")
	for _, name := range sortedKeys(tools) {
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
		for _, effect := range spec["effects"].([]any) {
			toolSpec.Effects = append(toolSpec.Effects, effect.(string))
		}
		toolSpec.Idempotent, _ = spec["idempotent"].(bool)
		if isolation, ok := spec["isolation"].(string); ok {
			toolSpec.Isolation = isolation
		}
		opts.Tools = append(opts.Tools, reins.NewTool(toolSpec, h.tool(name, spec)))
	}
	models := h.section("models")
	if len(models) > 0 {
		opts.Models = map[string]reins.Model{}
		for _, name := range sortedKeys(models) {
			opts.Models[name] = h.model(name, models[name].(map[string]any))
		}
	}
	policies := h.section("policies")
	if len(policies) > 0 {
		opts.Policies = map[string]reins.Policy{}
		for _, name := range sortedKeys(policies) {
			opts.Policies[name] = h.policy(name, policies[name].(map[string]any))
		}
	}
	return opts, nil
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

// answer plays a reply: progress items, then a value, an error, or blocking until cancelled;
// a reply with a hold waits for its release before its value or error.
func (h *host) answer(ctx context.Context, kind, name string, reply map[string]any, request any, progress func(any)) (any, []reins.Evidence, error) {
	deltas, _ := reply["progress"].([]any)
	for _, delta := range deltas {
		expanded, err := expand(delta, nil, request)
		if err != nil {
			h.problem("%s %s: %v", kind, name, err)
			continue
		}
		progress(json.RawMessage(mustJSON(expanded)))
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
		value, evidence, err := h.answer(ctx, "tool", name, pickReply(spec, index), request, progress)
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
		value, _, err := h.answer(ctx, "model", name, pickReply(spec, index), request, delta)
		return value, err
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
				_, _, err := h.answer(ctx, "policy", name, map[string]any{"block": true}, request, func(any) {})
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
