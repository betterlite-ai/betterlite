# Betterlite for VS Code

Chat in VS Code with every model your Betterlite AI Gateway exposes. The extension registers the gateway as a language model provider, so its models appear in the chat model picker with the price, context size and reasoning effort controls the gateway reports for each one.

## What it does

The model list comes from the gateway's `GET /model_group/info` endpoint, read with the virtual key you configure, so the picker shows the chat models that key can use. Each model shows its input and output price per 1M tokens, and its context limits come from the gateway so VS Code sizes prompts correctly. A model whose gateway entry lists `supported_reasoning_efforts` gets a Reasoning Effort menu in the picker's Configure Model menu, and the chosen effort is sent as `reasoning_effort` with the request. Chat requests go to `POST /v1/chat/completions` on the gateway as streaming completions, so routing, fallbacks and spend tracking apply as usual.

## Setup

1. Install the extension.
2. Run `Chat: Manage Language Models` from the Command Palette and pick `Betterlite`.
3. Enter a name for the connection, your gateway URL (for example `https://gateway.example.com`), and a Betterlite virtual key. The key is stored in VS Code's secret storage. The manifest default `http://localhost:4000` is only a starting value; enter the address your gateway actually listens on.
4. Open the chat model picker. The gateway's chat models are listed under the name you chose.

Add the provider again with another name to reach a second gateway or another key. Run `Betterlite: Refresh Models` after the gateway's model list changes. To change the key of an existing connection, use the gear on its row in the Language Models editor (`Update API Key`, `Delete`); to change the URL, open its entry with `Open in Language Models (JSON)` from the same menu. If the stored key is lost, the editor shows a `missing its API key` row for that connection until you update it.

## Requirements

VS Code 1.115 or newer, and a Betterlite gateway the key can reach. The key needs access to at least one model group whose mode is `chat`.

## Development

Nothing is published from this repository; build and install the extension locally.

```
npm ci
npm run typecheck
npm test
npm run package
```

`npm run package` writes a `.vsix`, which you can install with `code --install-extension betterlite-vscode-<version>.vsix`.
