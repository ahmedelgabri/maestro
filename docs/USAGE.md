# Maestro user guide

[Maestro](../README.md) is experimental. It runs local Pi, Codex, Claude Code and Antigravity workers directly, without opening terminal sessions or panes. Maestro never types into terminals or captures scrollback.

## Run

Use Rust 1.93 or newer and a C compiler to build the bundled SQLite library. Local chat, worker discovery and saved history do not require Rex. Only `ma hosts` and explicit `-H` queries use the Rex CLI.

```sh
cargo build --locked
./target/debug/ma
```

| Command | Result |
| --- | --- |
| `ma` | Start typing in a local chat draft. When piped, print the live session list instead. |
| `ma new [--cwd <path>]` | Start Pi in the specified local project directory and print its worker ID. Defaults to the current directory. |
| `ma ls` | Print live agents, states, projects, worker IDs and conversation IDs as tab-separated text. |
| `ma kill worker:<uuid>` | Confirm and stop one local Maestro worker, even if its agent is busy. Use the full LOCATION from `ma ls`. |
| `ma show <worker-id>` | Print available history for a live local worker from its full `worker:<uuid>` ID. |
| `ma show --agent <pi\|claude\|codex\|agy> <uuid>` | From the project directory, print a saved conversation by full UUID without starting or resuming an agent. |
| `ma hosts` | List configured Rex host labels. |
| `ma -H <host> ls` | Query one Rex host without installing Maestro there. |

## Start a chat

Run `ma` and type your prompt. The project defaults to the current directory. Use `/project` to change it. Use `/agent` to select Pi, Codex, Claude Code or Antigravity. On first send, choose a model, then press **Enter** again to submit. Choosing a model never sends your draft. Maestro starts a detached local worker in the project directory, confirms the model and conversation, and sends the prompt once. A project name and short conversation ID distinguish chats without exposing prompt text.

Press **Ctrl+P** with a draft open, or type **/** in an empty composer. Commands, agents, models, effort levels, projects and live chats support case-insensitive fuzzy search. Type letters in order, for example `prj` for `/project` or `mdl` for `/model`. Use the arrows to select, **Enter** to confirm or **Esc** to cancel. Select **Insert as literal text** to pass a slash command to the agent. Pasting never triggers a Maestro command.

| Choice | Action |
| --- | --- |
| `/project` | Choose a local project directory for a new chat. The current chat keeps running. |
| `/agent` | Choose an agent for a new chat. Antigravity is experimental. |
| `/model` | Choose a model for the draft or switch models in an idle chat. Each provider and model appears once, regardless of effort. |
| `/effort` | Choose the reasoning effort for the selected model. The change applies to the next prompt, not a running turn. |
| `/permissions` | Choose native permissions in a draft or idle chat with Claude Code, Codex or Antigravity. |
| `/delegation` | [Configure child agents and files](#experimental-delegation) for a new local chat. |
| `/spawn` | [Start a task](#manual-tasks) in an idle chat with delegation enabled. |
| `/workers` | Inspect, cancel or retry a task in this chat. |
| `/agents` | Show all live local workers across projects for the current agent profiles, clearing filters. |
| `/chats` | Browse live conversations with the current filters. On wide terminals the list can appear beside the open chat. **Esc** or **→** returns without switching. |
| `/new` | Leave the conversation running and return to the project's new-chat draft. Unsent drafts are preserved. |
| `/end` | Close an idle managed chat after confirmation. Antigravity’s live diffs end with the worker. |
| `/kill` | Interrupt and stop the current local worker after confirmation. Force the agent to exit if needed. |

### Permissions

Type `/permissions` in an empty composer or use **Ctrl+P** with a draft open. Search by mode name, select with the arrows and press **Enter**. **Esc** cancels. The header shows the selected mode in a draft and the worker's reported mode in a chat. A change does not send the draft. It does not change other running chats or edit the agent's configuration.

Maestro saves ordinary choices per project and agent profile. Choose **Agent settings** in a draft to stop overriding the native configuration. If the agent cannot confirm your selection, check `/permissions` before sending again. A mode name is not a guarantee of filesystem isolation.

| Agent | Choices |
| --- | --- |
| Claude Code | Manual, Plan, Accept edits, Auto and Don't ask. **Don't ask** denies actions that would require approval. Bypass must be selected before launch. |
| Codex | Read-only, Workspace write, Auto review and Bypass permissions. **Auto review** uses workspace write with Codex's automatic reviewer. **Bypass permissions** disables approvals and the sandbox. |
| Antigravity | Default, Plan and Accept edits. Select **Auto** in an idle chat if the session offers it. Maestro remembers that choice for future drafts and checks it again at launch. |
| Pi | No `/permissions` command or mode indicator. **Ctrl+G** still opens native extension requests. |

**Bypass permissions** requires a separate confirmation with **Cancel** selected. It applies only to the selected chat. Quitting Maestro leaves that worker running with the same permissions. Starting another chat restores the previous ordinary choice.

### Model and effort

Use `/model` to choose **Gemini 4 Neon**, for example, then `/effort` to choose **High**. The chat header shows **Antigravity · Gemini 4 Neon · High**. You can search by friendly name, provider or native model ID. Searching for an ID such as `gemini-4-neon-low` finds the model without changing its effort.

Maestro remembers explicit effort choices separately for each project, agent profile, provider and model. Otherwise the agent supplies the default. The picker lists only advertised levels. If the model has no adjustable effort, Maestro tells you instead. With text in the composer, use **Ctrl+P** → **/effort**. Neither picker sends the draft or starts a new conversation.

