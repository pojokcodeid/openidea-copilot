# Copilot Suggestions for OpenIDEA

Ghost text as you type — the Copilot-style inline suggestion — with **three
backends you can switch between**, the way
[copilot.lua](https://github.com/zbirenbaum/copilot.lua) does it for Neovim:

| Backend | What it needs |
| --- | --- |
| **GitHub Copilot** | A Copilot subscription and a one-time device-code sign-in. No language server, no `npm install`. |
| **OpenAI-compatible** | An endpoint and an API key: OpenAI, DeepSeek, OpenRouter, LM Studio, vLLM, … |
| **Ollama (local)** | `ollama serve` on this machine and a pulled model. |

Suggestions arrive as ghost text at the caret in every language, cancelled the
moment you keep typing.

## Install

```sh
./scripts/build.sh          # cargo build --release --target wasm32-wasip2 + openidea-plugin check
openidea-plugin pack plugins/copilot   # optional: pojokcodeid.copilot-0.1.0.oiplugin
openidea-plugin link plugins/copilot   # load it in the IDE without installing
```

## Setup

### GitHub Copilot

1. Run **Copilot: Sign In to GitHub** (Command Palette or *Tools* menu).
2. The browser opens at `github.com/login/device`; enter the code the plugin
   shows. Approval is polled in the background, so you can keep working.
3. The plugin exchanges the GitHub token for a short-lived Copilot session and
   remembers the endpoint GitHub hands out. The session is renewed on its own
   about two minutes before it expires.

**Copilot: Sign Out** forgets both tokens and everything derived from them.

### OpenAI-compatible

1. Store your key in **Settings › Plugins › Copilot Suggestions › API key**
   (it goes to the system keychain and is only ever injected into a request
   aimed at the endpoint you configured).
2. Pick the backend with **Copilot: Choose Backend**, then set the endpoint and
   model — in Settings, or with **Copilot: Set Endpoint URL** / **Set Model**.

`Set Endpoint URL` also reaches for the host once, from the command. That is
the only place the IDE can ask for permission to a host the manifest does not
name, so choose *Always allow* there if you want later suggestions to get
through to a custom proxy.

Defaults: `https://api.openai.com/v1` + `gpt-4o-mini` (chat) or
`gpt-3.5-turbo-instruct` (completions).

### Ollama

Defaults: `http://localhost:11434` + `qwen2.5-coder:1.5b`, fill-in-the-middle
through `/v1/completions`. Pull a model first:

```sh
ollama pull qwen2.5-coder:1.5b
```

## Commands

| Command | Does |
| --- | --- |
| `Copilot: Sign In to GitHub` | Device-code sign-in for the Copilot backend |
| `Copilot: Sign Out` | Forget the tokens and the session |
| `Copilot: Enable / Disable Suggestions` | Quick toggle (overrides the setting until toggled back) |
| `Copilot: Choose Backend` | Copilot / OpenAI-compatible / Ollama |
| `Copilot: Set Endpoint URL` | Base URL of the server (asks for network permission) |
| `Copilot: Set Model` | Model id, as the backend lists it |
| `Copilot: Show Status` | Backend, sign-in state, endpoint, model, on/off |

The status bar shows **Copilot**; clicking it runs *Show Status*.

## Settings

**Settings › Plugins › Copilot Suggestions › Suggestions**

- **Backend**, **Endpoint URL**, **Model**, **Request style** (`auto`,
  `chat`, `completions`)
- **Enable suggestions**, **Minimum characters**, **Context before/after the
  caret**, **Disabled languages**

A command-written value lives in the plugin's storage and wins over the
Settings value, so *Set Model* is never silently overridden by a stale setting.

## Permissions

`storage` is required. Everything else is optional and only needed by the
backend you actually use: `secrets` and the `net:*` hosts (github.com,
api.github.com, `*.githubcopilot.com`, api.openai.com, api.deepseek.com,
openrouter.ai, localhost, 127.0.0.1) plus `net:ask` for endpoints you type
yourself. Nothing is sent anywhere until you choose a backend and, for Copilot,
sign in.

## How it works

- One `inline-completion` provider; the IDE's own ghost text UI renders the
  result (accept with *Tab*, dismiss with *Esc*).
- The request carries the text before and after the caret. For `chat` style the
  model is asked to continue the code at a `<cursor/>` marker; for
  `completions` style it gets a plain `prompt` + `suffix` pair, which is what
  local code models are trained on.
- Tokens are declared secrets. The plugin never reads them: it writes
  `{{secret:name}}` into a header and the IDE fills it in on the way out.
- Failures are reported once — with what to do next (missing network grant,
  missing API key, expired sign-in, model not pulled, server not running) —
  instead of once per keystroke. A request cancelled by your own typing is not
  a failure and stays silent.

## Tests

```sh
cargo test
```

Eleven tests run against the SDK's `MockHost`: the Ollama fill-in-the-middle
request, the Copilot request with its headers and injected session, session
refresh before a suggestion goes out, the whole device-code flow (code shown,
poll → pending → approved → exchange), sign-out, quiet behaviour when
cancelled/disabled/unsigned, permission advice, command switching and the
answer cleaning.

## Notes and limits

- The GitHub Copilot backend speaks the HTTP API directly (device flow →
  `copilot_internal/v2/token` → the inference endpoint GitHub returns). It is
  not a documented public API; GitHub can change it. The flow mirrors what
  other clients do — the reference for the endpoints and headers used here is
  [skaft-software/octet](https://github.com/skaft-software/octet)'s Copilot
  auth.
- No chat panel, agent mode or diff view: this plugin is only the inline
  suggestion. For a Copilot chat sidebar in OpenIDEA see
  [BadJacky/openidea-copilot](https://github.com/BadJacky/openidea-copilot).
- Only one suggestion per keystroke batch; long generations are cut by the
  `max_tokens` the plugin sends (96–160), which is what ghost text needs.

## License

MIT
