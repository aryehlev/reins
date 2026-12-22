package reins_test

// Subscriptions that end in every possible way, readers that fall behind, events of unknown types, and the
// errors of every code.

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
	"sync"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/internal/jsonx"
)

// subscribe subscribes through the fake, which answers with the subscription ID.
func subscribe(t *testing.T, client *reins.Client, fake *wireFake, run, id string) *reins.Subscription {
	t.Helper()
	from := len(fake.all())
	go func() {
		request, _ := fake.await(from, 5*time.Second, op("subscribe"))
		fake.send(map[string]any{"v": 1, "id": request["id"], "result": map[string]any{"sub": id}})
	}()
	sub, err := client.Subscribe(timeout(t), run, 0)
	if err != nil {
		t.Fatal(err)
	}
	return sub
}

func durableNote(sub, run string, seq int) map[string]any {
	return map[string]any{"v": 1, "op": "event", "sub": sub, "event": map[string]any{
		"type": "checkpoint.saved", "run": run, "seq": seq, "revision": seq,
	}}
}

func ephemeralNote(sub, run string, seq, n int) map[string]any {
	return map[string]any{"v": 1, "op": "event", "sub": sub, "event": map[string]any{
		"type": "tool.progress", "run": run, "seq": seq, "ephemeral": true, "call": "call_1", "tool": "echo", "delta": map[string]any{"n": n},
	}}
}

