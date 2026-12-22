package reins_test

// RetryAfter and IsRunOwned on a refusal by a runtime that does not own the run, and on every other error.

import (
	"encoding/json"
	"errors"
	"fmt"
	"path/filepath"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
)

// TestRetryAfterReadsRunOwned: RetryAfter reads data.retry_after_ms of a run_owned conflict
// (sections 4.3 and 10.3, revision 1.4) as the fixture writes it, also wrapped; any other error,
// and a member that is absent or not a non-negative integer, gives false; a long value is
// clamped to MaxRetryAfter.
func TestRetryAfterReadsRunOwned(t *testing.T) {
	var reply struct {
		Error *reins.Error `json:"error"`
	}
	if err := json.Unmarshal(readFixture(t, filepath.Join(protocolDir(), "fixtures", "valid", "common", "ErrorReply", "conflict-run-owned.json")), &reply); err != nil {
		t.Fatal(err)
	}
	if wait, ok := reins.RetryAfter(reply.Error); !ok || wait != 41250*time.Millisecond || !reins.IsRunOwned(reply.Error) {
		t.Fatalf("the fixture: %v %v", wait, ok)
	}
	if wait, ok := reins.RetryAfter(fmt.Errorf("resume: %w", reply.Error)); !ok || wait != 41250*time.Millisecond {
		t.Fatalf("wrapped: %v %v", wait, ok)
	}
	owned := func(data string) error {
		var failure reins.Error
		if err := json.Unmarshal([]byte(`{"code":"conflict","message":"owned","data":`+data+`}`), &failure); err != nil {
			t.Fatal(err)
		}
		return &failure
	}
	for data, want := range map[string]time.Duration{
		`{"reason":"run_owned","run":"r","retry_after_ms":0}`:                0,
		`{"reason":"run_owned","run":"r","retry_after_ms":1}`:                time.Millisecond,
		`{"reason":"run_owned","run":"r","retry_after_ms":3600000}`:          reins.MaxRetryAfter,
		`{"reason":"run_owned","run":"r","retry_after_ms":9007199254740991}`: reins.MaxRetryAfter,
		`{"reason":"run_owned","run":"r","retry_after_ms":1e3}`:              time.Second,
	} {
		if wait, ok := reins.RetryAfter(owned(data)); !ok || wait != want {
			t.Errorf("%s: %v %v, want %v", data, wait, ok, want)
		}
	}
	for _, data := range []string{
		`{"reason":"run_owned","run":"r"}`,
		`{"reason":"run_owned","run":"r","retry_after_ms":-1}`,
		`{"reason":"run_owned","run":"r","retry_after_ms":1.5}`,
		`{"reason":"run_owned","run":"r","retry_after_ms":"100"}`,
		`{"reason":"run_owned","run":"r","retry_after_ms":null}`,
		`{"reason":"run_final","run":"r","retry_after_ms":100}`,
	} {
		if wait, ok := reins.RetryAfter(owned(data)); ok {
			t.Errorf("%s: %v", data, wait)
		}
	}
	if !reins.IsRunOwned(owned(`{"reason":"run_owned","run":"r"}`)) || reins.IsRunOwned(owned(`{"reason":"run_final"}`)) {
		t.Error("IsRunOwned")
	}
	for _, err := range []error{nil, errors.New("conflict"), &reins.Error{Code: reins.CodeNotFound, Data: map[string]any{"reason": "run_owned", "retry_after_ms": 5}}} {
		if _, ok := reins.RetryAfter(err); ok || reins.IsRunOwned(err) {
			t.Errorf("%v reads as run_owned", err)
		}
	}
	if wait, ok := reins.RetryAfter(&reins.Error{Code: reins.CodeConflict, Data: map[string]any{"reason": "run_owned", "retry_after_ms": 250}}); !ok || wait != 250*time.Millisecond {
		t.Errorf("an int member: %v %v", wait, ok)
	}
}
