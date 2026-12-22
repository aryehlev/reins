package reins_test

// The types of run information, provide, context builders, observers, artifacts and media against every
// fixture of the protocol, and how a client serves and changes them on a fake runtime.

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"slices"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
	"github.com/aryehlev/reins/bindings/go/internal/jsonx"
)

// The Go types of revision 1.4's served extensions against the protocol fixtures and a wire
// fake: run_info, chat features, provide, context builders, observers, artifacts of a call,
// structured output and media blocks (protocol sections 3.3, 6.1, 7.7, 7.9, 7.10, 8.15, 8.16).

// validFixtures are the files of fixtures/valid/<schema>/<definition>, which must exist.
func validFixtures(t *testing.T, schema, definition string) []string {
	t.Helper()
	files, err := filepath.Glob(filepath.Join(protocolDir(), "fixtures", "valid", schema, definition, "*.json"))
	if err != nil || len(files) == 0 {
		t.Fatalf("no valid fixtures of %s %s: %v", schema, definition, err)
	}
	return files
}

func readFixture(t *testing.T, file string) []byte {
	t.Helper()
	data, err := os.ReadFile(file)
	if err != nil {
		t.Fatal(err)
	}
	return data
}

// member is a member of a fixture object, as it is written.
func fixtureMember(t *testing.T, data []byte, path ...string) json.RawMessage {
	t.Helper()
	current := json.RawMessage(data)
	for _, name := range path {
		var object map[string]json.RawMessage
		if err := json.Unmarshal(current, &object); err != nil {
			t.Fatalf("%s: %v", name, err)
		}
		current = object[name]
	}
	return current
}

func equalJSON(t *testing.T, what string, got, want []byte) {
	t.Helper()
	gotText, err := jsonx.Canonical(got)
	if err != nil {
		t.Fatalf("%s: %v: %s", what, err, got)
	}
	wantText, err := jsonx.Canonical(want)
	if err != nil {
		t.Fatalf("%s: %v: %s", what, err, want)
	}
	if string(gotText) != string(wantText) {
		t.Errorf("%s:\n got %s\nwant %s", what, gotText, wantText)
	}
}

// roundTrip decodes the fixture into a fresh T and encodes it again: the JSON must be the
// fixture's.
func roundTrip[T any](t *testing.T, what string, data []byte) T {
	t.Helper()
	var value T
	if err := json.Unmarshal(data, &value); err != nil {
		t.Fatalf("%s: decoding: %v", what, err)
	}
	encoded, err := json.Marshal(value)
	if err != nil {
		t.Fatalf("%s: encoding: %v", what, err)
	}
	equalJSON(t, what, encoded, data)
	return value
}

// TestRevision14TypesRoundTripTheFixtures: every valid fixture of a definition revision 1.4
// added or changed decodes into its Go type and encodes back to the same JSON value.
func TestRevision14TypesRoundTripTheFixtures(t *testing.T) {
	for _, file := range validFixtures(t, "controller", "RunInfo") {
		roundTrip[reins.RunInfo](t, file, readFixture(t, file))
	}
	for _, file := range validFixtures(t, "common", "ProvidedController") {
		roundTrip[reins.ProvidedController](t, file, readFixture(t, file))
	}
	for _, file := range validFixtures(t, "common", "ProvidedModel") {
		roundTrip[reins.ProvidedModel](t, file, readFixture(t, file))
	}
	for _, file := range validFixtures(t, "common", "ArtifactPut") {
		roundTrip[reins.ArtifactPut](t, file, readFixture(t, file))
	}
	for _, file := range validFixtures(t, "adapter", "ContextArgs") {
		roundTrip[reins.ContextRequest](t, file, readFixture(t, file))
	}
	for _, file := range validFixtures(t, "adapter", "ContextValue") {
		roundTrip[reins.ContextValue](t, file, readFixture(t, file))
	}
	for _, file := range validFixtures(t, "adapter", "ObserverArgs") {
		batch := roundTrip[reins.ObserverBatch](t, file, readFixture(t, file))
		if len(batch.Events) == 0 || batch.Events[0].Type == "" {
			t.Errorf("%s: the batch has no typed events: %+v", file, batch)
		}
	}
	for _, file := range validFixtures(t, "model", "ChatRequest") {
		roundTrip[reins.ChatRequest](t, file, readFixture(t, file))
	}
	for _, file := range validFixtures(t, "model", "ChatOutput") {
		roundTrip[reins.ChatOutput](t, file, readFixture(t, file))
	}
	for _, file := range validFixtures(t, "host", "ProvideRequest") {
		data := readFixture(t, file)
		if provides := fixtureMember(t, data, "params", "provides"); provides != nil {
			roundTrip[reins.Provision](t, file+" provides", provides)
		}
		if withdraw := fixtureMember(t, data, "params", "withdraw"); withdraw != nil {
			roundTrip[reins.Withdrawal](t, file+" withdraw", withdraw)
		}
	}
	for _, file := range validFixtures(t, "host", "ProvideReply") {
		roundTrip[reins.ProvidedNames](t, file, fixtureMember(t, readFixture(t, file), "result", "provides"))
	}
	for _, file := range validFixtures(t, "adapter", "WorkerArtifactRequest") {
		roundTrip[reins.WorkerArtifactParams](t, file, fixtureMember(t, readFixture(t, file), "params"))
	}
	type putParams struct {
		Invoke string `json:"invoke"`
		reins.ArtifactPut
	}
	for _, definition := range [][2]string{{"adapter", "WorkerPutArtifactRequest"}, {"host", "PutArtifactRequest"}} {
		for _, file := range validFixtures(t, definition[0], definition[1]) {
			roundTrip[putParams](t, file, fixtureMember(t, readFixture(t, file), "params"))
		}
	}
	for _, definition := range [][2]string{{"adapter", "WorkerPutArtifactReply"}} {
		for _, file := range validFixtures(t, definition[0], definition[1]) {
			roundTrip[reins.ArtifactRef](t, file, fixtureMember(t, readFixture(t, file), "result"))
		}
	}
	for _, file := range validFixtures(t, "adapter", "WorkerArtifactReply") {
		roundTrip[reins.ArtifactChunk](t, file, fixtureMember(t, readFixture(t, file), "result"))
	}
}

