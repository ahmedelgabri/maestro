# Proposed terminal experience

**Design target.** Local Pi, Codex and Claude Code workers, the project picker, fuzzy search, live agent overview and model switching are implemented. Antigravity uses the same controls and supports read-only saved history. Its inline diffs are available only while the worker runs. Inline review is available for supported local permission requests. Host selection remains a proposal. Delegation is available in new local drafts through `/delegation`. See [README.md](../README.md) for current behavior. The examples use illustrative model and project names, not a fixed catalog.

## 1. Start typing

```text
 Maestro   ~/code/shop · local                              New chat

 Pi · Claude Sonnet 5.5 · Medium                              Ready
 ───────────────────────────────────────────────────────────────────
 › Review the checkout changes. Where could we lose an order?▏

 Enter send   Ctrl+N newline   Ctrl+P choices   / commands
```

- Open interactive `ma` in the current directory with the cursor in the composer. Do not open a list, ask for a block ID or launch a paid turn on startup. Discovery runs in the background. Piped output and explicit inspection commands are separate.
- Show a previously confirmed choice when it is still available for this host and project. Otherwise show `Choose agent` or `Choose model`. Enter on a nonempty draft with missing choices opens the picker. Confirming a choice returns to the draft; it does not send.
- **Ctrl+P** opens a searchable menu without changing the draft. Offer Host, Project, Agent, Model, Effort, New chat, Chats and Workers. The order of selection is flexible. Changing host, project or agent invalidates incompatible choices. Show why a choice is unavailable.
- At an empty composer, slash shortcuts open the same actions. Distinguish Maestro actions from native agent commands in the menu. Never intercept pasted text as an action. Show the choice before executing a conflicting command.

In an empty draft, `/` searches commands and skills. An exact Maestro command wins a name collision. `$` searches only enabled skills. Prefer the project skill over a user skill with the same name. Select one to insert `$name`, then type the request. At a word boundary `@` opens fuzzy file search. Insert a project-relative reference, not the contents.

```text
 Maestro   ~/code/shop · local                               New chat
 Codex · GPT-6 Luna · Low
 ────────────────────────────────────────────────────────────────────
 › $review Check @src/main.rs and @"test data/input.txt"▏
```

## 2. Choose a model and effort without losing context

```text
 Antigravity · Model
   ✓ Gemini 4 Neon      · Google
   › Gemini 4 Carbon    · Google
     Claude Opus 5.5    · Anthropic
 Search ›
```

```text
 Reasoning effort · Gemini 4 Neon
     Low
     Medium
   ✓ High
     Extra High
 Search ›
```

Use `/model` to select a provider and model, and `/effort` to select a supported level independently. Both pickers support fuzzy search. Match native IDs without displaying them as names. Use the agent's default until the user chooses an effort for this model in this project. Show the resulting selection in the chat header: `Antigravity · Gemini 4 Neon · High`.

Use **Ctrl+P** to change either setting with an unfinished draft. Show a pending choice separately from the active model. After confirmation, show the selected setting and when it takes effect. Keep the same transcript, draft and children. If busy, explain when switching becomes available. Do not queue a silent change. If the agent cannot switch in place, offer a new chat instead.

If the user types “Switch to model-b for the next turn,” a parent with a model-change tool can propose the same selection for confirmation. Show the exact model and when it takes effect. If the agent cannot do this, keep `/model` available when supported. A reply that says “switched” is not proof of a change.

Before the first send, `/agent` changes the draft's agent. Afterwards, offer a new chat with that agent and explain that no transcript will be copied. `/new` saves the current draft and opens a blank one. `/chats` is the secondary entry to active chats and discovered sessions; mark external sessions read-only.

## 3. Delegate in ordinary language

```text
 Maestro   ~/code/shop · local                 Pi · GPT-6 Luna · High

 You
 Ask Codex to check test coverage and Claude to review the API.
 Compare the findings. Do not edit files.

 Pi
 I'll ask each reviewer for evidence and compare their results.

 Workers  1 of 2 finished
   1  Codex         Test coverage                         Complete
   2  Claude Code   API review                       Needs approval
 ───────────────────────────────────────────────────────────────────
 › Also check retry behavior▏

 Enter send   Ctrl+P choices   Esc navigate
```

