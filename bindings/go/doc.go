// Package reins is the Go binding of Reins, a headless SDK for coding harnesses. It starts a
// reins-runtime process and speaks the Reins protocol (protocol/README.md, version 1) with it
// over the process's standard input and output: JSON Lines, one message per line. ConnectHTTP
// reaches a runtime over HTTP instead.
//
// README.md, next to this file, shows the common tasks with complete examples;
// docs/reference/go.md describes every operation, option, error and bound.
//
// # Connecting
//
// Connect starts the runtime and sends hello:
//
//	client, err := reins.Connect(ctx, reins.Options{
//		Args:        []string{"--store", reins.SQLiteStore("/var/lib/app/runs.db").String()},
//		Controllers: map[string]reins.Controller{"mine": myController},
//		Tools:       []reins.Tool{lint},
//		Policies:    map[string]reins.Policy{"gate": gate},
//	})
//	defer client.Close()
//
// The executable is Options.Runtime, else the environment variable REINS_RUNTIME, else
// reins-runtime in PATH (FindRuntime). Attach speaks the protocol over any reader and writer
// instead, for a runtime started some other way. A reader goroutine classifies every inbound
// line (section 2.2) and a writer goroutine writes outbound lines in order, one per Write,
// flushed; every request and notification is validated against the protocol's JSON Schemas
// (embedded from protocol/schema, see internal/schema) before it is handled.
//
// # Host operations
//
// Every host operation of section 8 is a method of Client: Start, Events (and EventsPage),
// Subscribe and Unsubscribe, Signal, Resolve, Cancel, Resume, Result (and Wait), Artifact (and
// ReadArtifact). Options of a call are CallOptions: Limit, Wait, Offset, Reason.
//
//	run, _ := client.Start(ctx, reins.StartParams{Task: reins.Task{Goal: "..."}, Config: config})
//	events, next, err := client.Events(ctx, run.Run, 0, reins.Limit(100), reins.Wait(time.Second))
//	sub, _ := client.Subscribe(ctx, run.Run, next) // sub.Events() is a channel; sub.Close()
//	client.Resolve(ctx, run.Run, requestID, reins.Allow().WithReason("reviewed"))
//	result, _ := client.Result(ctx, run.Run, reins.Wait(time.Minute))
//
// Every method honours its context: when ctx ends, the method returns ctx.Err() and the
// reply, when it comes, is discarded. That abandons the wait, never the run: only
// Client.Cancel cancels a run. A Wait option is capped by ctx's deadline, so a result arrives
// before the deadline rather than after it. A subscription whose subscribe was abandoned is
// unsubscribed as soon as its reply arrives.
//
// Events are Event values: the type, run, seq, timestamp and the raw object. Event.Decode
// gives a typed struct for every event type of the specification (RunStarted, ToolCompleted,
// ...) and an *UnknownEvent, with every member, for types this version does not know;
// Event.MarshalJSON writes the raw object unchanged, so unknown events and extension members
// survive a round trip.
//
// # Errors
//
// Errors of the protocol are *Error values with Code, Message, Retryable and Data; Code has a
// constant for every code of the registry (section 4.2). Use errors.As, or IsCode and CodeOf:
//
//	var failure *reins.Error
//	if errors.As(err, &failure) && failure.Code == reins.CodeAlreadyResolved { ... }
//
// errors.Is(err, reins.NewError(code, "")) also matches by code. When the connection ends
// (Close, Kill, the runtime exits, a connection fault) every pending and later operation fails
// with an error that wraps ErrClosed and the cause, including how the process ended and the end
// of its diagnostics.
//
// # Served extensions
//
// A host may serve controllers (Controller, ControllerFunc), tools (Tool, NewTool), model
// providers (Model, ModelFunc) and policies (Policy, PolicyFunc) on its connection (section
// 8.12); hello lists them under provides, and runs refer to them with Hosted(name),
// RunConfig.Tools, ModelBinding{Provider: name} and HostPolicy(name). Each request runs in a
// goroutine of its own, so implementations must be safe for concurrent use. The context given
// to Decide, Invoke, Call and Decide (of a policy) is cancelled when the runtime sends a cancel
// notification for the request (its deadline passed, the run was cancelled, or the reply is no
// longer wanted) and when the connection ends; an invoke's context also carries the request's
// deadline_ms. A progress or delta function streams InvokeDelta messages until the reply is
// sent. A returned *Error is sent as it is; context.Canceled becomes cancelled,
// context.DeadlineExceeded deadline_exceeded, any other error tool_failed, model_failed or
// internal (controllers and policies), and a panic internal. The runtime restricts what it
// accepts (section 4.4): a code a tool may not report reaches the controller as tool_failed
// with the original as data.cause.
//
// # Script controllers
//
// Script turns a Go function into a controller that runs the function from the start at every
// decision and replays the outcomes of its earlier actions from a journal kept in the
// controller state. The journal is the one of section 6.8 of the specification, shared with
// core/src/script.rs and the other bindings: the state layout, the argument digests (sha256 of
// the RFC 8785 form), the determinism checks and the data.reason of each error are the same,
// so a run started by a Rust script can be continued by the equivalent Go script and the other
// way round (script_journal_test.go replays journals between the two, script_fixtures_test.go
// plays the specification's journal fixtures). A script must be
// deterministic: the same task and the same outcomes must lead to the same calls, and it must
// reach every outside value through the context. A script that waits on something else (a
// channel, a lock, a sleep, the network) fails its decide call with awaited_outside once it
// stayed blocked for ScriptController.BlockedLimit (1 s by default, WithBlockedLimit), as a
// Python or TypeScript script that awaits something foreign does. Spawn and Join create and
// wait for child runs (capability children); MCPCall answers the input an MCP server asks for.
//
// ScriptCapabilities are what the Rust script controller negotiates, and deadline: children,
// not signal (a signal is not part of the journal), verify or budget. A Go script declares
// ScriptCapabilities (CapabilityDeclarer). Each declaring controller has its own capability
// set: when the runtime lists the host capability provide, Connect sends the declared
// sets in the provide that follows hello, and a controller's runs are governed by
// the base set plus what it declared and the runtime offered (Client.ControllerCapabilities),
// so a signal to a script's run fails with unsupported_capability as with Rust while a
// controller that declares signal accepts one. The connection's set still governs controllers
// that declare nothing and every run on a runtime without provide, so Connect with
// Options.Capabilities nil still offers in hello only what every declaring controller handles.
// On a connection that negotiates more without provide (an explicit Options.Capabilities), a Go
// script ignores the signals and the budget of its decide requests, and a finish the
// verification gate rejects fails the run with the gate's error; an Agent refuses such a
// connection for a script loop.
//
// # Composition
//
// New composes an agent from parts:
//
//	agent := reins.New(reins.Config{
//		Model:    reins.Anthropic("..."),
//		Context:  coding.RepoContext(),
//		Tools:    tools.Combine(tools.Editing(), tools.Host(parity)),
//		Loop:     coding.Repair(coding.MaxRepairs(2)),
//		Verify:   coding.Require("parity"),
//		Policy:   reins.StaticPolicy(reins.DecisionAllow),
//		Grants:   []string{reins.EffectFSRead, reins.EffectFSWrite, reins.EffectExec},
//		Store:    reins.SQLiteStore("/var/lib/app/runs.db"),
//		MaxSteps: 24,
//	})
//	run, err := agent.Start(ctx, reins.Task{Goal: "Make add() add.", Workspace: reins.Disposable(repo)})
//
// The agent turns everything but Runtime, Client and Store into the RunConfig of each run
// (Agent.RunConfig) and starts the runtime on first use with what it must serve: the loop's
// host controllers, host tools, served models (ServedModel) and served policies
// (ServedPolicy). Two things are not settings of a run:
//
//   - Store is a setting of the runtime process (--store), not of a run: the agent passes it to
//     the runtime it starts, and refuses it together with an existing Config.Client.
//   - What a host serves belongs to its connection, not to a run. It can change after hello
//     (Client.Update): an agent given an existing Config.Client adds what the configuration
//     needs and the client does not serve with Update, and refuses the client only when it
//     cannot change what it serves (a runtime without the host capability provide, or a worker
//     on a pipe).
//
// Credentials never appear in a configuration, an event or a result: the runtime's model
// adapters read them from the runtime's environment (Options.Env).
//
// docs/missing-primitives.md records what the protocol and the runtime lack.
package reins
