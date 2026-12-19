// Package workerlink links the worker package to the connection of package reins, whose
// worker role is unexported: package reins sets the functions in an init function, and package
// worker, which imports reins, calls them. It adds nothing to the exported surface of reins.
package workerlink

import (
	"context"
	"errors"
	"io"
	"time"
)

// Config is what a worker answers hello with and how it ends.
type Config struct {
	// Name and Version name the worker in its hello answer.
	Name, Version string
	// Capabilities are the protocol capabilities the worker answers hello with; nil means
	// every capability the binding supports, narrowed to what the controllers that declare
	// theirs handle.
	Capabilities []string
	// Grace is how long the handlers get after the end of the input, once their contexts
	// are cancelled.
	Grace time.Duration
	// Logf receives the diagnostics.
	Logf func(format string, args ...any)
}

// ErrHandlersRunning is returned when a handler did not return within the grace period.
var ErrHandlersRunning = errors.New("worker: a handler did not return within the grace period")

// Serve answers hello, decide and invoke on r and w until r ends or ctx is done. handlers is
// a reins.Options holding the controllers, tools, models and policies to serve. Set by package
// reins.
var Serve func(ctx context.Context, r io.Reader, w io.Writer, handlers any, cfg Config) error

// HandlersRunning reports whether a handler of client (a *reins.Client) is still running.
// Set by package reins.
var HandlersRunning func(client any) bool