Maestro remembers the chosen agent and model for a new draft in this project. The initial picker uses a temporary offline Pi RPC query without extensions or MCP, a Codex app-server query without starting a thread, a Claude Code initialization without session persistence, or `agy models`. Pi models supplied only by extensions require the live catalog. For those models Pi chooses the initial effort, and Maestro verifies any explicit override with the running agent. The live picker queries the running worker. If the model, effort or target changes between selection and delivery, Maestro refuses the prompt and keeps the draft.

## Skills, instructions and files

- In an empty composer, type `/` to search Maestro commands and skills together, or `$` for skills only. A matching command takes precedence: use `$model` for a skill named `model`. Select with **Enter**, add your request, then press **Enter** to send. Selecting a skill never sends it.
- For all four agents, both pickers show enabled skills from `~/.agents/skills/` and project `.agents/skills/` as reported by the selected agent. Project skills win when both are available. Maestro does not modify the agent's saved trust settings. Pi skips protected project skills in RPC mode unless Pi trusts that project.
- A selected skill appears as `$name` at the start of the draft. Maestro checks the selected name and path again before using the agent's native skill command or structured input. Pasting text does not select a skill.
- Type `@` at the start of a word to fuzzy-search files in the active project. This requires ripgrep (`rg`). The picker respects ignore files and skips `.git` and `.jj`. Choose multiple paths one at a time, for example `$review Check @src/main.rs and @"test data/input.txt"`. Only paths go into the prompt. The agent decides what to read under its permissions.
- Claude Code also lists native skills from its user and project skill directories. Maestro passes temporary skills-only plugins for the two `.agents/skills` directories, without installing anything. It uses Claude's published command names and hides the plugin prefixes in saved prompts.
- Antigravity requires `agy` 1.5.16 or later for shared skills. Maestro uses the read-only `/skills` catalog for paths and checks the running session's published commands before sending. If the selection no longer matches, the draft stays unsent.
- All four agents load applicable `AGENTS.md` files from the selected project using their own instruction rules. Maestro does not append another copy.

## Choose a project

Open `/project` to browse the current directory and recent projects. Type to filter the list. Use **↑/↓** to move, **→** to open a directory, **←** to go to its parent, and **Enter** to select. Choose `./` to use the directory you are browsing. You can also type or paste an absolute path or a path starting with `~/`. Maestro checks these paths exactly. A missing path does not select a similar directory.

Selecting a project opens its draft and restores its model preference. It does not start an agent, move a running conversation, or copy a draft between projects. The first send starts the selected agent in that directory. To launch Pi immediately from the shell, use `ma new --cwd "../second repo"`.

