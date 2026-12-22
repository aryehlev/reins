package reins

import (
	"context"
	"fmt"
	"reflect"
	"slices"
	"sort"
	"sync"
)

// Store is where the runtime keeps runs: a setting of the runtime process (--store), not of a
// run. MemoryStore is the default.
type Store struct {
	spec string
}

// MemoryStore keeps runs in the runtime's memory: they end with the process.
func MemoryStore() Store { return Store{spec: "memory"} }

// SQLiteStore keeps runs in the SQLite file at path (created if missing; its directory must
// exist), shared by every runtime process that opens it.
func SQLiteStore(path string) Store { return Store{spec: "sqlite:" + path} }

// String is the value of --store.
func (s Store) String() string { return s.spec }

// ToolSet is the tools of a run: names of the runtime's built-in tools, tools this host
// serves, and tools of worker processes. Build one with BuiltinTools, HostTools and
// WorkerTools, or with the tools subpackage, and join sets with With (tools.Combine).
type ToolSet struct {
	names   []string
	served  []Tool
	workers map[string]Worker
	err     error
}

// BuiltinTools are tools built into the runtime ("workspace.read", "check", ...), by name.
func BuiltinTools(names ...string) ToolSet {
	return ToolSet{names: append([]string(nil), names...)}
}

// HostTools are tools this host serves on its connection.
func HostTools(tools ...Tool) ToolSet {
	set := ToolSet{}
	for _, tool := range tools {
		if tool == nil {
			set.err = compositionError("reins: a host tool is nil")
			continue
		}
		set.names = append(set.names, tool.Spec().Name)
		set.served = append(set.served, tool)
	}
	return set
}

// WorkerTools are tools of the worker process name (started by the runtime for each run),
// whose configuration is worker.
func WorkerTools(name string, worker Worker, tools ...string) ToolSet {
	return ToolSet{names: append([]string(nil), tools...), workers: map[string]Worker{name: worker}}
}

// With joins two sets; a name in both is listed once.
func (s ToolSet) With(other ToolSet) ToolSet {
	joined := ToolSet{err: s.err}
	if joined.err == nil {
		joined.err = other.err
	}
	seen := map[string]bool{}
	for _, name := range append(append([]string(nil), s.names...), other.names...) {
		if !seen[name] {
			seen[name] = true
			joined.names = append(joined.names, name)
		}
	}
	served := map[string]Tool{}
	for _, tool := range append(append([]Tool(nil), s.served...), other.served...) {
		name := tool.Spec().Name
		if previous, twice := served[name]; twice {
			if !sameServed(previous, tool) && joined.err == nil {
				joined.err = compositionError("reins: two different host tools are named %q; name each differently, "+
					"or pass a pointer if they are the same tool, as NewTool returns", name)
			}
			continue
		}
		served[name] = tool
		joined.served = append(joined.served, tool)
	}
	for _, set := range []ToolSet{s, other} {
		for name, worker := range set.workers {
			if joined.workers == nil {
				joined.workers = map[string]Worker{}
			}
			joined.workers[name] = worker
		}
	}
	return joined
}

// Names are the tool names of the set, in order.
func (s ToolSet) Names() []string { return append([]string(nil), s.names...) }

// Served are the tools this host serves.
func (s ToolSet) Served() []Tool { return append([]Tool(nil), s.served...) }

// Workers are the worker processes the tools need.
func (s ToolSet) Workers() map[string]Worker {
	workers := map[string]Worker{}
	for name, worker := range s.workers {
		workers[name] = worker
	}
	return workers
}

// Has reports whether the set has a tool of that name.
func (s ToolSet) Has(name string) bool {
	for _, have := range s.names {
		if have == name {
			return true
		}
	}
	return false
}

// Err is the first problem found while building the set.
func (s ToolSet) Err() error { return s.err }

// Loop is the controller of an agent's runs: built into the runtime (coding.Repair,
// coding.Review, BuiltinLoop), served by this host (HostLoop, for example a Script) or by a
// worker (WorkerLoop).
type Loop struct {
	// Controller selects the controller.
	Controller ControllerSpec
	// Serve are controllers this host serves for the loop, by name.
	Serve map[string]Controller
	// Workers are worker processes the loop needs.
	Workers map[string]Worker
	// ModelRole is the model role the loop asks, which Config.Model is bound to; "" means
	// "coder".
	ModelRole string
	// Prepare adjusts the composed configuration, for example to keep a loop's checks and the
	// verification gate in step (coding.Repair does).
	Prepare func(*RunConfig) error
}

