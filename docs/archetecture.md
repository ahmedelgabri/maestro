# Maestro architecture

Maestro is a terminal client and a local process supervisor in one Rust executable, `ma`. **The terminal owns the view. A detached worker owns each running conversation. The selected agent decides what to do.** Closing the view does not close the conversation.

This guide describes the current code. See the [user guide](USAGE.md) for controls, the [integration contract](CONTRACT.md) for safety rules and the [verification log](log.tsv) for tested behavior and gaps.

## One chat, three processes

```mermaid
flowchart LR
    User["Terminal"] --> UI["ma · Ratatui client"]
    UI <-->|"Private Unix socket"| W["ma · detached worker"]
    W <-->|"Native protocol over stdio"| A["Selected agent CLI"]
    A <-->|"Native account"| Model["Model provider"]
    A --> Logs["Native conversation history"]
    Logs --> Reader["History reader"]
    Reader <--> Index[("index.sqlite3")]
    Reader --> UI
    UI <--> State[("state.sqlite3")]
    W -->|"Delegated attempts"| State
```

[The entry point](../src/main.rs) selects the terminal interface, a CLI command or an internal worker or tool process. Interactive `ma` opens a project draft without waiting for discovery. The diagram shows an active local chat. Catalog lookups can start short-lived processes, and delegation adds a tool helper and child workers.

- **Client:** [src/ui.rs](../src/ui.rs) handles input and redraws. [Home](../src/ui/home.rs) holds the project draft and choices. [Chat](../src/ui/chat.rs) brings together the composer, live preview, history and Workers panel. Background refresh keeps discovery and indexing off the input path.
- **Worker:** [local.rs](../src/managed/local.rs) starts a separate `ma` process and verifies its identity. The worker starts one native agent in the project directory, owns its standard streams and exposes a private socket. A separate stop socket works even if the agent stops answering normal requests.
- **Agent:** The CLI owns authentication, native tools, permissions and conversation history. Maestro does not drive an agent TUI or read terminal scrollback.

The worker UUID identifies the supervisor. The native conversation ID identifies the agent's transcript. They can differ. Before sending a prompt, Maestro checks the socket peer and the expected worker, process, agent, profile, project and conversation. Model and permission changes require fresh native state. A matching title or directory is not enough.

## From Enter to a saved reply

```mermaid
sequenceDiagram
    actor U as User
    participant UI as Terminal client
    participant W as Local worker
    participant A as Agent CLI
    participant H as Native history
    U->>UI: Enter
    opt First prompt in a draft
        UI->>W: Launch in the selected project
        W->>A: Start a new native conversation
    end
    UI->>W: Connect and verify target
    W-->>UI: Identity and current configuration
    UI->>W: Submit once
    W->>A: Native prompt
    opt Native protocol acknowledges submission separately
        A-->>W: Acceptance or rejection
    end
    W-->>UI: Submission status
    loop While the turn runs
        A-->>W: Native events
        W-->>UI: Public preview and activity
        opt Supported permission request
            U->>UI: Review with Ctrl+G
            UI->>W: Decision for the current ticket
            W->>A: Native response
        end
    end
    A->>H: Save native conversation records
    A-->>W: Terminal turn event
    W-->>UI: Refresh
    UI->>H: Read verified saved records when available
```

This shows the usual path, not a required event order. A permission request can arrive before acceptance. A saved reply can arrive before the last preview. **Acceptance is not completion.** For example, Antigravity replies to `session/prompt` only when the turn ends. Its worker confirms that it wrote the request and tracks the pending request ID separately. If the worker cannot confirm submission, Maestro preserves the uncertain draft instead of sending it again.

[The shared protocol](../src/managed.rs) handles worker actions. [Live updates](../src/managed/live.rs) coalesce previews in memory. [Approval handlers](../src/managed/approval.rs) turn supported requests into one-time tickets. A changed or expired ticket cannot authorize the next request. Esc closes the review without answering.