// TestRunInfoAccessors read the run information of the fixture and behave on a nil one.
func TestRunInfoAccessors(t *testing.T) {
	data := readFixture(t, filepath.Join(protocolDir(), "fixtures", "valid", "controller", "RunInfo", "full.json"))
	var info *reins.RunInfo
	if err := json.Unmarshal(data, &info); err != nil {
		t.Fatal(err)
	}
	if names := info.ToolNames(); !slices.Equal(names, []string{"workspace.read", "parity"}) {
		t.Errorf("ToolNames %v", names)
	}
	if spec, ok := info.Tool("parity"); !ok || spec.Isolation != reins.IsolationProcess || !slices.Equal(spec.Effects, []string{"fs.read", "exec"}) {
		t.Errorf("Tool(parity) %+v %v", spec, ok)
	}
	if info.HasTool("workspace.discard") {
		t.Error("HasTool(workspace.discard)")
	}
	if !info.Supports("coder", reins.FeatureStructured) || !info.Supports("coder", reins.FeatureImage) || info.Supports("coder", reins.FeatureDocument) {
		t.Errorf("coder features %v", info.Features("coder"))
	}
	if features := info.Features("reviewer"); features == nil || len(features) != 0 {
		t.Errorf("a role without features has %v, want an empty list", features)
	}
	if info.Features("writer") != nil {
		t.Error("a role the run does not configure has features")
	}
	if !slices.Equal(info.VerifyRequire(), []string{"parity"}) || !slices.Equal(info.Grants, []string{"fs.read", "fs.write", "exec"}) {
		t.Errorf("verify %v grants %v", info.VerifyRequire(), info.Grants)
	}
	var options struct {
		MaxAttempts int `json:"max_attempts"`
	}
	if err := info.DecodeOptions(&options); err != nil || options.MaxAttempts != 3 {
		t.Errorf("options %+v %v", options, err)
	}
	var none *reins.RunInfo
	if none.HasTool("parity") || none.Features("coder") != nil || none.VerifyRequire() != nil || none.ToolNames() != nil || none.Supports("coder", reins.FeatureImage) {
		t.Error("a nil run information has members")
	}
	empty, err := json.Marshal(reins.RunInfo{})
	if err != nil || string(empty) != `{"tools":[],"models":[],"grants":[]}` {
		t.Errorf("an empty run information encodes as %s (%v)", empty, err)
	}
	bare, err := json.Marshal(reins.RunInfo{Models: []reins.RoleFeatures{{Role: "coder"}}})
	if err != nil || string(bare) != `{"tools":[],"models":[{"role":"coder","features":[]}],"grants":[]}` {
		t.Errorf("a role without features encodes as %s (%v)", bare, err)
	}
}