// BuiltinLoop is a controller built into the runtime with options ("one-pass", "repair",
// "coding.repair", "coding.review").
func BuiltinLoop(name string, options map[string]any) Loop {
	return Loop{Controller: Builtin(name, options)}
}

// HostLoop is a controller this host serves under name, for example a Script. The runtime the
// agent starts offers only the capabilities every served controller handles (see
// CapabilityDeclarer): with a Script, a signal to the run fails with unsupported_capability
// rather than reaching a script that would drop it.
func HostLoop(name string, controller Controller) Loop {
	return Loop{Controller: Hosted(name), Serve: map[string]Controller{name: controller}}
}

// WorkerLoop is the controller name of the worker process workerName.
func WorkerLoop(name, workerName string, worker Worker) Loop {
	return Loop{Controller: FromWorker(name, workerName), Workers: map[string]Worker{workerName: worker}}
}

// Config composes an agent:
//
//	reins.New(reins.Config{Model, Context, Tools: tools.Combine(...), Loop: coding.Repair(...),
//		Verify: coding.Require("parity"), Policy, Store, MaxSteps: 24})
//
// Everything but Runtime, Client and Store becomes the RunConfig of each run the agent
// starts. Store is a setting of the runtime process: the agent passes it as --store to the
// runtime it starts, and it cannot be combined with a Client.
type Config struct {
	// Runtime are the options of the runtime process the agent starts on first use. The
	// agent adds what it serves (the loop's controllers, host tools, served models and policy)
	// and --store.
	Runtime Options
	// Client is an existing connection to use instead; it must serve what the configuration
	// needs. The agent does not close it.
	Client *Client
	// Store is where the runtime keeps runs. Zero means the runtime's default (memory).
	Store Store

	// Model is bound to the loop's model role (Loop.ModelRole, "coder" by default).
	Model ModelBinding
	// Models binds further roles.
	Models map[string]ModelBinding
	// Context configures the context builder (coding.RepoContext for the repository map).
	Context *ContextSettings
	// Tools are the run's tools.
	Tools ToolSet
	// Loop is the controller.
	Loop Loop
	// Verify is the verification gate (coding.Require).
	Verify *Verify
	// Policy decides about tool actions: StaticPolicy, HostPolicy or ServedPolicy. Nil denies
	// every tool action.
	Policy *PolicyConfig
	// Grants are the side-effect classes runs may cause at all. None when empty.
	Grants []string
	// MaxSteps bounds the number of decisions of a run (budget max_steps); 0 means no bound
	// beyond Budget.
	MaxSteps int64
	// Budget holds the other limits.
	Budget *Budget
	// Deadlines of single requests.
	Deadlines *Deadlines
	// Workers are further worker processes.
	Workers map[string]Worker
}

// Agent starts runs of one composed configuration.
type Agent struct {
	config Config

	mu     sync.Mutex
	client *Client
	owned  bool
}

// New is an agent. The configuration is checked when it is first used (RunConfig, Connect or
// Start).
func New(config Config) *Agent {
	return &Agent{config: config, client: config.Client}
}

// RunConfig is the run configuration the agent starts runs with.
func (a *Agent) RunConfig() (RunConfig, error) {
	c := a.config
	loop := c.Loop
	if loop.Controller.Kind == "" || loop.Controller.Name == "" {
		return RunConfig{}, compositionError("reins: Config.Loop is empty: use coding.Repair, coding.Review, HostLoop, BuiltinLoop or WorkerLoop")
	}
	if err := c.Tools.Err(); err != nil {
		return RunConfig{}, err
	}
	config := RunConfig{Version: 1, Controller: loop.Controller}
	role := loop.ModelRole
	if role == "" {
		role = "coder"
	}
	if c.Model.Provider != "" {
		config.Models = map[string]ModelBinding{role: c.Model}
	}
	for name, binding := range c.Models {
		if config.Models == nil {
			config.Models = map[string]ModelBinding{}
		}
		if _, twice := config.Models[name]; twice {
			return RunConfig{}, compositionError("reins: the model role %q is bound by Config.Model and Config.Models", name)
		}
		config.Models[name] = binding
	}
	config.Tools = c.Tools.Names()
	workers := map[string]Worker{}
	for _, source := range []map[string]Worker{c.Workers, c.Tools.workers, loop.Workers} {
		for name, worker := range source {
			workers[name] = worker
		}
	}
	if len(workers) > 0 {
		config.Workers = workers
	}
	if c.Policy != nil {
		policy := *c.Policy
		config.Policy = &policy
	}
	if c.Verify != nil {
		config.Verify = &Verify{Require: append([]string(nil), c.Verify.Require...)}
	}
	config.Context = c.Context
	if c.Budget != nil {
		budget := *c.Budget
		config.Budget = &budget
	}
	if c.MaxSteps > 0 {
		if config.Budget == nil {
			config.Budget = &Budget{}
		}
		config.Budget.MaxSteps = c.MaxSteps
	}
	config.Grants = append([]string(nil), c.Grants...)
	config.Deadlines = c.Deadlines
	if loop.Prepare != nil {
		if err := loop.Prepare(&config); err != nil {
			return RunConfig{}, err
		}
	}
	return config, nil
}