// TestSubscriptionsEndedByEitherSide: the runtime ends a subscription (end), the host closes one
// while events still flow (from several goroutines at once), the runtime sends notifications
// for unknown or ended subscriptions and an invalid one, a consumer falls far behind on
// ephemeral events, and the connection ends with events still queued. Durable events are never
// lost, nothing faults the connection, and no goroutine is left.
func TestSubscriptionsEndedByEitherSide(t *testing.T) {
	before := goroutineBaseline()
	client, fake := attachWire(t, reins.Options{})

	// The runtime ends it: every queued event is delivered, then the channel closes.
	ended := subscribe(t, client, fake, "run_1", "sub_1")
	for seq := 1; seq <= 3; seq++ {
		fake.send(durableNote("sub_1", "run_1", seq))
	}
	fake.send(ephemeralNote("sub_1", "run_1", 3, 0))
	fake.send(map[string]any{"v": 1, "op": "end", "sub": "sub_1"})
	// Late and foreign notifications are ignored.
	fake.send(durableNote("sub_1", "run_1", 4))
	fake.send(durableNote("sub_unknown", "run_1", 1))
	fake.send(map[string]any{"v": 1, "op": "end", "sub": "sub_unknown"})
	var got []reins.Event
	for event := range ended.Events() {
		got = append(got, event)
	}
	if len(got) != 4 || got[3].Type != reins.EventToolProgress || !ended.Ended() || ended.Err() != nil || ended.Cursor() != 3 {
		t.Fatalf("ended: %v ended=%v err=%v cursor=%d", types(got), ended.Ended(), ended.Err(), ended.Cursor())
	}
	if err := ended.Close(); err != nil {
		t.Fatalf("Close of an ended subscription: %v", err)
	}

	// The host closes it while the runtime keeps streaming, from several goroutines at once.
	closing := subscribe(t, client, fake, "run_2", "sub_2")
	stop := make(chan struct{})
	streamed := make(chan struct{})
	go func() {
		defer close(streamed)
		for seq := 1; ; seq++ {
			select {
			case <-stop:
				return
			default:
			}
			fake.send(durableNote("sub_2", "run_2", seq))
			time.Sleep(time.Millisecond)
		}
	}()
	<-closing.Events()
	from := len(fake.all())
	go func() {
		request, _ := fake.await(from, 5*time.Second, op("unsubscribe"))
		fake.send(map[string]any{"v": 1, "id": request["id"], "result": map[string]any{}})
	}()
	var wg sync.WaitGroup
	for i := 0; i < 8; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			if err := closing.Close(); err != nil {
				t.Errorf("Close: %v", err)
			}
		}()
	}
	wg.Wait()
	close(stop)
	<-streamed
	for range closing.Events() {
		t.Fatal("an event after Close")
	}
	if closing.Ended() || closing.Err() != nil {
		t.Fatalf("a closed subscription: ended=%v err=%v", closing.Ended(), closing.Err())
	}
	unsubscribes := 0
	for _, message := range fake.all()[from:] {
		if message["op"] == "unsubscribe" {
			unsubscribes++
		}
	}
	if unsubscribes != 1 {
		t.Fatalf("%d unsubscribe requests for one subscription", unsubscribes)
	}

	// The runtime no longer knows it: not_found is not an error of Close.
	forgotten := subscribe(t, client, fake, "run_3", "sub_3")
	from = len(fake.all())
	go func() {
		request, _ := fake.await(from, 5*time.Second, op("unsubscribe"))
		fake.send(map[string]any{"v": 1, "id": request["id"], "error": map[string]any{"code": "not_found", "message": "no sub_3"}})
	}()
	if err := forgotten.Close(); err != nil {
		t.Fatalf("Close with not_found: %v", err)
	}

	// An invalid notification ends that subscription with invalid_message, and only it.
	invalid := subscribe(t, client, fake, "run_4", "sub_4")
	from = len(fake.all())
	fake.send(map[string]any{"v": 1, "op": "event", "sub": "sub_4", "event": map[string]any{"type": "checkpoint.saved", "seq": 1}})
	for range invalid.Events() {
		t.Fatal("an invalid event was delivered")
	}
	if !reins.IsCode(invalid.Err(), reins.CodeInvalidMessage) || invalid.Ended() {
		t.Fatalf("after an invalid notification: %v", invalid.Err())
	}
	request, _ := fake.await(from, 5*time.Second, op("unsubscribe"))
	fake.send(map[string]any{"v": 1, "id": request["id"], "result": map[string]any{}})
	if client.Err() != nil {
		t.Fatalf("an invalid notification ended the connection: %v", client.Err())
	}

	// A consumer that falls behind loses ephemeral events beyond the bound, never durable ones.
	slow := subscribe(t, client, fake, "run_5", "sub_5")
	const flood = 3 * reins.MaxQueuedEphemeral
	for n := 0; n < flood; n++ {
		if n%500 == 0 {
			fake.send(durableNote("sub_5", "run_5", n/500+1))
		}
		fake.send(ephemeralNote("sub_5", "run_5", n/500+1, n))
	}
	fake.send(map[string]any{"v": 1, "op": "end", "sub": "sub_5"})
	// Wait until the reader has queued everything, then read.
	deadline := time.Now().Add(10 * time.Second)
	for slow.Dropped() < flood-reins.MaxQueuedEphemeral-10 && time.Now().Before(deadline) {
		time.Sleep(10 * time.Millisecond)
	}
	var seqs []int64
	ephemerals := 0
	for event := range slow.Events() {
		if event.Ephemeral {
			ephemerals++
		} else {
			seqs = append(seqs, event.Seq)
		}
	}
	if len(seqs) != (flood+499)/500 || ephemerals+slow.Dropped() != flood || slow.Dropped() == 0 {
		t.Fatalf("durable %v, %d ephemeral delivered, %d dropped", seqs, ephemerals, slow.Dropped())
	}
	for i, seq := range seqs {
		if seq != int64(i+1) {
			t.Fatalf("durable events out of order: %v", seqs)
		}
	}

	// The connection ends with events queued: they are still delivered, then the channel closes
	// with the connection's error.
	queued := subscribe(t, client, fake, "run_6", "sub_6")
	for seq := 1; seq <= 5; seq++ {
		fake.send(durableNote("sub_6", "run_6", seq))
	}
	time.Sleep(100 * time.Millisecond)
	if err := client.Close(); err != nil {
		t.Fatal(err)
	}
	n := 0
	for range queued.Events() {
		n++
	}
	if n != 5 || !errors.Is(queued.Err(), reins.ErrClosed) || queued.Ended() {
		t.Fatalf("after the connection ended: %d events, err %v", n, queued.Err())
	}
	// Closing a subscription of an ended connection neither blocks nor fails; a subscription
	// whose consumer stops reading is released by its Close.
	client, fake = attachWire(t, reins.Options{})
	abandoned := subscribe(t, client, fake, "run_7", "sub_7")
	for seq := 1; seq <= 5; seq++ {
		fake.send(durableNote("sub_7", "run_7", seq))
	}
	time.Sleep(100 * time.Millisecond)
	if err := client.Close(); err != nil {
		t.Fatal(err)
	}
	began := time.Now()
	if err := abandoned.Close(); err != nil || time.Since(began) > time.Second {
		t.Fatalf("Close of an unread subscription of a closed connection: %v after %v", err, time.Since(began))
	}
	if after := goroutinesSettle(before, 5*time.Second); after > before {
		t.Fatalf("%d goroutines before, %d after:\n%s", before, after, goroutineDump())
	}
}