The parent chooses how to act using Maestro tools. The user does not need to learn a spawning command. If the requested agent or access limit is unavailable, state that explicitly instead of substituting a worker. For a requested action that needs consent, show the task, agent, model, target and access before it runs.

The worker strip appears only for bound children. It never takes keyboard focus. Press **Esc** to leave the composer, then **w** to collapse or expand the strip. Narrow terminals show one line. The current implementation shows the agent, review or edit, short worker ID and state. Only parents with delegation enabled can create these tasks. The finished count tracks turns, not successful assignments. After a matching native receipt, show `Complete` for an explicit completion report with a summary and `Incomplete` for a partial or unconfirmed report. A worker that finished its turn can still have a result waiting for the parent. Show `Result pending` until the parent claims it. Show `Delivery unknown` until the parent CLI reports the matching full tool result. Do not ask the model or the user to confirm delivery. The parent's reply, not the status strip, is the outcome.

## 4. Inspect and return

```text
 Checkout review  ›  Claude Code · API review         Needs approval

 Requested by Claude Code in ~/code/shop · local
 Read the API schema outside the current project?

   Deny     Allow once                         Esc back to parent
```

- The chat shows its active agent, model and state. Only verified children of this conversation belong in its inline worker panel. Other chats contribute to the global live and working counts, not to the child list.
- `/agents` opens the full live overview across projects. `/chats` preserves filters. Use arrows to select, Enter to open and Esc to return. A live worker may be idle. Closing the TUI leaves it running.
- Keep approval scoped to the requesting child. Esc leaves it pending, not approved. Show this screen only for a verified pending request that supports a response. If the integration cannot handle it, show the blocked or denied outcome.
- Returning restores the parent's cursor, draft and reading position. A new result does not move a user reading older messages. Show a jump-to-latest cue instead.
- On narrow terminals, keep the prompt and agent/model visible, collapse workers into one status line and open details full screen. On wide terminals, an optional details pane can show a selected worker. Do not reserve a permanent column for unrelated sessions.

## Keyboard and recovery

| Context | Behavior |
| --- | --- |
| Composer | Printable characters always type. Enter sends once. Ctrl+N inserts a newline. In a chat, ↑/↓ browse saved user prompts. Down past the latest prompt restores the unfinished draft. Bracketed paste never submits. Esc saves the draft and enters navigation. |
| Navigation | `i` returns to the composer. Arrows or `j/k` scroll. In every chat, `d` toggles the latest visible edit and `[` or `]` opens the previous or next edit. End follows new messages. `q` closes the UI only. |
| Picker | Fuzzy search commands, agents, models, effort levels, projects and chats. Use arrows to select, Enter to choose, Esc to cancel. Restore the original input and cursor. Confirmation dialogs do not filter. |
| Permission request | Show **Ctrl+G review · Needs you** without taking focus. Mark the worker **blocked**. Ctrl+G opens an inline review. Page through long details, then use ↑/↓ and Enter. Default to Decline or Cancel. When Codex requires interruption instead of declining one action, label it **Cancel turn**. Esc or Ctrl+C returns without deciding. If the request expires, keep focus until dismissed. |
| Claude Code trust | If Claude lacks saved trust, show the project path and warn that hooks and MCP servers can run. Default to **Cancel**. **Trust for this Maestro run** continues the picker or returns to the unsent draft. Never change Claude settings. |
| Project | `/project` opens local directories and recent projects. Right opens the selection, Left goes up, Enter selects. Resolve typed or pasted absolute paths exactly. Switching projects preserves the running chat and opens the destination project's draft. |
| Ctrl+Z | Restore terminal modes and suspend only Maestro. On `fg`, redraw at the current terminal size without losing the draft, picker or position. |
| Ctrl+C | Cancel the focused picker or confirmation first. In a working chat, interrupt the turn and preserve the draft. Otherwise clear an editable draft, never one awaiting acknowledgement or with unknown delivery. With an empty composer, show “Press Ctrl+C again to quit” for two seconds. Any other key or paste cancels it. Quitting leaves workers running. |
| End chat | `/end` asks for confirmation with **Keep chatting** selected. Keep the chat open if a child is starting or running. For uncollected results, show the count and **End without collecting** instead of **End chat**. Reject stale confirmation. Otherwise stop only the verified managed worker. Keep history and unrelated workers. Return to the project draft after confirmed shutdown. |
| Stop worker | `/kill` targets the open chat. **K** in the session picker targets the highlighted worker. Show the agent, project and short worker ID, with **Keep running** selected. Confirm **Stop now** to interrupt and stop it. Keep saved history, leave an unsent draft visible and preserve unrelated chats. |
| Agent busy | Stream public reply text into the conversation and show active tool names or the retry attempt in the header. Scrolling up holds the reading position. End resumes following. Keep the composer usable. If immediate send is unsupported, keep the draft and explain why. Interrupt targets the displayed turn, never an implicit group. |
| Disconnected | Keep the transcript and draft visible. Disable writes until identity is verified. For uncertain delivery, offer history inspection before a deliberate retry. |

