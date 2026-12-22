package reins

import (
	"context"
	"errors"
	"fmt"
	"slices"
	"sort"
)

// Handlers are handlers a client adds to what it serves on a live connection (Client.Update):
// the same kinds as Options, by the same names.
type Handlers struct {
	Controllers     map[string]Controller
	Tools           []Tool
	Models          map[string]Model
	Policies        map[string]Policy
	ContextBuilders map[string]ContextBuilder
	Observers       map[string]Observer
}

// check refuses a nil handler and a tool listed twice.
func (h Handlers) check() error {
	for name, controller := range h.Controllers {
		if controller == nil {
			return fmt.Errorf("reins: the controller %q is nil", name)
		}
	}
	seen := map[string]bool{}
	for _, tool := range h.Tools {
		if tool == nil {
			return errors.New("reins: a tool is nil")
		}
		name := tool.Spec().Name
		if seen[name] {
			return fmt.Errorf("reins: the tool %q is listed twice", name)
		}
		seen[name] = true
	}
	for name, model := range h.Models {
		if model == nil {
			return fmt.Errorf("reins: the model %q is nil", name)
		}
	}
	for name, policy := range h.Policies {
		if policy == nil {
			return fmt.Errorf("reins: the policy %q is nil", name)
		}
	}
	for name, builder := range h.ContextBuilders {
		if builder == nil {
			return fmt.Errorf("reins: the context builder %q is nil", name)
		}
	}
	for name, observer := range h.Observers {
		if observer == nil {
			return fmt.Errorf("reins: the observer %q is nil", name)
		}
	}
	return nil
}

// names are the names h adds, per kind, in the order of the lists of a Withdrawal.
func (h Handlers) names() [6][]string {
	tools := make([]string, 0, len(h.Tools))
	for _, tool := range h.Tools {
		tools = append(tools, tool.Spec().Name)
	}
	return [6][]string{
		sortedKeys(h.Controllers), tools, sortedKeys(h.Models),
		sortedKeys(h.Policies), sortedKeys(h.ContextBuilders), sortedKeys(h.Observers),
	}
}

// lists are the withdrawal's names per kind, in the order of Handlers.names.
func (w Withdrawal) lists() [6][]string {
	return [6][]string{w.Controllers, w.Tools, w.Models, w.Policies, w.ContextBuilders, w.Observers}
}

// withdrawalKinds name the lists of a withdrawal as the protocol does.
var withdrawalKinds = [6]string{"controllers", "tools", "models", "policies", "context_builders", "observers"}

// checkUpdate refuses a withdrawal that names an item twice in one kind, or an item that the same
// update adds, as the runtime does (section 8.15).
func checkUpdate(add Handlers, withdraw Withdrawal) error {
	added := add.names()
	for kind, names := range withdraw.lists() {
		seen := map[string]bool{}
		for index, name := range names {
			path := fmt.Sprintf("/params/withdraw/%s/%d", withdrawalKinds[kind], index)
			if seen[name] {
				return &Error{Code: CodeInvalidMessage, Message: fmt.Sprintf("%s is listed twice in withdraw.%s", name, withdrawalKinds[kind]), Data: map[string]any{"path": path}}
			}
			seen[name] = true
			if slices.Contains(added[kind], name) {
				return &Error{Code: CodeInvalidMessage, Message: fmt.Sprintf("%s is both provided and withdrawn in one request", name), Data: map[string]any{"path": path}}
			}
		}
	}
	return nil
}

func sortedKeys[T any](items map[string]T) []string {
	names := make([]string, 0, len(items))
	for name := range items {
		names = append(names, name)
	}
	sort.Strings(names)
	return names
}

// provision is what a provide of these handlers adds (section 8.15): each controller with the
// capabilities it declares (CapabilityDeclarer), each tool with its specification, each model
// with the chat features it declares (FeatureDeclarer), and the policies, context builders and
// observers, by name.
func (h Handlers) provision() Provision {
	var provision Provision
	for _, item := range namedItems(h.Controllers) {
		provided := ProvidedController{Name: item.Name, Description: item.Description}
		if declarer, ok := h.Controllers[item.Name].(CapabilityDeclarer); ok {
			provided.Capabilities = uniqueNames(declarer.Capabilities())
		}
		provision.Controllers = append(provision.Controllers, provided)
	}
	for _, tool := range h.Tools {
		provision.Tools = append(provision.Tools, tool.Spec())
	}
	for _, item := range namedItems(h.Models) {
		provided := ProvidedModel{Name: item.Name, Description: item.Description}
		if declarer, ok := h.Models[item.Name].(FeatureDeclarer); ok {
			provided.Features = uniqueNames(declarer.Features())
		}
		provision.Models = append(provision.Models, provided)
	}
	provision.Policies = namedItems(h.Policies)
	provision.ContextBuilders = namedItems(h.ContextBuilders)
	provision.Observers = namedItems(h.Observers)
	return provision
}