// TestProvidedControllerKeepsAnEmptyCapabilityList: nil capabilities are absent (the set of the
// connection), an empty list is present (the base set only).
func TestProvidedControllerKeepsAnEmptyCapabilityList(t *testing.T) {
	for _, c := range []struct {
		item reins.ProvidedController
		want string
	}{
		{reins.ProvidedController{Name: "loop"}, `{"name":"loop"}`},
		{reins.ProvidedController{Name: "loop", Capabilities: []string{}}, `{"capabilities":[],"name":"loop"}`},
		{reins.ProvidedController{Name: "loop", Description: "d", Capabilities: []string{"input"}}, `{"capabilities":["input"],"description":"d","name":"loop"}`},
	} {
		data, err := json.Marshal(c.item)
		if err != nil || string(data) != c.want {
			t.Errorf("%+v encodes as %s (%v), want %s", c.item, data, err, c.want)
		}
		var back reins.ProvidedController
		if err := json.Unmarshal(data, &back); err != nil || (back.Capabilities == nil) != (c.item.Capabilities == nil) {
			t.Errorf("%s decodes as %+v (%v)", data, back, err)
		}
	}
}

// TestDecideCallCarriesTheRunInfo: a decide request with run_info (capability run_info) gives
// the served controller DecideCall.RunInfo; one without gives nil. The binding offers run_info.
func TestDecideCallCarriesTheRunInfo(t *testing.T) {
	if !slices.Contains(reins.AllCapabilities, reins.CapRunInfo) {
		t.Fatalf("AllCapabilities %v lacks run_info", reins.AllCapabilities)
	}
	calls := make(chan reins.DecideCall, 2)
	controllers := map[string]reins.Controller{
		"port.loop": reins.ControllerFunc(func(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
			calls <- call
			return reins.Decision{Action: reins.Finish(nil)}, nil
		}),
	}
	client, fake := attachWire(t, reins.Options{Controllers: controllers})
	if !client.HasCapability(reins.CapRunInfo) {
		t.Fatalf("run_info was not negotiated: %v", client.Capabilities())
	}
	request := readFixture(t, filepath.Join(protocolDir(), "fixtures", "valid", "controller", "DecideRequest", "run-info.json"))
	fake.sendLine(string(compactJSON(t, request)))
	call := <-calls
	if call.RunInfo == nil || !slices.Equal(call.RunInfo.ToolNames(), []string{"workspace.read", "parity"}) ||
		!call.RunInfo.Supports("coder", reins.FeatureStructured) || !slices.Equal(call.RunInfo.VerifyRequire(), []string{"tests"}) {
		t.Fatalf("the controller saw the run information %+v", call.RunInfo)
	}
	equalJSON(t, "run_info", mustMarshal(t, call.RunInfo), fixtureMember(t, request, "run_info"))
	fake.await(0, 10*time.Second, replyTo("port/0"))

	fake.send(map[string]any{"v": 1, "op": "decide", "id": "port/1", "run": "port", "controller": "port.loop",
		"input": map[string]any{}, "state": map[string]any{}, "event": map[string]any{"type": "start"}})
	if call := <-calls; call.RunInfo != nil {
		t.Fatalf("a request without run_info gave %+v", call.RunInfo)
	}
}

func compactJSON(t *testing.T, data []byte) []byte {
	t.Helper()
	var value any
	if err := json.Unmarshal(data, &value); err != nil {
		t.Fatal(err)
	}
	return mustMarshal(t, value)
}

