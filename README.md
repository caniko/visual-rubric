# visual-rubric

<!-- simit:badges:start -->

[![CI](https://img.shields.io/badge/CI-managed-2088ff)](.github/workflows/ci.yaml) [![Nix](https://img.shields.io/badge/Nix-drift-5277c3)](flake.nix) [![crates.io](https://img.shields.io/badge/crates.io-publishable-f46623)](https://crates.io/crates/visual-rubric) [![artifacts](https://img.shields.io/badge/artifacts-configured-2ea44f)](.github/workflows/release.yml)

<!-- simit:badges:end -->

`visual-rubric` uses `codex-acp` for local, AI-assisted visual UX review.
Deterministic tests verify structure; screenshot rubrics can catch layout,
hierarchy, and readability regressions.

Library and CLI:

- `evaluate_image_rubric_with_options` for one-off checks.
- `evaluate_image_rubric_with_config` for a custom `codex-acp`
  binary, environment, or working directory.
- `evaluate_image_sequence_rubric_with_options` for ordered interaction
  checkpoints. It caps frames and can require semantic before/after
  transition assessment.
- `RubricPool` for repeated checks with process reuse, retry backoff, quota
  detection, and worker recycling.
- `BatchRubricRun` for caller-provided asset batches with changed-file
  selection, partial-error reports, ACP log capture, and optional issue
  classification hooks.
- `visual-rubric` CLI for image checks, local static hosting, screenshot
  capture, and advisory audit reports.

Feature flags: the crate defaults to no features. `fake-codex-acp` builds the
`fake-codex-acp` test helper binary and enables `codex-acp` (and transitively
`pool`), exposing those image and pool APIs. The Rust batch example needs only
the `batch` feature. Building with `audit,pipeline` enables all CLI examples
below (`audit` also enables `codex-acp`; individual subcommands may need fewer
features), while running them additionally requires Chromium for browser
commands, the selected ACP backend for model checks, and `[vision].url` or
`--vision-url` for configured pipeline mode.

Supply project criteria in `system_prompt`. Custom prompts replace the entire
default prompt, so include the JSON verdict contract (`verdict` as `pass` or
`fail`, `reason`, and `anomalies`); the default covers only generic screenshot
breakage such as clipped text, overlapping controls, blank regions, illegible
contrast, and visibly broken layout.

```sh
visual-rubric \
  --image site-desktop.png \
  --question "Does the install flow make prerequisites, commands, and next steps clear?" \
  --system-prompt "You are auditing a software project website install section. Return only JSON with verdict (pass or fail), reason, and anomalies."
```

The explicit subcommand takes the same options:

```sh
visual-rubric image \
  --image site-desktop.png \
  --question "Does the install section stay readable?"
```

One labelled multimodal request lets the rubric assess both the ordered
checkpoints and the interaction between them:

```sh
visual-rubric sequence \
  --frame menu=target/menu.png \
  --frame settings=target/settings.png \
  --question "Did opening Settings produce the expected usable panel?"
```

The default sequence limit is eight frames with transition assessment enabled.
On Linux, configuration is loaded from the first existing file—checking
`$XDG_CONFIG_HOME/visual-rubric/config.toml` (defaulting to
`~/.config/visual-rubric/config.toml`) and falling back to
`/etc/visual-rubric/config.toml` without layering or merging—where deployments
can configure `[sequence]` defaults. Override the limit locally with
`--max-frames`; use `--no-require-transition` only for single-state diagnostics.

For generated assets, callers can keep project-specific discovery downstream
and use the crate for batching (requires the `batch` feature plus a direct
`sha2` dependency for the hashing closure below; with only the `batch` feature
enabled, this example requires `opencode` on `PATH`):

```rust
use sha2::{Digest, Sha256};
use visual_rubric::{
    AssetSnapshot, BatchRubricConfig, BatchRubricRun, PoolConfig, SelectionMode,
    diff_snapshots,
};

let sha256_hex = |bytes: &[u8]| format!("{:x}", Sha256::digest(bytes));
let before = AssetSnapshot::capture(["target/site/install.png"], sha256_hex)?;
// ... regenerate target/site/install.png ...
let after = AssetSnapshot::capture(["target/site/install.png"], sha256_hex)?;
let changes = diff_snapshots(&before, &after);
let report = BatchRubricRun::new(BatchRubricConfig {
    pool: PoolConfig::default(),
    question: "Does this image pass visual QA?".to_owned(),
    selection_mode: SelectionMode::ChangedOnly,
    cache_dir: Some("target/visual-rubric/cache".into()),
    classifier: None,
})
.run(&changes);
```

Iterate locally against an existing built static site (substitute your own
static root and page path for the placeholders below): serve the directory,
capture browser screenshots, and write a report:

```sh
visual-rubric audit \
  --root website/public \
  --path __audit/install.html \
  --browser chromium \
  --browser-arg=--disable-dev-shm-usage \
  --wait-ms 250 \
  --capture-retries 1 \
  --viewport desktop=1440x1100 \
  --viewport mobile=390x1800 \
  --question "Does this install section make the next action obvious?" \
  --report target/visual-rubric/report.json
```

Versioned JSON audit reports include aggregate status, capture URL, elapsed
time, requested model and effort, rubric flags, and one rubric result per
screenshot. Use `--fail-on-rubric` to fail CI on rubric failures or rubric
errors.

`capture` uses one Chromium session for a versioned browser matrix and writes
full-page/viewport images plus DOM, accessibility, readiness, console, and
deterministic layout evidence:

```sh
visual-rubric capture \
  --root tests/fixtures/calibration-site \
  --job tests/fixtures/calibration/corpus.json \
  --output target/visual/captures \
  --manifest target/visual/capture_manifest.json \
  --report target/visual/run_report.json \
  --preset ui-regression \
  --fake-pass
```

Use `--fake-pass` only to test capture/report plumbing, not for a semantic
visual verdict.

Then check calibration fixtures without a model call:

```sh
visual-rubric calibrate \
  --corpus tests/fixtures/calibration/corpus.json \
  --manifest target/visual/capture_manifest.json \
  --report target/visual/deterministic_report.json
```

The deterministic gate catches declared DOM/layout/runtime classes and
complements semantic screenshot review without replacing it.

Select the backend in your `config.toml` (on Linux, use the lookup order above;
on other platforms, pass `--config <path>` to specify the file explicitly), then
run:

```sh
visual-rubric configured \
  --image site-desktop.png \
  --question "Does this page stay readable?"
```

Set `mode = "direct"` for direct `codex-acp` screenshot review, or
`mode = "pipeline"` for Qwen3-VL extraction followed by ACP rubric scoring.
`--mode direct` and `--mode pipeline` override the TOML mode for one run.

Inspect an existing built static site manually without rubric evaluation
(replace `website/public` with your built site directory):

```sh
visual-rubric serve --root website/public --port 1111
```

The model must return strict JSON:

```json
{ "verdict": "pass", "reason": "short reason", "anomalies": [] }
```
