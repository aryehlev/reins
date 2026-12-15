// Package conformance holds the Go runner of the language-neutral compatibility suite in the
// repository's conformance directory. The runner is a test (go test ./conformance): it
// interprets every scenario file through the public API of the reins package only, and with
// REINS_CONFORMANCE_RESULTS set it writes go.json there for conformance/tools/matrix.py. See
// conformance/README.md for the scenario format and the runner contract.
package conformance
