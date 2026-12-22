package reins

import (
	"encoding/json"
	"fmt"
	"slices"
	"strings"
)

// RunConfig is the versioned configuration of a run (section 9), passed to Start, persisted with
// the run and never changed afterwards. It never contains credentials: a provider adapter reads
// its credential from the runtime's own environment (Options.Env).
type RunConfig struct {
	// Version of the configuration format; 0 is written as 1.
	Version int `json:"version"`
	// Controller drives the run.
	Controller ControllerSpec `json:"controller"`
	// Models binds model roles to providers.
	Models map[string]ModelBinding `json:"models,omitempty"`
	// Tools are the tools the run may use. None when empty.
	Tools []string `json:"tools,omitempty"`
	// Workers are the worker processes the runtime starts for the run, by name.
	Workers map[string]Worker `json:"workers,omitempty"`
	// Policy decides about tool actions. Nil means {"default": "deny"}: no tool runs.
	Policy *PolicyConfig `json:"policy,omitempty"`
	// Verify is the verification gate.
	Verify *Verify `json:"verify,omitempty"`
	// Context configures the context builder.
	Context *ContextSettings `json:"context,omitempty"`
	// Budget holds the limits of the run.
	Budget *Budget `json:"budget,omitempty"`
	// Grants are the side-effect classes the task may cause at all. None when empty.
	Grants []string `json:"grants,omitempty"`
	// Deadlines of single requests.
	Deadlines *Deadlines `json:"deadlines,omitempty"`
	// Extensions are extension members ("x_..." names) of the configuration.
	Extensions map[string]any `json:"-"`
}

// MarshalJSON writes the configuration with its extension members.
func (c RunConfig) MarshalJSON() ([]byte, error) {
	type plain RunConfig
	copied := plain(c)
	if copied.Version == 0 {
		copied.Version = 1
	}
	data, err := json.Marshal(copied)
	if err != nil || len(c.Extensions) == 0 {
		return data, err
	}
	members := map[string]json.RawMessage{}
	if err := json.Unmarshal(data, &members); err != nil {
		return nil, err
	}
	for name, value := range c.Extensions {
		if !strings.HasPrefix(name, "x_") {
			return nil, fmt.Errorf("reins: the extension member %q of a run configuration must start with x_", name)
		}
		encoded, err := json.Marshal(value)
		if err != nil {
			return nil, err
		}
		members[name] = encoded
	}
	return json.Marshal(members)
}

// UnmarshalJSON reads a configuration, extension members included.
func (c *RunConfig) UnmarshalJSON(data []byte) error {
	type plain RunConfig
	var decoded plain
	if err := json.Unmarshal(data, &decoded); err != nil {
		return err
	}
	members := map[string]json.RawMessage{}
	if err := json.Unmarshal(data, &members); err != nil {
		return err
	}
	for name, value := range members {
		if strings.HasPrefix(name, "x_") {
			if decoded.Extensions == nil {
				decoded.Extensions = map[string]any{}
			}
			var member any
			if err := json.Unmarshal(value, &member); err != nil {
				return err
			}
			decoded.Extensions[name] = member
		}
	}
	*c = RunConfig(decoded)
	return nil
}

// Controller kinds (section 9).
const (
	KindBuiltin = "builtin"
	KindHost    = "host"
	KindWorker  = "worker"
)

// ControllerSpec selects the controller of a run.
type ControllerSpec struct {
	// Kind is "builtin" (compiled into the runtime), "host" (served by this host, see
	// Options.Controllers) or "worker" (served by the worker named in Worker).
	Kind string `json:"kind"`
	// Name of the controller.
	Name string `json:"name"`
	// Worker is the key in RunConfig.Workers; only for kind "worker".
	Worker string `json:"worker,omitempty"`
	// Options configure a built-in controller. They are not sent on the wire.
	Options map[string]any `json:"options,omitempty"`
}