// TestProvideSendsTheChange: Provide sends the host operation provide with what is not empty
// and answers the names of the reply; an empty change and an item that is not well-formed fail
// before anything is sent; a reply that does not validate is invalid_message.
func TestProvideSendsTheChange(t *testing.T) {
	client, fake := attachWire(t, reins.Options{})
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	if _, err := client.Provide(ctx, reins.Provision{}, reins.Withdrawal{}); !reins.IsCode(err, reins.CodeInvalidMessage) {
		t.Fatalf("an empty provide: %v", err)
	}
	if _, err := client.Provide(ctx, reins.Provision{ContextBuilders: []reins.NamedItem{{Name: "not a name"}}}, reins.Withdrawal{}); !reins.IsCode(err, reins.CodeInvalidMessage) {
		t.Fatalf("a provide with a bad name: %v", err)
	}

	type answer struct {
		names reins.ProvidedNames
		err   error
	}
	answers := make(chan answer, 1)
	go func() {
		names, err := client.Provide(ctx, reins.Provision{
			Controllers:     []reins.ProvidedController{{Name: "loop", Capabilities: []string{reins.CapInput}}},
			Models:          []reins.ProvidedModel{{Name: "local", Features: []reins.ChatFeature{reins.FeatureStructured}}},
			ContextBuilders: []reins.NamedItem{{Name: "notes", Description: "Recent notes."}},
			Tools:           []reins.ToolSpec{{Name: "lint", Description: "Lint."}},
		}, reins.Withdrawal{Observers: []string{"audit"}})
		answers <- answer{names, err}
	}()
	request, index := fake.await(0, 10*time.Second, op("provide"))
	equalJSON(t, "the provide params", mustMarshal(t, request["params"]), []byte(`{
		"provides": {
			"controllers": [{"name": "loop", "capabilities": ["input"]}],
			"tools": [{"name": "lint", "description": "Lint.", "input_schema": {"type": "object"}, "effects": [], "idempotent": false}],
			"models": [{"name": "local", "features": ["structured"]}],
			"context_builders": [{"name": "notes", "description": "Recent notes."}]
		},
		"withdraw": {"observers": ["audit"]}
	}`))
	fake.send(map[string]any{"v": 1, "id": request["id"], "result": map[string]any{"provides": map[string]any{
		"controllers": []string{"loop"}, "tools": []string{"lint"}, "models": []string{"local"},
		"policies": []string{}, "context_builders": []string{"notes"}, "observers": []string{},
	}}})
	got := <-answers
	if got.err != nil || !slices.Equal(got.names.ContextBuilders, []string{"notes"}) || !slices.Equal(got.names.Controllers, []string{"loop"}) || got.names.Observers == nil {
		t.Fatalf("Provide answered %+v, %v", got.names, got.err)
	}
	if len(fake.all()) != index+1 {
		t.Fatalf("the refused provides were sent: %v", fake.all())
	}

	go func() {
		names, err := client.Provide(ctx, reins.Provision{}, reins.Withdrawal{Tools: []string{"lint"}})
		answers <- answer{names, err}
	}()
	request, _ = fake.await(index+1, 10*time.Second, op("provide"))
	fake.send(map[string]any{"v": 1, "id": request["id"], "result": map[string]any{"provides": map[string]any{"tools": []string{}}}})
	if got := <-answers; !reins.IsCode(got.err, reins.CodeInvalidMessage) {
		t.Fatalf("a reply without every kind: %+v, %v", got.names, got.err)
	}
}

