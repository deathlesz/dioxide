# Telegram

`dx telegram` runs in the foreground in the current project. No daemon, public port or webhook is needed. Stop with Ctrl-C. This is not a mirror of the TUI.

**Allow only users you trust with your OS account.** Every allowed user can run `/code`, even if you start in plan mode. Coding commands can read credentials and other journals, change files outside the project, and access the network. Separate conversations share files, provider accounts and costs. Concurrent edits can conflict. Telegram bot chats are not end-to-end encrypted.

## Setup

1. Configure your provider and model locally as for [dx](../README.md). Create a dedicated bot with Telegram's `@BotFather` using `/newbot`. Keep its token private. Use numeric user IDs, not usernames or phone numbers.
2. In Bash, read the token without putting it in shell history. Replace the sample ID with yours:

   ```bash
   read -rs -p 'Bot token: ' token; echo
   DX_TELEGRAM_BOT_TOKEN="$token" dx telegram --allow-user 123456789
   unset token
   ```

3. Wait for the ready message, then send `/start` in a private chat with your bot. Group, edited, forwarded and unauthorized messages are ignored. Use only one poller per bot. Remove any existing webhook first; dx does not remove it for you.

For persistent access, put this in your **user** config (`dx config path`) or an explicit `--config` file, then omit `--allow-user`:

```toml
[telegram]
allowed_user_ids = [123456789, 987654321]
```

Repeated `--allow-user` replaces the configured list for one launch. Restart to apply access changes. Sessions start fresh; queued offline updates are discarded at startup. Normal dx journals remain on disk. Neither `--resume` nor `--continue` is supported. A disconnected bot can catch up while the same process is running; delivery is not durable. Check the terminal for transport errors before resending work.

## Chat

Send text to start work or steer it at the next safe point. Send a single photo or supported image file when idle, optionally with a caption. Albums are unsupported. The bot shows typing and formatted final responses, not tool logs or reasoning. Session warnings and errors include their details, formatted with Markdown and emoji labels. Tap a choice, or toggle multiple choices and tap Done. Reply directly to the current question to submit custom text with any checked options. Send ordinary prompts as new messages, not replies.

`/reasoning` without an argument opens inline buttons for the levels the current model supports; choosing one updates the session. `/model` lists models with display names and exact selectors to send.

| Commands | Action |
| --- | --- |
| `/start`, `/help`, `/status` | Show controls or current mode, model and activity. |
| `/cancel`, `/new` | Interrupt work and pause members, or start fresh when idle. |
| `/plan`, `/code` | Change this session's mode. |
| `/model [route:model-id]`, `/reasoning [level]` | List or choose a model or effort for this session. |
| `/usage`, `/compact` | Show current session usage or summarize context. |
| `/btw <question>`, `/fork`, `/handoff` | Ask a side question, branch the conversation or continue with a summary. |
| `/skill:<name> [value]` | Invoke a skill. |
| `/process`, `/agents`, `/tasks`, `/mcp` | Request a snapshot. |
| `/swarm [--budget <usd>] <task>` | Start a swarm. |
| `/swarm board`, `/swarm status`, `/swarm budget <usd>`, `/swarm finish` | Inspect or control the swarm. |

On startup dx publishes the fixed command list as the bot's Telegram command menu; `/skill:<name>` commands remain typed because Telegram command names allow only letters, digits and underscores. The `telegram` Cargo feature is enabled by default. To build just this frontend, use `cargo build -p dx --no-default-features --features telegram`.
