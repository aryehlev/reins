//go:build !linux

package main

import "os/exec"

// dieWithParent does nothing outside Linux: the signal handling of main stops the runtime instead.
func dieWithParent(*exec.Cmd) {}