// TestServedContextBuilder: an invoke of context:<name> reaches the builder with the request's
// members, and its value is the reply; an unknown builder is unsupported_capability, args that
// are not ContextArgs are invalid_message, and a value whose args are not an object is internal.
func TestServedContextBuilder(t *testing.T) {
	requests := make(chan reins.ContextRequest, 4)
	tokens := int64(512)
	builders := map[string]reins.ContextBuilder{
		"repo-map": reins.ContextBuilderFunc(func(ctx context.Context, request reins.ContextRequest) (reins.ContextValue, error) {
			requests <- request
			chat, err := request.Chat()
			if err != nil {
				return reins.ContextValue{}, err
			}
			chat.System = "Files: src/lib.rs"
			return reins.ContextValue{Args: chat, Items: []reins.ContextItem{{Source: "file", Ref: "src/lib.rs", Bytes: 120, Selected: true}}, Tokens: &tokens}, nil
		}),
		"broken": reins.ContextBuilderFunc(func(ctx context.Context, request reins.ContextRequest) (reins.ContextValue, error) {
			return reins.ContextValue{Args: []string{"not", "an", "object"}}, nil
		}),
		// Encodes, but a negative size is not a ContextValue: the reply is validated before it is sent.
		"negative": reins.ContextBuilderFunc(func(ctx context.Context, request reins.ContextRequest) (reins.ContextValue, error) {
			negative := int64(-1)
			return reins.ContextValue{Args: map[string]any{}, Items: []reins.ContextItem{}, Tokens: &negative}, nil
		}),
	}
	_, fake := attachWire(t, reins.Options{ContextBuilders: builders})
	invoke := readFixture(t, filepath.Join(protocolDir(), "fixtures", "valid", "adapter", "InvokeRequest", "context-builder.json"))
	fake.sendLine(string(compactJSON(t, invoke)))
	request := <-requests
	if request.ID != "run_42/c3" || request.Run != "run_42" || request.Effect != "run_42/3" || request.Builder != "repo-map" ||
		request.Role != "coder" || request.MaxTokens != 32000 || request.Workspace == nil || request.Workspace.ID != "ws_1" ||
		string(compactJSON(t, request.Options)) != `{"max_files":20}` || request.Deadline.IsZero() {
		t.Fatalf("the builder saw %+v", request)
	}
	reply, _ := fake.await(0, 10*time.Second, replyTo("run_42/c3"))
	value := mustMarshal(t, reply["value"])
	var assembled struct {
		Args   reins.ChatRequest   `json:"args"`
		Items  []reins.ContextItem `json:"items"`
		Tokens int64               `json:"tokens"`
	}
	if err := json.Unmarshal(value, &assembled); err != nil || assembled.Args.System != "Files: src/lib.rs" || len(assembled.Items) != 1 || assembled.Tokens != 512 {
		t.Fatalf("the reply value %s (%v)", value, err)
	}

	send := func(id, capability string, args any) {
		fake.send(map[string]any{"v": 1, "op": "invoke", "id": id, "capability": capability, "run": "run_42", "args": args, "deadline_ms": 10000})
	}
	send("c4", "context:missing", map[string]any{"role": "coder", "args": map[string]any{}})
	if failure := replyError(t, fake, "c4"); failure["code"] != string(reins.CodeUnsupportedCapability) {
		t.Errorf("an unknown builder: %v", failure)
	}
	send("c5", "context:repo-map", map[string]any{"args": map[string]any{}})
	if failure := replyError(t, fake, "c5"); failure["code"] != string(reins.CodeInvalidMessage) {
		t.Errorf("args without a role: %v", failure)
	}
	send("c6", "context:broken", map[string]any{"role": "coder", "args": map[string]any{}})
	if failure := replyError(t, fake, "c6"); failure["code"] != string(reins.CodeInternal) {
		t.Errorf("a value whose args are an array: %v", failure)
	}
	send("c7", "context:negative", map[string]any{"role": "coder", "args": map[string]any{}})
	if failure := replyError(t, fake, "c7"); failure["code"] != string(reins.CodeInternal) {
		t.Errorf("a value with negative tokens: %v", failure)
	}
	select {
	case extra := <-requests:
		t.Fatalf("the builder was called for a refused request: %+v", extra)
	default:
	}
}

// TestServedObserver: an invoke of observer:<name> gives the observer the batch, with the
// dropped count, and is answered {}; an observer's error is the error reply.
func TestServedObserver(t *testing.T) {
	batches := make(chan reins.ObserverBatch, 2)
	observers := map[string]reins.Observer{
		"audit": reins.ObserverFunc(func(ctx context.Context, batch reins.ObserverBatch) error {
			batches <- batch
			if batch.Run == "fails" {
				return errors.New("the audit log is full")
			}
			return nil
		}),
	}
	_, fake := attachWire(t, reins.Options{Observers: observers})
	invoke := readFixture(t, filepath.Join(protocolDir(), "fixtures", "valid", "adapter", "InvokeRequest", "observer-batch.json"))
	fake.sendLine(string(compactJSON(t, invoke)))
	batch := <-batches
	if batch.ID != "obs_9" || batch.Run != "run_42" || batch.Observer != "audit" || batch.Dropped != 3 || len(batch.Events) != 1 ||
		batch.Events[0].Type != "custom" || batch.Events[0].Seq != 12 {
		t.Fatalf("the observer saw %+v", batch)
	}
	reply, _ := fake.await(0, 10*time.Second, replyTo("obs_9"))
	if value, ok := reply["value"].(map[string]any); !ok || len(value) != 0 {
		t.Fatalf("the reply %v, want the value {}", reply)
	}
	fake.send(map[string]any{"v": 1, "op": "invoke", "id": "obs_10", "capability": "observer:audit", "run": "fails",
		"args": map[string]any{"events": []any{map[string]any{"type": "custom", "run": "fails", "seq": 1, "name": "x"}}}, "deadline_ms": 10000})
	<-batches
	if failure := replyError(t, fake, "obs_10"); failure["code"] != string(reins.CodeInternal) {
		t.Errorf("an observer that fails: %v", failure)
	}
	fake.send(map[string]any{"v": 1, "op": "invoke", "id": "obs_11", "capability": "observer:audit", "run": "run_42",
		"args": map[string]any{"events": []any{}}, "deadline_ms": 10000})
	if failure := replyError(t, fake, "obs_11"); failure["code"] != string(reins.CodeInvalidMessage) {
		t.Errorf("an empty batch: %v", failure)
	}
}