## Run a local agent

To start a separate Pi session before composing, use `ma new` or press **n** in `/chats` and confirm the directory. Use a Pi installation that supports `--mode rpc` and `--session-id` (tested with Pi 1.10.0). Put `pi` on the `PATH` of the shell that starts Maestro. Configure credentials and models in Pi. Reopen Maestro with the same Pi profile and state directory.

For Codex, install a CLI with `codex app-server --stdio` and paginated thread history (tested with 0.177.3). Configure credentials, permissions and providers in Codex. Use `/agent` → **Codex** and choose a model. Codex creates the native thread on first send. The worker ID and the native thread ID are different. `/model` selects a catalog entry for the next turn. Codex applies it on send, not when you close the picker. The worker checks the resulting thread, model and reasoning effort. A catalog entry does not guarantee provider access.

For Claude Code, put `claude` on your PATH (tested with 2.1.346). Use `/agent` → **Claude Code** and choose a model. Maestro starts a new stream-JSON session on first send. Maestro uses the normal Claude profile, including configured hooks, skills, plugins and MCP servers. Claude's print mode skips the [workspace trust dialog](https://code.claude.com/docs/en/permissions), so Maestro checks for saved trust before running Claude, including for model and skill lookups. If Claude has no applicable saved trust, Maestro shows the project path and asks before starting Claude. Choose **Cancel** (the default) or **Trust for this Maestro run**. Approval allows project hooks and MCP servers to run. It covers only that directory and Claude profile until you quit Maestro. It never submits a draft. If you have a remembered Claude model, use `$` to review trust before browsing skills. Trust in a parent folder does not cover a nested Git or Jujutsu repository, including one with only a `.jj` directory. Maestro does not change Claude's saved settings or your login. For managed chats, Maestro requests tool approvals over Claude’s native stdio channel. Catalog lookups cannot grant permissions.

### Antigravity (experimental)

Put `agy` on your PATH and sign in separately with `agy login`. Select **/agent → Antigravity** and a model. On first send, Maestro starts `agy acp --stdio` with the normal agent configuration and requests a new session in the project. Use a project you trust. Maestro selects the base model and thought level without requesting a permission mode change. **Sent to Antigravity worker** means the worker wrote the prompt to ACP and recorded it in memory. ACP replies when the turn ends, not when it starts.

Quit Maestro and reopen the running worker in `/agents` to reconnect. Use `ma show worker:<uuid>` while the worker is running. After shutdown, use `ma show --agent agy <conversation-uuid>` from the original project to read the native transcript. This does not start or resume Antigravity. Structured diffs are available only while the worker runs.

Signed-in tests with `agy` 1.5.30 verified streaming, command and file edit approvals, reconnection, inline diffs, `ma show`, `/end` and `ma kill`. The same conversation received a reply from Gemini 4 Neon Low, then another from Gemini 4 Carbon Medium after switching model and effort. The approved edit remained expandable after reopening Maestro. These tests disabled default customizations. An isolated offline Gemini profile verified skills, project instructions, file references, interruption and saved history.

## Work in a chat

| Key | Action in a managed conversation |
| --- | --- |
| `i` | Compose a prompt or reopen the saved draft. |
| Ctrl+N | Insert a newline. Bracketed paste also preserves line breaks. |
| ↑ / ↓ | In the composer, browse saved prompts in this chat. Down past the newest prompt restores the unfinished draft and cursor. Editing a recalled prompt makes it the new draft. Recall does not send or select a skill. |
| Ctrl+Z | Suspend Maestro in a shell with job control. Workers keep running. Use `fg` to return to the same screen. |
| Enter | Submit once when the agent is ready. Maestro does not queue prompts while it is working. |
| Esc | Save the draft and enter navigation. Press Esc again to return to the new-chat draft. |
| Ctrl+C | Cancel the open picker or confirmation. Otherwise, interrupt a working agent without losing the draft, or clear an idle composer's text. With an empty composer, press twice within two seconds to quit Maestro only. |
| Ctrl+U | Clear the editor. |
| `x` | Interrupt a running turn outside the editor. This does not stop the worker. |
| `q` | Quit outside the editor. Workers keep running. |

