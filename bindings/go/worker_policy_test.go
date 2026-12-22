package reins_test

// A run that names a policy of a worker: its configuration, and the capability that Connect offers for it.

import (
	"bufio"
	"context"
	"encoding/json"
	"io"
	"slices"
	"testing"
	"time"

	reins "github.com/aryehlev/reins/bindings/go"
)

// TestWorkerPolicyConfiguration: WorkerPolicy is {"kind": "worker", "worker", "name"} in a run
// configuration that validates against the protocol's schema (section 9, revision 1.4), it
// reads back as itself, and a worker without a handshake lists the policies it serves under
// provides.policies.
func TestWorkerPolicyConfiguration(t *testing.T) {
	handshake := false
	config := reins.RunConfig{
		Version:    1,
		Controller: reins.Hosted("loop"),
		Policy:     reins.WorkerPolicy("ci", "review"),
		Workers: map[string]reins.Worker{
			"ci": reins.RemoteWorker(),
			"gate": {Command: []string{"gate-worker"}, Handshake: &handshake,
				Provides: &reins.WorkerProvides{Policies: []reins.NamedItem{{Name: "review", Description: "Ask before writes."}}}},
		},
	}
	value := configJSON(t, config)
	policy, _ := value["policy"].(map[string]any)
	if len(policy) != 3 || policy["kind"] != "worker" || policy["worker"] != "ci" || policy["name"] != "review" {
		t.Fatalf("the policy is %v", value["policy"])
	}
	gate, _ := value["workers"].(map[string]any)["gate"].(map[string]any)
	policies, _ := gate["provides"].(map[string]any)["policies"].([]any)
	if len(policies) != 1 || policies[0].(map[string]any)["name"] != "review" {
		t.Fatalf("the worker without a handshake provides %v", gate["provides"])
	}

	var read reins.PolicyConfig
	if err := json.Unmarshal([]byte(`{"kind":"worker","worker":"ci","name":"review"}`), &read); err != nil {
		t.Fatal(err)
	}
	if read.Worker != "ci" || read.Name != "review" || read.Host != "" || read.Default != "" {
		t.Fatalf("read back as %+v", read)
	}
	again, err := json.Marshal(read)
	if err != nil || string(again) != `{"kind":"worker","name":"review","worker":"ci"}` {
		t.Fatalf("written again as %s (%v)", again, err)
	}
	for _, other := range []*reins.PolicyConfig{reins.HostPolicy("p"), reins.StaticPolicy(reins.DecisionAllow)} {
		data, _ := json.Marshal(other)
		var back reins.PolicyConfig
		if err := json.Unmarshal(data, &back); err != nil || back.Worker != "" {
			t.Fatalf("%s read back as %+v (%v)", data, back, err)
		}
	}

	agent := reins.New(reins.Config{Loop: reins.WorkerLoop("loop", "ci", reins.RemoteWorker()),
		Policy: reins.WorkerPolicy("ci", "review")})
	composed, err := agent.RunConfig()
	if err != nil {
		t.Fatal(err)
	}
	if composed.Policy == nil || composed.Policy.Worker != "ci" || configJSON(t, composed)["policy"].(map[string]any)["kind"] != "worker" {
		t.Fatalf("an agent's policy: %+v", composed.Policy)
	}
}