// Builtin selects a controller compiled into the runtime: "one-pass", "repair",
// "coding.repair" or "coding.review" (see docs/reference/coding.md).
func Builtin(name string, options map[string]any) ControllerSpec {
	return ControllerSpec{Kind: KindBuiltin, Name: name, Options: options}
}

// Hosted selects a controller this host serves (Options.Controllers).
func Hosted(name string) ControllerSpec {
	return ControllerSpec{Kind: KindHost, Name: name}
}

// FromWorker selects a controller the worker serves.
func FromWorker(name, worker string) ControllerSpec {
	return ControllerSpec{Kind: KindWorker, Name: name, Worker: worker}
}

// ModelTarget is one provider binding. ModelBinding.Target makes one of a binding.
type ModelTarget struct {
	Provider string         `json:"provider"`
	Model    string         `json:"model,omitempty"`
	Options  map[string]any `json:"options,omitempty"`

	// served is the implementation an Agent registers on its connection (ServedModel).
	served *servedModel
	// fallback are those of the binding that Target was called on. A target has none: they are written
	// so that the runtime refuses them.
	fallback []ModelTarget
}

// MarshalJSON writes the target.
func (t ModelTarget) MarshalJSON() ([]byte, error) {
	type plain ModelTarget
	return json.Marshal(struct {
		plain
		Fallback []ModelTarget `json:"fallback,omitempty"`
	}{plain(t), t.fallback})
}

// servedModel is the implementation of one ServedModel call. The copies of its binding share it, which
// tells that they are one model: Go cannot compare functions.
type servedModel struct{ model Model }

// ModelBinding binds a model role to a provider: built into the runtime ("anthropic",
// "openai", a replay provider of its settings), or served by this host (Options.Models) or a
// worker. Options never hold a credential; {"api_key_env": "NAME"} names the variable of the
// runtime's environment that holds it.
type ModelBinding struct {
	Provider string         `json:"provider"`
	Model    string         `json:"model,omitempty"`
	Options  map[string]any `json:"options,omitempty"`
	// Fallback bindings are tried in order when the previous one fails with model_failed or
	// deadline_exceeded.
	Fallback []ModelTarget `json:"fallback,omitempty"`

	// served is the implementation an Agent registers on its connection (ServedModel).
	served *servedModel
}

// Target is the binding as a fallback of another one. The target of a ServedModel keeps the
// implementation, so that an Agent serves it. A fallback has no fallbacks of its own: a run with the
// target of a binding that has some is refused with invalid_message.
func (b ModelBinding) Target() ModelTarget {
	return ModelTarget{Provider: b.Provider, Model: b.Model, Options: b.Options, served: b.served, fallback: slices.Clone(b.Fallback)}
}

// ServedModel binds a role to a model this host serves under the provider name, with its
// implementation: an Agent registers it on the connection it opens (Options.Models). To use one
// ModelFunc for several roles, or as a fallback too, make one binding and use it for each: two
// bindings with functions are two models, and an Agent refuses two models of one name.
func ServedModel(provider string, model Model) ModelBinding {
	return ModelBinding{Provider: provider, served: &servedModel{model}}
}

// Anthropic binds a role to the runtime's built-in Anthropic adapter. The adapter reads its
// credential from the runtime's environment (see docs/reference/models.md); options such as
// {"api_key_env": "NAME"} name the variable, never the value.
func Anthropic(model string) ModelBinding {
	return ModelBinding{Provider: "anthropic", Model: model}
}

// OpenAI binds a role to the runtime's built-in OpenAI-compatible adapter at baseURL, which
// the runtime's settings must allow (--allow-endpoint, or --allow-endpoint-key NAME=URL when
// the binding names a credential with {"api_key_env": "NAME"}).
func OpenAI(model, baseURL string) ModelBinding {
	return ModelBinding{Provider: "openai", Model: model, Options: map[string]any{"base_url": baseURL}}
}

// Replay binds a role to a replay provider of the runtime's settings (models.replay): answers
// from a recording, without network or credentials.
func Replay(provider string) ModelBinding {
	return ModelBinding{Provider: provider}
}

