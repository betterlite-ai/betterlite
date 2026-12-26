# Aggregator HTTP scenarios

To replay the deployment switch against a built gateway, run this from the workspace root.

```sh
cargo run --locked -p betterlite-oracle -- tools/oracle/cases/http/aggregator-structured/fireworks-responses-folding.yaml
```

The two planet questions share the same input and instructions. Compare the
provider requests when diagnosing a difference, since both providers can
return a valid answer even if the proxy selected the wrong deployment.

| Deployment | Mock path | Request body |
| --- | --- | --- |
| `fw-responses` | `/inference/v1/responses` | Both developer text parts follow the original instructions, separated by blank lines. Only the user message remains in `input`. |
| `pplx-fast-search` | `/v1/responses` | Both messages have `type: message`. The original instructions stay separate and `preset: fast-search` replaces `model`. |

The next request switches back to Fireworks and receives a mock 400. Its
captured path and authorization should match the first deployment again.
The oracle compares the client error status, type, param and code after the
proxy handles the error.

On successful steps, each `capture` requires a scalar at its response pointer
on both sides. A missing capture can therefore reveal two matching error
responses. The whole-body comparison checks the remaining fields.
