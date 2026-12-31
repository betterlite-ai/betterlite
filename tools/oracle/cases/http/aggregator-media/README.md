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
Generation inherits `seed`, `temperature`, `presence_penalty` and
`frequency_penalty` from the deployment. The router supplies `top_p: 0.4`
over the deployment's `0.8`. The next request overrides all five, including
an explicit zero for `presence_penalty`. The caller then drops `top_p`,
`image_config`, `stop_token_ids` and `return_token_ids`. This replaces the
deployment drop list and lets `quality` reach the mapper.

On the deployment with the full chat URL, the router supplies `top_k: 17`
and `image_config` with a 4:3 aspect ratio. It also supplies
`stop_token_ids: [1, 2]` and `return_token_ids: true`. The next request
overrides these four options with zero, 3:2, `[3]` and `false`.
The night request clears the default stop IDs with an empty list. The
provider body omits `stop_token_ids` and keeps `return_token_ids: false`.
The kite request drops `top_k` and `image_config` so its size still maps
to 1:1. The other size and quality cases also drop the router's
`image_config` to exercise the provider's mapping.
The captures require image data or usage on each success so two matching
error responses cannot pass.

| Scenario | What to look for in the transcript |
| --- | --- |
| Generation | One text message without modalities. The lighthouse has 9 text input tokens and 2580 image output tokens. The kite has no reported cost. The tools and search deployments reject unsupported defaults before transport. |
| Edit | The PNG and JPEG data URLs precede the text in upload order. For the rainbow, 516 of 524 input tokens belong to the images. The portrait has no text part. |
| Auth errors | The first two calls leave the mock untouched. The next two calls each consume a 401 on separate deployments so cooldown cannot mask an upstream failure. The last edit retains HTTP 413 for “Request too large”. |

Charged replies expose `x-litellm-response-cost`. On both routes a
reported usage cost takes precedence over the price in the upstream header.
Edits compare the deployment name, group, retry and fallback counts, plus
`llm_provider-x-litellm-response-cost` and both names for the remaining
request count. The starry night edit reports 0.0387243 from usage even
when the upstream header says 0.25. Omitting the usage cost makes both
cost headers read 0.25. Both image routes also receive a single image
without an upstream price. Both use the selected deployment's
`model_info.output_cost_per_image` of 0.16 and inherit its size and quality
defaults when the caller omits them. The pixel-priced deployment charges
0.000001 per pixel. OpenRouter maps the requested 512x512
size into `image_config`, so the calculator uses its default 1024x1024
dimensions and charges 1.048576.

The edit defaults also supply `X-Source` in `headers` and `X-View` in
`extra_headers`. Both maps set `X-Title`, and the latter wins. The final
edit gets a 503 from the primary deployment and succeeds through the
pixel-priced fallback. The primary receives the caller’s low quality as
1K. The fallback target overrides it with high quality (4K) and `n: 2`.
The response should show zero retries and one fallback.

The Rust HTTP test `edit_deployment_headers` checks that both the configured
and generated credentials stay out of the generation JSON body. See
`docs/deviations/B041.yaml` for the difference from LiteLLM.
`generation_router_options` compares the whole provider request, including
the nested `provider` option and token ID controls. It checks that the
mapper removes empty lists, that the router can drop one token ID option
independently, and that credentials and routing controls stay out of the
JSON. `generation_sampling_defaults` checks
explicit drops of defaults and overrides.
In `gemini_fallback_mask`, the primary drops the uploaded mask
and returns 503. Gemini applies its own drop policy to the original upload.
If it rejects the mask, the client receives the primary 503 and the mock
receives no second request.

Only the local creation timestamp and the wording of error messages are
excluded from body comparisons.
