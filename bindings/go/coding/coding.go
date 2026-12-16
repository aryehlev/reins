// Package coding configures the coding controllers built into the Reins runtime (the coding/
// crate): the default coding loop coding.repair, the read-only reviewer coding.review, the
// verification gate and the repository context builder coding.repo.
//
//	agent := reins.New(reins.Config{
//		Model:   reins.Anthropic("..."),
//		Context: coding.RepoContext(),
//		Tools:   tools.Combine(tools.Editing(), tools.Host(lint)),
//		Loop:    coding.Repair(coding.MaxRepairs(2)),
//		Verify:  coding.Require("parity"),
//		Policy:  reins.StaticPolicy(reins.DecisionAllow),
//		Grants:  []string{reins.EffectFSRead, reins.EffectFSWrite, reins.EffectExec},
//		MaxSteps: 24,
//	})
//
// The options are those of coding/schema/repair-options.schema.json and
// review-options.schema.json; the runtime validates them when a run starts.
package coding

import (
	"fmt"

	reins "github.com/aryehlev/reins/bindings/go"
)

// Controller names of the built-in coding controllers, and the context builder.
const (
	RepairController = "coding.repair"
	ReviewController = "coding.review"
	RepoBuilder      = "coding.repo"
	// CheckTool is the built-in tool a check name resolves to when no tool has its name.
	CheckTool = "check"
)

// Option is an option of Repair or Review. Each names the controllers it applies to; giving
// one to the other controller is an error the agent reports.
type Option struct {
	member string
	repair bool
	review bool
	apply  func(*settings)
}

type settings struct {
	members map[string]any
	role    string
	checks  []check
	err     error
}

type check struct {
	evidence string
	tool     string
	args     map[string]any
	explicit bool
}

func (c check) value() any {
	if !c.explicit {
		return c.evidence
	}
	args := c.args
	if args == nil {
		args = map[string]any{}
	}
	return map[string]any{"evidence": c.evidence, "tool": c.tool, "args": args}
}

func set(member string, repair, review bool, value any) Option {
	return Option{member: member, repair: repair, review: review, apply: func(s *settings) {
		s.members[member] = value
	}}
}

// ModelRole is the model role the loop asks (option model): "coder" for Repair and
// "reviewer" for Review by default. reins.Config.Model is bound to it.
func ModelRole(role string) Option {
	return Option{member: "model", repair: true, review: true, apply: func(s *settings) {
		s.members["model"] = role
		s.role = role
	}}
}

// System replaces the default system prompt.
func System(text string) Option { return set("system", true, true, text) }

// Instructions are appended to the system prompt, after a blank line.
func Instructions(text string) Option { return set("instructions", true, true, text) }

// OfferTools are the tools offered to the model (option tools). Each must be a tool of the
// run.
func OfferTools(names ...string) Option {
	return set("tools", true, true, append([]string{}, names...))
}

// MaxTurns bounds the model turns (per attempt for Repair, in all for Review).
func MaxTurns(n int) Option { return set("max_turns", true, true, n) }

// MaxToolResultBytes caps one tool result in the history.
func MaxToolResultBytes(n int) Option { return set("max_tool_result_bytes", true, true, n) }

// MaxHistoryBytes caps the conversation.
func MaxHistoryBytes(n int) Option { return set("max_history_bytes", true, true, n) }

// MaxTokens is max_tokens of every model call.
func MaxTokens(n int) Option { return set("max_tokens", true, true, n) }

// ModelOptions are sent as options of every chat request for provider (option
// model_options, one member per provider); several calls add providers.
func ModelOptions(provider string, options map[string]any) Option {
	return Option{member: "model_options", repair: true, review: true, apply: func(s *settings) {
		all, _ := s.members["model_options"].(map[string]any)
		if all == nil {
			all = map[string]any{}
			s.members["model_options"] = all
		}
		all[provider] = options
	}}
}

// MaxRepairs is the number of repair attempts after the first (Repair only).
func MaxRepairs(n int) Option { return set("max_repairs", true, false, n) }

