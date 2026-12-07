# visual-rubric vision

`visual-rubric` uses `codex-acp` and other ACP backends for local, AI-assisted
visual UX review. Deterministic tests verify structure; screenshot rubrics
can catch layout, hierarchy and readability regressions. It ships a library,
the `visual-rubric` CLI, a calibration corpus and a usage skill for downstream
agents.

## Problem

Structural tests can pass despite clipped text, overlapping controls, blank
regions or unreadable contrast. Humans catch these, but not on every commit.
`visual-rubric` sends a screenshot and written question to the model, requests
JSON, and parses the response into a typed verdict. For CI it adds process
reuse, retries, quota detection, caching, ordered interaction steps and a
model-free deterministic gate.

## Principles

- **Deterministic checks first, semantic review second.** The model-free
  calibration gate catches declared DOM, layout and runtime classes. It
  complements semantic screenshot review without replacing it.
- **Verdict contract.** The model must return strict JSON (`verdict`, `reason`,
  `anomalies`) so callers branch on a value, not prose.
- **Caller-owned judgment.** The default prompt covers only generic breakage.
  Supply project standards in the system prompt, as the skill explains.
- **Journey framing.** Direct ACP evaluation sends all labelled frames in one
  multimodal request. Pipeline evaluation sends the frames to the vision model,
  then scores the resulting description in a separate request.
- **Process reuse and partial results.** `RubricPool` reuses processes, backs
  off, detects quota and recycles workers. `BatchRubricRun` selects changed
  assets, reports partial errors, captures ACP logs and supports issue
  classification hooks.
- **Plumbing is not a verdict.** As documented, `--fake-pass` and the fake ACP
  helper test capture and reporting, not semantic visual quality.
- **ACP mode negotiation.** If ACP exposes a `mode` config option, the
  evaluator prefers `read-only` over `plan`, attempts `read-only` when no
  choices are listed, and otherwise leaves the mode unchanged if neither choice
  is supported. Only when the config option is absent does it check legacy
  modes for `read-only`. The evaluator does not approve permission requests,
  and it does not sandbox the backend.
- **Versioned reports.** Audit JSON records aggregate status, capture URL,
  elapsed time, requested model and effort, rubric flags, and one result per
  screenshot. `--fail-on-rubric` fails CI on rubric failures or rubric errors.

## Scope

- Single-image and batch rubric checks with a caller-provided question and
  system prompt.
- Ordered sequences with a bounded frame count and semantic transition
  assessment.
- Direct ACP backends (`codex-acp`, OpenCode `acp`) with model, effort and mode
  negotiation, and a pipeline mode that extracts with Qwen3-VL before scoring.
- Process pooling, retries, quota detection and worker recycling.
- Content-addressed verdict caching and changed-file batch selection.
- A calibration corpus and deterministic checks; the Chromium capture
  pipeline records images, DOM, accessibility, readiness, console and layout
  evidence for a browser matrix.
- Local static hosting (`serve`) and advisory audit reports; versioned coverage
  contracts for declared surfaces, transitions and exclusions.
- Configured mode reading the first existing config file (on Linux,
  `$XDG_CONFIG_HOME/visual-rubric/config.toml`, defaulting to
  `~/.config/visual-rubric/config.toml`, falling back to
  `/etc/visual-rubric/config.toml` without layering).

## Non-goals

- Replacing unit, integration or snapshot tests. Rubrics judge what structure
  cannot express.
- Fabricating, synthesizing or substituting missing screenshots, reports or
  captures. The tool reports missing artifacts instead of improvising.
- General screenshot diffing or a design system.
- Giving the reviewing model write access or permission approval.
- Treating a fake or pipeline-only pass as a semantic verdict.

## Direction

Version 0.4.0 added coverage contracts, the calibration corpus with browser
capture, all-feature package checks and the MSRV check. It broke compatibility
by removing the public ACP argument-building re-export. Subsequent 0.4.x
releases shipped fallback `opencode acp` launch (`0.4.3`), advertised model,
effort and read-only mode negotiation including OpenCode's `plan` mode
(`0.4.4`), and option refresh after model selection (`0.4.5`). Custom launch
arguments remain separate: `configured --mode direct` still uses inferred
arguments rather than `[rubric].args` or `--acp-arg`. Earlier additions include
the capture pipeline with content-addressed verdict caching and calibration,
ordered sequence evaluation, and rubric model configuration through ACP.

## Place in the fleet

Canix takes the repository as the `visual-rubric` flake input and runs it from
Infernix on atlas in direct mode against OpenCode. Regicide's autonomous QA plan
uses it as a gate and forbids weakening visual-rubric, SSIM or baseline rules
to get green results. The repository ships the `visual-rubric` skill used by
downstream projects.
