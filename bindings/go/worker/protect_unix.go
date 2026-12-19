//go:build linux || darwin || freebsd || netbsd || openbsd || dragonfly

package worker

import (
	"io"
	"os"
	"syscall"
)

// protectStdout moves the standard output to a private descriptor, which it returns as the
// protocol's writer, and makes descriptor 1 and os.Stdout write to standard error: whatever
// else writes to the standard output (fmt.Println, C code, a child process given os.Stdout or
// inheriting descriptor 1) cannot corrupt the protocol.
func protectStdout() (io.WriteCloser, error) {
	// Child processes must not inherit the protocol's descriptor: the fork lock keeps a
	// process from being started between the dup and the close-on-exec flag.
	syscall.ForkLock.RLock()
	fd, err := syscall.Dup(1)
	if err == nil {
		syscall.CloseOnExec(fd)
	}
	syscall.ForkLock.RUnlock()
	if err != nil {
		return nil, err
	}
	if err := stderrOntoStdout(); err != nil {
		_ = syscall.Close(fd)
		return nil, err
	}
	os.Stdout = os.Stderr
	return os.NewFile(uintptr(fd), "reins-protocol"), nil
}