| Agent | Native connection | Adapter | Review child |
| --- | --- | --- | --- |
| Pi | RPC | [managed.rs](../src/managed.rs) | Exclude known writing tools. Pi has no native permission mode. |
| Claude Code | Persistent stream JSON | [claude.rs](../src/managed/claude.rs) | Plan. Check trust separately for the private copy. |
| Codex | App-server JSON-RPC | [codex.rs](../src/managed/codex.rs) | Read-only. The agent can use permitted commands to read files. |
| Antigravity | Agent Client Protocol (ACP) | [antigravity.rs](../src/managed/antigravity.rs) | Plan. Live public records and edit details come from the worker. |

## Delegating from the conversation

Delegation is local, experimental and off by default. The [delegation editor](../src/ui/delegation.rs) opens from `/delegation` or Ctrl+P before the first prompt. It reuses the native model and effort catalogs and the project file search. Saving changes only the in-memory draft. The [launcher](../src/managed/local.rs) checks the project and passes the selection to that parent worker using its process environment. The worker removes the delegation variables before starting the native CLI. A child worker cannot inherit the grant.

The worker uses the same [scope checks](CONTRACT.md#experimental-delegation-tools) for the form and the optional developer configuration. A context-only probe cannot start tasks. Registering or listing tools never starts a task.

```mermaid
flowchart TD
    F["New draft · /delegation"] -->|"Scope for one chat at launch"| W["Parent worker"]
    P["Parent agent"] -->|"context · delegate · inspect · cancel · collect"| M["ma agent-tools · stdio MCP"]
    M <-->|"Authenticated socket"| W
    S["/spawn or explicit retry"] -->|"Local client · idle parent"| W
    W -->|"Check scope and launch consent"| L["Task launcher"]
    L -->|"Copy authorized files"| D["Private directory"]
    L -->|"Bind identity and submit once"| C["Child worker"]
    W -->|"Verify task and inspect or interrupt"| C
    C <-->|"Native protocol"| A["Child agent"]
    A -->|"Works in"| D
    C -->|"Public answer or failure"| W
    P -->|"Native collect result"| W
    W <-->|"Reserve, claim and verify receipt"| J[("Attempt journal")]
    J -->|"Status metadata only"| UI["/workers and inline panel"]
    UI -->|"Inspect or confirm interrupt"| C
    UI -->|"Prefill eligible assignment"| S
    C -->|"Report lost owner"| J
    W -->|"Collected result via helper"| P
```

1. **Plan.** The parent agent chooses the task, child and files for natural-language requests. The [manual form](../src/ui/spawn.rs) lets the user make that choice in an idle chat. Both paths use the model and effort selected for that child in the chat's scope. [parent.rs](../src/managed/parent.rs) serves the same Model Context Protocol (MCP) tools for all four agents. Pi loads a temporary [embedded extension](../src/managed/maestro.ts) for that worker only. The other adapters register the helper through their native launch or session settings.
2. **Authorize.** The worker verifies the helper's process relationship to its agent. [Task tools](../src/managed/task/tools.rs) check the active parent turn, canonical project, allowed agent and model, file list and review or edit access. Optional Ask first consent precedes copying. The [manual path](../src/managed/task/manual.rs) checks the socket peer’s executable path instead of relying on an active model turn. The form checks the parent’s current mode before offering edit access. The worker independently verifies permissions at launch. Submitting the form grants consent for that task. It does not send a parent prompt. Native approvals and Claude workspace trust are separate decisions.
3. **Isolate.** [Workspace preparation](../src/managed/workspace.rs) copies authorized regular text files as they exist on disk, including uncommitted changes. It does not share Git or Jujutsu metadata. A private copy prevents ordinary edit collisions. It does not confine processes, hooks or extensions.
4. **Run.** [The launcher](../src/managed/task/launch.rs) verifies the child and its effective permissions, then claims one prompt before sending it. Children cannot delegate again. Only the launching worker can prompt or reconfigure a task child. Different children can run at the same time. The parent can inspect one request without claiming its result. For cancellation via MCP, the worker verifies the bound child, checks that the parent turn is still active and sends a launcher-only interrupt. The child's native outcome, not the interrupt request, determines the result.
5. **Return.** [Native completion](../src/managed/completion.rs) identifies a terminal turn and its public answer. Before recording the finding, the [workspace](../src/managed/workspace.rs) maps recognized absolute paths and local file links for assigned files to project-relative paths. It preserves line anchors. It does not open links, change proposed patches or rewrite the child's native history. [The journal](../src/managed/task.rs) distinguishes the child's report from successful transport. Only an explicit completion report with a summary can produce `completed`. A partial or missing report produces `incomplete`. This is a self-report, not independent verification. Failed and cancelled turns have separate outcomes.
6. **Compare or integrate.** The parent can discover running and pending request IDs through `context.tasks`, including manual launches absent from the transcript. The user can ask the parent to collect a manual result in a later turn. The parent worker checks native tool results for delivery. It does not depend on another model tool call. Review results never contain patches. Completed edits can include proposed changes and conflict flags relative to the original snapshot. The parent must recheck the project and apply changes through its own tools and permissions. Maestro does not apply patches automatically.

### Delivery is separate from task outcome

```mermaid
stateDiagram-v2
    [*] --> reserved: Reserve request and worker
    reserved --> running: Bind verified child
    reserved --> pending: Confirmed startup failure
    running --> pending: Record terminal outcome
    running --> unconfirmed: Cannot verify supervision
    reserved --> orphaned: Live child lost launcher
    running --> orphaned: Live child lost launcher
    unconfirmed --> orphaned: Live child lost launcher
    orphaned --> [*]: Child exits without delivery
    pending --> sending: Commit collection claim
    note right of pending
        Ending without collection leaves the result unclaimed.
    end note
    sending --> delivered: Exact native receipt
    delivered --> [*]
```

The parent worker and request UUID identify a task. A repeated request cannot start a second child. After committing the claim and before replying, the [tool handler](../src/managed/task/tools.rs) registers the request and parent identity for the active turn. [Live state](../src/managed/live.rs) drops outstanding receipt checks when the turn ends. The durable claim survives.

| Native parent | Evidence for receipt |
| --- | --- |
| [Pi](../src/managed.rs) | Match the registered `collect` call at tool execution start to the successful final `toolResult` message by call ID and name. |
| [Claude Code](../src/managed/claude.rs) | Match a top-level assistant `tool_use` with its non-error `tool_result` by ID in the same session. Pi and Claude share [call tracking](../src/managed/parent.rs). |
| [Codex](../src/managed/codex.rs) | Check the active thread and turn, registered server, arguments and completed MCP item with a single text result. |
| [Antigravity](../src/managed/antigravity.rs) | Check the active ACP session and prompt, previously registered call ID, matching arguments and raw input. Require completed status and the same result in raw output and the text block. |

The [journal](../src/managed/task.rs) checks the original parent identity, request, attempt, sending phase and entire stored JSON payload in one update. A match clears the payload, not the outcome. Missing, truncated or changed results leave delivery unknown. Maestro never replays them. A receipt proves delivery to the CLI, not that the model understood or used the finding.

[Worker status](../src/managed/workers.rs) joins bound child metadata with live sessions. [The panel](../src/ui/workers.rs) never reads findings or patches. An idle child can be waiting. A pending result can already contain a failure. A delivered result can say **Incomplete**. Independent chats appear in `/agents`, not in the parent panel.

The panel tracks the selected worker by ID across refreshes. The [client](../src/ui.rs) keeps the parent chat while inspecting a live child or its saved native history. A confirmed interrupt targets that verified child, without an MCP call or parent prompt. After confirmed delivery of a failure, cancellation or incomplete result, the parent worker can supply the original assignment for review. Only explicit submission creates a fresh request, attempt and worker. The original journal entry stays separate.

## What survives a restart

| Source | What it owns | Recovery |
| --- | --- | --- |
| Native agent history | Saved conversation records | [History readers](../src/history/mod.rs) validate the conversation and read public records. Viewing a saved chat does not resume a process. |
| `index.sqlite3` | Rebuildable offsets, branch information and checkpoints | Reuse unchanged records, index appends and rescan replaced files. Read message bodies for the visible view. |
| `state.sqlite3` | Drafts, preferences, reading positions, marks, recent projects, delivery flags and task journal | Reopen the same [local state](../src/storage.rs). This is not a disposable cache. Drafts and pending results may contain project data. |
| Worker memory | Live preview, retry assignments, outstanding approval tickets and live Antigravity edit details | Reconnect to the same worker. These details are not reconstructed from terminal output. |

Quitting or suspending the interface leaves workers running. Reopen `/agents` to reconnect. Confirm `/end` for an idle worker or `/kill` to interrupt and stop it. The [worker](../src/managed.rs) rejects `/end` while its journal has a reserved or running child, even if the parent agent is idle. The [confirmation](../src/ui/choices.rs) defaults to keeping the chat open. When pending results exist it displays their count and offers **End without collecting**. Both the [chat](../src/ui/chat.rs) and worker recheck the ordered pending attempt IDs, including unbound startup failures. Only the local Maestro client can confirm that choice. Ending does not claim, deliver or delete pending results. They can no longer be collected.

After a forced stop or crash, a surviving child checks its OS parent against its original launcher PID. It rejects a replacement owner and records `orphaned` for an active attempt. Discovery labels the child **Parent exited**. It remains available for inspection and explicit shutdown. This does not restore supervision or deliver its result. After the native agent exits, the surviving supervisor checks ownership again. Only a bound orphaned review with the matching journal identity can remove its [private directory](../src/managed/workspace.rs). The path must be under the temporary root and match the device and inode of the worker’s own working directory. Keep orphaned edits, unbound copies and uncertain workspaces. If no child survives to report the loss, an unfinished reservation can remain. Discovery never deletes files.

## Remote hosts: discovery only

Local chats do not require Rex. `ma hosts` lists configured Rex hosts. For `ma -H <host> ls`, the [Rex adapter](../src/rex.rs) runs a [read-only Lua query](../src/discover.lua) against the selected server. It returns session and process metadata, not transcript text. A discovered block has no managed worker PID. Even a matching conversation UUID does not authorize prompts, approvals or shutdown.

```mermaid
flowchart LR
    Client["ma"] -->|"ma ls"| Local["Local worker discovery"]
    Local <-->|"Verify socket peer and worker"| Worker["Detached worker"]
    Client -->|"ma -H HOST ls"| Rex["Rex CLI"]
    Rex <-->|"Query session and process metadata"| Server["Selected Rex server"]
    Rex -->|"Read-only results"| Client
```

### What the transport experiments established

The [verification log](log.tsv) records tests on isolated Rex servers on one Mac, not on a second machine. These experiments are not part of the executable.

- **Identity:** The [local connection check](../src/managed/local.rs) compares the worker’s reported PID with the operating system’s socket peer PID. On a forwarded socket the peer was the Rex forwarder, not the worker.
- **Recovery:** All four native CLIs answered new requests after a clean reconnect. None recovered an interrupted reply. A Pi approval request lost during disconnection expired without appearing again. Reconnecting to a process does not restore its outstanding events.

Maestro does not yet launch remote workers, read remote history or delegate across hosts. No remote helper or SSH execution path is implemented.

## Maintaining this guide

Review this guide with every change. Update affected text, diagrams and source links in the same commit. Keep planned behavior in the [product direction](PRODUCT.md) and [interaction design](UX.md). Record what was actually verified in the [log](log.tsv).
