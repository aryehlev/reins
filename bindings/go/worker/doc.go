// Package worker serves controllers, tools, models and policies as a worker of the Reins
// runtime: a process the runtime starts from config.workers and talks to over its standard input
// and output (Serve, protocol sections 7 and 13), or a remote worker that leases requests from
// the runtime's HTTP endpoint (ServeHTTP, section 11.6). It is the Go counterpart of the Python
// reins.worker and the TypeScript reins/worker modules.
//
// A tool worker:
//
//	func main() {
//		words := reins.NewTool(reins.ToolSpec{
//			Name: "text.words", Description: "Count the words of a text.", Effects: []string{},
//			Idempotent: true, InputSchema: map[string]any{"type": "object"},
//		}, func(ctx context.Context, call reins.ToolCall, progress func(any)) (reins.ToolResult, error) {
//			var args struct{ Text string `json:"text"` }
//			if err := call.Decode(&args); err != nil {
//				return reins.ToolResult{}, err
//			}
//			return reins.ToolResult{Value: map[string]any{"words": len(strings.Fields(args.Text))}}, nil
//		})
//		if err := worker.Serve(context.Background(), worker.Options{Tools: []reins.Tool{words}}); err != nil {
//			log.Fatal(err)
//		}
//	}
//
// The handlers are the binding's: a reins.Controller (reins.Script among them), a reins.Tool,
// a reins.Model and a reins.Policy, served exactly as a host serves them (each request in its
// own goroutine, cancellation, deadlines from deadline_ms, deltas, the mapping of errors). The
// runtime sends hello first; the worker answers with its name, its capabilities and what it
// provides.
//
// Policies (revision 1.4) are served only when the runtime negotiates the worker capability
// policies: Serve lists the capability and its policies in the hello answer only when the
// runtime's hello offered it, and ServeHTTP announces first without them, listing the capability,
// and again with them once the response lists it. A run names such a policy with
// reins.WorkerPolicy, which needs the host capability worker_policies on a pipe.
//
// Serve keeps the protocol stream clean: unless Options.Output is given, it moves the
// process's standard output to a private descriptor and points descriptor 1 and os.Stdout at
// standard error, so that a stray fmt.Println, a C library or a child process started with
// os.Stdout cannot write into the protocol. On Windows a C library still can.
//
// ServeHTTP announces the handlers to the runtime's HTTP endpoint and serves leased requests
// until its context ends or the process gets SIGINT or SIGTERM. The endpoint, the token and
// the worker's name come from HTTPOptions or from the environment (REINS_URL,
// REINS_TOKEN_FILE, REINS_TOKEN, REINS_WORKER); the variable REINS_TOKEN is always removed from
// the environment, so that the processes the handlers start do not inherit it.
package worker