// TestUnknownEventsAndMembersArePreserved: events of types version 1 does not define, and
// extension members of known and unknown events, are kept byte for byte in Raw, written back
// unchanged, decoded as UnknownEvent where the type is unknown, and advance the cursor; a member
// that is neither defined nor an extension member is refused as invalid_message without ending
// the connection.
func TestUnknownEventsAndMembersArePreserved(t *testing.T) {
	client, fake := attachWire(t, reins.Options{})
	unknown := `{"type":"run.paused","run":"run_1","seq":1,"ts":"2026-12-15T10:00:00Z","why":{"nested":[1,2.50,"é "]},"x_vendor":true}`
	known := `{"type":"tool.completed","run":"run_1","seq":2,"call":"call_1","effect":"run_1/1","tool":"echo","x_trace":{"span":"a1"},"duration_ms":3}`
	future := `{"type":"x_acme.audit","run":"run_1","seq":3,"who":"bot"}`
	go func() {
		request, _ := fake.await(0, 5*time.Second, op("events"))
		fake.sendLine(fmt.Sprintf(`{"v":1,"id":%q,"result":{"events":[%s,%s,%s],"next":3,"status":"running","done":false},"x_extra":1}`,
			request["id"], unknown, known, future))
	}()
	page, err := client.EventsPage(timeout(t), "run_1", 0)
	if err != nil {
		t.Fatal(err)
	}
	if len(page.Events) != 3 || page.Next != 3 {
		t.Fatalf("page %+v", page)
	}
	for i, want := range []string{unknown, known, future} {
		event := page.Events[i]
		if string(event.Raw) != want {
			t.Fatalf("event %d is not kept byte for byte:\n%s\n%s", i, event.Raw, want)
		}
		// MarshalJSON writes the bytes as they arrived; json.Marshal may escape U+2028 and
		// HTML characters on top, which is the same JSON value.
		if encoded, err := event.MarshalJSON(); err != nil || string(encoded) != want {
			t.Fatalf("event %d is not written back unchanged: %s %v", i, encoded, err)
		}
		if encoded, err := json.Marshal(event); err != nil || !jsonx.EqualJSON(encoded, []byte(want)) {
			t.Fatalf("event %d is not encoded as the same value: %s %v", i, encoded, err)
		}
		if event.Seq != int64(i+1) || event.Run != "run_1" {
			t.Fatalf("event %d header %+v", i, event)
		}
	}
	if page.Events[0].Known() || !page.Events[1].Known() || page.Events[2].Known() {
		t.Fatal("Known")
	}
	decoded, err := page.Events[0].Decode()
	if err != nil {
		t.Fatal(err)
	}
	paused, ok := decoded.(*reins.UnknownEvent)
	if !ok || string(paused.Members["why"]) != `{"nested":[1,2.50,"é "]}` || string(paused.Members["x_vendor"]) != "true" {
		t.Fatalf("the unknown event decoded as %#v", decoded)
	}
	typed, err := page.Events[1].Decode()
	if err != nil {
		t.Fatal(err)
	}
	if completed, ok := typed.(*reins.ToolCompleted); !ok || completed.Tool != "echo" {
		t.Fatalf("the known event decoded as %#v", typed)
	}

	// A member that is not defined and not an extension: invalid_message, the connection lives.
	go func() {
		request, _ := fake.await(0, 5*time.Second, func(m map[string]any) bool {
			params, _ := m["params"].(map[string]any)
			return m["op"] == "events" && params["after"] == float64(3)
		})
		fake.sendLine(fmt.Sprintf(`{"v":1,"id":%q,"result":{"events":[{"type":"tool.completed","run":"run_1","seq":4,"call":"c","effect":"e","tool":"t","surprise":1}],"next":4,"status":"running","done":false}}`,
			request["id"]))
	}()
	_, err = client.EventsPage(timeout(t), "run_1", 3)
	var failure *reins.Error
	if !errors.As(err, &failure) || failure.Code != reins.CodeInvalidMessage || failure.DataString("path") == "" {
		t.Fatalf("an undefined member: %v", err)
	}
	if client.Err() != nil {
		t.Fatalf("the connection ended: %v", client.Err())
	}

	// Through a subscription as well.
	sub := subscribe(t, client, fake, "run_1", "sub_1")
	fake.sendLine(`{"v":1,"op":"event","sub":"sub_1","event":` + unknown + `,"x_note":"n"}`)
	fake.sendLine(`{"v":1,"op":"event","sub":"sub_1","event":` + future + `}`)
	fake.send(map[string]any{"v": 1, "op": "end", "sub": "sub_1"})
	var streamed []string
	for event := range sub.Events() {
		streamed = append(streamed, string(event.Raw))
	}
	if len(streamed) != 2 || streamed[0] != unknown || streamed[1] != future || sub.Cursor() != 3 || !sub.Ended() {
		t.Fatalf("streamed %v, cursor %d", streamed, sub.Cursor())
	}
}

