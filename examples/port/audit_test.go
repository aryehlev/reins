package main

import (
	"fmt"
	"strings"
	"testing"

	"github.com/aryehlev/reins/bindings/go/tools"
)

// notIdempotent are the tools of the port that are not idempotent: workspace.apply_patch. The
// built-in workspace.read, workspace.list and workspace.fork and the parity worker's tools are
// idempotent.
var notIdempotent = map[string]bool{tools.ApplyPatch: true}

// effectRecord is what the store keeps for an effect (section 10.3), rebuilt from the event log
// alone: the decided action, the calls that started it, and its result.
type effectRecord struct {
	Effect string
	// Action and Name are the type and name of the decided action (step.decided).
	Action, Name string
	// Started are the calls of its tool.started or model.started events, in order.
	Started []string
	// Result is the value of its tool.completed or model.completed (or the artifact holding
	// it), Error the error of its tool.failed or model.failed.
	Result, Error any
	// Reconciled are the outcomes of its effect.reconciled events, in order.
	Reconciled []string
}

// auditEffects checks exactly-once execution from the event log alone (protocol section 10.3,
// "Auditing exactly-once execution", revision 1.4) and returns the effect records in the order
// they were decided. For each effect: every event about it comes after its step.decided; it has
// at most one result (one completed, or one failed that is not a fallback) and at most one
// effect.reconciled with outcome applied or unknown; a result follows a start; and every start
// of a tool that is not idempotent after the first follows an effect.reconciled not_applied
// for that effect, written after the start before it.
func auditEffects(events []map[string]any, notIdempotent map[string]bool) ([]*effectRecord, error) {
	var order []*effectRecord
	records := map[string]*effectRecord{}
	// reconciledSinceStart: an effect.reconciled not_applied came after the effect's last start.
	reconciledSinceStart := map[string]bool{}
	for _, event := range events {
		kind, _ := event["type"].(string)
		effect, _ := event["effect"].(string)
		if kind == "step.decided" {
			if records[effect] != nil {
				return nil, fmt.Errorf("event %v: the effect %s was decided twice", event["seq"], effect)
			}
			action, _ := event["action"].(map[string]any)
			record := &effectRecord{Effect: effect}
			record.Action, _ = action["type"].(string)
			record.Name, _ = action["name"].(string)
			records[effect] = record
			order = append(order, record)
			continue
		}
		var tool string
		switch kind {
		case "tool.started", "tool.completed", "tool.failed", "effect.reconciled":
			tool, _ = event["tool"].(string)
		case "model.started", "model.completed", "model.failed":
		default:
			continue
		}
		record := records[effect]
		if record == nil {
			return nil, fmt.Errorf("event %v: %s of the effect %q, which no step.decided announced", event["seq"], kind, effect)
		}
		switch kind {
		case "tool.started", "model.started":
			if len(record.Started) > 0 && notIdempotent[tool] && !reconciledSinceStart[effect] {
				return nil, fmt.Errorf("event %v: the effect %s of %s, which is not idempotent, started again without effect.reconciled not_applied", event["seq"], effect, tool)
			}
			call, _ := event["call"].(string)
			record.Started = append(record.Started, call)
			reconciledSinceStart[effect] = false
		case "tool.completed", "model.completed", "tool.failed", "model.failed":
			if kind == "model.failed" && event["fallback"] != nil {
				continue
			}
			if record.Result != nil || record.Error != nil {
				return nil, fmt.Errorf("event %v: a second result (%s) of the effect %s", event["seq"], kind, effect)
			}
			if strings.HasSuffix(kind, ".completed") {
				if len(record.Started) == 0 {
					return nil, fmt.Errorf("event %v: %s of the effect %s, which never started", event["seq"], kind, effect)
				}
				record.Result = event["value"]
				if record.Result == nil {
					record.Result = event["value_ref"]
				}
				if record.Result == nil {
					record.Result = "null"
				}
			} else {
				record.Error = event["error"]
			}
		case "effect.reconciled":
			outcome, _ := event["outcome"].(string)
			if outcome != "not_applied" {
				for _, earlier := range record.Reconciled {
					if earlier != "not_applied" {
						return nil, fmt.Errorf("event %v: a second effect.reconciled %s of the effect %s", event["seq"], outcome, effect)
					}
				}
			}
			record.Reconciled = append(record.Reconciled, outcome)
			reconciledSinceStart[effect] = outcome == "not_applied"
		}
	}
	return order, nil
}

