# Release tests

The plan's section 6 names the tests a release must pass:

> Run without a terminal, presentation dependency or interactive input. Test hosts that authorize
> automatically, defer a request and deny every write. Interrupt at each persistence boundary. Test duplicate
> approvals, modified files, expired requests, unavailable isolation, unknown command outcomes and cancelled
> model streams. Test malformed messages, mixed language implementations, Unicode, large outputs and version
> mismatch. Publish the tested transport and capability matrix for each package.

This page maps each of these release tests to the tests that cover it in each package, per transport where
the transport matters. It also lists where coverage is missing, with the reason, and says where the exit
test of weeks 9–12 and that of child runs are proven, and which tests prove the additions of step 8, phase 4
(including the wire recordings of the model APIs). The tested transport and capability matrix of the bindings is
[`conformance/MATRIX.md`](../conformance/MATRIX.md). The four runners regenerate it, and
`python3 conformance/tools/matrix.py --check` fails when it is out of date.

Every test named here runs in the pre-release checklist of [releasing.md](releasing.md#3-pre-release-checklist),
without a terminal, network access, API keys or interactive input, and in CI. The live tests are the only exception.
CI has Linux, Windows and macOS; [Gaps](#gaps) lists what does not run on each. `tests/release_page.rs` checks that
every test named here exists.

## How to read the tables

* A test is written `file::name`, with the file relative to the repository root. For the TypeScript
  binding, the name is the quoted string of its `test(...)`.
* A **conformance row** is a scenario of [`conformance/scenarios/`](../conformance/scenarios). Four runners
  play it, each through its own package:
  * `rust`: the `reins-runtime` binary, driven by a `reins-protocol` host;
  * `go`: the Go binding;
  * `python`: the Python binding;
  * `typescript`: the TypeScript binding.

  Each runner plays the scenario twice: over the scenario's own transport (`pipes`, or `attach` for a fake
  runtime) and over HTTP (protocol section 11). The transports are given after the name, for example
  `resolve-expired` (pipes, http). The verdicts are in `conformance/MATRIX.md`.
* "Transport" tells where a test runs:
  * in-process (a library call);
  * pipes (JSON Lines on standard input and output);
  * http.
* "(new)" marks a test added in step 7 to fill a hole this audit found.
* `n/a` means the release test cannot apply to the package, and says why. A gap is coverage that could
  apply but is missing; the [Gaps](#gaps) section lists every one.

## Packages

| Short name | Package |
|---|---|
| protocol | `protocol/`: schemas, fixtures, `protocol/tools/validate.py`, the `reins-protocol` crate |
| core | `core/`: the `reins-core` engine |
| models | `adapters/models/`: `reins-models` |
| tools | `adapters/tools/`: `reins-tools` |
| sqlite | `adapters/sqlite/`: `reins-sqlite` |
| mcp | `adapters/mcp/`: `reins-mcp` |
| lsp | `adapters/lsp/`: `reins-lsp` |
| coding | `coding/`: `reins-coding` |
| runtime | `runtime/`: `reins-runtime`, the binary and its HTTP transport |
| go | `bindings/go/` |
| python | `bindings/python/`: `reins` and `reins.worker` |
| typescript | `bindings/typescript/`: `reins` and `reins/worker` |
| conformance | `conformance/`: played by all four runners |
| harness_demo | `examples/harness_demo/`: the plan's working example, an in-memory prototype in Python |
| port | `examples/port/`: a Go host, a Python parity worker and Rust output |
| raw | `examples/raw/`: Ruby workers and a POSIX shell host, written from the specification alone |

## Overview

`✓` means covered, with the tests in the section of that release test. `n/a` means the release test does not
apply, with the reason in the section. `part` means covered except for a limit named under
[Gaps](#gaps).

| Release test | protocol | core | models | tools | sqlite | mcp | lsp | coding | runtime | go | python | typescript | conformance | harness_demo | port | raw |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| [Run without a terminal](#run-without-a-terminal) | n/a | ✓ | ✓ | ✓ | n/a | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | n/a | ✓ | ✓ | ✓ |
| [Hosts that authorize automatically](#hosts-that-authorize-automatically) | ✓ | ✓ | n/a | ✓ | n/a | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | n/a |
| [Hosts that defer](#hosts-that-defer) | ✓ | ✓ | n/a | ✓ | n/a | n/a | n/a | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
| [Hosts that deny every write](#hosts-that-deny-every-write) | n/a | ✓ | n/a | ✓ | n/a | ✓ | n/a | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
| [Interruption at each persistence boundary](#interruption-at-each-persistence-boundary) | n/a | ✓ | n/a | ✓ | ✓ | n/a | n/a | ✓ | part | part | part | part | part | n/a | part | n/a |
| [Duplicate approvals](#duplicate-approvals) | ✓ | ✓ | n/a | n/a | ✓ | n/a | n/a | n/a | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | n/a |
| [Modified files](#modified-files) | ✓ | ✓ | n/a | ✓ | n/a | n/a | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
| [Expired requests](#expired-requests) | ✓ | ✓ | n/a | n/a | n/a | n/a | n/a | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | n/a | n/a |
| [Unavailable isolation](#unavailable-isolation) | ✓ | ✓ | n/a | ✓ | n/a | n/a | n/a | n/a | ✓ | ✓ | ✓ | ✓ | ✓ | n/a | n/a | n/a |
| [Unknown command outcomes](#unknown-command-outcomes) | ✓ | ✓ | n/a | ✓ | n/a | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | n/a | n/a | n/a |
| [Cancelled model streams](#cancelled-model-streams) | n/a | ✓ | ✓ | n/a | n/a | n/a | n/a | n/a | ✓ | ✓ | ✓ | ✓ | ✓ | n/a | ✓ | ✓ |
| [Malformed messages](#malformed-messages) | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
| [Mixed-language implementations](#mixed-language-implementations) | ✓ | n/a | n/a | n/a | n/a | ✓ | ✓ | n/a | ✓ | ✓ | ✓ | ✓ | ✓ | n/a | ✓ | ✓ |
| [Unicode](#unicode) | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
| [Large outputs](#large-outputs) | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | n/a | ✓ | ✓ |
| [Version mismatch](#version-mismatch) | ✓ | n/a | n/a | n/a | ✓ | ✓ | n/a | n/a | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ | n/a | ✓ |

## Run without a terminal

The release test covers three things: no terminal, no presentation dependency and no interactive input.

**Presentation dependencies.** The Rust crates depend on no terminal or presentation crate. Both checks below
print nothing:

```sh
cargo tree --workspace -e normal --prefix none | sort -u \
  | grep -iE '^(crossterm|termion|termcolor|console|indicatif|atty|is-terminal|anstream|colored|ratatui|dialoguer|rustyline|clap|env_logger) '
```

The Python package has `dependencies = []`. The TypeScript package has no `dependencies`. The Go module
requires nothing.

| Package | Tests | Transport |
|---|---|---|
| core | `core/tests/week1.rs::a_host_starts_a_task_and_receives_a_structured_result`: the week-1 exit test, with no interactive I/O | in-process |
| models | `adapters/models/tests/anthropic.rs::missing_credentials_name_the_variable`, `adapters/models/tests/openai.rs::configuration_and_credential_errors`: a missing key is an error that names the variable, never a prompt | in-process |
| tools | `adapters/tools/tests/commands.rs::a_command_gets_its_arguments_directory_and_environment` (every platform), `adapters/tools/tests/exec.rs::runs_argv_and_reports_how_it_ended` and `::timeouts_kill_the_whole_process_group`: commands run with standard input from `/dev/null`, in their own process group | in-process |
| mcp | `adapters/mcp/tests/client.rs::the_program_gets_its_arguments_verbatim_and_only_the_baseline_environment`: a server gets pipes and the baseline environment only | pipes |
| lsp | `adapters/lsp/tests/servers.rs::a_server_has_its_directories_and_its_variables`: a server gets pipes, the baseline environment and what is configured for it, nothing else | pipes |
| coding | `coding/tests/exit.rs::the_loop_fixes_a_failing_test_after_one_repair`: the loop needs only its events and reads nothing else | in-process |
| runtime | `runtime/tests/binary.rs::the_binary_needs_no_terminal_and_no_environment` (new). In a new session (`setsid`, no controlling terminal, `tty_nr` 0) and with an empty environment, the binary serves a host on its pipes and writes nothing else. Also `::the_binary_serves_one_host_on_standard_input_and_output` | pipes |
| go | `bindings/go/headless_test.go::TestAHostProgramRunsWithoutATerminalOrInput` (new). A host program in a new session, with standard input at end of file and an environment holding only the runtime's path, answers an approval through the API and prints the structured result | pipes |
| python | `bindings/python/tests/test_client.py::test_a_host_program_runs_without_a_terminal_or_input` (new): the same host program; `/dev/tty` cannot be opened. Workers: `bindings/python/tests/test_worker.py::test_a_worker_exits_at_end_of_input_once_its_threads_stop` | pipes |
| typescript | `bindings/typescript/test/client.test.ts::"a host program runs without a terminal or input"` (new): the same host program. Workers: `bindings/typescript/test/worker.test.ts::"the worker process protects standard output and exits at the end of its input"` | pipes |
| harness_demo | `examples/harness_demo/tests/test_example.py::test_the_example_runs_in_a_process_without_a_terminal`, `::test_nothing_is_read_from_a_terminal_and_nothing_is_printed` | in-process |
| port | `examples/port/exit_test.go::TestResumeInAnotherProcess`: two host processes, with approvals answered by the program | pipes |
| raw | `examples/raw/test_raw.py::test_http_run_with_remote_ruby_workers_and_host_sh`: `examples/raw/sh/host.sh` is a non-interactive shell script; `::test_host_sh_refuses_tokens_on_the_command_line_and_reports_transport_failures` | http |
| protocol, sqlite | n/a: libraries with no process I/O | |
| conformance | n/a: the scenarios start the runtime on pipes or HTTP; no scenario has a terminal to remove | |

## Hosts that authorize automatically

| Package | Tests | Transport |
|---|---|---|
| protocol | Policy messages: `protocol/fixtures/valid/adapter/PolicyQuery/*` and `valid/adapter/PolicyDecision/*`, checked by `protocol/tests/fixtures.rs::every_valid_fixture_validates_deserializes_and_round_trips` | — |
| core | `core/tests/permissions.rs::a_host_that_authorizes_automatically_runs_every_call_without_a_request` | in-process |
| tools | `adapters/tools/tests/exit.rs::a_failing_test_is_fixed_in_a_disposable_workspace_and_verified` | in-process |
| mcp | `runtime/tests/mcp_adversarial.rs::a_tool_of_undeclared_effects_runs_only_when_the_host_allows_it_explicitly`, `adapters/mcp/tests/engine.rs::configured_effects_are_what_policy_reasons_about` | pipes |
| lsp | `adapters/lsp/tests/servers.rs::an_agent_sees_what_its_patch_changed`: a run asks, patches a file and asks again | pipes |
| coding | `coding/tests/adversarial.rs::a_host_that_authorizes_everything_gets_a_verified_fix` | in-process |
| runtime | `runtime/tests/host_served.rs::host_tools_and_policies_round_trip`; the `rust` runner's conformance rows below | pipes, http |
| go | `bindings/go/run_test.go::TestAScriptControllerWithHostToolsModelsAndPolicy`; conformance rows | pipes, http |
| python | `bindings/python/tests/test_run.py::test_a_script_controller_with_host_tools_models_and_policy`; conformance rows | pipes, http |
| typescript | `bindings/typescript/test/served.test.ts::"a script controller with host tools, models and a policy"`; conformance rows | pipes, http |
| conformance | `permissions-host-allows` (pipes; host policy). `permissions-static-allows` (pipes, http; new) | pipes, http |
| harness_demo | `examples/harness_demo/tests/test_host.py::test_the_policy_lets_model_calls_through_and_defers_check_patch` | in-process |
| port | `examples/port/harness/adversarial_test.go::TestApproveCrateEditsOnlyAllowsTheCrate`, `examples/port/harness/harness_test.go::TestPortsThePackage` | pipes |
| models, sqlite | n/a: neither takes part in authorization | |
| raw | n/a: the raw host defers writes and answers them (next row), so no call is authorized automatically | |

## Hosts that defer

| Package | Tests | Transport |
|---|---|---|
| protocol | `protocol/tests/plan_examples.rs::the_approval_event_is_a_valid_typed_event`, fixtures `valid/events/ApprovalRequested/*` | — |
| core | `core/tests/permissions.rs::a_host_that_defers_writes_gets_a_bound_request_with_its_deadline`, `core/tests/approvals.rs::an_approval_is_resolved_by_a_new_engine_and_the_tool_runs_once` | in-process |
| tools | `adapters/tools/tests/exit.rs::a_deferred_patch_is_bound_to_base_hashes_and_a_host_denial_changes_nothing` | in-process |
| coding | `coding/tests/adversarial.rs::a_host_that_defers_then_denies_changes_nothing`, `coding/tests/exit.rs::an_approval_answered_after_a_restart_applies_the_patch_once` | in-process |
| runtime | `runtime/tests/remote_workers.rs::path_args_give_a_remote_tool_the_paths_policy_and_approvals_are_bound_to`, `runtime/tests/http_process.rs::an_http_client_resolves_an_approval_after_the_runtime_was_killed_and_restarted` | pipes, http |
| go | `bindings/go/run_test.go::TestPathArgsBindAServedToolsPaths`, `bindings/go/headless_test.go::TestAHostProgramRunsWithoutATerminalOrInput`; conformance rows | pipes, http |
| python | `bindings/python/tests/test_run.py::test_path_args_bind_a_served_tools_paths`; conformance rows | pipes, http |
| typescript | `bindings/typescript/test/served.test.ts::"path_args bind a served tool's paths"`; conformance rows | pipes, http |
| conformance | `permissions-host-defers` (pipes). `permissions-static-defers` (pipes, http; new; rules by effect class and path). `resolve-allow`, `resolve-deny`, `resolve-deny-reason`, `resolve-input-value` (pipes, http) | pipes, http |
| harness_demo | `examples/harness_demo/tests/test_host.py::test_only_the_exact_path_of_the_rule_is_deferred`, `::test_the_pending_request_says_exactly_what_would_run` | in-process |
| port | `examples/port/exit_test.go::TestResumeInAnotherProcess` | pipes |
| raw | `examples/raw/test_raw.py::test_http_run_with_remote_ruby_workers_and_host_sh` and `::test_stdio_run_with_ruby_workers`: a `paths` rule defers `file.write` of `*.rb`; the approvals carry `["greet.rb"]` | pipes, http |
| models, sqlite, mcp, lsp | n/a: they never ask a host. An MCP or language server tool is deferred like any tool (core) | |

## Hosts that deny every write

| Package | Tests | Transport |
|---|---|---|
| core | `core/tests/permissions.rs::a_host_that_denies_every_write_leaves_the_workspace_untouched`, `core/tests/permissions.rs::grants_are_checked_before_the_host_is_asked`, `core/tests/approvals.rs::a_denied_call_never_runs_and_its_identical_repetition_is_denied_without_asking` | in-process |
| tools | `adapters/tools/tests/exit.rs::a_denied_patch_changes_nothing` | in-process |
| mcp | `adapters/mcp/tests/engine.rs::a_tool_without_configured_effects_needs_every_grant_and_an_explicit_policy` | in-process |
| coding | `coding/tests/exit.rs::a_host_that_denies_every_patch_changes_nothing`, `coding/tests/adversarial.rs::a_policy_that_denies_every_write_blocks_the_loop_and_changes_nothing`, `coding/tests/review.rs::a_reviewer_allowed_to_write_is_still_stopped_by_the_grants` | in-process |
| runtime | `runtime/tests/replay.rs::repair_denied`; conformance rows | pipes, http |
| go, python, typescript | conformance rows; `TestPathArgsBindAServedToolsPaths` and its Python and TypeScript twins also deny | pipes, http |
| conformance | `permissions-host-denies-writes` (pipes). `permissions-static-denies-writes` (pipes, http; new): reads run, a patch and a new file are denied, the repetition is denied as `previous`, and no file changes. `permissions-grants` (pipes), `permissions-static-grants` (pipes, http; new) | pipes, http |
| harness_demo | `examples/harness_demo/tests/test_host.py::test_a_host_that_denies_everything_gets_a_typed_failure_and_nothing_ran`, `::test_a_denial_is_final_for_the_same_action_in_the_same_run` | in-process |
| port | `examples/port/harness/harness_test.go::TestBlocksWhenThePatchIsDenied` | pipes |
| protocol | n/a: a denial is an ordinary `PolicyDecision` (fixtures of the row above) | |
| models, sqlite | n/a: neither takes part in authorization | |
| lsp | n/a: its tools change no file | |
| raw | `examples/raw/test_raw.py::test_stdio_run_with_ruby_workers` (a run whose write the host denies fails `blocked` with the denial as its cause) and `::test_http_run_with_remote_ruby_workers_and_host_sh` (`host.sh deny`, the same over HTTP) | pipes, http |

## Interruption at each persistence boundary

The engine and the SQLite store are injected with a fault at **every** store write, as an error and as a
crash, and recovery is checked after each one. The runtime, the bindings and the examples kill or close
real processes at chosen points. Since step 8, phase 3, the matrices also cover trees of child runs: a
fault at every write of a spawn, an admission, a child's end, a join and a cascade, then recovery of the
whole tree. See [Gaps](#gaps).

| Package | Tests | Transport |
|---|---|---|
| core | `core/tests/crash_matrix.rs::a_fault_at_every_single_write_changes_nothing_but_the_log` (since step 8, phase 2, also with marks created with the run and a discarded fork), `::a_recovery_that_is_itself_interrupted_changes_nothing_either`, `core/tests/recovery.rs::a_fresh_engine_finishes_the_run_after_a_fault_at_every_persistence_boundary`, `core/tests/races.rs::two_engines_resuming_a_waiting_run_at_once_still_apply_the_approval_once`, `core/tests/discards.rs::discarding_a_fork_marks_it_and_recovery_skips_it`; phase 3 (child runs): `core/tests/crash_matrix.rs::the_trees_survive_a_fault_at_every_write`, `::the_trees_survive_an_interrupted_recovery`, `core/tests/races.rs::two_engines_share_a_parent_and_its_children` (the engine that drives the parent dies while it waits for the join), `core/tests/children.rs::exit_test_on_memory_workspaces` | in-process |
| tools | `adapters/tools/tests/exit.rs::a_crash_at_any_write_never_applies_the_patch_twice`, `adapters/tools/tests/workspace.rs::workspaces_reopen_after_a_restart`; phase 2: `adapters/tools/tests/across_runs.rs::a_snapshot_interrupted_at_each_write_leaves_a_readable_state`, `::a_source_open_interrupted_at_each_write_reopens`, `adapters/tools/tests/retention.rs::a_discard_interrupted_at_each_write_finishes_when_repeated`, `::a_release_interrupted_at_each_write_finishes_later`, `::gc_interrupted_at_each_deletion_deletes_the_rest`; phase 3: `adapters/tools/tests/exit.rs::children_produce_checked_patches_and_the_controller_resolves_a_conflict` (the exit test of child runs, on directory workspaces) | in-process |
| sqlite | `adapters/sqlite/tests/crash_matrix.rs::a_fault_at_every_single_write_then_a_reopened_file_changes_nothing_but_the_log`, `::a_recovery_that_is_itself_interrupted_changes_nothing_either`, `::delete_run_and_reclaim_are_whole_or_absent_at_a_fault`, `adapters/sqlite/tests/adversarial.rs::a_process_killed_while_committing_leaves_every_commit_whole_or_absent`, `adapters/sqlite/tests/multiprocess.rs::a_run_waiting_for_approval_is_finished_by_another_process_once`, `adapters/sqlite/tests/owners.rs::a_lease_of_an_ended_process_is_taken_over_at_once`; phase 3 (child runs): `adapters/sqlite/tests/crash_matrix.rs::the_trees_survive_a_fault_at_every_write_of_a_file`, `::a_tree_whose_recovery_is_interrupted_survives_on_a_file`, `adapters/sqlite/tests/multiprocess.rs::a_killed_process_during_a_join_is_completed_by_another` | in-process, processes |
| coding | `coding/tests/crash.rs::a_failure_or_crash_at_any_write_gives_the_same_verified_fix` | in-process |
| runtime | `runtime/tests/recovery_takeover.rs::a_killed_runtime_s_run_is_taken_over_at_once`, `::the_takeover_completes_the_run_wherever_the_tool_step_was_killed` (phase 2), `runtime/tests/adversarial_process.rs::sigterm_during_tool_calls_stops_cleanly_and_the_next_process_takes_over`, `runtime/tests/http_process.rs::an_http_client_resolves_an_approval_after_the_runtime_was_killed_and_restarted`, `runtime/tests/lifecycle.rs::the_end_of_input_stops_the_workers_and_a_new_connection_recovers_the_run`, `runtime/tests/remote_workers.rs::leases_do_not_survive_a_restart_of_the_runtime`; phase 3: `runtime/src/retention.rs::a_tree_interrupted_before_its_root_is_finished_by_the_next_sweep`, `runtime/tests/adversarial_process.rs::a_worker_does_not_outlive_a_runtime_that_is_killed_nor_does_its_grandchild` (Linux; a killed runtime leaves no worker acting on a workspace while another process recovers the run) | pipes, http |
| go | `bindings/go/recovery_test.go::TestResumeAfterTheOwnerWasKilled`, `::TestResumeOnAnotherProcessAfterClose`, `bindings/go/http_test.go::TestHTTPSubscriptionResumesAcrossARestart`; conformance rows | pipes, http |
| python | `bindings/python/tests/test_adversarial.py::test_the_runtime_killed_under_a_subscription_a_stream_and_the_sync_client`, `bindings/python/tests/test_http.py::test_a_subscription_resumes_across_a_restart`; conformance rows | pipes, http |
| typescript | `bindings/typescript/test/process.test.ts::"another process resumes a run after its owner was killed"`, `::"another process resumes a run after a clean close"`, `bindings/typescript/test/http.test.ts::"a subscription resumes across a restart"`; conformance rows | pipes, http |
| conformance | `recovery-kill-awaiting-approval`, `recovery-kill-during-tool`, `recovery-close-awaiting-input`, `recovery-kill-takeover`, `children-recovery-kill-during-join` (pipes, http; phase 3: the runtime is killed while a parent waits in its join, and a new process resumes it without creating a child twice), `http-subscribe-resume` (http) | pipes, http |
| port | `examples/port/exit_test.go::TestResumeInAnotherProcess`, `examples/port/exit_kill_test.go::TestKillTheHostAtOtherPoints` | pipes |
| protocol, models, mcp, lsp | n/a: they persist nothing (a server is started again, see `adapters/mcp/tests/adversarial.rs::the_tool_list_can_change_from_one_process_to_the_next` and `adapters/lsp/tests/servers.rs::a_server_that_exits_is_started_again`) | |
| harness_demo | n/a: an in-memory prototype with no store | |
| raw | n/a: the raw example uses the memory store; recovery is the runtime's (rows above) | |

## Duplicate approvals

| Package | Tests | Transport |
|---|---|---|
| protocol | `protocol/fixtures/valid/common/ErrorReply/*` and the `already_resolved` and `request_not_pending` rows of section 4.3, checked by `protocol/src/error.rs::registry_has_twenty_eight_codes_that_round_trip` | — |
| core | `core/tests/approvals.rs::duplicate_and_stale_answers_while_the_run_is_live`, `core/tests/races.rs::while_another_engine_executes_the_run_a_repeated_resolve_is_a_duplicate_and_a_signal_a_conflict`, `::resolve_in_one_engine_racing_with_cancel_in_another` | in-process |
| sqlite | `adapters/sqlite/tests/multiprocess.rs::a_run_waiting_for_approval_is_finished_by_another_process_once` | processes |
| runtime | `runtime/tests/http.rs::resolve_records_the_principal_and_refuses_another_identity_unless_trusted`, `runtime/tests/adversarial_served.rs::a_tool_reply_sent_twice_is_mismatched_and_the_tool_counts_once`; conformance rows | pipes, http |
| go, python, typescript | conformance rows | pipes, http |
| conformance | `resolve-duplicate-stale` (pipes, http): the same response again gives `already_resolved`, a different one `request_not_pending`. `http-status-codes` (pipes, http) | pipes, http |
| harness_demo | `examples/harness_demo/tests/test_host.py::test_a_duplicate_response_is_rejected_and_runs_nothing_twice`, `::test_a_stale_response_is_rejected_after_the_run_has_ended` | in-process |
| port | `examples/port/exit_test.go::TestResumeInAnotherProcess`: a second resolve gets `already_resolved` | pipes |
| models, tools, mcp, lsp, coding | n/a: they never resolve a request (the engine does; the coding loop only sees the outcome) | |
| raw | n/a: `examples/raw/sh/host.sh` answers each request once; duplicates over HTTP are in `resolve-duplicate-stale` | |

## Modified files

| Package | Tests | Transport |
|---|---|---|
| protocol | `protocol/fixtures/valid/events/ApprovalInvalidated/*`, `protocol/src/common.rs::base_hashes_keep_null` | — |
| core | `core/tests/approvals.rs::a_file_that_changed_before_the_allow_arrives_invalidates_the_approval`, `::a_file_that_changed_after_the_allow_stops_the_execution`, `core/tests/permissions.rs::a_file_changed_and_changed_back_keeps_the_approval`, `::an_approved_patch_is_bound_to_its_files_not_to_the_rest_of_the_workspace`, `::an_approval_without_base_hashes_is_bound_to_the_workspace_revision` | in-process |
| tools | `adapters/tools/tests/exit.rs::an_approval_is_invalidated_when_the_file_changed_meanwhile`, `adapters/tools/tests/workspace.rs::changes_check_base_hashes_and_change_nothing_when_stale`, `adapters/tools/tests/tools.rs::write_checks_the_base_hash_and_reconciles` | in-process |
| lsp | An answer is about the files as they are when it is asked for: `adapters/lsp/tests/servers.rs::every_server_knows_every_change`, `::an_answer_is_about_one_revision`, `::a_change_that_was_undone_while_the_server_started_is_told`; with the real servers `adapters/lsp/tests/real.rs::every_change_is_in_the_next_answer`, `::a_broken_caller_is_found` | pipes |
| coding | `coding/tests/adversarial.rs::an_invalidated_approval_reaches_the_model_as_a_tool_error`, `::a_stale_revision_from_a_write_reaches_the_model_and_the_loop_recovers` | in-process |
| runtime, go, python, typescript | conformance rows | pipes, http |
| conformance | `resolve-modified-file` (pipes, http; new). Another run writes the file a pending patch is bound to. The late allow gets `request_not_pending` with `data.state` `invalidated`, `approval.invalidated` names the path, and the patch never runs | pipes, http |
| harness_demo | `examples/harness_demo/tests/test_host.py::test_an_approval_is_void_when_the_files_it_was_bound_to_changed` | in-process |
| port | `examples/port/harness/apply_test.go::TestApplyRefusesAStaleBase` | in-process |
| models, sqlite, mcp | n/a: they hold no files | |
| raw | `examples/raw/test_raw.py::test_tool_worker_on_its_pipe`: a write against a stale base hash gets `stale_revision` and changes nothing | pipes |

## Expired requests

| Package | Tests | Transport |
|---|---|---|
| protocol | `protocol/fixtures/valid/events/ApprovalExpired/*`, `valid/events/InputExpired/*`, `protocol/fixtures/valid/controller/DecideRequest/input-error-expired.json` | — |
| core | `core/tests/approvals.rs::an_unanswered_approval_expires_at_its_deadline`, `::a_deadline_that_passed_while_no_engine_ran_is_applied_on_recovery`, `core/tests/permissions.rs::an_input_request_that_expires_while_no_engine_runs_expires_on_recovery`, `::a_host_policy_that_does_not_answer_denies_at_the_deadline` | in-process |
| coding | `coding/tests/adversarial.rs::an_expired_approval_reaches_the_model_as_a_tool_error` | in-process |
| runtime | `runtime/tests/host_served.rs::the_decide_deadline_closes_the_request_and_late_replies_change_nothing`, `runtime/tests/remote_workers.rs::an_expired_lease_goes_back_to_the_front_and_its_late_reply_changes_nothing`; conformance rows | pipes, http |
| go, python, typescript | conformance rows | pipes, http |
| conformance | `resolve-expired` (pipes, http): the deferred tool never runs, the controller receives `request_expired`, and a late resolve gets `request_not_pending` with `data.state` `expired` | pipes, http |
| harness_demo | `examples/harness_demo/tests/test_host.py::test_an_unanswered_request_expires_and_the_tool_never_runs` | in-process |
| models, tools, sqlite, mcp, lsp | n/a: requests and their deadlines belong to the engine | |
| port, raw | n/a: their hosts answer at once; expiry is covered by the conformance row for every binding | |

## Unavailable isolation

| Package | Tests | Transport |
|---|---|---|
| protocol | `protocol/fixtures/invalid/common/ToolSpec/unknown-isolation.json`, `protocol/src/common.rs::workspace_kinds` | — |
| core | `core/tests/permissions.rs::a_tool_that_needs_isolation_this_engine_lacks_never_runs`, `::an_approval_resolved_on_an_engine_without_the_isolation_does_not_run_the_tool`; phase 3 (P2): `::a_tool_that_is_not_contained_is_disabled_with_reason_not_contained`, `::machine_reason_is_kept_for_unavailable_levels`, `::a_start_with_an_unavailable_workspace_kind_says_workspace` | in-process |
| tools | `adapters/tools/tests/exec.rs::without_a_launcher_the_sandbox_is_unavailable`, `adapters/tools/tests/workspace.rs::other_kinds_and_bad_specs_are_refused`; phase 3 (P2, Linux): `adapters/tools/tests/sandbox.rs::the_probe_fails_closed_when_a_mount_fails`, `::a_failing_unshare_means_no_sandbox`, `::executor_tools_are_contained_at_the_probed_levels`, and the tests of what the sandbox withholds (`sandbox_cannot_write_outside_the_workspace`, `sandbox_hides_home`, `sandbox_has_no_network`, `sandbox_hides_the_runtime_sockets`, `sandbox_kills_everything_on_exit`, `sandbox_drops_every_privilege`) | in-process |
| runtime | phase 3 (S7, P2): `runtime/tests/host_served.rs::refused_peer_claims_disable_host_tools_that_declare_isolation`, `runtime/tests/remote_workers.rs::refused_peer_claims_disable_remote_tools_that_declare_isolation`, `runtime/tests/containment.rs::a_worker_is_restarted_into_the_sandbox_after_hello_and_remembered`, `::a_sandboxed_worker_writes_only_its_own_runs_workspaces`, `::a_sandboxed_worker_reaches_no_runtime_socket`, `::a_changed_hello_fails_the_worker_start`, `::limits_without_the_launcher_are_refused` (Linux); conformance rows | pipes, http |
| go, python, typescript | conformance rows | pipes, http |
| conformance | `permissions-isolation-unavailable` (pipes, http): `start` with a workspace kind the runtime lacks fails with `isolation_unavailable`, and nothing is created. `permissions-isolation-not-contained` (pipes, http; phase 3): with peer claims refused (`--isolation-claims refuse`), a host tool that declares `process` isolation fails with `isolation_unavailable` and reason `not_contained` before the policy is asked, and the host is never invoked | pipes, http |
| models, sqlite, mcp, lsp, coding | n/a: isolation is checked by the engine and the executor before their code runs | |
| harness_demo | n/a: the prototype has no executor | |
| port, raw | n/a: they use local and disposable workspaces, which are always available | |

## Unknown command outcomes

| Package | Tests | Transport |
|---|---|---|
| protocol | `protocol/fixtures/valid/events/ToolFailed/unknown-outcome.json` | — |
| core | `core/tests/recovery.rs::an_effect_whose_outcome_cannot_be_determined_reaches_the_controller_as_unknown_outcome`, `::an_idempotent_tool_is_executed_again`, `::an_effect_that_happened_before_the_crash_is_reconciled_as_applied`, `core/tests/adversarial.rs::a_reconciliation_that_panics_leaves_the_outcome_unknown` | in-process |
| tools | `adapters/tools/tests/exit.rs::a_crash_at_any_write_never_applies_the_patch_twice` (reconciled, never repeated); `adapters/tools/tests/exec.rs::runs_argv_and_reports_how_it_ended` | in-process |
| mcp | `adapters/mcp/tests/adversarial.rs::calls_in_flight_when_the_server_crashes_all_end`, `adapters/mcp/tests/client.rs::a_server_that_dies_during_a_call`, `runtime/tests/mcp_adversarial.rs::servers_that_crash_while_starting_or_in_a_call` | pipes |
| lsp | Its tools are idempotent, so a call that fails may be repeated: `adapters/lsp/tests/servers.rs::a_server_that_exits_is_started_again`, `::a_server_that_keeps_ending_is_left_alone`, `::a_stop_ends_the_calls_that_run` | pipes |
| coding | `coding/tests/loop.rs::every_kind_of_tool_error_becomes_an_error_result` | in-process |
| runtime | `runtime/tests/remote_workers.rs::a_worker_that_crashes_mid_lease_gets_idempotent_calls_again_and_others_fail_unknown`, `runtime/tests/workers.rs::an_exited_worker_is_restarted_and_calls_that_may_be_repeated_are_sent_again`, `runtime/tests/adversarial_process.rs::sigterm_during_tool_calls_stops_cleanly_and_the_next_process_takes_over` | pipes, http |
| go, python, typescript | conformance rows | pipes, http |
| conformance | `recovery-kill-during-tool` (pipes, http): the idempotent call runs again; the other is never repeated and the controller receives `unknown_outcome` | pipes, http |
| models, sqlite | n/a: a model call has no side effect to reconcile, and a store commit is whole or absent (sqlite row of the persistence test) | |
| harness_demo, port, raw | n/a: none of them crash a host with a call in flight (port kills hosts, but its calls are idempotent or reconciled) | |

## Cancelled model streams

| Package | Tests | Transport |
|---|---|---|
| core | `core/tests/control.rs::cancel_during_a_model_stream_closes_the_call_and_discards_what_comes_later`, `core/tests/streams.rs::an_elapsed_budget_that_runs_out_mid_stream_closes_the_call` | in-process |
| models | `adapters/models/tests/anthropic.rs::cancellation_mid_stream_closes_the_connection`, `::the_deadline_ends_a_hanging_stream`, `adapters/models/tests/openai.rs::cancellation_and_deadline` (local fake servers) | http (to a fake provider) |
| runtime | `runtime/src/peer.rs::a_dropped_call_is_closed_and_its_late_reply_discarded`, `runtime/tests/remote_workers.rs::renewals_keep_a_lease_and_tell_the_worker_of_a_cancellation`, `runtime/tests/workers.rs::deadlines_cancel_malformed_output_and_deltas_on_a_worker_connection` | pipes, http |
| go | `bindings/go/fake_test.go::TestDeltasStopWhenTheRequestIsCancelled`; conformance rows | attach, pipes, http |
| python | `bindings/python/tests/test_fake.py::test_deltas_stop_when_the_request_is_cancelled`; conformance rows | attach, pipes, http |
| typescript | `bindings/typescript/test/adversarial.test.ts::"killed under a subscription, a streamed model and a wait"`, `bindings/typescript/test/worker.test.ts::"cancel aborts the handler and nothing is sent; a deadline ends it with deadline_exceeded"`; conformance rows | pipes, http |
| conformance | `cancel-model-call` (pipes, http): the call in flight receives a cancel notification, no further decide request is sent, and `run.cancelled` is the last event | pipes, http |
| port | `examples/port/harness/worker_test.go::TestParityWorkerCancelAndDeadline` | pipes |
| raw | `examples/raw/test_raw.py::test_a_cancelled_model_stream_stops_on_its_pipe` (new): a cancel in the middle of the Ruby model worker's stream stops its deltas, the call is never answered, and the worker serves the next call | pipes |
| protocol | n/a: the `cancel` notification is a fixture like any other (Malformed and Unicode rows) | |
| tools, sqlite, mcp, lsp | n/a: they stream no model output | |
| coding | n/a: the loop is a controller and never holds a model stream; the engine cancels it (core row) | |
| harness_demo | n/a: its scripted provider does not stream | |

## Malformed messages

| Package | Tests | Transport |
|---|---|---|
| protocol | `protocol/tests/fixtures.rs::every_invalid_fixture_is_rejected_by_the_validator`, `::decode_reports_invalid_fixtures_with_the_right_code`, `::unknown_members_are_refused`, `protocol/src/codec.rs::duplicate_members_are_found_at_any_depth`, `::the_disposition_follows_the_class`, `::a_text_nests_128_levels_and_no_more` (new); `python3 protocol/tools/validate.py` (393 invalid fixtures, 12 malformed lines) | — |
| core | `core/src/wire.rs::invalid_messages_are_recorded`, `core/tests/adversarial.rs::arguments_that_fail_a_schema_too_costly_to_explain_are_refused_at_once`, `core/tests/control.rs::actions_and_members_beyond_the_negotiated_capabilities_are_rejected` | in-process |
| models | `adapters/models/tests/anthropic.rs::malformed_streams_fail`, `adapters/models/tests/openai.rs::stream_endings`, `adapters/models/tests/sse.rs::an_event_cut_off_mid_line_is_dropped`, `adapters/models/src/sse.rs::byte_order_mark_and_invalid_utf8` | http (to a fake provider) |
| tools | `adapters/tools/tests/exec.rs::malformed_commands_and_missing_programs`, `adapters/tools/tests/vdiff.rs::the_host_helper_refuses_what_it_cannot_verify` | in-process |
| sqlite | `adapters/sqlite/tests/store.rs::an_unreadable_row_is_reported_not_trusted`, `adapters/sqlite/tests/adversarial.rs::truncated_files_are_refused_as_damaged`, `::overwritten_pages_never_pass_for_data` | in-process |
| mcp | `adapters/mcp/tests/adversarial.rs::lines_too_long_too_deep_or_not_utf8_end_the_connection`, `::answers_with_wrong_or_repeated_ids_reach_no_other_call`, `adapters/mcp/src/jsonrpc.rs::what_is_not_json_rpc_is_a_fault` | pipes |
| lsp | `adapters/lsp/tests/servers.rs::a_server_that_breaks_the_protocol_is_stopped` (a bad header, a message over the limit, one nested too deeply), `adapters/lsp/src/frame.rs::anything_else_is_an_error`, `adapters/lsp/src/connection.rs::what_is_not_a_message_ends_the_reading` | pipes |
| coding | `coding/tests/loop.rs::a_model_output_that_is_not_canonical_fails_validation`, `coding/tests/adversarial.rs::arguments_that_are_not_objects_fail_the_run_without_dispatching`, `coding/tests/adversarial_review.rs::every_way_to_break_the_submission_schema_is_corrected_then_fails` | in-process |
| runtime | `runtime/tests/host.rs::malformed_requests_are_answered_in_the_order_of_section_2_7`, `runtime/tests/adversarial_host.rs::lines_that_are_not_messages_are_answered_ignored_or_close_the_connection`, `::a_string_with_an_unpaired_surrogate_fails_its_request_and_the_connection_stays`, `runtime/tests/http.rs::bodies_are_limited_typed_and_parsed`, `runtime/tests/remote_workers.rs::mismatched_and_malformed_steps_have_no_effect_and_a_rejected_reply_answers_the_lease`, `::a_step_whose_body_is_a_request_has_no_effect` (new), `::remote_worker_steps_take_no_query_and_a_granted_lease_has_no_retry_after` (new), `runtime/tests/adversarial_host.rs::a_message_nests_128_levels_and_a_deeper_request_fails_alone` (new), `runtime/tests/http_hardening.rs::a_body_nests_128_levels_and_a_deeper_one_fails_at_its_value` (new) | pipes, http |
| go | `bindings/go/fake_test.go::TestHostSideValidationOfRuntimeRequests`, `bindings/go/handlers_test.go::TestServedHandlersThatMisbehave`, `bindings/go/http_test.go::TestHTTPAnswersOutsideTheProtocolAreTransportFailures`, `bindings/go/http_faults_test.go::TestHTTPFaultsBodiesThatBreakOrNeverEnd`, `::TestHTTPFaultsEventStreamsLoseAndRepeatNothing` (new); conformance rows | attach, http |
| python | `bindings/python/tests/test_fake.py::test_host_side_validation_of_runtime_requests`, `bindings/python/tests/test_json.py::test_strict_parsing_rejects`, `bindings/python/tests/test_adversarial.py::test_a_worker_survives_malformed_input_and_keeps_text_exact`, `bindings/python/tests/test_http.py::test_answers_outside_the_protocol_are_transport_failures`, `bindings/python/tests/test_http_faults.py::test_bodies_that_break_or_never_end_are_transport_failures`, `::test_event_streams_lose_and_repeat_nothing` (new); conformance rows | attach, http |
| typescript | `bindings/typescript/test/wire.test.ts::"tolerated and fatal lines"`, `bindings/typescript/test/adversarial.test.ts::"malformed lines are described and the worker goes on; text comes back exactly"`, `bindings/typescript/test/http.test.ts::"answers outside the protocol are transport failures"`, `bindings/typescript/test/http-faults.test.ts::"bodies that break or never end are transport failures"`, `::"event streams lose and repeat nothing"` (new); conformance rows | attach, http |
| conformance | `malformed-requests`, `malformed-connection-faults` (raw: the runner writes the lines); `malformed-runtime-no-id`, `-not-json`, `-not-object`, `-oversized-line`, `-replies` (attach: a fake runtime sends them to the binding); `host-handler-errors` (pipes, http) | raw, attach, pipes, http |
| harness_demo | `examples/harness_demo/tests/test_wire_contract.py::test_no_malformed_line_of_the_protocol_fixtures_is_accepted`, `::test_other_lines_that_are_not_messages_are_refused` | in-process |
| port | `examples/port/harness/worker_adversarial_test.go::TestParityWorkerOnTrickyCorpora`, `examples/port/harness/controller_internal_test.go::TestProposalRefusesUntrustedFiles` | pipes |
| raw | `examples/raw/test_raw.py::test_validator_agrees_with_every_fixture`, `::test_tool_worker_on_its_pipe` (malformed and hostile messages to a Ruby worker); `examples/raw/test_raw_http_faults.py::test_ruby_worker_cuts_off_answers_that_break_or_never_end`, `::test_host_sh_refuses_pages_that_skip_or_repeat_events_and_waits_that_never_end` (new: a hostile HTTP server) | pipes, http |

## Mixed-language implementations

| Package | Tests | Transport |
|---|---|---|
| protocol | Shared argument digests: `protocol/tests/fixtures.rs` with `core/tests/digests.rs::args_hash_matches_the_hashed_fixtures`, `bindings/go/internal/jsonx/jsonx_test.go::TestArgsHashOfTheHashedFixtures`, `bindings/python/tests/test_json.py::test_args_hash_of_the_hashed_fixtures`, `bindings/typescript/test/json.test.ts::"every *-hashed.json fixture"` | — |
| mcp | `adapters/mcp/tests/client.rs::a_modern_server_is_spoken_to_statelessly_and_its_tools_are_offered`: a Python MCP server under the Rust client | pipes |
| lsp | `adapters/lsp/tests/real.rs::the_first_answer_is_complete`: servers written in Rust, Go and TypeScript under the Rust client (CI job `language-servers`) | pipes |
| runtime | `runtime/tests/workers.rs::the_example_controller_workers_drive_runs_in_every_language`, `runtime/tests/remote_workers.rs::a_run_mixes_a_process_worker_of_a_pipe_host_and_a_remote_worker` | pipes, http |
| go | `bindings/go/mixed_test.go::TestAGoHostControllerUsesAPythonToolWorker`, `bindings/go/script_journal_test.go::TestScriptJournalsAreSharedWithRust`, `bindings/go/worker/runtime_test.go::TestGoToolWorkerServesARun`, `::TestGoControllerWorkerDrivesARun`, `::TestGoRemoteWorkerOverHTTP` (Go workers under the Rust runtime, step 8) | pipes, http |
| python | `bindings/python/tests/test_mixed.py::test_a_python_controller_worker_uses_a_typescript_tool_worker_and_the_builtin_tools`, `bindings/python/tests/test_script_journal.py::test_the_typescript_script_runner_takes_part` | pipes |
| typescript | `bindings/typescript/test/mixed.test.ts::"a TypeScript controller worker uses a Python tool worker and the built-in tools"`, `bindings/typescript/test/journal.test.ts::"the Python script runner takes part"` | pipes |
| conformance | `workers-controller-worker`, `workers-tool-workers` (pipes, http), `workers-remote-tools` (http): Python and TypeScript workers under every runner; `workers-go-workers` (pipes), `workers-remote-go` (http): Go workers under every runner (step 8) | pipes, http |
| port | `examples/port/exit_test.go::TestResumeInAnotherProcess`: a Go host, a Python parity worker and the Rust runtime | pipes |
| raw | `examples/raw/test_raw.py::test_stdio_run_with_ruby_workers`, `::test_http_run_with_remote_ruby_workers_and_host_sh`: Ruby workers and a shell host, with no binding | pipes, http |
| core, models, tools, sqlite, coding | n/a: single-language libraries; their interoperation is the runtime's | |
| harness_demo | n/a: one Python process; it agrees with the Rust runtime through the recorded exchanges (`examples/harness_demo/tests/test_wire_contract.py::test_the_recorded_exchanges_are_what_the_runtime_sends_and_accepts`) | |

## Unicode

| Package | Tests | Transport |
|---|---|---|
| protocol | Fixtures `valid/*/*/unicode*.json` (15 files), `protocol/src/codec.rs::an_unpaired_surrogate_fails_its_message_at_step_7_not_the_connection`, `protocol/tests/fixtures.rs::valid_messages_survive_the_line_codec` | — |
| core | `core/src/engine/mod.rs::chunks_do_not_split_characters`, `core/src/hash.rs::canonical_form_sorts_members_and_escapes_minimally`, `core/tests/store_suite.rs::memory_store_conforms` (exact round trips of non-ASCII text) | in-process |
| models | `adapters/models/tests/anthropic.rs::the_stream_decodes_the_same_however_it_is_split` (multi-byte text split at every byte), `adapters/models/tests/sse.rs::every_split_gives_the_same_events` | http (to a fake provider) |
| tools | `adapters/tools/tests/workspace.rs::unicode_binary_and_large_files`, `adapters/tools/src/vdiff/mod.rs::bytes_that_are_not_utf8_survive_a_text_patch` | in-process |
| sqlite | `adapters/sqlite/tests/store.rs::sqlite_store_conforms` (the same round trips) | in-process |
| mcp | `adapters/mcp/src/content.rs::cut_keeps_whole_characters`, `adapters/mcp/tests/client.rs::content_blocks_become_the_value` | pipes |
| lsp | `adapters/lsp/tests/servers.rs::a_place_is_a_file_a_line_and_a_column` (UTF-8 and UTF-16 positions), `adapters/lsp/src/text.rs::positions_count_what_the_server_counts`, `adapters/lsp/src/uri.rs::a_path_and_its_uri` | pipes |
| coding | `coding/tests/adversarial.rs::unicode_survives_every_cut`, `::unicode_and_binary_files_flow_through_tool_results` | in-process |
| runtime | `runtime/tests/adversarial_host.rs::a_string_with_an_unpaired_surrogate_fails_its_request_and_the_connection_stays`, `runtime/tests/adversarial_workers.rs::a_reply_with_an_unpaired_surrogate_fails_its_call_and_the_worker_stays`; conformance rows | pipes, http |
| go | `bindings/go/artifacts_test.go::TestLogsThatAreNotUTF8AreReadAsTheirBytes`, `bindings/go/internal/jsonx/jsonx_test.go::TestCanonicalFormSortsMembersAndEscapesMinimally`, `bindings/go/http_faults_test.go::TestHTTPFaultsLeases` (new); conformance rows | pipes, http |
| python | `bindings/python/tests/test_json.py::test_unpaired_surrogates_are_found_by_path`, `bindings/python/tests/test_script_journal.py::test_unicode_numbers_and_nesting`, `bindings/python/tests/test_http_faults.py::test_leases_under_slow_late_stuck_unicode_and_huge_handlers` (new); conformance rows | pipes, http |
| typescript | `bindings/typescript/test/wire.test.ts::"unpaired surrogate escapes fail their own message"`, `bindings/typescript/test/journal.test.ts::"unicode, numbers and nesting"`, `bindings/typescript/test/http-faults.test.ts::"leases under slow, late, stuck, Unicode and huge handlers"` (new); conformance rows | pipes, http |
| conformance | `payloads-unicode` (pipes, http) | pipes, http |
| harness_demo | `examples/harness_demo/tests/test_wire_contract.py::test_what_is_sent_is_one_line_whatever_the_content` | in-process |
| port | `examples/port/harness/worker_adversarial_test.go::TestLoneSurrogate`, `::TestParityWorkerOnTrickyCorpora` | pipes |
| raw | `examples/raw/test_raw.py::test_tool_worker_on_its_pipe`: the Ruby tool worker writes non-ASCII text byte for byte (its digest and size are checked); `examples/raw/test_raw_http_faults.py::test_ruby_worker_leases_under_slow_late_trickling_stuck_unicode_and_huge_handlers` (new: Unicode arguments come back unchanged over HTTP) | pipes, http |

## Large outputs

| Package | Tests | Transport |
|---|---|---|
| protocol | Fixtures `protocol/fixtures/valid/controller/DecideRequest/tool-value-large-output-by-reference.json`, `protocol/fixtures/valid/adapter/InvokeRequest/large-args-by-reference.json`, `protocol/fixtures/valid/host/ArtifactReply/middle-of-large-log.json` | — |
| core | `core/tests/control.rs::values_larger_than_64_kib_travel_in_events_as_artifact_references` | in-process |
| models | `adapters/models/tests/sse.rs::oversized_events_are_refused`, `adapters/models/src/sse.rs::the_limit_applies_to_lines_and_events` | http (to a fake provider) |
| tools | `adapters/tools/tests/exec.rs::output_is_capped_with_a_marker`, `adapters/tools/tests/tools.rs::large_files_are_read_in_part` | in-process |
| sqlite | `adapters/sqlite/tests/adversarial.rs::very_large_artifacts_round_trip_and_stay_content_addressed`, `::very_many_events_stay_ordered_and_pageable` | in-process |
| mcp | `adapters/mcp/tests/client.rs::large_content_goes_behind_artifacts`, `adapters/mcp/tests/adversarial.rs::huge_errors_and_progress_are_cut` | pipes |
| lsp | `adapters/lsp/src/answer.rs::an_answer_stays_below_the_size_a_model_is_shown`, `adapters/lsp/tests/servers.rs::a_list_that_may_be_cut_is_not_complete` | pipes |
| coding | `coding/tests/adversarial.rs::enormous_tool_outputs_errors_and_evidence_are_cut_and_marked`, `coding/tests/adversarial_context.rs::a_huge_repository_costs_bounded_reads_and_bytes` | in-process |
| runtime | `runtime/tests/adversarial_host.rs::a_line_of_the_largest_size_is_served_and_a_longer_one_closes_the_connection`, `::a_result_always_fits_the_line_limit_on_both_transports`, `::a_failure_always_fits_the_line_limit_on_both_transports`, `runtime/tests/http.rs::bodies_are_limited_typed_and_parsed`, `runtime/tests/http_hardening.rs::no_response_body_is_larger_than_the_largest_message` (new), `runtime/tests/lease_hardening.rs::a_request_too_large_for_a_lease_fails_and_is_never_leased` (new); conformance rows | pipes, http |
| go | `bindings/go/recovery_test.go::TestArtifactsOfLargeValues`, `bindings/go/subscriptions_test.go::TestASlowConsumerOfDurableEventsIsBounded`, `bindings/go/http_faults_test.go::TestHTTPFaultsOversizedEventStreams`, `::TestHTTPFaultsLeases` (new: event streams and replies beyond 16 MiB); conformance rows | pipes, http |
| python | `bindings/python/tests/test_adversarial.py::test_large_events_are_bounded_by_bytes`, `bindings/python/tests/test_fake.py::test_a_line_longer_than_16_mib_is_a_connection_fault`, `bindings/python/tests/test_http_faults.py::test_oversized_event_streams_are_refused` (new); conformance rows | pipes, http |
| typescript | `bindings/typescript/test/adversarial.test.ts::"large events are bounded by bytes, durable and ephemeral alike"`, `bindings/typescript/test/wire.test.ts::"a message too long to send fails its call, not the connection"`, `bindings/typescript/test/http-faults.test.ts::"oversized event streams are refused"` (new); conformance rows | pipes, http |
| conformance | `payloads-large-output` (pipes, http): 1.1 MB of multi-byte text, carried by artifact reference and read back in chunks | pipes, http |
| port | `examples/port/harness/adversarial_test.go::TestACorpusWithLargeOutputs`, `examples/port/harness/worker_adversarial_test.go::TestParityReportsStayBounded` | pipes |
| raw | `examples/raw/test_raw.py::test_stdio_run_with_ruby_workers`: a file over the worker's limit fails with `x_file_too_large`; `examples/raw/test_raw_http_faults.py::test_ruby_worker_leases_under_slow_late_trickling_stuck_unicode_and_huge_handlers` (an 18 MiB reply becomes an `internal` error), `::test_host_sh_bounds_bodies_follows_no_redirect_and_never_shows_its_token` (64 MiB answers are cut off at 16 MiB) (new) | pipes, http |
| harness_demo | n/a: fixed small responses | |

## Version mismatch

| Package | Tests | Transport |
|---|---|---|
| protocol | `protocol/src/capability.rs::version_selection`, `protocol/src/schema.rs::the_version_is_checked_before_the_schema`, fixtures `protocol/fixtures/invalid/config/RunConfig/version-2.json`, `protocol/fixtures/valid/common/ErrorReply/unsupported-version.json` | — |
| sqlite | `adapters/sqlite/tests/store.rs::a_newer_schema_is_refused` (the store's own schema version) | in-process |
| mcp | `adapters/mcp/tests/client.rs::every_legacy_revision_is_accepted_and_others_are_refused`, `::a_modern_server_without_this_revision_is_not_asked_for_initialize` | pipes |
| runtime | `runtime/tests/host.rs::hello_negotiates_version_and_capabilities`, `runtime/tests/http.rs::paths_queries_and_versions_are_examined_in_order` (`/v2/...` answers `unsupported_version`) | pipes, http |
| go | `bindings/go/fake_test.go::TestAHelloReplyOutsideTheOfferedVersionsIsRefused`; `bindings/go/http_test.go::TestHTTPAnswersOutsideTheProtocolAreTransportFailures` (extended: a 400 `unsupported_version` is a protocol error with its data); conformance rows | attach, http |
| python | `bindings/python/tests/test_worker.py::test_a_worker_refuses_a_protocol_range_without_version_1`; `bindings/python/tests/test_http.py::test_answers_outside_the_protocol_are_transport_failures` (extended likewise); conformance rows | pipes, attach, http |
| typescript | `bindings/typescript/test/worker.test.ts::"hello lists what the worker serves, with the capabilities its controllers handle"` (a range without version 1), `bindings/typescript/test/wire.test.ts::"tolerated and fatal lines"`; `bindings/typescript/test/http.test.ts::"answers outside the protocol are transport failures"` (extended likewise); conformance rows | pipes, attach, http |
| conformance | `version-mismatch` (raw), `version-hello-out-of-range`, `version-hello-reply`, `version-binding-requests` (attach) | raw, attach |
| harness_demo | `examples/harness_demo/tests/test_wire_contract.py::test_what_the_base_profile_excludes_is_rejected_with_the_code_of_the_specification` | in-process |
| raw | `examples/raw/test_raw.py::test_tool_worker_on_its_pipe`: a message with another `v` gets `unsupported_version` | pipes |
| core, models, tools, coding | n/a: they speak no versioned wire (`protocol` checks versions before they see a message) | |
| lsp | n/a: the Language Server Protocol negotiates capabilities, not a version | |
| port | n/a: it negotiates through the Go binding (go row) | |

## SQLite: reclaiming space and use from several machines

Not a release test of the plan's list, but a limit a deployment depends on (step 8, phase 2;
[`docs/reference/sqlite.md`](reference/sqlite.md#limits)). What is verified:

| What | Tests |
|---|---|
| Deleting a final run removes it whole, and the file shrinks | `adapters/sqlite/tests/store.rs::reclaim_shrinks_the_file_after_delete_run`, `::reclaim_shrinks_the_file_although_a_read_is_in_its_way`, `::a_failed_delete_changes_nothing`, `::new_files_use_incremental_auto_vacuum`, `::journal_size_limit_bounds_the_wal_of_every_connection`, `adapters/sqlite/tests/crash_matrix.rs::delete_run_and_reclaim_are_whole_or_absent_at_a_fault` |
| A file of an earlier revision is converted offline, and not while in use | `adapters/sqlite/tests/store.rs::migration_2_backfills_ended_ms_for_final_runs`, `::reclaim_on_an_old_file_is_a_no_op`, `::compact_converts_an_old_file_and_keeps_every_run`, `::compact_refuses_while_an_owner_lock_is_held`, `runtime/tests/binary.rs` (`--compact`) |
| The runtime's retention releases workspaces, deletes runs and gives pages back | `runtime/tests/retention.rs::the_runtime_reclaims_workspaces_then_deletes_runs`, `::a_deleted_run_is_not_found_on_both_transports`, `::sweeper_reclaims_space_after_deleting_runs` (a real SQLite file) |
| A store on a network file system is refused, unless allowed | `adapters/sqlite/tests/adversarial.rs::a_store_on_a_network_filesystem_is_refused`, `::a_link_to_a_file_on_a_network_filesystem_is_refused`, `::allow_network_filesystem_opens_it`, `::an_unknown_filesystem_is_allowed`, through a probe that answers "nfs" (no network file system can be mounted here); the real probe on local directories (`::tmpfs_and_the_test_disk_are_local`, the test disk, `/dev/shm`, `/proc`); the tables of Linux magic numbers, BSD and macOS type names and Windows paths as pure functions (`adapters/sqlite/src/fs.rs::classifies_linux_magics`, `::classifies_bsd_type_names`, `::classifies_windows_canonical_paths`) |
| A process takes over at once the runs of an owner that has ended, on one host | `adapters/sqlite/tests/owners.rs` (real child processes that exit or are killed; a live owner, a reused name, a missing lock file and an unwritable lock directory are honoured until expiry), `runtime/tests/recovery_takeover.rs` (a runtime killed with `SIGKILL`), the conformance scenario `recovery-kill-takeover` |

What needs real hardware or a real network file system, and was **not** verified:

* a store on an actual NFS, SMB/CIFS, 9p or FUSE mount (the refusal is tested only through the probe), and the
  real `statfs` answers of those file systems;
* the type names of network file systems on macOS and the BSDs, and UNC paths on Windows, from a real system (tested
  only as tables);
* the Windows rule that `-wal` and `-shm` stay next to a link;
* failover by moving a file, cold, to another host and taking its runs over there;
* serving several machines through one runtime's HTTP transport beyond loopback (the HTTP tests run on
  loopback, as `--http` requires);
* reclaiming space in a large store (many gigabytes) and how long a sweep with the default `reclaim_pages`
  takes there.

## Gaps

These are the limits of the coverage above, and the reasons for them.

1. **Platforms.** CI runs the tests of every crate and binding on Linux, macOS and Windows
   (`.github/workflows/ci.yml`). What does not run on each of them, and why:

   | Platform | Does not run there |
   |---|---|
   | macOS | The examples `examples/harness_demo` and `examples/raw` and the tests of the benchmark scripts (`bench/`), which run in the CI job `checks` on Linux only, and the tests with real language servers (gap 7). What macOS does not have: the sandbox (`adapters/tools/tests/sandbox.rs`, `runtime/tests/containment.rs`), the child subreaper, the limit on address space, and the checks that read `/proc` (`adapters/tools/tests/launch.rs` in part). That a worker and what it started end with a killed runtime does run there (`runtime/tests/adversarial_process.rs::a_worker_does_not_outlive_a_runtime_that_is_killed_nor_does_its_grandchild`). |
   | Windows | The same examples, benchmark tests and tests with real language servers. Tests that need a POSIX shell (`adapters/tools/tests/commands.rs` tests the executor without one), signals, `/proc`, symbolic links or named pipes, and the sandbox. Each is marked in its source; for the Rust tests of `runtime`, `adapters` and `coding`, `tests/platform_gates.rs` checks that. Of the 69 verified-diff fixtures, the 15 with a symbolic link or an executable file are left out, in every language. The Rust tests that start `python3` (153, the conformance runner among them) are ignored by a plain `cargo test`, because Windows installs Python as `python`; CI has a `python3.exe` and runs them with `--ignored`. |
   | Linux | `sys/tests/job.rs`, the Windows job objects of `reins-sys`, and `runtime/tests/lifecycle.rs::workers_die_when_the_runtime_is_killed`, their use by the runtime. The sandbox tests skip on a machine without user namespaces; the CI job `checks`, which has them, makes both suites fail instead (`REINS_REQUIRE_SANDBOX=1`). |

   Where a platform cannot enforce something, a test checks that it is refused:
   `runtime/tests/binary.rs::a_limit_the_platform_cannot_enforce_is_refused_at_start` (every resource limit on Windows,
   `memory_mb` on macOS). The Windows rules of `reins-tools` (names, program lookup, modes, links, rename retries) also
   run on Linux, as pure functions or through a test seam. Ctrl-Break, which stops a runtime or a remote worker on
   Windows, is sent by `bindings/python/tests/test_stop_signals.py`. These platform specifics also apply:
   * since phase 3 every worker, MCP server and command starts through the resident launcher, which kills its
     process group when its parent dies (it polls `getppid` every 100 ms on Linux and macOS; on Windows the
     launcher and what it starts are in a kill-on-close job object). Since phase 4 the launcher is a child
     subreaper on Linux and ends every live descendant, also one that left its process group with `setsid`, when
     the command ends, at its deadline and when its parent dies
     (`adapters/tools/tests/launch.rs::children_in_a_new_session_die_when_the_command_ends`,
     `::children_in_a_new_session_die_at_the_deadline`, `::children_in_a_new_session_die_with_the_parent`), and the
     runtime does the same for a killed worker
     (`runtime/tests/adversarial_workers.rs::a_killed_worker_takes_along_what_it_started_in_a_session_of_its_own`).
     Without the launcher such a process outlives the command
     (`adapters/tools/tests/exec.rs::children_in_a_new_session_outlive_a_command_without_a_launcher`), and macOS
     has no subreaper, so there it is not followed at the `process` level; the descendants of a launcher that is
     killed outright are not reached either (protocol section 10.12);
   * the sandbox (`--sandbox-exec`: user, mount, PID and network namespaces) is Linux-only; it hides `/run`,
     `/var/run` and `XDG_RUNTIME_DIR`, not every socket a machine may have elsewhere;
   * the runtime's no-terminal test reads `/proc` and uses `setsid(1)`, so it is Linux-only;
   * the Go headless test needs `Setsid` (Linux and macOS).
2. **Interruption at each persistence boundary, for processes** (the `part` cells). Faults are injected at
   *every* store write for the engine (`core/tests/crash_matrix.rs`, with `MemoryStore`) and for SQLite
   (`adapters/sqlite/tests/crash_matrix.rs`, through the same driver). The runtime binary, the bindings and
   the examples kill or close real processes only at chosen points:
   * awaiting approval;
   * awaiting input;
   * during a tool call;
   * in the middle of a resume.

   To kill a process at every write, the binary would need a fault-injection hook, which it does not have.
   The writes between those points are the same store writes the crash matrices cover.
3. **Host-served policies over HTTP.** The runtime refuses a policy of kind `host` over HTTP (protocol section
   11.4), so `permissions-host-*` and `permissions-grants` are not applicable over HTTP by design. Since step 8
   (phase 2) a remote worker provides policies: `permissions-worker-policy` and
   `permissions-worker-policy-cancelled` prove a policy served by a remote worker over HTTP, and the same three
   decisions and the grants check are also proven with static policies by `permissions-static-allows`,
   `-defers`, `-denies-writes` and `-grants`. Each binding also runs a worker policy against the runtime over
   both transports (Go `bindings/go/worker/policies_runtime_test.go`, Python
   `tests/test_worker_policies_runtime.py`, TypeScript `test/worker-policies-runtime.test.ts`).
4. **Fake-runtime and raw scenarios over HTTP.** `malformed-runtime-*`, `unknown-event-types` and
   `version-hello-*` play a fake runtime over in-process pipes. `malformed-requests`,
   `malformed-connection-faults` and `version-mismatch` write raw lines. None of them is played over HTTP.
   Their HTTP counterparts are tests of each package instead:
   * malformed and unexpected answers: `TestHTTPAnswersOutsideTheProtocolAreTransportFailures` and its
     Python and TypeScript twins;
   * `unsupported_version` over HTTP: the same tests;
   * malformed requests to the runtime: `runtime/tests/http.rs::bodies_are_limited_typed_and_parsed` and
     `::paths_queries_and_versions_are_examined_in_order`.
5. **Live model providers.** No test calls a model provider; model streams are cancelled against local fake
   servers only. Since phase 4 the adapters are also checked against wire recordings
   ([The wire recordings](#the-wire-recordings-step-8-phase-4)), but those recordings are synthetic: written
   against local mock servers, not recorded from the APIs. These live tests are opt-in and were not run:
   * `adapters/models/tests/anthropic.rs::live_smoke_test` and `::live_wire_cases`;
   * `adapters/models/tests/openai.rs::live_smoke_test` and `::live_wire_cases`;
   * `coding/tests/live.rs::a_live_model_fixes_the_failing_test`.

   They need API keys and network access. With `REINS_LIVE_RECORD_DIR` set they also write scrubbed recordings,
   which the owner can commit next to or instead of the synthetic ones ([`releasing.md`](releasing.md),
   section 3, item 8). Only live runs catch:
   * an API that no longer answers as recorded: a renamed or added stream event, a moved usage member, another
     shape of a refusal or of a stop reason;
   * what the APIs accept today: whether a structured-output request with the adapters' schema adaptations, an
     image or a document block of a given type and size, or a tool result with an image is taken or refused;
   * authentication, rate limits, retries against real `retry-after` answers and the timing of a cancelled
     stream on the provider's side;
   * the coding loop with a real model, whose answers no recording fixes in advance.
6. **Go workers.** Until step 8 the Go binding had no worker SDK, and Go took part in mixed-language runs as a
   host only (`bindings/go/mixed_test.go`, `examples/port`). Since phase 1 of step 8 Go is a worker language
   too (the package `worker`):
   * `bindings/go/worker/runtime_test.go::TestGoToolWorkerServesARun`, `::TestGoControllerWorkerDrivesARun`
     and `::TestGoRemoteWorkerOverHTTP`, against the real runtime;
   * the conformance scenarios `workers-go-workers` (a Go controller worker with Go and TypeScript tool workers,
     pipes) and `workers-remote-go` (a Go remote worker, http), played by every runner; in
     `workers-remote-durable-lease` the Go runner's remote worker is the Go binding's.

   Ruby in `examples/raw` and Python in the port remain the other worker languages of the examples.
7. **Language servers.** `adapters/lsp/tests/servers.rs` runs on every platform, with a small server that plays what
   was seen of the real ones. The real ones, in `adapters/lsp/tests/real.rs`, run in the CI job `language-servers`: on
   Linux only, in one version each, `gopls` in two, and with small projects. `clangd` stands there for the servers
   without a preset (`real_clangd_is_right_without_a_preset`). So these are not tested:
   * a real server on macOS or Windows, among them the npm servers, which Windows starts through a batch file;
   * other versions of the servers, and other servers without a preset;
   * large projects, with their loading times and memory.

## The exit test of weeks 9–12

> A language with no official binding implements a controller and tool from the specification alone. All
> bindings pass recovery and permission tests.

**A language with no official binding.** This is proven by `examples/raw` (`cd examples && python3 -m
pytest raw -q`). Ruby workers and a POSIX shell host (`curl`, `jq`) were written from
[`protocol/README.md`](../protocol/README.md) alone. They run a controller, a tool and a model:
* over pipes (`test_stdio_run_with_ruby_workers`);
* as remote workers over HTTP, with `examples/raw/sh/host.sh` answering the approvals (`test_http_run_with_remote_ruby_workers_and_host_sh`).

Every message they exchange is checked against the schemas. The questions this raised about the
specification are resolved in [`examples/raw/README.md`](../examples/raw/README.md), in the table of
findings F1–F9 and D1.

**All bindings pass recovery and permission tests.** This is proven by the `recovery` and `permissions`
rows of [`conformance/MATRIX.md`](../conformance/MATRIX.md). Every binding plays each row on pipes and on
HTTP: the Go, Python and TypeScript bindings, with the `rust` runner for the runtime itself.

* Recovery, every runner on pipes and HTTP:
  * `recovery-close-awaiting-input`;
  * `recovery-kill-awaiting-approval`;
  * `recovery-kill-during-tool`.
* Permissions, every runner on pipes and HTTP:
  * `permissions-isolation-unavailable`;
  * `permissions-static-allows`;
  * `permissions-static-defers`;
  * `permissions-static-denies-writes`;
  * `permissions-static-grants`.
* Permissions, every runner on pipes; over HTTP they are not applicable (gap 3):
  * `permissions-grants`;
  * `permissions-host-allows`;
  * `permissions-host-defers`;
  * `permissions-host-denies-writes`.

`python3 conformance/tools/matrix.py --check` fails if a committed result is missing, stale or failed.

## The exit test of child runs (step 8, phase 3)

> Later: Parallel workers, remote execution, richer retrieval, language-specific tooling and optional learning.
> Exit test: Independent workers produce checked patches. Overlapping edits trigger explicit conflict handling.

How child runs were built is in [roadmap.md, section 1](roadmap.md#1-parallel-workers-child-runs-done-in-step-8-phase-3).

This is proven by `adapters/tools/tests/exit.rs::children_produce_checked_patches_and_the_controller_resolves_a_conflict`,
on directory workspaces with the built-in `workspace.write`, `workspace.apply_patch` and `check` tools, and by
its twin on memory workspaces, `core/tests/children.rs::exit_test_on_memory_workspaces`:
* two children edit different files and finish with passing evidence; the parent applies both through
  `diff_ref`, without a conflict;
* two more children rewrite the same file; the second patch fails with `stale_revision` naming the path, and
  no approval is asked for it;
* the controller resolves the conflict: it spawns a `merge` child with both versions and applies its patch.
  The parent runs no check of its own; `merge`'s joined evidence, bound to the parent's final revision,
  passes the parent's gate.

In every binding the same tree runs end to end against the real runtime, over pipes and HTTP, through the
conformance category `children` (nine scenarios, among them `children-conflict` for the conflict, and
`children-recovery-kill-during-join` for a runtime killed during the join).

## The additions of step 8, phase 4

Not release tests of the plan's list, but the features of protocol revision 1.4, phase 4, and the tests that
prove them; each also has a conformance scenario that all four runners play over pipes and over HTTP where it
applies ([`conformance/MATRIX.md`](../conformance/MATRIX.md): 136 plays passed and 38 not applicable of 174 per
runner, and the 3 `raw` scenarios).

| Feature | Tests |
|---|---|
| Run information (`run_info`) | `core/tests/run_info.rs::run_info_lists_exactly_the_runs_tools`, `::every_decide_request_of_the_run_carries_the_same_run_info`, `::the_store_never_holds_run_info`, `::run_info_over_the_bound_refuses_start`, `::run_info_after_recovery_describes_the_new_resolution`; `core/tests/script.rs::a_script_served_by_the_engine_reads_the_runs_run_info`; `core/tests/agent.rs::start_with_passes_per_run_options_to_the_factory`; scenarios `host-extensions-run-info`, `host-extensions-run-info-not-negotiated`, `workers-run-info` |
| Capability sets per controller | `runtime/tests/provide.rs`; Go `bindings/go/phase4_test.go::TestPerControllerCapabilitiesAndRunInfo`, Python `bindings/python/tests/test_extensions_runtime.py::test_each_controller_has_its_own_capabilities_and_run_information`, TypeScript "each controller has its own capabilities and run information"; scenarios `host-extensions-controller-capabilities`, `workers-controller-capabilities` |
| `provide` | `runtime/tests/provide.rs`; Go `TestUpdateAddsAndWithdraws`, Python `test_provide_adds_and_withdraws_what_the_host_serves`, TypeScript "provide adds and withdraws what the host serves"; scenarios `host-extensions-provide`, `host-extensions-provide-not-negotiated`, `workers-update` |
| Served context builders and observers | `core/tests/context.rs` (among them `observers_of_one_run_never_receive_deltas`), `runtime/tests/served.rs`, `runtime/src/observe.rs` (unit tests, among them `the_observers_of_a_run_are_flushed_until_the_same_instant`); Go `TestServedContextBuilderAndObserver`, Python `test_a_served_context_builder_and_observer`, TypeScript "a context builder and an observer the host serves"; scenarios `host-extensions-context-builder`, `host-extensions-observer`, `workers-context-builder` |
| Artifacts of a call | `core/tests/artifacts.rs`; crash coverage `core/tests/crash_matrix.rs::the_case_artifacts_survives_a_fault_at_every_write_and_in_recovery` and `runtime/tests/lease_restart.rs::a_crash_at_the_artifact_put_of_a_leased_call_loses_nothing_the_worker_was_told`; the bound on a worker's requests `runtime/tests/workers.rs::a_worker_that_does_not_read_its_replies_is_not_read_from`; `adapters/mcp/tests/client.rs::large_result_spills_through_the_call_handle`; `examples/port/harness/worker_test.go::TestParityWorkerBaselineByReference`; Go `TestArtifactsMediaStructuredAndAsk`, Python `test_artifacts_media_and_structured_requests`, TypeScript "artifacts, media and structured requests"; scenarios `host-extensions-put-artifact`, `workers-artifacts`; the fixtures are checked by `protocol/tools/validate.py` (check 17) |
| Structured output and media | `core/tests/models.rs`; `adapters/models/tests/anthropic.rs` and `openai.rs` (structured requests, image and document blocks, `no_structured_output`); `adapters/mcp/tests/input.rs::sampling_with_images_asks_for_image_blocks`, `runtime/tests/mcp.rs::sampling_with_an_image_needs_a_provider_with_the_image_feature`; the journal fixture `echo-structured`, replayed by `core/tests/script_fixtures.rs` and the three bindings; scenarios `host-extensions-structured-model`, `host-extensions-image-content`, `workers-structured-model`, `workers-image-content` |
| Ask and trial helpers | the journal fixture `echo-trial-ask` and cases 20 to 24 of `args-digests.json` (`core/tests/script_fixtures.rs::the_trial_and_ask_conversation_pins_the_helpers_requests`); Go `bindings/go/script_helpers_test.go::TestTrialDiscardedByTheScriptIsNotDiscardedAgain` and `phase4_test.go::TestTrialCloseDiscardsAgainstTheRuntime`, Python `test_a_trial_discards_its_fork_on_exit`, TypeScript "a trial discards its fork at its end" |
| MCP output schemas | `adapters/mcp/tests/client.rs::output_schema_wraps_the_servers_schema`, `runtime/tests/mcp.rs::run_info_carries_the_mcp_output_schema` |

### The wire recordings (step 8, phase 4)

`adapters/models/tests/wire/anthropic/` and `adapters/models/tests/wire/openai/` hold eight cases per provider
(text, tool call, structured output, image, refusal, `max_tokens`, stop sequence, an unknown stream event), each a
`request.json`, a `response.sse` and a `meta.json`: 48 files, with `"source": "synthetic"` and the model name
`recorded-model`. `wire_recordings_replay` (in `adapters/models/tests/anthropic.rs` and `openai.rs`) sends every case
through the real adapter to a local server that answers with the recorded stream, and checks that the request body
equals `request.json` and that the output, stop reason, usage, structured value and number of deltas equal what
`meta.json` expects. `wire_recordings_are_scrubbed` checks that every file is at the fixed point of the scrubber
and holds no secret, no e-mail address and no model identifier, and that tampered copies are refused.
`coding/tests/recorded.rs::a_recorded_model_fixes_the_failing_test` replays a recorded repair
(`coding/tests/fixtures/repair.jsonl`) through the coding loop. `REINS_WIRE_WRITE=1` rewrites the synthetic cases;
`REINS_LIVE_RECORD_DIR`, with the ignored live tests and the owner's keys, records live ones (gap 5 says what only
those catch).