// TestServedToolCreatesAndReadsArtifacts: a host-served tool's context carries the artifacts of
// its call: Put sends put_artifact with the invoke's id and the encoded content, Read the host
// operation artifact for the call's run. A controller's context reads but creates none.
func TestServedToolCreatesAndReadsArtifacts(t *testing.T) {
	type result struct {
		ref   reins.ArtifactRef
		chunk reins.ArtifactChunk
		err   error
	}
	results := make(chan result, 2)
	tool := reins.NewTool(reins.ToolSpec{Name: "report", Description: "Report."}, func(ctx context.Context, call reins.ToolCall, _ func(any)) (reins.ToolResult, error) {
		artifacts := reins.ArtifactsFrom(ctx)
		if artifacts == nil {
			return reins.ToolResult{}, errors.New("no artifacts")
		}
		ref, err := artifacts.Put(ctx, reins.ArtifactJSON, "application/json", []byte(`{"failed":["empty-input"]}`))
		if err != nil {
			results <- result{err: err}
			return reins.ToolResult{}, err
		}
		chunk, err := artifacts.Read(ctx, "", "art_12", reins.Limit(10))
		results <- result{ref: ref, chunk: chunk, err: err}
		return reins.ToolResult{Value: ref}, err
	})
	controllers := map[string]reins.Controller{
		"loop": reins.ControllerFunc(func(ctx context.Context, call reins.DecideCall) (reins.Decision, error) {
			// Bounded: a put that were sent would never be answered by the fake.
			bounded, cancel := context.WithTimeout(ctx, 2*time.Second)
			defer cancel()
			_, err := reins.ArtifactsFrom(ctx).Put(bounded, reins.ArtifactText, "", []byte("notes"))
			results <- result{err: err}
			return reins.Decision{Action: reins.Finish(nil)}, nil
		}),
	}
	if reins.ArtifactsFrom(context.Background()) != nil {
		t.Fatal("a context of no request has artifacts")
	}
	_, fake := attachWireListing(t, reins.Options{Tools: []reins.Tool{tool}, Controllers: controllers}, reins.CapArtifacts)
	fake.send(map[string]any{"v": 1, "op": "invoke", "id": "call_7", "capability": "tool:report", "run": "run_42",
		"effect": "run_42/3", "args": map[string]any{}, "deadline_ms": 10000})
	put, index := fake.await(0, 10*time.Second, op("put_artifact"))
	equalJSON(t, "the put_artifact params", mustMarshal(t, put["params"]),
		[]byte(`{"invoke":"call_7","kind":"json","content":"{\"failed\":[\"empty-input\"]}","media_type":"application/json"}`))
	fake.send(map[string]any{"v": 1, "id": put["id"], "result": map[string]any{"ref": "json_8c1d0e5a7f3b2946", "kind": "json", "bytes": 26, "media_type": "application/json"}})
	read, _ := fake.await(index+1, 10*time.Second, op("artifact"))
	equalJSON(t, "the artifact params", mustMarshal(t, read["params"]), []byte(`{"run":"run_42","ref":"art_12","limit":10}`))
	fake.send(map[string]any{"v": 1, "id": read["id"], "result": map[string]any{
		"artifact": map[string]any{"ref": "art_12", "kind": "text", "bytes": 5}, "offset": 0, "next": 5, "eof": true, "encoding": "utf8", "content": "hello"}})
	got := <-results
	if got.err != nil || got.ref.Ref != "json_8c1d0e5a7f3b2946" || got.ref.Bytes != 26 || got.chunk.Content != "hello" {
		t.Fatalf("the tool got %+v", got)
	}
	reply, _ := fake.await(0, 10*time.Second, replyTo("call_7"))
	if value, _ := reply["value"].(map[string]any); value["ref"] != "json_8c1d0e5a7f3b2946" {
		t.Fatalf("the tool's reply %v", reply)
	}

	fake.send(map[string]any{"v": 1, "op": "decide", "id": "run_43/0", "run": "run_43", "controller": "loop",
		"input": map[string]any{}, "state": map[string]any{}, "event": map[string]any{"type": "start"}})
	if got := <-results; !reins.IsCode(got.err, reins.CodeConflict) {
		t.Fatalf("a controller created an artifact: %+v", got)
	}
	for _, message := range fake.all() {
		if message["op"] == "put_artifact" && message["id"] != put["id"] {
			t.Fatalf("a decide request sent %v", message)
		}
	}
}