// served is what the agent's runs need this host to serve.
type served struct {
	controllers map[string]Controller
	tools       []Tool
	models      map[string]Model
	policies    map[string]Policy
}

func (a *Agent) served() (served, error) {
	c := a.config
	need := served{controllers: map[string]Controller{}, models: map[string]Model{}, policies: map[string]Policy{}}
	for name, controller := range c.Loop.Serve {
		need.controllers[name] = controller
	}
	need.tools = c.Tools.Served()
	targets := append([]ModelTarget{c.Model.Target()}, c.Model.Fallback...)
	for _, binding := range c.Models {
		targets = append(append(targets, binding.Target()), binding.Fallback...)
	}
	bound := map[string]*servedModel{}
	for _, target := range targets {
		if target.served == nil || target.served.model == nil {
			continue
		}
		if previous := bound[target.Provider]; previous != nil && previous != target.served &&
			!sameServed(previous.model, target.served.model) {
			return served{}, compositionError("reins: two different served models are named %q; name each differently, "+
				"or use the value of one ServedModel call for all roles if they are the same function", target.Provider)
		}
		bound[target.Provider] = target.served
		need.models[target.Provider] = target.served.model
	}
	if c.Policy != nil && c.Policy.served != nil {
		need.policies[c.Policy.Host] = c.Policy.served
	}
	return need, nil
}

// Connect returns the agent's connection, starting the runtime on first use.
func (a *Agent) Connect(ctx context.Context) (*Client, error) {
	a.mu.Lock()
	defer a.mu.Unlock()
	if a.client != nil {
		if a.client.Err() == nil || !a.owned {
			return a.client, a.check(ctx, a.client)
		}
		a.client = nil
	}
	need, err := a.served()
	if err != nil {
		return nil, err
	}
	opts := a.config.Runtime
	opts.Args = append([]string(nil), opts.Args...)
	if a.config.Store.spec != "" {
		opts.Args = append(opts.Args, "--store", a.config.Store.spec)
	}
	opts.Controllers = mergeServed(opts.Controllers, need.controllers)
	opts.Models = mergeServed(opts.Models, need.models)
	opts.Policies = mergeServed(opts.Policies, need.policies)
	opts.Tools = append([]Tool(nil), opts.Tools...)
	have := map[string]bool{}
	for _, tool := range opts.Tools {
		have[tool.Spec().Name] = true
	}
	for _, tool := range need.tools {
		if !have[tool.Spec().Name] {
			opts.Tools = append(opts.Tools, tool)
		}
	}
	client, err := Connect(ctx, opts)
	if err != nil {
		return nil, err
	}
	if err := checkCapabilities(client, need.controllers); err != nil {
		client.Close()
		return nil, err
	}
	a.client, a.owned = client, true
	return client, nil
}

func mergeServed[T any](base map[string]T, extra map[string]T) map[string]T {
	merged := make(map[string]T, len(base)+len(extra))
	for name, item := range base {
		merged[name] = item
	}
	for name, item := range extra {
		if _, given := merged[name]; !given {
			merged[name] = item
		}
	}
	return merged
}