// Baseline runs the checks once before the first model call (Repair only; default: true when
// there are checks).
func Baseline(on bool) Option { return set("baseline", true, false, on) }

// MaxDenials is the number of denied tool calls after which the loop stops blocked (Repair
// only).
func MaxDenials(n int) Option { return set("max_denials", true, false, n) }

// Checks are evidence names the loop produces after each attempt (Repair only): a name n runs
// the tool n with {} when the run has a tool n (other than check), else the tool check with
// {"name": n}.
func Checks(names ...string) Option {
	return Option{member: "checks", repair: true, apply: func(s *settings) {
		for _, name := range names {
			s.addCheck(check{evidence: name})
		}
	}}
}

// CheckCall is a check that calls tool with args and expects the evidence named evidence to
// pass (Repair only).
func CheckCall(evidence, tool string, args map[string]any) Option {
	return Option{member: "checks", repair: true, apply: func(s *settings) {
		s.addCheck(check{evidence: evidence, tool: tool, args: args, explicit: true})
	}}
}

// MaxCorrections is the number of rounds in which findings with invalid locations go back to
// the model (Review only).
func MaxCorrections(n int) Option { return set("max_corrections", false, true, n) }

// AllowEffects are effect classes besides fs.read that offered tools may declare (Review
// only; unsafe for a reviewer meant to be read-only).
func AllowEffects(effects ...string) Option {
	return set("allow_effects", false, true, append([]string{}, effects...))
}

// addCheck adds a check unless one with its evidence name is there, as Repair::check does.
func (s *settings) addCheck(c check) {
	for _, known := range s.checks {
		if known.evidence == c.evidence {
			return
		}
	}
	s.checks = append(s.checks, c)
}

func build(controller string, repair bool, opts []Option) *settings {
	s := &settings{members: map[string]any{}}
	for _, opt := range opts {
		if opt.apply == nil {
			s.err = refused("coding: a zero Option given to %s", controller)
			continue
		}
		if (repair && !opt.repair) || (!repair && !opt.review) {
			if s.err == nil {
				s.err = refused("coding: %s is not an option of %s", opt.member, controller)
			}
			continue
		}
		opt.apply(s)
	}
	return s
}

// Repair is the default coding loop (coding.repair) as an agent's loop. When the agent's
// configuration is composed it mirrors the Rust Repair::configure: every name of the
// verification gate whose check tool is a tool of the run becomes a check of the loop, every
// tool the loop offers or checks with must be a tool of the run, and the evidence names of the
// checks join the gate.
func Repair(opts ...Option) reins.Loop {
	s := build(RepairController, true, opts)
	role := s.role
	if role == "" {
		role = "coder"
	}
	return reins.Loop{
		Controller: reins.Builtin(RepairController, nil),
		ModelRole:  role,
		Prepare: func(config *reins.RunConfig) error {
			if s.err != nil {
				return s.err
			}
			known := map[string]bool{}
			for _, name := range config.Tools {
				known[name] = true
			}
			checks := append([]check(nil), s.checks...)
			local := &settings{checks: checks}
			if config.Verify != nil {
				for _, name := range config.Verify.Require {
					c := check{evidence: name}
					if known[c.resolvedTool(known)] {
						local.addCheck(c)
					}
				}
			}
			if err := usesKnownTools(s.members, local.checks, known); err != nil {
				return err
			}
			options := copyMembers(s.members)
			if len(local.checks) > 0 {
				values := make([]any, len(local.checks))
				for i, c := range local.checks {
					values[i] = c.value()
				}
				if options == nil {
					// copyMembers returns nil when no option other than the checks was given.
					options = map[string]any{}
				}
				options["checks"] = values
				if config.Verify == nil {
					config.Verify = &reins.Verify{}
				} else {
					config.Verify = &reins.Verify{Require: append([]string(nil), config.Verify.Require...)}
				}
				for _, c := range local.checks {
					if !contains(config.Verify.Require, c.evidence) {
						config.Verify.Require = append(config.Verify.Require, c.evidence)
					}
				}
			}
			config.Controller = reins.Builtin(RepairController, options)
			return nil
		},
	}
}