// change applies add and withdraw to the client's handlers and returns what undoes it. A handler
// added under a name the client serves replaces it.
func (c *Client) change(add Handlers, withdraw Withdrawal) (undo func()) {
	c.handlersMu.Lock()
	defer c.handlersMu.Unlock()
	controllers, tools, models := copyMap(c.controllers), copyMap(c.tools), copyMap(c.models)
	policies, builders, observers := copyMap(c.policies), copyMap(c.contextBuilders), copyMap(c.observers)
	order, declared := slices.Clone(c.toolOrder), copyMap(c.declared)
	for name, controller := range add.Controllers {
		c.controllers[name] = controller
	}
	for _, tool := range add.Tools {
		name := tool.Spec().Name
		if _, served := c.tools[name]; !served {
			c.toolOrder = append(c.toolOrder, name)
		}
		c.tools[name] = tool
	}
	for name, model := range add.Models {
		c.models[name] = model
	}
	for name, policy := range add.Policies {
		c.policies[name] = policy
	}
	for name, builder := range add.ContextBuilders {
		c.contextBuilders[name] = builder
	}
	for name, observer := range add.Observers {
		c.observers[name] = observer
	}
	for _, name := range withdraw.Controllers {
		delete(c.controllers, name)
		delete(c.declared, name)
	}
	for _, name := range withdraw.Tools {
		if _, served := c.tools[name]; served {
			delete(c.tools, name)
			c.toolOrder = slices.DeleteFunc(c.toolOrder, func(other string) bool { return other == name })
		}
	}
	for _, name := range withdraw.Models {
		delete(c.models, name)
	}
	for _, name := range withdraw.Policies {
		delete(c.policies, name)
	}
	for _, name := range withdraw.ContextBuilders {
		delete(c.contextBuilders, name)
	}
	for _, name := range withdraw.Observers {
		delete(c.observers, name)
	}
	return func() {
		c.handlersMu.Lock()
		defer c.handlersMu.Unlock()
		c.controllers, c.tools, c.models = controllers, tools, models
		c.policies, c.contextBuilders, c.observers = policies, builders, observers
		c.toolOrder, c.declared = order, declared
	}
}

// copyMap is a copy of a map.
func copyMap[T any](items map[string]T) map[string]T {
	copied := make(map[string]T, len(items))
	for name, item := range items {
		copied[name] = item
	}
	return copied
}

// providedNames are the names of what the client serves, per kind and sorted, as a provide
// answers them; policies only when listed, context builders and observers only with provide.
func (c *Client) providedNames(policies, provide bool) ProvidedNames {
	c.handlersMu.RLock()
	defer c.handlersMu.RUnlock()
	names := ProvidedNames{
		Controllers: sortedKeys(c.controllers), Tools: sortedKeys(c.tools), Models: sortedKeys(c.models),
		Policies: []string{}, ContextBuilders: []string{}, Observers: []string{},
	}
	if policies {
		names.Policies = sortedKeys(c.policies)
	}
	if provide {
		names.ContextBuilders = sortedKeys(c.contextBuilders)
		names.Observers = sortedKeys(c.observers)
	}
	return names
}

// Update changes what this client serves while it is connected: it adds the handlers in add
// (one under a name the client serves replaces it) and withdraws the names in withdraw, and
// tells the runtime. It answers what the connection provides afterwards.
//
// On a pipe it is a provide (Provide, section 8.15) of the items add serves, each as hello and
// the provide that follows it describe it: a controller with the capabilities it declares
// (CapabilityDeclarer), a tool with its specification, a model with its chat features
// (FeatureDeclarer). It needs the host capability provide, and the runtime refuses it with
// unsupported_capability otherwise. The handlers are in place before the provide is sent, so a
// request for an added item that follows its answer at once is served, and the withdrawn ones are
// removed once the runtime took the withdrawal; when the provide fails nothing changes.
//
// Over HTTP (ConnectHTTP with a Worker) it is the update of the remote worker: it announces again
// with what it now serves (section 11.6), and the names it answers are those of the
// announcement. A name both added and withdrawn fails with invalid_message, as the runtime fails
// it.
func (c *Client) Update(ctx context.Context, add Handlers, withdraw Withdrawal) (ProvidedNames, error) {
	unlock, err := c.lockUpdates(ctx)
	if err != nil {
		return ProvidedNames{}, err
	}
	defer unlock()
	return c.update(ctx, add, withdraw)
}

