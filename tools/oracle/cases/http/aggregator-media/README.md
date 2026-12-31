# OpenRouter image HTTP scenarios

Run the three scenarios and the hosted-platform regression against the same
built gateway from the workspace root.

```sh
cargo run --locked -p betterlite-oracle -- \
  tools/oracle/cases/http/aggregator-media/openrouter-generation.yaml \
  tools/oracle/cases/http/aggregator-media/openrouter-edit.yaml \
  tools/oracle/cases/http/aggregator-media/media-auth-errors.yaml \
  tools/oracle/cases/http/hosted-platform-remainder
```

All deployments point at the mock. Even the full chat URL and the base with
a trailing slash should produce a single `/api/v1/chat/completions` suffix.
The defaults deployment keeps `/gateway?route=/chat/completions` intact on
both routes. It supplies `n: 2` unless the caller overrides it, removes
`quality` before mapping and drops the unsupported `response_format`.
The captures require image data or usage on each success so two matching
error responses cannot pass.

| Scenario | What to look for in the transcript |
| --- | --- |
| Generation | One text message without modalities. The lighthouse has 9 text input tokens and 2580 image output tokens. The kite has no reported cost. |
| Edit | The PNG and JPEG data URLs precede the text in upload order. For the rainbow, 516 of 524 input tokens belong to the images. The portrait has no text part. |
| Auth errors | The first two calls leave the mock untouched. The next two calls each consume a 401 on separate deployments so cooldown cannot mask an upstream failure. |

Charged replies expose `x-litellm-response-cost`. On both routes a
reported usage cost takes precedence over the price in the upstream header.
Edits compare the deployment name, group, retry and fallback counts, plus
`llm_provider-x-litellm-response-cost` and both names for the remaining
request count. The starry night edit reports 0.0387243 from usage even
when the upstream header says 0.25. Omitting the usage cost makes both
cost headers read 0.25. Each scenario ends with one image and no upstream
price. The gateway then uses the selected deployment's
`litellm_params.output_cost_per_image` rate of 0.16.

Only the local creation timestamp and the wording of error messages are
excluded from body comparisons.
