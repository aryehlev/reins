//go:build !(linux || darwin || freebsd || netbsd || openbsd || dragonfly || windows)

package worker

import (
	"io"
	"os"
)

// protectStdout keeps the original standard output as the protocol's writer and points
// os.Stdout at standard error. Without a portable way to move descriptor 1 on this platform,
// only writes through os.Stdout are kept out of the protocol.
func protectStdout() (io.WriteCloser, error) {
	protocol := os.Stdout
	os.Stdout = os.Stderr
	return protocol, nil
}