// TestAHostPutNeedsTheCapabilityArtifacts: a host-served tool on a connection that did not
// negotiate the host capability artifacts gets unsupported_capability for Put, and no
// put_artifact is sent; Read, a host operation of every connection, still goes out.
func TestAHostPutNeedsTheCapabilityArtifacts(t *testing.T) {
	errs := make(chan error, 2)
	tool := reins.NewTool(reins.ToolSpec{Name: "report", Description: "Report."}, func(ctx context.Context, call reins.ToolCall, _ func(any)) (reins.ToolResult, error) {
		_, err := reins.ArtifactsFrom(ctx).Put(ctx, reins.ArtifactText, "", []byte("notes"))
		errs <- err
		bounded, cancel := context.WithTimeout(ctx, 2*time.Second)
		defer cancel()
		_, err = reins.ArtifactsFrom(ctx).Read(bounded, "", "art_12")
		errs <- err
		return reins.ToolResult{}, nil
	})
	_, fake := attachWire(t, reins.Options{Tools: []reins.Tool{tool}})
	fake.send(map[string]any{"v": 1, "op": "invoke", "id": "call_7", "capability": "tool:report", "run": "run_42",
		"effect": "run_42/3", "args": map[string]any{}, "deadline_ms": 10000})
	var failure *reins.Error
	if err := <-errs; !errors.As(err, &failure) || failure.Code != reins.CodeUnsupportedCapability || failure.DataString("capability") != reins.CapArtifacts {
		t.Fatalf("Put without artifacts: %v", err)
	}
	read, _ := fake.await(0, 10*time.Second, op("artifact"))
	fake.send(map[string]any{"v": 1, "id": read["id"], "result": map[string]any{
		"artifact": map[string]any{"ref": "art_12", "kind": "text", "bytes": 5}, "offset": 0, "next": 5, "eof": true, "encoding": "utf8", "content": "hello"}})
	if err := <-errs; err != nil {
		t.Fatalf("Read: %v", err)
	}
	for _, message := range fake.all() {
		if message["op"] == "put_artifact" {
			t.Fatalf("a put was sent: %v", message)
		}
	}
}

// TestMediaBlocksAndStructuredRequests: image and document blocks, their sources and helpers,
// tool results with images, and the member structured encode as the schema says.
func TestMediaBlocksAndStructuredRequests(t *testing.T) {
	result, err := reins.ToolResultParts("toolu_1", false, reins.TextBlock("Rendered:"), reins.ImageFromBytes("image/png", []byte{0x89, 'P', 'N', 'G'}))
	if err != nil {
		t.Fatal(err)
	}
	request := reins.ChatRequest{
		Messages: []reins.Message{
			reins.UserBlocks(
				reins.TextBlock("Compare these."),
				reins.ImageBlock(reins.ArtifactSourceIn("port.lexer", "img_1")),
				reins.DocumentBlock(reins.TextSource("Notes."), "notes"),
				reins.DocumentBlock(reins.Base64Source("application/pdf", []byte("%PDF")), ""),
			),
			{Role: reins.RoleUser, Blocks: []reins.ContentBlock{result}},
		},
		Structured: &reins.StructuredRequest{Name: "plan", Description: "The plan.", Schema: map[string]any{"type": "object"}},
	}
	equalJSON(t, "the chat request", mustMarshal(t, request), []byte(`{"messages":[
		{"role":"user","content":[
			{"type":"text","text":"Compare these."},
			{"type":"image","source":{"type":"artifact","ref":"img_1","run":"port.lexer"}},
			{"type":"document","source":{"type":"text","media_type":"text/plain","data":"Notes."},"title":"notes"},
			{"type":"document","source":{"type":"base64","media_type":"application/pdf","data":"JVBERg=="}}]},
		{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":[
			{"type":"text","text":"Rendered:"},
			{"type":"image","source":{"type":"base64","media_type":"image/png","data":"iVBORw=="}}]}]}],
		"structured":{"name":"plan","description":"The plan.","schema":{"type":"object"}}}`))
	text, parts, err := result.ResultParts()
	if err != nil || text != "" || len(parts) != 2 || parts[1].Source == nil {
		t.Fatalf("ResultParts %q %+v %v", text, parts, err)
	}
	if data, err := parts[1].Source.Bytes(); err != nil || string(data) != "\x89PNG" {
		t.Fatalf("the image bytes %q %v", data, err)
	}
	if text, _, _ := reins.ToolResultBlock("toolu_2", "ok", false).ResultParts(); text != "ok" {
		t.Fatalf("a text result reads as %q", text)
	}
	if _, err := reins.ToolResultParts("toolu_3", false, reins.DocumentBlock(reins.TextSource("x"), "")); err == nil {
		t.Fatal("a document in a tool result was accepted")
	}
	if _, err := json.Marshal(reins.ContentBlock{Type: reins.BlockImage}); err == nil {
		t.Fatal("an image block without a source encoded")
	}
	if _, err := json.Marshal(reins.MediaSource{Type: "url"}); err == nil {
		t.Fatal("an unknown source type encoded")
	}
	var output reins.ChatOutput
	if err := json.Unmarshal([]byte(`{"text":"","tool_calls":[],"stop":"end","usage":{"input_tokens":1,"output_tokens":1},"structured":null}`), &output); err != nil || string(output.Structured) != "null" {
		t.Fatalf("a null structured value reads as %q (%v)", output.Structured, err)
	}
	if !json.Valid(mustMarshal(t, output)) || !jsonHas(t, mustMarshal(t, output), "structured") {
		t.Fatal("a null structured value is not written back")
	}
	if jsonHas(t, mustMarshal(t, reins.ChatOutput{Stop: reins.StopEnd}), "structured") {
		t.Fatal("an output without structured writes the member")
	}
}