## Permission settings

Use `/permissions` or **Ctrl+P** in a draft or idle chat with Claude Code, Codex or Antigravity. Show the mode in the header. Pi has no native mode selector, so omit the command and indicator. Keep **Ctrl+G** available for native requests on all four agents. Remember ordinary choices for that project and agent profile across restarts. Confirm bypass explicitly for one chat only. Reconnecting to that chat is not a new grant. A new chat uses the prior ordinary choice, never the previous chat's bypass.

## Agreed delegation behavior (experimental)

- In a new draft, open `/delegation` directly or from Ctrl+P. Use ↑/↓ to move, Space to change the selected row, Enter to save and Esc to cancel. A nested model, effort or file picker returns to the form. Preserve the draft and cursor. Show **Delegation on** in the draft header only after saving an enabled selection.
- Start with delegation off, Automatic launch and Review only. Require a model for at least one child agent and at least one exact file path. Do not copy files, authorize a task or send a prompt when saving. Do not persist the selection as a default. In a running chat, direct the user to `/new` instead of silently changing the next chat.
- The parent can call a scoped tool from the conversation. The selection fixes one model per allowed agent. In a [live two-reviewer check](log.tsv), Pi, Codex, Claude Code and Antigravity each launched two children, displayed both inline and compared their findings. Maestro confirmed receipt without another model call. In an idle parent, `/spawn` selects an authorized agent and its fixed model and effort, access, files and task. Do not start a parent turn. The user can ask the parent to collect the result.
- `/workers` selects a bound child by worker ID, not row number. Enter inspects the live or saved conversation. Esc returns to the parent draft. Ctrl+G reviews the displayed child's request. The **x** confirmation defaults to **Keep running**. After confirmed delivery of failure, cancellation or incomplete work, **r** opens a prefilled form. Only Enter launches a new attempt.
- **Automatic** is the default for delegation. The parent can start a child within the allowed scope without a separate Maestro confirmation. **Ask first** prompts before each parent-requested launch and defaults to Decline. Submitting `/spawn` counts as consent for that task in either mode.
- Children inherit the parent's native permission mode where supported. A child can edit when the task and both agents' permissions allow it. Do not ask for a second approval just because a child can edit. Keep native trust and permission prompts, including stricter rules on the child.
- Editing children work on private copies of authorized files. They return proposed changes to the parent, not commits to the user's repository. If the parent's file changed in the meantime, flag the conflict. The parent integrates changes with its own tools and permission checks.
- The private copy prevents normal edits from colliding. It does not confine a child to that directory. Use native permissions without adding a separate OS sandbox. Explain unavailable modes and refuse incompatible tasks. Never grant bypass to a child or substitute a different agent.
