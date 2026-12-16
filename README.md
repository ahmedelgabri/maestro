# Maestro

**Maestro is experimental.** The interface and storage format may change. Use it in projects you trust and review proposed actions before approving them.

Maestro (`ma`) is a terminal interface for Pi, Claude Code, Codex and Antigravity. Start a chat in a project, switch models mid-conversation, review edits and come back to a running agent after closing the terminal.

Each agent uses its own credentials, tools, permissions and conversation history. You can run several chats at once. Delegation is off by default. The [opt-in development tools](docs/CONTRACT.md#experimental-delegation-tools) can launch real local agents and incur model charges. Pi has launched two reviewers from a plain-language request over MCP. The Workers panel distinguishes reported completion from incomplete work. Maestro does not verify the quality of a review.

## Run from source

You need Rust 1.93 or newer, a C compiler for bundled SQLite, and at least one configured agent CLI on your `PATH`: `pi`, `claude`, `codex` or `agy`. Sign in with that CLI first. Install `rg` if you want to search for files with `@`.

```sh
cargo run --locked
```

Maestro opens a draft in the current directory. Use `/project` to work somewhere else. To install the `ma` command from this checkout, run `cargo install --locked --path .`.

## Start a chat

1. Choose an agent with `/agent` and a model with `/model`. Use `/effort` to change the reasoning level when the model supports it.
2. Type a prompt and press **Enter**. If Maestro asks you to choose a model, press **Enter** again after selection to send the draft.
3. Press **Ctrl+G** when an agent needs approval. **Esc** leaves the request pending. Agents may also run tools without prompting if their own permissions allow it.
4. After an edit, press **Esc** then **d** to inspect the recorded diff. Use **[** and **]** to move between edits and **i** to return to the composer.

Use `/permissions` with Claude Code, Codex or Antigravity to set the agent's permission mode. Maestro remembers ordinary choices for this project and agent profile. **Bypass permissions** requires confirmation and applies to one chat only. Pi has no native mode picker.

Press **Ctrl+P** to open the command picker without clearing your draft. Type `$` in an empty composer to pick a skill, or `@` to insert a project-relative file path. Maestro inserts the path, not the file contents.

## Leave and return

**Quitting Maestro leaves agents running.** Press **Esc** then **q** to quit. Run `ma` again and open `/agents` to reconnect. Use `/end` to close an idle chat or `/kill` to stop a busy or unresponsive worker. Both require confirmation.

From the shell, `ma ls` lists live workers. Use `ma show worker:<uuid>` for a running chat or `ma show --agent <agent> <conversation-uuid>` from the original project for saved history. Worker IDs and conversation IDs can differ.

Maestro stores unsent drafts as plain text in its local state database. Keep the [state directory](docs/USAGE.md#local-history-and-storage) private.

## Documentation

- [User guide](docs/USAGE.md) — setup, commands, shortcuts, approvals and troubleshooting
- [Architecture](doc/archetecture.md) — processes, message flow, delegation and recovery
- [Product direction](docs/PRODUCT.md) and [terminal design](docs/UX.md) — planned workflows
- [Integration contract](docs/CONTRACT.md) — agent protocols and safety rules
- [Verification log](docs/log.tsv) — what has been tested and what remains unverified
