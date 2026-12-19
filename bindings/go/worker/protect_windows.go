//go:build windows

package worker

import (
	"io"
	"os"
	"syscall"
)

// stdOutputHandle is STD_OUTPUT_HANDLE, (DWORD)-11.
const stdOutputHandle = uintptr(0xFFFFFFF5)

var setStdHandle = syscall.NewLazyDLL("kernel32.dll").NewProc("SetStdHandle")

// protectStdout keeps the original standard output as the protocol's writer and makes
// os.Stdout and the process's standard output handle refer to standard error, so that nothing
// else (fmt.Println, C code, a child process that inherits the standard handles) writes into
// the protocol. os/exec never passes the standard output to a child implicitly.
func protectStdout() (io.WriteCloser, error) {
	protocol := os.Stdout
	if ok, _, err := setStdHandle.Call(stdOutputHandle, uintptr(syscall.Stderr)); ok == 0 {
		return nil, err
	}
	os.Stdout = os.Stderr
	return protocol, nil
}