func jsonHas(t *testing.T, data []byte, name string) bool {
	t.Helper()
	var object map[string]json.RawMessage
	if err := json.Unmarshal(data, &object); err != nil {
		t.Fatal(err)
	}
	_, ok := object[name]
	return ok
}

// TestAFailedUpdateServesNothingNew: the tool an Update adds serves while the provide is in
// flight, and stops serving when the runtime refuses the provide; a withdrawal the runtime
// refused leaves the item served (section 8.15).
func TestAFailedUpdateServesNothingNew(t *testing.T) {
	words := func(name string) reins.Tool {
		return reins.NewTool(reins.ToolSpec{Name: name, Description: "Count."}, func(ctx context.Context, call reins.ToolCall, _ func(any)) (reins.ToolResult, error) {
			return reins.ToolResult{Value: map[string]any{"tool": name}}, nil
		})
	}
	client, fake := attachWireListing(t, reins.Options{Tools: []reins.Tool{words("kept")}}, reins.CapProvide)
	if !client.HasCapability(reins.CapProvide) {
		t.Fatalf("the connection did not negotiate provide: %v", client.Capabilities())
	}
	invoke := func(id, tool string) map[string]any {
		t.Helper()
		from := len(fake.all())
		fake.send(map[string]any{"v": 1, "op": "invoke", "id": id, "capability": "tool:" + tool, "run": "run_1",
			"effect": "run_1/3", "args": map[string]any{}, "deadline_ms": 10000})
		reply, _ := fake.await(from, 10*time.Second, replyTo(id))
		return reply
	}
	refuse := func(update func() error) error {
		t.Helper()
		from := len(fake.all())
		done := make(chan error, 1)
		go func() { done <- update() }()
		provide, _ := fake.await(from, 10*time.Second, op("provide"))
		fake.send(map[string]any{"v": 1, "id": provide["id"], "error": map[string]any{"code": "conflict", "message": "refused", "data": map[string]any{"reason": "in_use"}}})
		select {
		case err := <-done:
			return err
		case <-time.After(10 * time.Second):
			t.Fatal("Update did not return")
			return nil
		}
	}
	ctx := context.Background()
	err := refuse(func() error {
		_, err := client.Update(ctx, reins.Handlers{Tools: []reins.Tool{words("added")}}, reins.Withdrawal{})
		return err
	})
	if !reins.IsCode(err, reins.CodeConflict) {
		t.Fatalf("a refused provide: %v", err)
	}
	if failure, _ := invoke("call_1", "added")["error"].(map[string]any); failure["code"] != string(reins.CodeUnsupportedCapability) {
		t.Fatal("the tool of a refused update serves")
	}
	err = refuse(func() error {
		_, err := client.Update(ctx, reins.Handlers{}, reins.Withdrawal{Tools: []string{"kept"}})
		return err
	})
	if !reins.IsCode(err, reins.CodeConflict) {
		t.Fatalf("a refused withdrawal: %v", err)
	}
	if value, _ := invoke("call_2", "kept")["value"].(map[string]any); value["tool"] != "kept" {
		t.Fatal("the tool of a refused withdrawal stopped serving")
	}
}