// helloAnswered attaches a client with opts to a runtime that answers hello with answered, and
// returns the client and the capabilities its hello offered.
func helloAnswered(t *testing.T, opts reins.Options, answered []string) (*reins.Client, []string) {
	t.Helper()
	hostReader, toHost := io.Pipe()
	fromHost, hostWriter := io.Pipe()
	offered := make(chan []string, 1)
	go func() {
		scanner := bufio.NewScanner(fromHost)
		scanner.Buffer(make([]byte, 1<<20), 1<<24)
		for scanner.Scan() {
			var message struct {
				ID     string `json:"id"`
				Op     string `json:"op"`
				Params struct {
					Capabilities []string `json:"capabilities"`
				} `json:"params"`
			}
			if json.Unmarshal(scanner.Bytes(), &message) != nil || message.Op != "hello" {
				continue
			}
			offered <- message.Params.Capabilities
			line, _ := json.Marshal(map[string]any{"v": 1, "id": message.ID, "result": map[string]any{
				"protocol": 1, "runtime": map[string]any{"name": "fake", "version": "0"}, "capabilities": answered,
			}})
			_, _ = toHost.Write(append(line, '\n'))
		}
	}()
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	client, err := reins.Attach(ctx, hostReader, hostWriter, opts)
	if err != nil {
		t.Fatalf("Attach: %v", err)
	}
	t.Cleanup(func() {
		toHost.Close()
		client.Close()
	})
	return client, <-offered
}

// TestHostsOfferWorkerPolicies: a host offers the host capability worker_policies unless
// Options.Capabilities says otherwise, so that its runs may name a WorkerPolicy on a pipe
// (section 3.3, revision 1.4); host capabilities are reported by HasCapability and never join
// the set that governs a run (Capabilities), so a script loop is not refused for them.
func TestHostsOfferWorkerPolicies(t *testing.T) {
	everything := append(append([]string{}, reins.AllCapabilities...), reins.CapWorkerPolicies, reins.CapRemoteWorkers)

	client, offered := helloAnswered(t, reins.Options{}, everything)
	if !slices.Contains(offered, reins.CapWorkerPolicies) || slices.Contains(offered, reins.CapRemoteWorkers) {
		t.Fatalf("the default hello offered %v", offered)
	}
	if !client.HasCapability(reins.CapWorkerPolicies) || client.HasCapability(reins.CapRemoteWorkers) {
		t.Fatalf("HasCapability: worker_policies %v, remote_workers %v", client.HasCapability(reins.CapWorkerPolicies), client.HasCapability(reins.CapRemoteWorkers))
	}
	if got := client.Capabilities(); !slices.Equal(got, reins.AllCapabilities) {
		t.Fatalf("the run capabilities are %v, want %v", got, reins.AllCapabilities)
	}

	script := reins.Script(func(ctx *reins.ScriptContext) (reins.Outcome, error) { return ctx.Success(nil) })
	client, offered = helloAnswered(t, reins.Options{Controllers: map[string]reins.Controller{"s": script}}, everything)
	if !slices.Contains(offered, reins.CapWorkerPolicies) || slices.Contains(client.Capabilities(), reins.CapWorkerPolicies) {
		t.Fatalf("a script host offered %v and negotiated %v", offered, client.Capabilities())
	}
	agent := reins.New(reins.Config{Client: client, Loop: reins.HostLoop("s", script), Policy: reins.WorkerPolicy("ci", "review")})
	if _, err := agent.Connect(context.Background()); err != nil {
		t.Fatalf("an agent with a script loop on a client that negotiated worker_policies: %v", err)
	}

	client, offered = helloAnswered(t, reins.Options{Capabilities: []string{reins.CapModel, reins.CapTool, reins.CapRemoteWorkers}}, everything)
	if slices.Contains(offered, reins.CapWorkerPolicies) || !client.HasCapability(reins.CapRemoteWorkers) || client.HasCapability(reins.CapWorkerPolicies) {
		t.Fatalf("a given set offered %v; remote_workers %v, worker_policies %v", offered, client.HasCapability(reins.CapRemoteWorkers), client.HasCapability(reins.CapWorkerPolicies))
	}
	if slices.Contains(client.Capabilities(), reins.CapRemoteWorkers) {
		t.Fatalf("the run capabilities hold a host capability: %v", client.Capabilities())
	}

	client, _ = helloAnswered(t, reins.Options{}, reins.AllCapabilities)
	if client.HasCapability(reins.CapWorkerPolicies) {
		t.Fatal("worker_policies is negotiated although the runtime did not answer it")
	}
}
