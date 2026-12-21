package main

import (
	"encoding/json"
	"errors"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
)

// TestOwnedWaitUsesRetryAfter: a resume refused because another process owns the run waits for
// the runtime's data.retry_after_ms (revision 1.4) when it is given, at least minOwnedWait, and
// polls every ownedPoll when it is not; any other error is not waited for.
func TestOwnedWaitUsesRetryAfter(t *testing.T) {
	owned := func(data string) error {
		var failure reins.Error
		if err := json.Unmarshal([]byte(`{"code":"conflict","message":"run port is owned by another live runtime process","data":`+data+`}`), &failure); err != nil {
			t.Fatal(err)
		}
		return &failure
	}
	for _, c := range []struct {
		err   error
		wait  time.Duration
		owned bool
	}{
		{owned(`{"reason":"run_owned","run":"port","retry_after_ms":41250}`), 41250 * time.Millisecond, true},
		{owned(`{"reason":"run_owned","run":"port","retry_after_ms":0}`), minOwnedWait, true},
		{owned(`{"reason":"run_owned","run":"port"}`), ownedPoll, true},
		{owned(`{"reason":"run_final","run":"port","status":"completed"}`), 0, false},
		{errors.New("the runtime exited"), 0, false},
		{nil, 0, false},
	} {
		if wait, owned := ownedWait(c.err); wait != c.wait || owned != c.owned {
			t.Errorf("%v: %v %v, want %v %v", c.err, wait, owned, c.wait, c.owned)
		}
	}
}