// Review is the read-only reviewer (coding.review) as an agent's loop. Every tool it offers
// must be a tool of the run.
func Review(opts ...Option) reins.Loop {
	s := build(ReviewController, false, opts)
	role := s.role
	if role == "" {
		role = "reviewer"
	}
	return reins.Loop{
		Controller: reins.Builtin(ReviewController, nil),
		ModelRole:  role,
		Prepare: func(config *reins.RunConfig) error {
			if s.err != nil {
				return s.err
			}
			known := map[string]bool{}
			for _, name := range config.Tools {
				known[name] = true
			}
			if err := usesKnownTools(s.members, nil, known); err != nil {
				return err
			}
			config.Controller = reins.Builtin(ReviewController, copyMembers(s.members))
			return nil
		},
	}
}

func (c check) resolvedTool(known map[string]bool) string {
	if c.explicit {
		return c.tool
	}
	if c.evidence != CheckTool && known[c.evidence] {
		return c.evidence
	}
	return CheckTool
}

func usesKnownTools(members map[string]any, checks []check, known map[string]bool) error {
	var used []string
	if offered, ok := members["tools"].([]string); ok {
		used = append(used, offered...)
	}
	for _, c := range checks {
		used = append(used, c.resolvedTool(known))
	}
	for _, name := range used {
		if !known[name] {
			return refused("coding: the loop uses the tool %s, which the agent configuration does not have", name)
		}
	}
	return nil
}

func copyMembers(members map[string]any) map[string]any {
	if len(members) == 0 {
		return nil
	}
	copied := make(map[string]any, len(members))
	for name, value := range members {
		if all, ok := value.(map[string]any); ok && name == "model_options" {
			inner := make(map[string]any, len(all))
			for provider, options := range all {
				inner[provider] = options
			}
			value = inner
		}
		copied[name] = value
	}
	return copied
}

func contains(names []string, name string) bool {
	for _, have := range names {
		if have == name {
			return true
		}
	}
	return false
}

// Require is the verification gate: the run completes only with passing evidence of each
// name. With Repair, a name whose check tool is a tool of the run also becomes a check of the
// loop.
func Require(names ...string) *reins.Verify {
	return &reins.Verify{Require: append([]string(nil), names...)}
}

// RepoOption is an option of the repository context builder (context.options.repo_context).
type RepoOption struct {
	member string
	value  any
}

// MaxEntries bounds the entries of the repository map.
func MaxEntries(n int) RepoOption { return RepoOption{"max_entries", n} }

// MaxMapBytes bounds the size of the repository map.
func MaxMapBytes(n int) RepoOption { return RepoOption{"max_map_bytes", n} }

// MaxRuleBytes bounds the size of each rules file.
func MaxRuleBytes(n int) RepoOption { return RepoOption{"max_rule_bytes", n} }

// Rules are the project rules files read, in order (default AGENTS.md, CLAUDE.md,
// .reins/rules.md).
func Rules(paths ...string) RepoOption {
	return RepoOption{"rules", append([]string{}, paths...)}
}

// RepoContext selects the context builder coding.repo: a map of the repository and its rules
// files in the system prompt of every chat request.
func RepoContext(opts ...RepoOption) *reins.ContextSettings {
	settings := &reins.ContextSettings{Builder: RepoBuilder}
	if len(opts) == 0 {
		return settings
	}
	members := map[string]any{}
	for _, opt := range opts {
		if opt.member != "" {
			members[opt.member] = opt.value
		}
	}
	settings.Options = map[string]any{"repo_context": members}
	return settings
}

// refused is how a loop refuses its options or the agent's configuration: a *reins.Error with
// validation_failed, as the agent's own composition errors are.
func refused(format string, args ...any) *reins.Error {
	return &reins.Error{Code: reins.CodeValidationFailed, Message: fmt.Sprintf(format, args...)}
}
