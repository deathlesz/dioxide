# Authentication

[Usage](../README.md) · [Commands](commands.md) · [Configuration](configuration.md) · [Troubleshooting](troubleshooting.md)

dx supports four billing routes. A model pin is `route:model-id`; the prefix selects the account billed (`openrouter`, `opencode-go`, `chatgpt`, or `litellm`). A request never falls back to a different route when credentials are missing.

## Sign in

Set an environment variable for an API-key route, or save a credential with `dx login`:

```bash
dx login chatgpt                 # browser sign-in (eligible ChatGPT plan)
dx login openrouter              # masked API-key entry
dx login opencode-go             # masked API-key entry
dx login litellm                 # gateway URL (blank keeps current), then masked key
dx login litellm --url https://gateway.example.com   # save URL without the URL prompt
```

`--url` is accepted only by `dx login litellm`. Interactive terminal entry hides the key; Escape or Ctrl-C cancels. Piped stdin reads one line as the secret, so scripts can use `printf '%s\n' "$KEY" | dx login openrouter` without putting the key in argv. Do not put keys in shell history or config files.

The TUI offers the same sign-in flows during first-run onboarding (ChatGPT, OpenRouter, OpenCode Go, LiteLLM, or skip) and from `/login [provider]`. Reopening onboarding while already signed in adds a `Continue with current sign-in` row so model discovery does not require signing in again, while keeping provider sign-in choices reachable. After credentials arrive, onboarding discovers models and opens the model picker; selecting a model saves it as the TUI's remembered default (`$XDG_STATE_HOME/dx/last_model.json`) and proceeds to the composer.

**ChatGPT:** `dx login chatgpt` (or `/login chatgpt`) starts a browser sign-in for an eligible subscription. Over SSH or without a browser, dx shows a URL to open locally; paste the final callback URL back into dx. `Ctrl+O` opens the current authorization URL. `dx logout chatgpt` clears the stored login; sign out of the OpenAI account as well if the device is shared.

**LiteLLM:** the route needs a gateway URL and an API key. URL precedence is `LITELLM_BASE_URL`, the URL saved by `dx login litellm`, `provider.litellm_base_url`, then `http://localhost:4000/v1`. Use `https://` for a remote gateway; a bare `host:port` normalizes to `http://`. Invalid saved URLs are reported instead of silently falling back; re-save with `dx login litellm --url <URL>`.

## Precedence and storage

| Source | Behavior |
| --- | --- |
| Environment (`OPENROUTER_API_KEY`, `OPENCODE_GO_API_KEY`, `LITELLM_API_KEY`, `LITELLM_BASE_URL`) | Always overrides the saved value for that route. |
| Saved credentials in `$XDG_STATE_HOME/dx/auth.json` | Owner-only (0600) JSON written atomically; created by `dx login` or TUI sign-in. |
| ChatGPT login | Stored in the same owner-only file; refreshed by dx when needed. |
| `dx config` / TOML | Never stores credentials. |

When an environment variable wins, `dx login` reports `... is set, so <route> stays connected through the environment.` after saving, and `dx logout` reports that the route remains connected through the environment. Unset the variable to actually disconnect that source.

## Verify credentials

```bash
dx doctor
dx doctor --format json
```

`dx doctor` checks the selected route (configured model pin, or an authenticated remembered TUI fallback from `last_model.json` when no model is configured) without contacting providers. If that route is authenticated, the check passes and summarizes only the configured providers. If it is missing, the check fails with route-specific guidance. With no selected model it fails when no credentials are configured, passes when all four routes are present, and otherwise warns with `missing optional provider credentials: ...` for the remaining routes. A route with missing credentials is a failed `credentials` check with route-specific guidance:

```text
dx: OpenRouter credentials are missing. Run dx login openrouter or set OPENROUTER_API_KEY.
dx: OpenCode Go credentials are missing. Run dx login opencode-go or set OPENCODE_GO_API_KEY.
dx: LiteLLM credentials are missing. Run dx login litellm or set LITELLM_API_KEY.
dx: ChatGPT credentials are missing. Run dx login chatgpt.
```

The same messages are printed by `dx run` before starting a turn when the selected route has no usable credential (before opening a new session; for a resumed session after opening the existing journal, without mutating it) with exit code 2, empty stdout, and no provider request. `dx doctor` never prints secret values and never refreshes or writes `auth.json`; if the credential store is malformed it reports the file path and fails rather than using a partial login.

## Remove credentials and revoke access

```bash
dx logout openrouter
dx logout opencode-go
dx logout litellm                # forgets the saved key and gateway URL
dx logout chatgpt
```

Logout removes only that route's saved entry; other providers are unaffected. A CLI `dx logout` affects the next run; `/logout` in a running TUI updates that session's routing immediately and warns if an environment credential keeps the route connected. A malformed `auth.json` or an in-progress credential refresh can make logout fail with an error; retry after the refresh settles or fix/delete the malformed file. Environment credentials are not removed by logout—unset the variable and revoke the key at the provider dashboard.

Sessions and other local state are separate: `dx logout` does not delete session journals or exports, which can contain sensitive transcript content. See [Sessions](sessions.md).