// toolRecords are the records of the effects that call the tool.
func toolRecords(records []*effectRecord, tool string) []*effectRecord {
	var out []*effectRecord
	for _, record := range records {
		if record.Action == "tool" && record.Name == tool {
			out = append(out, record)
		}
	}
	return out
}

// resumes are the positions of the run.resumed events: each process after the first begins at
// one, so events[:resumes[i]] is what the processes before the (i+1)-th resume wrote.
func resumes(events []map[string]any) []int {
	var at []int
	for i, event := range events {
		if event["type"] == "run.resumed" {
			at = append(at, i)
		}
	}
	return at
}

// TestEffectAudit: the audit accepts an effect started again after effect.reconciled
// not_applied, and refuses a second result, a second applied or unknown reconciliation, a start
// of a tool that is not idempotent again without not_applied, a result without a start and an
// event of an effect no step.decided announced.
func TestEffectAudit(t *testing.T) {
	decided := func(seq int, effect, tool string) map[string]any {
		return map[string]any{"seq": seq, "type": "step.decided", "effect": effect, "action": map[string]any{"type": "tool", "name": tool}}
	}
	event := func(seq int, kind, effect, tool string, members ...any) map[string]any {
		e := map[string]any{"seq": seq, "type": kind, "effect": effect, "tool": tool}
		for i := 0; i+1 < len(members); i += 2 {
			e[members[i].(string)] = members[i+1]
		}
		return e
	}
	patch := tools.ApplyPatch
	good := []map[string]any{
		decided(1, "r/1", patch),
		event(2, "tool.started", "r/1", patch, "call", "c1"),
		{"seq": 3, "type": "run.resumed"},
		event(4, "effect.reconciled", "r/1", patch, "outcome", "not_applied"),
		event(5, "tool.started", "r/1", patch, "call", "c2"),
		event(6, "tool.completed", "r/1", patch, "call", "c2", "value", map[string]any{"applied": true}),
		decided(7, "r/2", tools.Read),
		event(8, "tool.started", "r/2", tools.Read, "call", "c3"),
		event(9, "tool.started", "r/2", tools.Read, "call", "c4"),
		event(10, "tool.failed", "r/2", tools.Read, "error", map[string]any{"code": "tool_failed"}),
	}
	records, err := auditEffects(good, notIdempotent)
	if err != nil {
		t.Fatalf("a correct log: %v", err)
	}
	if len(records) != 2 || len(toolRecords(records, patch)) != 1 || strings.Join(records[0].Started, ",") != "c1,c2" ||
		records[0].Result == nil || records[1].Error == nil || len(records[0].Reconciled) != 1 {
		t.Fatalf("records %+v %+v", records[0], records[1])
	}
	if at := resumes(good); len(at) != 1 || at[0] != 2 {
		t.Fatalf("resumes at %v", at)
	}
	broken := map[string][]map[string]any{
		"two results": {
			decided(1, "r/1", patch), event(2, "tool.started", "r/1", patch, "call", "c1"),
			event(3, "tool.completed", "r/1", patch, "value", 1), event(4, "tool.failed", "r/1", patch, "error", map[string]any{}),
		},
		"started again without not_applied": {
			decided(1, "r/1", patch), event(2, "tool.started", "r/1", patch, "call", "c1"),
			event(3, "effect.reconciled", "r/1", patch, "outcome", "not_applied"),
			event(4, "tool.started", "r/1", patch, "call", "c2"),
			event(5, "tool.started", "r/1", patch, "call", "c3"),
		},
		"two reconciliations with an outcome": {
			decided(1, "r/1", patch), event(2, "tool.started", "r/1", patch, "call", "c1"),
			event(3, "effect.reconciled", "r/1", patch, "outcome", "unknown"),
			event(4, "effect.reconciled", "r/1", patch, "outcome", "applied"),
		},
		"a result without a start": {
			decided(1, "r/1", patch), event(2, "tool.completed", "r/1", patch, "value", 1),
		},
		"an effect never decided": {
			event(1, "tool.started", "r/9", patch, "call", "c1"),
		},
		"decided twice": {
			decided(1, "r/1", patch), decided(2, "r/1", patch),
		},
	}
	for name, events := range broken {
		if _, err := auditEffects(events, notIdempotent); err == nil {
			t.Errorf("%s: the audit accepted it", name)
		}
	}
}
