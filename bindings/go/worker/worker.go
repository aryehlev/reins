package worker

import (
	"context"
	"fmt"
	"io"
	"os"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/internal/workerlink"
)

// The environment of a worker.
const (
	// URLEnv names ServeHTTP's endpoint when HTTPOptions.URL is empty.
	URLEnv = "REINS_URL"
	// TokenFileEnv names a file holding the token, when neither HTTPOptions.Token nor
	// HTTPOptions.TokenFile is set.
	TokenFileEnv = "REINS_TOKEN_FILE"
	// TokenEnv holds the token itself, the last resort. ServeHTTP always removes it from the
	// environment.
	TokenEnv = "REINS_TOKEN"
	// WorkerEnv names the remote worker when HTTPOptions.Worker is empty.
	WorkerEnv = "REINS_WORKER"
	// DefaultName names the worker in its hello answer when Options.Name is empty.
	DefaultName = "reins-go-worker"
)

// Bounds of the options.
const (
	// DefaultGrace is how long the handlers get after the end, when Options.Grace is zero.
	DefaultGrace = 5 * time.Second
	// MaxGrace is the largest Options.Grace.
	MaxGrace = 10 * time.Minute
)

// ErrHandlersRunning is returned by Serve and ServeHTTP when a handler did not return within
// the grace period after the end: the caller should exit, since a goroutine cannot be stopped.
var ErrHandlersRunning = workerlink.ErrHandlersRunning

// Options are what a worker serves and how.
type Options struct {
	// Controllers the worker serves, by name.
	Controllers map[string]reins.Controller
	// Tools the worker serves.
	Tools []reins.Tool
	// Models the worker serves, by provider name.
	Models map[string]reins.Model
	// Policies the worker serves, by name (revision 1.4). They are served only when the runtime
	// negotiates the worker capability policies: Serve lists the capability and the policies in
	// its hello answer only when the runtime's hello offered it, and ServeHTTP announces without
	// them first and again with them once the response lists the capability (protocol sections
	// 7.2 and 11.6). A policy query is an invoke of policy:<name>; its context ends at the
	// query's deadline_ms or when the runtime cancels it, and an error or no answer in time
	// counts as deny. A run names such a policy with reins.WorkerPolicy(worker, name).
	Policies map[string]reins.Policy
	// ContextBuilders and Observers the worker serves, by name, as the adapter capabilities
	// context:<name> and observer:<name> (protocol section 7.9, revision 1.4). They are served only
	// when the runtime negotiates the worker capability provide, which also carries the
	// capabilities each controller declares (reins.CapabilityDeclarer, protocol section 3.2) and
	// the chat features each model declares (reins.FeatureDeclarer): Serve lists them in its hello
	// answer only when the runtime's hello offered provide, and ServeHTTP announces without them
	// first and again with them once the response lists it.
	ContextBuilders map[string]reins.ContextBuilder
	Observers       map[string]reins.Observer
	// Name and Version name the worker in its hello answer and its announcement; empty means
	// DefaultName and reins.Version.
	Name    string
	Version string
	// Capabilities are the protocol capabilities the worker answers with. Nil means every
	// capability the binding supports (reins.AllCapabilities), narrowed to what the controllers
	// that declare theirs handle, as reins.Connect narrows them, and the worker capabilities
	// provide and artifacts (revision 1.4), each listed only when the runtime offers it. A list
	// given here names those two itself; the worker capability policies is listed whenever the
	// worker serves policies and the runtime offers it. With artifacts the handlers create and
	// read artifacts of their calls (reins.ArtifactsFrom).
	Capabilities []string
	// Input is what the runtime writes; nil means os.Stdin.
	Input io.Reader
	// Output is what the runtime reads; nil means the process's standard output, protected
	// unless ProtectStdout says otherwise.
	Output io.Writer
	// ProtectStdout moves the standard output out of reach of everything but the protocol:
	// descriptor 1 and os.Stdout then write to standard error. Nil means true when Output is
	// nil, false otherwise.
	ProtectStdout *bool
	// Grace is how long the handlers get after the end (end of input, ServeHTTP's context or
	// signal), once their contexts are cancelled. Zero means DefaultGrace; it must not be
	// negative or above MaxGrace.
	Grace time.Duration
	// Logf receives the diagnostics; nil means standard error, each line prefixed with the
	// worker's name.
	Logf func(format string, args ...any)
}

// settled is the options with their defaults, or why they cannot be used.
func (o Options) settled() (Options, error) {
	if o.Name == "" {
		o.Name = DefaultName
	}
	if o.Version == "" {
		o.Version = reins.Version
	}
	switch {
	case o.Grace == 0:
		o.Grace = DefaultGrace
	case o.Grace < 0 || o.Grace > MaxGrace:
		return o, fmt.Errorf("worker: the grace period %s is outside 0 to %s", o.Grace, MaxGrace)
	}
	if o.Logf == nil {
		name := o.Name
		o.Logf = func(format string, args ...any) {
			fmt.Fprintf(os.Stderr, "%s: %s\n", name, fmt.Sprintf(format, args...))
		}
	}
	return o, nil
}

func (o Options) handlers() reins.Options {
	return reins.Options{
		Controllers: o.Controllers, Tools: o.Tools, Models: o.Models, Policies: o.Policies,
		ContextBuilders: o.ContextBuilders, Observers: o.Observers,
	}
}

// Serve answers hello, decide and invoke on the pipes until the input ends or ctx is done
// (protocol sections 7 and 13). Then it cancels the contexts of the handlers in flight, waits
// for them at most Options.Grace, and closes the output. It returns nil when every handler
// returned within the grace period, ErrHandlersRunning when one did not, or the error that
// ended the connection (a line the runtime sent that is not a message, a failed write).
func Serve(ctx context.Context, opts Options) error {
	opts, err := opts.settled()
	if err != nil {
		return err
	}
	input := opts.Input
	if input == nil {
		input = os.Stdin
	}
	output := opts.Output
	protect := output == nil
	if opts.ProtectStdout != nil {
		protect = *opts.ProtectStdout
	}
	if protect {
		protocol, err := protectStdout()
		if err != nil {
			return fmt.Errorf("worker: protecting the standard output: %w", err)
		}
		if output == nil {
			output = protocol
		} else {
			// The protocol goes to Output; the original standard output is not needed.
			_ = protocol.Close()
		}
	}
	if output == nil {
		output = os.Stdout
	}
	return workerlink.Serve(ctx, input, output, opts.handlers(), workerlink.Config{
		Name: opts.Name, Version: opts.Version, Capabilities: opts.Capabilities, Grace: opts.Grace, Logf: opts.Logf,
	})
}