// EnvValue is the value of a worker environment variable: a literal that is not a secret, or a
// copy of a variable of the runtime's own environment.
type EnvValue struct {
	Literal string
	From    string
}

// EnvLiteral is a literal value. It is stored with the run: never a secret.
func EnvLiteral(value string) EnvValue { return EnvValue{Literal: value} }

// EnvFrom copies the runtime's variable name when the worker starts; the only way to hand a
// credential to a worker. The runtime's settings must allow the name (--allow-env-from NAME),
// or start fails with denied, data.reason env_not_allowed.
func EnvFrom(name string) EnvValue { return EnvValue{From: name} }

// MarshalJSON writes "literal" or {"from": "NAME"}.
func (e EnvValue) MarshalJSON() ([]byte, error) {
	if e.From != "" {
		return json.Marshal(map[string]string{"from": e.From})
	}
	return json.Marshal(e.Literal)
}

// UnmarshalJSON reads either form.
func (e *EnvValue) UnmarshalJSON(data []byte) error {
	var literal string
	if err := json.Unmarshal(data, &literal); err == nil {
		*e = EnvValue{Literal: literal}
		return nil
	}
	var from struct {
		From string `json:"from"`
	}
	if err := json.Unmarshal(data, &from); err != nil {
		return err
	}
	*e = EnvValue{From: from.From}
	return nil
}

// WorkerProvides lists what a worker serves.
type WorkerProvides struct {
	Controllers []NamedItem `json:"controllers,omitempty"`
	Tools       []ToolSpec  `json:"tools,omitempty"`
	Models      []NamedItem `json:"models,omitempty"`
	// Policies a worker without a handshake serves (revision 1.4); they need the host capability
	// worker_policies (CapWorkerPolicies).
	Policies []NamedItem `json:"policies,omitempty"`
}

// Worker is a process the runtime starts and supervises for a run (section 9). No shell is
// involved; the worker does not inherit the runtime's environment beyond a fixed baseline.
type Worker struct {
	// Kind is "process" (the default when empty: the runtime starts Command) or "remote" (a worker
	// that connects to the runtime's HTTP endpoint and leases its requests, protocol section 11.6;
	// it has no other member). RemoteWorker returns such an entry.
	Kind string `json:"kind,omitempty"`
	// Command is the program and its arguments of a process worker.
	Command []string `json:"command,omitempty"`
	// Handshake false means the runtime sends no hello; Provides then says what it serves.
	Handshake *bool `json:"handshake,omitempty"`
	// Env adds variables to the worker's environment.
	Env map[string]EnvValue `json:"env,omitempty"`
	// Provides is required without a handshake and forbidden with one.
	Provides *WorkerProvides `json:"provides,omitempty"`
}

// RemoteWorker is the entry of a remote worker in RunConfig.Workers: the key names a worker that
// announced itself over HTTP (protocol section 11.6). It needs the host capability remote_workers,
// which is always in effect over HTTP.
func RemoteWorker() Worker { return Worker{Kind: "remote"} }

// PolicyRule is one rule of a static policy (section 10.4).
type PolicyRule struct {
	// Tool matches the tool name; "*" matches any run of characters.
	Tool string `json:"tool,omitempty"`
	// Effect matches one side-effect class.
	Effect string `json:"effect,omitempty"`
	// Paths are globs over workspace-relative paths; every path of the call must match one.
	Paths []string `json:"paths,omitempty"`
	// Decision is "allow", "deny" or "defer".
	Decision string `json:"decision"`
	// DeadlineMS is, with defer, when the approval request expires.
	DeadlineMS int64 `json:"deadline_ms,omitempty"`
}

// PolicyConfig is the policy of a run: static rules the runtime evaluates, a policy this host
// serves (Options.Policies), or a policy a worker serves (revision 1.4).
type PolicyConfig struct {
	// Default and Rules form a static policy.
	Default string
	Rules   []PolicyRule
	// Host names a policy served by this host. When set, Default and Rules are not used.
	Host string
	// Worker and Name name a policy served by the worker that is the key Worker in the run's
	// workers (WorkerPolicy). When Worker is set, Default, Rules and Host are not used.
	Worker string
	Name   string

	// served is the implementation an Agent registers on its connection (ServedPolicy).
	served Policy
}

