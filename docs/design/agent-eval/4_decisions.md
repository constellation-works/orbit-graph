---
title: "Agent eval: decisions"
owner: maintainers
last_updated: 2026-12-05
status: Accepted
stage: shipped
next: "Remove the Codex CLI spawn when the harness is restructured"
feature: agent-eval
doc_role: decisions
summary: "Deviation for the confined agent-eval harness, which still starts the Codex CLI (ORB-28718, STD-02@8 §R46)."
---

# Agent eval: decisions

Decisions for the confined runner in `scripts/agent-eval/`. Study harnesses
under `evals/` that need a live agent call this runner. The offline check
`make agent-evaluation-check` does not.

## Agent eval D1. The harness still starts the Codex CLI (deviation from `STD-02@8 §R46`)

**Deviation, `STD-02@8 §R46`.** 2026-12-05, ORB-28718. A project other than
the orchestrator must not invoke a model or an agent provider, in process or
by spawning the provider's CLI. This repository still does, in one place.

The spawn is `scripts/agent-eval/eval_runner.py`:

- `Episode.exec_argv` builds `codex exec --json --ephemeral ...`.
- `preflight` runs `codex features list`, `codex mcp list` and `codex mcp get`
  through `broker.run_child`. `command_preflight` calls it.
- `tool_versions` runs `codex --version` through `probe_version`, which is
  `broker.run_child`. `command_preflight` and `command_run` both call it.
- `command_run` launches `eval_broker.py --launch` in front of `exec_argv`,
  and `supervise` starts that argv with `subprocess.Popen`.
- `Episode.resolve_auth` reads the provider credential store (`CODEX_HOME` /
  `auth.json`, or `--auth-file`) and `sandbox_prefix` bind-mounts it into the
  episode. Provider credentials and process supervision stay in this harness.

`USAGE_SOURCE` names `codex exec --json turn.completed.usage`. That string is
the recorded usage attribution, not a second spawn.

These study harnesses drive that runner (`--codex` on `eval_runner.py run`).
They do not start a provider CLI themselves, so they are the same remaining
spawn, not further ones:

- `evals/real-agent-navigation`
- `evals/plugin-agent-navigation`
- `evals/plugin-navigation-study-v1`
- `evals/plugin-navigation-study-v2`
- `evals/graph-effectiveness-v1`
- `evals/patch-effectiveness-v1`

Checked and not a provider spawn:

- `evals/real-agent-navigation/eval.py` `capture` is the bounded supervisor
  for `/usr/bin/git` only. The `codex-cli` checks later in that file require a
  provider name on a captured record. They do not start Codex. The task's
  citation of line 140 does not describe a provider spawn.
- `evals/agent-navigation/eval.py`, which `make agent-evaluation-check` runs,
  spawns no provider, product tool or Git. A green check does not exercise
  the spawn above.
- `scripts/agent-eval/tests/fake_codex.py` is a deterministic stand-in. Its
  module doc says it never contacts a provider. Tests that execute it are not
  a provider-CLI spawn.
- `scripts/agent-eval/plugin_profile.py` runs `git` and `orbit mcp serve`
  during plugin setup. Those are the product and Git, not a model provider.
- No Rust crate starts a provider CLI or an in-process model SDK.

Neither replacement in the task is done now.

An orchestrator job is not available inside this workspace.
[CONTRIBUTING.md](../../../CONTRIBUTING.md) keeps the workspace standalone: no
path dependency on an Orbit checkout, Orbit runtime configuration or private
crates. The runner prepares a solution-free tree, confines the provider and
checks the capture. Handing the provider process to Orbit would make that
operator path depend on the control plane this repository must not link.

Quarantine is the interim shape R46 allows: one unit that only the harness
imports, until a job replaces it. The spawn already has no second
implementation, but it is not that unit. It sits inside `eval_runner.py`,
which also owns layout, the snapshot, the artifact and the operator CLI.
`plugin_profile.py`, `patch_profile.py` and the tests import that module for
hashes, paths and errors, not only to start Codex. Splitting a provider-only
module out changes bytes that the studies pin (`eval_runner.py` is in each
harness hash set). That split is a restructure.

STD-02 adopting v6 binds R45–R47, including R46, on a new project and on any
restructuring of an existing one. This repository re-pinned to `STD-02@8`
without restructuring the harness, so the departure stands until that
restructure. The vendored standard is unchanged.