// lockUpdates waits until no other change of what the client serves is under way: before the
// runtime took it, its handlers are in place, but a run that needs them is refused. An Agent holds
// the lock while it looks at what a given client serves and adds the rest.
func (c *Client) lockUpdates(ctx context.Context) (unlock func(), err error) {
	select {
	case c.updates <- struct{}{}:
		return func() { <-c.updates }, nil
	case <-ctx.Done():
		return nil, ctx.Err()
	}
}

// update is Update for a caller that holds the lock of lockUpdates.
func (c *Client) update(ctx context.Context, add Handlers, withdraw Withdrawal) (ProvidedNames, error) {
	if c.worker != nil {
		return ProvidedNames{}, errors.New("reins: a worker on a pipe provides what its hello result lists; it cannot update it")
	}
	if err := add.check(); err != nil {
		return ProvidedNames{}, err
	}
	if err := checkUpdate(add, withdraw); err != nil {
		return ProvidedNames{}, err
	}
	if c.http != nil {
		if c.http.lease == nil {
			return ProvidedNames{}, errors.New("reins: an HTTP client updates what it serves as its remote worker; ConnectHTTP needs HTTPOptions.Worker for that")
		}
		return c.http.lease.update(ctx, add, withdraw)
	}
	provision := add.provision()
	if _, err := provideParams(provision, withdraw); err != nil {
		return ProvidedNames{}, err
	}
	// The added handlers serve before the runtime can ask for them; the withdrawn ones stay
	// until it took the withdrawal.
	undo := c.change(add, Withdrawal{})
	names, err := c.Provide(ctx, provision, withdraw)
	if err != nil {
		undo()
		return ProvidedNames{}, err
	}
	c.change(Handlers{}, withdraw)
	return names, nil
}

// canUpdate reports whether Update can tell the runtime: a pipe whose hello negotiated the host
// capability provide, or a client of an HTTP endpoint that serves as a remote worker.
func (c *Client) canUpdate() bool {
	if c.worker != nil {
		return false
	}
	if c.http != nil {
		return c.http.lease != nil
	}
	return c.HasCapability(CapProvide)
}

// servedAs is what the client serves of the kind (0 controllers, 1 tools, 2 models, 3 policies)
// under the name, or nil; an HTTP client serves through its remote worker.
func (c *Client) servedAs(kind int, name string) any {
	if c.http != nil {
		if c.http.lease == nil {
			return nil
		}
		c = c.http.lease.served
	}
	c.handlersMu.RLock()
	defer c.handlersMu.RUnlock()
	switch kind {
	case 0:
		return known(c.controllers, name)
	case 1:
		return known(c.tools, name)
	case 2:
		return known(c.models, name)
	default:
		return known(c.policies, name)
	}
}

func known[T any](items map[string]T, name string) any {
	if item, ok := items[name]; ok {
		return item
	}
	return nil
}

// servesAny reports whether the client serves a controller, tool, model or policy.
func (c *Client) servesAny() bool {
	c.handlersMu.RLock()
	defer c.handlersMu.RUnlock()
	return len(c.controllers) > 0 || len(c.tools) > 0 || len(c.models) > 0 || len(c.policies) > 0
}

// ControllerCapabilities is the capability set that governs the runs of the controller this
// client serves under name (section 3.3): base ∪ (declared ∩ the runtime's capabilities) when
// the controller declared its capabilities to the runtime (revision 1.4: the provide that
// follows hello, which Connect sends for a CapabilityDeclarer when the runtime lists the host
// capability provide, Provide or Update, or the announcement of ConnectHTTP's remote worker when
// the runtime lists the worker capability provide), and Capabilities otherwise.
func (c *Client) ControllerCapabilities(name string) []string {
	source := c
	if c.http != nil && c.http.lease != nil {
		source = c.http.lease.served
	}
	source.handlersMu.RLock()
	declared, ok := source.declared[name]
	source.handlersMu.RUnlock()
	if !ok {
		return c.Capabilities()
	}
	return negotiate(declared, c.Hello().Capabilities)
}
