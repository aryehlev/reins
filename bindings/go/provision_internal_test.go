package reins

// What a host tells the runtime after hello: declared capabilities and features, context builders and
// observers.

import (
	"context"
	"encoding/json"
	"reflect"
	"testing"

	"github.com/aryehlev/reins/bindings/go/internal/schema"
)

type declaredController struct {
	ControllerFunc
	capabilities []string
	description  string
}

func (d declaredController) Capabilities() []string { return d.capabilities }
func (d declaredController) Description() string    { return d.description }

type featuredModel struct {
	ModelFunc
	features []ChatFeature
}

func (m featuredModel) Features() []ChatFeature { return m.features }

// TestServedProvisionListsWhatHelloCannotCarry: the provide a host sends after hello (section
// 8.15, revision 1.4) lists each declaring controller with its capabilities (nil as the base set
// only, repeats once), each model with the features it declares (none: not listed), and every
// context builder and observer, sorted by name; controllers and models that declare nothing are
// left as hello listed them. The request it makes validates against ProvideRequest.
func TestServedProvisionListsWhatHelloCannotCarry(t *testing.T) {
	decide := ControllerFunc(func(context.Context, DecideCall) (Decision, error) { return Decision{}, nil })
	call := ModelFunc(func(context.Context, ModelCall, func(any)) (any, error) { return nil, nil })
	provision := servedProvision(
		map[string]Controller{
			"script": Script(func(*ScriptContext) (Outcome, error) { return Outcome{}, nil }),
			"plain":  decide,
			"bare":   declaredController{ControllerFunc: decide},
			"twice":  declaredController{ControllerFunc: decide, capabilities: []string{CapModel, CapRunInfo, CapModel}, description: "Twice."},
		},
		map[string]Model{
			"vision": featuredModel{ModelFunc: call, features: []ChatFeature{FeatureImage, FeatureStructured, FeatureImage}},
			"text":   featuredModel{ModelFunc: call},
			"plain":  call,
		},
		map[string]ContextBuilder{
			"retrieval": ContextBuilderFunc(func(context.Context, ContextRequest) (ContextValue, error) { return ContextValue{}, nil }),
			"notes":     ContextBuilderFunc(func(context.Context, ContextRequest) (ContextValue, error) { return ContextValue{}, nil }),
		},
		map[string]Observer{"audit": ObserverFunc(func(context.Context, ObserverBatch) error { return nil })},
	)
	want := Provision{
		Controllers: []ProvidedController{
			{Name: "bare", Capabilities: []string{}},
			{Name: "script", Capabilities: ScriptCapabilities},
			{Name: "twice", Description: "Twice.", Capabilities: []string{CapModel, CapRunInfo}},
		},
		Models:          []ProvidedModel{{Name: "vision", Features: []ChatFeature{FeatureImage, FeatureStructured}}},
		ContextBuilders: []NamedItem{{Name: "notes"}, {Name: "retrieval"}},
		Observers:       []NamedItem{{Name: "audit"}},
	}
	if !reflect.DeepEqual(provision, want) {
		t.Fatalf("the provision\n%+v\nwant\n%+v", provision, want)
	}
	params, err := provideParams(provision, Withdrawal{})
	if err != nil {
		t.Fatal(err)
	}
	line, err := encodeLine(requestMessage{V: ProtocolVersion, ID: "h1", Op: "provide", Params: params})
	if err != nil {
		t.Fatal(err)
	}
	if err := schema.Default().ValidateJSON(schema.Def("host.schema.json", "ProvideRequest"), line); err != nil {
		t.Fatalf("%s: %v", line, err)
	}
	var sent struct {
		Params struct {
			Provides struct {
				Controllers []map[string]any `json:"controllers"`
			} `json:"provides"`
		} `json:"params"`
	}
	if err := json.Unmarshal(line, &sent); err != nil {
		t.Fatal(err)
	}
	if got := sent.Params.Provides.Controllers[0]["capabilities"]; !reflect.DeepEqual(got, []any{}) {
		t.Fatalf("a controller that declares nothing sends capabilities %v, want []", got)
	}

	if empty := servedProvision(map[string]Controller{"plain": decide}, map[string]Model{"plain": call}, nil, nil); !empty.Empty() {
		t.Fatalf("nothing declared, yet %+v", empty)
	}
}