A private Unix socket connects Maestro to each local worker. Maestro checks the socket peer's user and process IDs, agent profile, project and native conversation UUID before sending. Each agent owns its tools and permissions. Maestro does not change the agent’s permission mode.

### Review a permission request

A waiting worker appears as **blocked** in `ma ls` and under **Needs you** in `/agents` and `/chats`. Open the chat and press **Ctrl+G** to see the project, proposed action and available decisions. The request does not take focus while you type. Details can include commands or file contents, so review them on a private screen.

- **↑/↓** selects a decision. **Enter** sends it. The default is **Decline**, **Cancel** or **Cancel turn**. In Codex, **Decline** skips the action and lets the turn continue. **Cancel turn** interrupts the turn. Use **Page Up/Page Down** to inspect long requests. Page to the end before allowing the action.
- **Esc** or **Ctrl+C** in the review leaves the request pending. Switching chats or quitting Maestro does not approve or decline it. Reopen the chat to answer while the worker is running and the request is still valid. If you quit before an extension acknowledges your prompt, the draft remains locked for review.
- A decision applies only to the displayed request. A changed patch needs a fresh review. **Decision sent** means the worker wrote the reply, not that the tool succeeded. Maestro does not retry an uncertain decision.

| Agent | Reviewable requests |
| --- | --- |
| Pi | Extension confirmations and selections, including native choices and timeouts. Pi itself does not ask before every tool call. |
| Claude Code | Bash, Read, Edit and Write. Decline or allow once. Edits show the proposed replacements. Writes show the new file contents, not a comparison with the current file. |
| Codex | Command and network approvals, plus file changes with a matching proposed patch. Session approval is offered where supported by the native request. |
| Antigravity | Commands and edits with a matching active tool and explicit one-time choices. Edits require structured diffs for every proposed change. With the [development probe](CONTRACT.md#read-only-parent-tool-probe) enabled, Ctrl+G can also review the registered Maestro context call. The experimental delegation tools require their own matching proposals. Other requests are cancelled. |

Unsupported requests, including free-form dialogs, broader permission grants and unverified patches, are rejected rather than approved. These controls require a worker started with approval support. Pi dialogs were verified with a real extension and Claude Code with a live Write approval. A live Codex command request offered **Cancel turn** and **Allow once**. The command ran only after **Allow once** was selected.

**Accepted** means the agent acknowledged the prompt, not that the provider succeeded. Failed turns show an error state, not the raw provider payload. Saved errors show a short explanation. For a Codex authentication error, run `codex login` in a separate terminal with the same Codex profile. For an expired Anthropic refresh token, run `pi auth login anthropic` in a separate terminal with the same Pi profile before retrying. If delivery is unknown, Maestro keeps the draft locked and never resends it automatically. Check history first. Use **Ctrl+R** in the editor to unlock the draft for a manual retry, or **Ctrl+U** to discard it.

### End a chat

Use `/end`, select **End chat** with **↓**, then press **Enter**. The default is **Keep chatting**. Send or clear any draft first. If the agent is busy, wait for it to finish or press **Ctrl+C** in the chat to interrupt the turn. Completing a reply, getting a provider error, and quitting Maestro do not end a chat.

Maestro asks the verified worker to shut down. The worker closes the agent's input, waits for it to exit and removes its socket. Other workers keep running.

After shutdown, read saved history from the project directory with `ma show --agent pi <uuid>`, `ma show --agent codex <uuid>`, `ma show --agent claude <uuid>` or `ma show --agent agy <uuid>`. A chat without any messages may have no saved history.

### Stop a working or stuck chat

- From the shell, copy the full `worker:<uuid>` from the LOCATION column of `ma ls`, run `ma kill worker:<uuid>` and type `yes`. Anything else cancels.
- In the chat, use `/kill` or **Ctrl+P** → **/kill**. In `/agents` or `/chats`, highlight a worker and press **K**. The default is **Keep running**. Select **Stop now** with **↓** and press **Enter** to confirm.

Maestro verifies the selected worker again, requests a native interrupt if the agent is busy, then asks it to exit. If the agent has not exited after two seconds, its worker forces that agent to exit. Work in progress can be lost. Native history stays on disk, but Antigravity's live diffs are lost. A stopped chat with an unfinished draft stays open so you can copy the text before leaving.

Only local Maestro workers started with stop support have this control. An agent that cannot answer normal requests can still appear as `unresponsive` if its worker is reachable. For an older worker, interrupt it with **Ctrl+C** and use `/end` once idle. Maestro does not stop external or remote sessions.

## See running agents

The chat header shows the selected agent, its activity, its model and the reported effort when available. When multiple workers are live, the header also shows the total and, on wider terminals, how many are working. Live includes idle workers. Independent chats are not delegated children.

Open `/agents` for the full list or `/chats` to keep your filters. Use **↑/↓** or **k/j** to select a session. **Enter** opens it and **r** refreshes. In chat navigation, **Page Up** and **Page Down** move by a screen. **Home** and **End** jump to the beginning and end. **m** toggles Markdown and syntax highlighting for agent replies. User prompts stay literal. The agent list and saved history refresh about every two seconds. Scroll up to hold your place or press **End** to follow the live reply.

In a local managed chat, Maestro displays reply text as it arrives. The header shows active tool names or categories, or the Pi or Claude retry attempt. It does not show reasoning, tool arguments, tool output or provider error payloads. The preview stays in memory. The recorded reply replaces it, and `ma show` excludes preview text. If live updates disconnect, reopen the chat through `/agents` to reconnect.

Maestro shows completed edits in the chat and in `ma show`. For example, `edit · ok · +3 -2` means three lines were added and two removed. Pi can also report tool duration. Maestro reads Pi edit patches, Claude Code structured patches and file creations, Codex completed file changes and Antigravity structured ACP diffs when supplied. Commands that change files without recording a patch do not have a diff. Patch contents are hidden by default and never appear in `ma show`.

Press **Esc** to enter navigation, then **d** to expand the latest visible edit. The diff shows the filename, context and line numbers. Deletions use the old line numbers in red. Additions use the new line numbers in green. Press **[** or **]** to inspect the previous or next edit on the saved branch. Press **d** again to collapse the visible diff. Maestro reads the recorded patch, not the current file.

| Key | Action |
| --- | --- |
| Tab / Shift+Tab | Cycle through All, Needs you, and Starred. Needs you shows agents reporting a blocked state. |
| `/` | Fuzzy search as you type. Each word must match the agent, model, project, directory, status, worker ID, conversation ID, or tags. Matching is case-insensitive. This does not search transcript text. |
| `K` | Confirm stopping the selected local worker. |
| `*` | Star or unstar the selected conversation. |
| `t` | Edit comma-separated tags. Clear the field and apply to remove all tags. |
| Enter / Esc / Delete | Apply, cancel, or clear the current input. Outside the editor, Esc clears an applied filter. |

Stars and tags stay in Maestro. They follow the host, agent and conversation UUID. Sessions without a verified conversation ID remain searchable but cannot be starred or tagged. The views show live sessions only.

## Experimental delegation

Delegation is off by default. **It can share project data with other providers and incur charges. There is no spending limit.** Use trusted projects and agents. Private copies prevent ordinary edit conflicts but do not confine processes or hooks. A parent can also include project information in the task text.

1. Choose the project and parent agent first. In a new draft, type `/delegation` or press **Ctrl+P** and search for **delegation**. In a running chat, use `/new` first. The agent registers its tools at launch.
2. Use **↑/↓** to select a row. Press **Space** to change **Enabled** to **Yes**. **Launch** defaults to **Automatic**. Choose **Ask first** to review each proposed task before Maestro copies files or starts a child.
3. Leave **Access** at **Review only** or choose **Review and edit** to allow proposed patches. Native restrictions still apply.
4. Press **Space** on each allowed agent to search its models, then **Enter** to select one. Press **e** on a selected agent to choose a supported effort. Otherwise the child uses its native default. Unselected agents stay off.
5. On **Files**, press **Space**, search for a project file and press **Enter**. Repeat for more files. Selecting a checked file removes it. **Delete** or **Backspace** on a file or agent row removes that selection. File search requires `rg`. Only regular text files can be copied.
6. Press **Enter** on the settings screen to save, or **Esc** to discard changes. Saving does not submit your draft. Check for **Delegation on** before sending your request.

The selection is for one local chat, not a saved default. Changing the parent agent or project clears the draft selection. Once started, the worker keeps its settings when you quit and reconnect. Child models do not replace the parent model. See the [integration contract](CONTRACT.md#experimental-delegation-tools) for the developer configuration.

Pi loads Maestro’s bundled extension in new parent workers with delegation or the development probe enabled. It requires Pi’s MCP support, not Bash. There is nothing to install. Maestro does not write to either Pi profile or project settings. Closing the TUI leaves the extension available to the worker. The worker removes its temporary files on exit.

A native approval for a Maestro tool is separate from launch consent. Use **Ctrl+G** in the parent to review the proposed action. The only choices for these tools are **Decline** and **Allow once**. If the child is still working when the parent checks for a result, the agent may request another approval to check again. This does not start a second child.

### Manual tasks

Use **Ctrl+P** → **/spawn** to keep an existing draft. You can also type `/spawn` in an empty composer. Wait until the parent is idle.

1. Use **↑/↓** to select a row. Press **Space** on **Agent** to choose an allowed agent with the model and effort set in `/delegation`. Access starts at **Review only**. Switch to **Edit** only if the chat and the parent’s current permissions allow it. In Plan or Read-only mode, the form stays on **Review only** and explains why.
2. On **Files**, press **Space**, search and press **Enter** to toggle a file. Reopen the picker to select more files. Select at least one.
3. On **Task**, type or paste the assignment. **Ctrl+N** inserts a newline. **Esc** discards the form. **Enter** on the form authorizes this launch, including in **Ask first** mode. Native approvals and Claude workspace trust still apply.
4. Maestro sends only the child prompt. When the result is pending, ask the parent, for example: “Collect the pending Maestro task and summarize its findings.” That is a separate parent turn. To read the child’s answer yourself without sending another prompt, use `/workers`.

### Inspect and control workers

When a child starts, **Workers** appears above the composer. Press **Esc**, then **w** to collapse or expand it. Press **i** to resume typing. Narrow terminals show a summary. Open `/workers` or use **Ctrl+P** → **/workers**. Select a child with **↑/↓**.

- **Enter** opens the live child or its saved transcript, if available. **Esc** returns to the parent and its draft. Inspection does not collect the result.
- **Ctrl+G** in the child reviews its native request. Use **Ctrl+G** in the parent for a launch or Claude workspace trust request. Approval is never automatic.
- **x** asks to interrupt just the selected active child. **Keep running** is the default.
- **r** opens a new attempt for a **Failed**, **Cancelled** or **Incomplete** task once delivery is confirmed and the parent is idle. Review or edit the prefilled assignment. **Esc** cancels. **Enter** starts a new, potentially billable task using current files. It does not replace the previous result.

The parent agent can check an individual task without collecting its result or ask to interrupt it. A cancellation request is not a confirmed cancellation. Check **Workers** for the outcome.

The finished count includes unsuccessful turns. After Maestro confirms receipt by the parent CLI, **Complete** means the child reported doing the full task and supplied a summary. **Incomplete** means it reported a limitation or did not confirm completion. The parent gets the explanation, not a patch. Maestro converts recognized references to assigned files in the private copy to project-relative paths in the findings it returns to the parent. For example, a link to the private copy of `src/lib.rs` becomes `./src/lib.rs#L7` if it cited line 7. The child's saved answer is unchanged. Maestro asks reviewers to check line numbers or cite a symbol or snippet. It cannot verify that a child's report is accurate.

For an editing child, **Complete** refers to work in its private copy. It does not mean the project files changed. Maestro flags conflicts in the proposed changes. The parent reviews the proposals and uses its own tools to apply edits. Check the parent’s reply and the project diff to see what changed.

**Result pending** means the parent has not collected the result. **Delivery unknown** means the parent claimed the result but Maestro could not verify the full response in the parent CLI’s live events. The parent might still answer. Maestro never resends the result. A verified receipt does not prove that the model used the result correctly.

Quitting the interface leaves the workers running. `/end` refuses to close a parent while a child is starting or running. If results are pending, **Keep chatting** is selected. Ask the parent to collect them before changing the model, effort or permissions. Collection requires the original settings. **End without collecting** closes the only worker that can collect those results. If the set changes during confirmation, check the results and use `/end` again.

A crash or `/kill` can leave a child running. Look for **Parent exited** in `/agents` or `ma ls`. Inspect the child, then use `/end` when idle or confirm `/kill` to stop it. A new parent cannot take over or receive its result. Before stopping an orphaned editor, note its directory in `ma ls` and save any changes you need. Maestro keeps orphaned edit copies, but the system can clear temporary files. After the agent exits, its worker removes only a verified orphaned review copy. If the worker also crashed, the copy can remain.

## Local history and storage

Maestro indexes native JSONL history for all four agents when you open a saved conversation. It reads one JSONL record at a time and loads messages for the visible part of the terminal. Refresh indexes appended records and waits for incomplete records to finish. There is no fixed transcript size limit. The initial scan still depends on file size, and a single large record can require substantial memory.

| SQLite file | Contents | Default directory |
| --- | --- | --- |
| `index.sqlite3` | Rebuildable session metadata, entry IDs, parent links, byte ranges, edit IDs and branch positions | `$XDG_CACHE_HOME/maestro` or `~/.cache/maestro` |
| `state.sqlite3` | Reading positions, stars, tags, drafts, selected skill names and paths, model, effort and ordinary permission choices, the ten most recent project directories, delivery flags and experimental task records including pending findings and patches | `$XDG_STATE_HOME/maestro` or `~/.local/state/maestro` |

The index does not store message bodies. Drafts are plain text in the state database, including prompts awaiting acknowledgement. Maestro clears the draft on acceptance. Keep the state directory private (mode `0700`). The agent's original files remain authoritative. To rebuild the index, close Maestro and remove only the index database and its SQLite sidecar files. Leave the state database in place.

## Current limits

Local discovery covers Maestro's direct Pi, Codex, Claude Code and Antigravity workers, not external terminal processes or workers started by the earlier Rex-based build. Workers started before the multi-agent handshake are not discoverable by this build. They keep running. Saved conversations remain readable by UUID where native transcripts are available. You can only configure delegation before starting a local chat.

Explicit remote discovery uses foreground process and Rex metadata for Pi, Claude Code, Codex, and Antigravity. It may miss wrapped processes that do not report their identity.

Local history requires an exact conversation UUID and a matching project directory. For managed Pi, Maestro verifies the UUID through RPC. Remote discovery never executes resume commands. The viewer shows saved messages and tool summaries, not private reasoning, raw tool output, or terminal scrollback.

| Agent | Local history | Location |
| --- | --- | --- |
| Pi | Last saved branch, which can differ from the live selection. | `PI_CODING_AGENT_SESSION_DIR` or the sessions directory under `PI_CODING_AGENT_DIR` (default `~/.pi/agent`). |
| Claude Code | Main conversation, following parent links across compaction. Skips side conversations. For relocated sessions, the latest main entry must match the current project. | `projects` under `CLAUDE_CONFIG_DIR` (default `~/.claude`). |
| Codex | Completed user messages, agent messages, file changes, command status and safe turn error summaries from paginated JSONL rollouts. | `sessions/YYYY/MM/DD` under `CODEX_HOME` (default `~/.codex`). |
| Antigravity | Completed user requests, public replies, command status and safe errors for top-level sessions with one matching local project. No ACP replay. | `~/.gemini/antigravity-cli/conversation_summaries.db` and `brain/<uuid>/.system_generated/logs/transcript.jsonl` under the same directory. |

Remote hosts support discovery only.

See [log.tsv](log.tsv) for verification and [CONTRACT.md](CONTRACT.md) for the intended scope.