// check verifies that a given client serves what the configuration needs. What it does not
// serve is added with Update when the client can tell the runtime (G2: a pipe that negotiated
// the host capability provide, or an HTTP client serving as a remote worker); otherwise the
// agent refuses the client.
func (a *Agent) check(ctx context.Context, client *Client) error {
	if a.owned {
		return nil
	}
	if a.config.Store.spec != "" {
		return compositionError("reins: Config.Store is a setting of the runtime process and cannot be applied to an existing Config.Client; start that runtime with --store, or leave Client nil")
	}
	need, err := a.served()
	if err != nil {
		return err
	}
	unlock, err := client.lockUpdates(ctx)
	if err != nil {
		return err
	}
	defer unlock()
	var missing, taken []string
	var add Handlers
	// lacks reports whether the client does not serve the item yet, and notes a name it serves
	// something else under.
	lacks := func(kind int, what, name string, item any) bool {
		served := client.servedAs(kind, name)
		if served != nil && differs(served, item) {
			taken = append(taken, what+" "+name)
		}
		return served == nil
	}
	for name, controller := range need.controllers {
		if lacks(0, "controller", name, controller) {
			missing = append(missing, "controller "+name)
			if add.Controllers == nil {
				add.Controllers = map[string]Controller{}
			}
			add.Controllers[name] = controller
		}
	}
	for _, tool := range need.tools {
		if lacks(1, "tool", tool.Spec().Name, tool) {
			missing = append(missing, "tool "+tool.Spec().Name)
			add.Tools = append(add.Tools, tool)
		}
	}
	for name, model := range need.models {
		if lacks(2, "model", name, model) {
			missing = append(missing, "model "+name)
			if add.Models == nil {
				add.Models = map[string]Model{}
			}
			add.Models[name] = model
		}
	}
	for name, policy := range need.policies {
		if lacks(3, "policy", name, policy) {
			missing = append(missing, "policy "+name)
			if add.Policies == nil {
				add.Policies = map[string]Policy{}
			}
			add.Policies[name] = policy
		}
	}
	if len(taken) > 0 {
		sort.Strings(taken)
		return compositionError("reins: Config.Client serves something else under the same name (%v); name each differently, "+
			"or make it once and use it for all agents of the client", taken)
	}
	if len(missing) > 0 {
		sort.Strings(missing)
		if !client.canUpdate() {
			if client.http != nil {
				return compositionError("reins: Config.Client does not serve what the configuration needs (%v); an HTTP client "+
					"serves it under a worker name: connect with HTTPOptions.Worker, a name the token's principal may serve", missing)
			}
			return compositionError("reins: Config.Client does not serve what the configuration needs (%v); "+
				"serve it in the Options of Connect, connect to a runtime that lists the host capability provide, "+
				"or leave Client nil so that the agent connects", missing)
		}
		if _, err := client.update(ctx, add, Withdrawal{}); err != nil {
			return fmt.Errorf("reins: providing what the configuration needs (%v) on Config.Client: %w", missing, err)
		}
	}
	return checkCapabilities(client, need.controllers)
}

// checkCapabilities refuses a connection that negotiated more than a controller the loop serves
// declares it handles (CapabilityDeclarer): the runtime would accept, say, a signal that the
// controller drops. The set compared is the controller's own when it declared its capabilities
// to the runtime (Client.ControllerCapabilities, revision 1.4), the connection's otherwise. The
// base capabilities always apply (section 3.2), so a declaration may leave them out.
func checkCapabilities(client *Client, controllers map[string]Controller) error {
	names := make([]string, 0, len(controllers))
	for name := range controllers {
		names = append(names, name)
	}
	sort.Strings(names)
	for _, name := range names {
		declarer, ok := controllers[name].(CapabilityDeclarer)
		if !ok {
			continue
		}
		handled := map[string]bool{}
		for _, capability := range slices.Concat(BaseCapabilities, declarer.Capabilities()) {
			handled[capability] = true
		}
		var extra []string
		for _, capability := range client.ControllerCapabilities(name) {
			if !handled[capability] {
				extra = append(extra, capability)
			}
		}
		if len(extra) > 0 {
			return compositionError("reins: the connection negotiated %v, which the controller %q does not handle; "+
				"leave Options.Capabilities nil (the agent then offers only what its controllers handle) or keep it within what the controller declares", extra, name)
		}
	}
	return nil
}

// Start starts a run of the task, with an ID the runtime chooses.
func (a *Agent) Start(ctx context.Context, task Task) (*Run, error) {
	return a.StartWith(ctx, task, StartOptions{})
}

// StartOptions are the options of StartWith.
type StartOptions struct {
	// Run is the run's ID, chosen by the host (section 8.3); empty lets the runtime choose. A
	// host that did not get the reply to a start can send it again with the same ID: the
	// runtime answers conflict (data.reason run_exists) for a run that exists, and nothing runs
	// twice.
	Run string
}

