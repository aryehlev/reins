package httpruntime

// How Stop asks the runtime to end (WIN-BINDINGS). On Unix it sends SIGTERM. Windows has no
// SIGTERM one process can send another (os.Process.Signal supports only Kill there), and a
// console Ctrl-Break event can be sent only with a foreign call into kernel32
// (GenerateConsoleCtrlEvent), which this module does not make, and only between processes that
// share a console, which a console-less CI service does not have. So on Windows the runtime also
// serves the pipe (--stdio) on a standard input that is a pipe from this process, never written
// to: closing it is the end of the runtime's input, after which it shuts down as on SIGTERM and
// exits with status 0. Nothing ever says hello on that pipe, so it serves no host.

// stopMethod is how a stop is requested.
type stopMethod string

const (
	stopSIGTERM    stopMethod = "sigterm"
	stopCloseInput stopMethod = "close_input"
)

// stopPlan is the stop method of the operating system goos (a runtime.GOOS value).
func stopPlan(goos string) stopMethod {
	if goos == "windows" {
		return stopCloseInput
	}
	return stopSIGTERM
}

// stopActions are the ways to ask one process to stop; injected in tests.
type stopActions struct {
	sigterm    func() error
	closeInput func() error
}

// request asks the process to stop as stopPlan(goos) says.
func (a stopActions) request(goos string) error {
	if stopPlan(goos) == stopCloseInput {
		return a.closeInput()
	}
	return a.sigterm()
}