// TestEveryRegistryCodeMapsToAnError: an error reply with any code of the registry, or an
// application code, reaches the caller as an *Error with that code, retryable flag and data
// (numbers exact), matched by errors.Is/errors.As/IsCode/CodeOf, and never as ErrClosed; a code
// outside the registry is refused as invalid_message.
func TestEveryRegistryCodeMapsToAnError(t *testing.T) {
	client, fake := attachWire(t, reins.Options{})
	codes := append(append([]reins.Code(nil), reins.Codes...), "x_vendor_quota", "x_9")
	answered := make(chan struct{})
	go func() {
		defer close(answered)
		for i, code := range codes {
			request, _ := fake.await(0, 10*time.Second, func(m map[string]any) bool {
				params, _ := m["params"].(map[string]any)
				return m["op"] == "resume" && params["run"] == fmt.Sprintf("run_%d", i)
			})
			fake.sendLine(fmt.Sprintf(`{"v":1,"id":%q,"error":{"code":%q,"message":"ünïcode %d","retryable":%v,"data":{"big":12345678901234567890,"n":%d,"nested":{"list":[1.5]}}}}`,
				request["id"], code, i, i%2 == 0, i))
		}
	}()
	for i, code := range codes {
		_, err := client.Resume(timeout(t), fmt.Sprintf("run_%d", i))
		var failure *reins.Error
		if !errors.As(err, &failure) {
			t.Fatalf("%s: %v is not an *Error", code, err)
		}
		if failure.Code != code || failure.Message != fmt.Sprintf("ünïcode %d", i) || failure.Retryable != (i%2 == 0) {
			t.Fatalf("%s: %+v", code, failure)
		}
		if failure.Data["big"] != json.Number("12345678901234567890") || failure.Data["n"] != json.Number(fmt.Sprint(i)) {
			t.Fatalf("%s: data %v", code, failure.Data)
		}
		if !errors.Is(err, &reins.Error{Code: code}) || !reins.IsCode(err, code) || reins.CodeOf(err) != code || errors.Is(err, reins.ErrClosed) {
			t.Fatalf("%s: matching", code)
		}
		if code.Registered() == code.Application() {
			t.Fatalf("%s: registered %v, application %v", code, code.Registered(), code.Application())
		}
		// The error is written back as it was read.
		encoded, err := json.Marshal(failure)
		if err != nil {
			t.Fatal(err)
		}
		var again reins.Error
		if err := json.Unmarshal(encoded, &again); err != nil || again.Code != code || again.Retryable != failure.Retryable ||
			!strings.Contains(string(encoded), `"retryable":`) {
			t.Fatalf("%s: round trip %s %v", code, encoded, err)
		}
	}
	<-answered
	// A code that is not in the registry is not passed on as if it were.
	go func() {
		request, _ := fake.await(0, 5*time.Second, func(m map[string]any) bool {
			params, _ := m["params"].(map[string]any)
			return m["op"] == "resume" && params["run"] == "run_bogus"
		})
		fake.sendLine(fmt.Sprintf(`{"v":1,"id":%q,"error":{"code":"made_up","message":"m"}}`, request["id"]))
	}()
	_, err := client.Resume(timeout(t), "run_bogus")
	if !reins.IsCode(err, reins.CodeInvalidMessage) {
		t.Fatalf("an unregistered code: %v", err)
	}
	if client.Err() != nil {
		t.Fatalf("the connection ended: %v", client.Err())
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if _, err := client.Resume(ctx, "x"); reins.CodeOf(err) != "" {
		t.Fatalf("a context error has a code: %v", err)
	}
}

// A consumer that falls behind on durable events: the subscription holds at most
// MaxQueuedEvents of them, unsubscribes past that, and once the consumer has read what it holds
// subscribes again after the last event it holds, so that the runtime sends the rest again. No
// durable event is lost or repeated, and memory stays bounded (the Python and TypeScript
// bindings do the same).
func TestASlowConsumerOfDurableEventsIsBounded(t *testing.T) {
	client, fake := attachWire(t, reins.Options{})
	slow := subscribe(t, client, fake, "run_1", "sub_1")
	const total = 3*reins.MaxQueuedEvents + 100
	from := len(fake.all())
	// The runtime keeps sending while nobody reads.
	for seq := 1; seq <= total; seq++ {
		fake.send(durableNote("sub_1", "run_1", seq))
	}
	request, at := fake.await(from, 10*time.Second, op("unsubscribe"))
	if request["params"].(map[string]any)["sub"] != "sub_1" {
		t.Fatalf("unsubscribe %v", request)
	}
	fake.send(map[string]any{"v": 1, "id": request["id"], "result": map[string]any{}})
	// Each time the subscription subscribes again, the fake continues after the cursor it names.
	var mu sync.Mutex
	var afters []int64
	done := make(chan struct{})
	defer close(done)
	go func() {
		next := at + 1
		for round := 2; ; round++ {
			var request map[string]any
			for request == nil {
				select {
				case <-done:
					return
				case <-time.After(5 * time.Millisecond):
				}
				lines := fake.all()
				for ; next < len(lines); next++ {
					if lines[next]["op"] == "subscribe" || lines[next]["op"] == "unsubscribe" {
						request = lines[next]
						next++
						break
					}
				}
			}
			params := request["params"].(map[string]any)
			if request["op"] == "unsubscribe" {
				fake.send(map[string]any{"v": 1, "id": request["id"], "result": map[string]any{}})
				continue
			}
			after := int64(params["after"].(float64))
			mu.Lock()
			afters = append(afters, after)
			mu.Unlock()
			sub := fmt.Sprintf("sub_%d", round)
			fake.send(map[string]any{"v": 1, "id": request["id"], "result": map[string]any{"sub": sub}})
			for seq := after + 1; seq <= total; seq++ {
				fake.send(durableNote(sub, "run_1", int(seq)))
			}
			fake.send(map[string]any{"v": 1, "op": "end", "sub": sub})
		}
	}()
	var seqs []int64
	for event := range slow.Events() {
		seqs = append(seqs, event.Seq)
	}
	if slow.Err() != nil || !slow.Ended() {
		t.Fatalf("the subscription ended with %v (ended %v)", slow.Err(), slow.Ended())
	}
	if len(seqs) != total {
		t.Fatalf("%d durable events delivered, want %d", len(seqs), total)
	}
	for i, seq := range seqs {
		if seq != int64(i+1) {
			t.Fatalf("event %d has seq %d", i, seq)
		}
	}
	mu.Lock()
	defer mu.Unlock()
	// The queue holds MaxQueuedEvents; the event the pump waits to hand over is one more.
	if len(afters) == 0 || afters[0] < reins.MaxQueuedEvents || afters[0] > reins.MaxQueuedEvents+1 {
		t.Fatalf("subscribed again after %v, want first after about %d", afters, reins.MaxQueuedEvents)
	}
	if slow.ID() == "sub_1" {
		t.Fatalf("the ID did not change")
	}
	if client.Err() != nil {
		t.Fatal(client.Err())
	}
}