// StartWith starts a run of the task with options.
func (a *Agent) StartWith(ctx context.Context, task Task, options StartOptions) (*Run, error) {
	config, err := a.RunConfig()
	if err != nil {
		return nil, err
	}
	client, err := a.Connect(ctx)
	if err != nil {
		return nil, err
	}
	snapshot, err := client.Start(ctx, StartParams{Task: task, Config: config, Run: options.Run})
	if err != nil {
		return nil, err
	}
	return &Run{ID: snapshot.Run, Client: client}, nil
}

// Run is a handle for a run started earlier, possibly by another process (after Resume).
func (a *Agent) Run(ctx context.Context, id string) (*Run, error) {
	client, err := a.Connect(ctx)
	if err != nil {
		return nil, err
	}
	return &Run{ID: id, Client: client}, nil
}

// Close closes the connection the agent opened; a Config.Client stays open.
func (a *Agent) Close() error {
	a.mu.Lock()
	defer a.mu.Unlock()
	if a.client == nil || !a.owned {
		return nil
	}
	err := a.client.Close()
	a.client = nil
	return err
}

// Run is one run of an agent: the host operations bound to its ID.
type Run struct {
	ID     string
	Client *Client
}

// Events reads the run's durable events after the cursor.
func (r *Run) Events(ctx context.Context, after int64, options ...CallOption) ([]Event, int64, error) {
	return r.Client.Events(ctx, r.ID, after, options...)
}

// Subscribe streams the run's events after the cursor.
func (r *Run) Subscribe(ctx context.Context, after int64) (*Subscription, error) {
	return r.Client.Subscribe(ctx, r.ID, after)
}

// Signal supplies a correction or a new constraint.
func (r *Run) Signal(ctx context.Context, input any) (SignalReceipt, error) {
	return r.Client.Signal(ctx, r.ID, input)
}

// Resolve answers a pending request.
func (r *Run) Resolve(ctx context.Context, request string, response Response) (ResolveResult, error) {
	return r.Client.Resolve(ctx, r.ID, request, response)
}

// Cancel stops the run.
func (r *Run) Cancel(ctx context.Context, options ...CallOption) (RunSnapshot, error) {
	return r.Client.Cancel(ctx, r.ID, options...)
}

// Resume recovers the run from the store.
func (r *Run) Resume(ctx context.Context) (RunSnapshot, error) {
	return r.Client.Resume(ctx, r.ID)
}

// Result reads the run's result.
func (r *Run) Result(ctx context.Context, options ...CallOption) (RunResult, error) {
	return r.Client.Result(ctx, r.ID, options...)
}

// Wait waits until the run is final or waits for the host.
func (r *Run) Wait(ctx context.Context) (RunResult, error) {
	return r.Client.Wait(ctx, r.ID)
}

// Artifact reads part of an artifact of the run.
func (r *Run) Artifact(ctx context.Context, ref string, options ...CallOption) (ArtifactChunk, error) {
	return r.Client.Artifact(ctx, r.ID, ref, options...)
}

// ReadArtifact reads a whole artifact of the run.
func (r *Run) ReadArtifact(ctx context.Context, ref string) ([]byte, ArtifactRef, error) {
	return r.Client.ReadArtifact(ctx, r.ID, ref)
}

// sameServed reports whether two served implementations are the same one, without panicking
// on implementations of an uncomparable type. Those count as different: two closures of one
// function literal share their code, and nothing tells whether they share their variables.
func sameServed(a, b any) bool {
	va, vb := reflect.ValueOf(a), reflect.ValueOf(b)
	if !va.IsValid() || !vb.IsValid() || va.Type() != vb.Type() {
		return !va.IsValid() && !vb.IsValid()
	}
	return va.Comparable() && vb.Comparable() && va.Equal(vb)
}

// differs reports whether two served implementations are known not to be the same one. Go cannot
// compare functions: two closures of one function literal may differ, and count as the same here.
func differs(a, b any) bool {
	va, vb := reflect.ValueOf(a), reflect.ValueOf(b)
	if va.IsValid() && vb.IsValid() && va.Type() == vb.Type() && !(va.Comparable() && vb.Comparable()) {
		return va.Kind() == reflect.Func && va.Pointer() != vb.Pointer()
	}
	return !sameServed(a, b)
}

// compositionError is how the composition layer refuses a configuration: an *Error with
// validation_failed, as in the Python and TypeScript bindings, so that a host can test for it
// with IsCode in every language.
func compositionError(format string, args ...any) *Error {
	return &Error{Code: CodeValidationFailed, Message: fmt.Sprintf(format, args...)}
}