// ServedPolicy refers to a policy this host serves under name, with its implementation: an
// Agent registers it on the connection it opens (Options.Policies).
func ServedPolicy(name string, policy Policy) *PolicyConfig {
	return &PolicyConfig{Host: name, served: policy}
}

// StaticPolicy is a static policy: the rules in order, then the default.
func StaticPolicy(defaultDecision string, rules ...PolicyRule) *PolicyConfig {
	return &PolicyConfig{Default: defaultDecision, Rules: rules}
}

// HostPolicy refers to a policy this host serves under name.
func HostPolicy(name string) *PolicyConfig {
	return &PolicyConfig{Host: name}
}

// WorkerPolicy refers to the policy name that the worker worker serves (protocol sections 7.8
// and 9, revision 1.4): worker is its key in the run's workers, a process worker or a remote
// worker (RemoteWorker), which provides the policy under the worker capability policies (package
// worker, or HTTPOptions.Policies). Its policy queries are invoke requests of policy:<name> on
// the worker's connection or leased to the remote worker; an error, or no answer within the
// query's deadline, counts as deny. It needs the host capability worker_policies, which a
// client offers on a pipe unless Options.Capabilities says otherwise and which is always in
// effect over HTTP; without it start fails with unsupported_capability.
func WorkerPolicy(worker, name string) *PolicyConfig {
	return &PolicyConfig{Worker: worker, Name: name}
}

// MarshalJSON writes {"default", "rules"}, {"kind": "host", "name"} or {"kind": "worker",
// "worker", "name"}.
func (p PolicyConfig) MarshalJSON() ([]byte, error) {
	if p.Worker != "" {
		return json.Marshal(map[string]string{"kind": KindWorker, "worker": p.Worker, "name": p.Name})
	}
	if p.Host != "" {
		return json.Marshal(map[string]string{"kind": "host", "name": p.Host})
	}
	static := struct {
		Default string       `json:"default"`
		Rules   []PolicyRule `json:"rules,omitempty"`
	}{p.Default, p.Rules}
	if static.Default == "" {
		static.Default = DecisionDeny
	}
	return json.Marshal(static)
}

// UnmarshalJSON reads each form.
func (p *PolicyConfig) UnmarshalJSON(data []byte) error {
	var decoded struct {
		Kind    string       `json:"kind"`
		Name    string       `json:"name"`
		Worker  string       `json:"worker"`
		Default string       `json:"default"`
		Rules   []PolicyRule `json:"rules"`
	}
	if err := json.Unmarshal(data, &decoded); err != nil {
		return err
	}
	switch decoded.Kind {
	case KindHost:
		*p = PolicyConfig{Host: decoded.Name}
		return nil
	case KindWorker:
		*p = PolicyConfig{Worker: decoded.Worker, Name: decoded.Name}
		return nil
	}
	*p = PolicyConfig{Default: decoded.Default, Rules: decoded.Rules}
	return nil
}

// Verify is the verification gate: evidence names that must have passed at exactly the
// candidate revision before finish is accepted (section 10.9).
type Verify struct {
	Require []string `json:"require"`
}

// ContextSettings configure the context builder (section 9).
type ContextSettings struct {
	Builder   string         `json:"builder,omitempty"`
	MaxTokens int64          `json:"max_tokens,omitempty"`
	MaxBytes  int64          `json:"max_bytes,omitempty"`
	Options   map[string]any `json:"options,omitempty"`
}

// Deadlines of single requests, in milliseconds. Zero means the default (30 000 for decide,
// 300 000 for model calls, 120 000 for tool calls).
type Deadlines struct {
	DecideMS int64 `json:"decide_ms,omitempty"`
	ModelMS  int64 `json:"model_ms,omitempty"`
	ToolMS   int64 `json:"tool_ms,omitempty"`
}
