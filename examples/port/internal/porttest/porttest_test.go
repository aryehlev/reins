package porttest

import (
	"strings"
	"testing"
	"time"
)

// TestLogWait: a line that reaches the log after the check started (as the parity worker's
// standard error can, after its reply on standard output) is found by Wait, also when it arrives
// in pieces; String alone, read before the write, misses it; a line never written is not found
// once the bound passes.
func TestLogWait(t *testing.T) {
	var log Log
	if _, err := log.Write([]byte("first line\n")); err != nil {
		t.Fatal(err)
	}
	release := make(chan struct{})
	done := make(chan struct{})
	go func() {
		defer close(done)
		<-release
		log.Write([]byte("answered from the "))
		log.Write([]byte("record\n"))
	}()
	if strings.Contains(log.String(), "answered from the record") {
		t.Fatal("the line is there before it was written")
	}
	close(release)
	if !log.Wait("answered from the record", 30*time.Second) {
		t.Fatalf("Wait did not find the line written after it started:\n%s", log.String())
	}
	<-done
	if !log.Wait("first line", 0) {
		t.Fatal("Wait with no time left does not find a line already there")
	}
	start := time.Now()
	if log.Wait("never written", 50*time.Millisecond) {
		t.Fatal("Wait found a line that was never written")
	}
	if elapsed := time.Since(start); elapsed < 50*time.Millisecond {
		t.Fatalf("Wait gave up after %s, before its bound", elapsed)
	}
}
