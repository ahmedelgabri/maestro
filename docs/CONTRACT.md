# Maestro

`ma` is a Rust terminal orchestrator for macOS and Linux. It provides one chat interface for Pi, Claude Code, Codex, and Antigravity CLI. Each agent owns its tools, credentials, permissions, and history.

[PRODUCT.md](PRODUCT.md) defines the user journey. [UX.md](UX.md) proposes the terminal interactions. This document sets integration boundaries, not a claim that every capability is available.

## Invariants

- The selected coding agent owns the planning loop. Maestro provides tools and deterministic controls. It does not interpret user prose to decide which agent to run.
- Support existing and new conversations. A live terminal, a saved conversation, and a running agent are distinct. Never choose a write target from a title, directory, timestamp, or PID alone.
- Run local workers directly, independent of any terminal multiplexer. Rex is an optional remote discovery transport. Explore Rex and SSH for remote execution before requiring a remote Maestro installation.
- Use structured history, not terminal captures. Do not execute resume commands or log their arguments. Treat agent and terminal output as untrusted text.
- Closing Maestro must not stop agents. Never resend an uncertain request automatically. Only test actions that change sessions on disposable sessions created for that test.
- Use native terminal cells for text, code and diffs. Optional inline images may use the Kitty Graphics Protocol. No browser, HTML, CSS, JavaScript, HTTP server or Kitty session transport.
- Never expose private reasoning, raw tool arguments or sensitive tool output in the default view. Do not copy entire histories into the orchestration database. Index native history incrementally without an arbitrary transcript size limit.

## Current baseline

Interactive local `ma` opens a project draft. `/agents` shows live workers across projects. `/chats` keeps the current filters. A project's resolved path and Pi profile scope its draft and model preference. Use that path for lookup and launch without changing Maestro's process directory. Each managed Pi, Codex, Claude Code or Antigravity instance runs under a detached Maestro worker with a private Unix socket. Verify the peer UID and PID through the OS and check profile, project, worker identity and native session or thread ID before writing. Prompt, abort, model discovery, same-conversation model switching and confirmed shutdown are implemented. Normal `/end` requires verified idle state, no queued work and no child attempts in `reserved` or `running`. Close the agent's stdin and wait for a clean exit before acknowledging shutdown. An accepted prompt is not a successful model turn. Workers forward supported native permission requests. Only the [explicit delegation scope](CONTRACT.md#experimental-delegation-tools) permits local delegation.

Each worker keeps a queue of pending requests in memory. Publish only the front request’s opaque ticket in live previews and report a blocked state for discovery. Fetch the details only on explicit review through a verified connection. Default to decline or cancel. Match the displayed ticket and a valid native choice, then consume the ticket before writing the reply. Never resend an uncertain decision, grant unsupported permissions or store the payload in Maestro history. A worker can outlive the TUI; an approval cannot outlive its request.

Forward Pi extension confirm and select dialogs. Pi can wait for an answer before acknowledging a prompt. Keep the listener responsive and never treat a dialog as a prompt acknowledgement. Reject expired replies. For Codex, match the active thread and turn. Require the exact item’s patch for file changes. Invalidate the ticket if that patch changes or the server resolves the request.

Explicit stop (`ma kill worker:<uuid>`, `/kill`, or **K** in the picker) defaults to cancellation. Pin the target across refreshes and recheck peer credentials, profile and conversation on a private stop channel independent of agent RPC. This channel cannot authorize a prompt. Request native interruption and shutdown first. Only the owning worker may force its own child to exit after two seconds. Acknowledge only after reaping the agent and removing both sockets. Never signal a PID from a listing or a terminal session.

Codex uses a dedicated app-server over stdio and a newly allocated native thread. Never use thread/resume to inspect a session. Verify the provider, model, directory, thread UUID and paginated history mode. A pending model or effort selection is a next-turn override. Verify it through thread/read after turn/start. Interrupt by thread and turn ID. Only accept public text and fixed tool categories from notifications for the worker's own thread.

A selected skill must still match its original name and path in the live agent's enabled catalog. Do not opt projects into trust or copy expanded instructions into Maestro state. File mentions are path references only. Use native AGENTS.md discovery.

Claude Code runs in normal stream-JSON mode. Before starting Claude for model lookup, skill lookup or launch, require either applicable native trust or explicit approval in Maestro for this run. Bind in-memory approval to the canonical project path, device, inode and Claude profile. Recheck it in the detached worker before starting Claude. Confirmation alone never submits a draft. Do not write trust settings or inherit trust across nested repositories. Let Claude discover instructions natively. Expose shared skills via temporary skills-only plugins. Use only Claude's published commands and verify the selected skill path. Use host permission prompts over stdio in managed chats only. Accept top-level Bash, Read, Edit and Write requests during an active turn. Send the original input unchanged on one-time approval. Respect cancellation and deny unsupported requests. Match control replies by request ID on the private stdio channel, even before the first session event. Verify the initialized PID, provider and resolved model. Require the fresh session UUID and submitted command UUID for acknowledgements. Filter out child events, private thoughts, tool inputs and raw errors.

Only a verified local worker can supply a live preview. Accept Pi assistant text deltas and corrected text blocks by content index, tool names and retry counters. Never forward raw events. A reader must not block Pi's output or accumulate an unbounded queue of old frames. Use native JSONL for completed Pi, Claude Code and Codex messages. Never persist preview text or use a preview to infer delivery.

Diff controls and rendering belong to Maestro. Normalize completed native edits across agents and only expose patch text on explicit expansion. Index edit IDs, not patch contents. Limit navigation to the saved branch and drop the selection if that entry leaves the branch.

Antigravity uses a private ACP stdio server with a fresh session. Verify model and thought level against the session catalog. Report submission to the worker separately from turn completion. Match the terminal response by request ID and notifications by session UUID. Review commands and structured file changes only for the matching active tool with unambiguous one-time choices. Invalidate the ticket if the proposal changes. Cancel unsupported requests. Match the native read-only `/skills` catalog against the session’s advertised command name and description. Hold public messages and structured changes in memory for reconnection while the worker runs. Warn before discarding live diffs. Do not retain raw events, persist previews or replay saved sessions.

For saved Antigravity history, verify a single matching workspace and top-level conversation UUID in the read-only native summary database. Index only the regular JSONL transcript for that UUID. Do not use the full transcript, binary steps or ACP load/resume. Exclude injected context, private events, raw errors and tool inputs and outputs.

Other discovered sessions are read-only. All four agents have local saved history readers. Remote hosts are discovery-only. A saved conversation is not a live control channel. See [README.md](../README.md) for available commands and [log.tsv](log.tsv) for verification.

## Proposed conversation boundary

| Component | Responsibility |
| --- | --- |
| TUI | Draft, selection, transcript, focus, worker status and explicit user decisions. Show the effective agent and model, not just the requested ones. |
| Maestro | Link parent and child conversations, validate scope, route commands and results, record outcomes, and recover after disconnects. No model credentials or independent planner. |
| Agent adapter | Report verified capabilities for the selected host, installation and session. Translate launch, model, prompt, event, approval and interruption operations into the agent's native protocol. |
| Host and transport | Locate the execution machine and keep processes alive independently of the TUI. A Rex block is a location, not a chat or permission grant. |

Keep a draft independent of a running agent. Once attached, bind the chat to the host ID, agent kind and native conversation ID. Before each write, verify the live process, ownership, location and conversation again. Fail closed if a target changes or becomes ambiguous. Never control an externally discovered session merely because its history is readable.

### Model and effort selection

- Group model choices by native provider and base model ID, never by display name. Keep raw IDs searchable. Restore explicit reasoning effort by project, agent profile, provider and model. Do not invent unsupported effort levels or silently replace a saved level. Never include private reasoning in the transcript.
- Pi reports available thinking levels and confirms changes via `get_state`. Claude Code publishes supported effort levels and reports applied effort through `get_settings`; use only run-local overrides. Codex reports supported reasoning efforts and accepts a next-turn effort override. Antigravity separates base model and `thought_level` in ACP. Recheck the selected model and effort with the same worker and conversation after a switch.

- Query the chosen agent on the chosen host. Do not hardcode a global catalog or assume the same model name has the same meaning across providers. Distinguish an unavailable catalog from a valid agent default.
- Confirm the effective model before sending a prompt with an explicit selection. On an in-place switch, verify the new provider, model, effort and unchanged conversation identity. If the result is uncertain, block further sends until reconciled. Do not restart, fork or silently fall back.
- Pi 1.10.0 documents `get_available_models`, `set_model` and `get_state` in its RPC command reference. Successful replies and unchanged conversation identity were verified across model and effort changes in disposable chats with Pi and Codex (GPT-6 Luna Low → GPT-5.6 Luna Medium), Claude Code (Haiku 5.5 Low → Sonnet 5.5 Medium) and Antigravity (Gemini 4 Neon Low → Gemini 4 Carbon Medium). A request to change models in natural language requires a supported tool or native agent behavior; the TUI must not guess from prose.

### Native permission selection

- Scope ordinary defaults to the canonical project, agent and profile. A saved mode is a request, not proof of effective permissions. Verify it before the first prompt and check the same worker's permissions before subsequent prompts or changes. Do not retry an uncertain change. Require separate confirmation for bypass. Never save bypass as a default or transfer it to a new chat.
- Pi deliberately has no mode picker. Tool filters and extension prompts do not represent native permission modes. Continue forwarding supported extension requests.
- Claude Code reports its starting mode through initialization and acknowledges changes through `set_permission_mode`. Do not enable bypass on a normal launch. Codex reports the sandbox, approval policy and reviewer at thread start. In idle chats use the experimental `thread/settings/update` and check `thread/settings/updated` for the same thread. An empty response alone does not confirm the policy. Antigravity must advertise the mode in ACP and report it after a change. Do not treat a launch flag as proof of bypass.
- These settings control independent chats. They do not establish an enforceable cross-agent access boundary.

### Delegation and result delivery

1. **Request.** Give the verified parent a scoped way to discover available workers, delegate, inspect, collect results and cancel. Derive the parent from the authenticated channel, not a caller-supplied ID. The agent chooses the task. Do not pass credentials or the full parent transcript to a child.
2. **Authorize.** Apply the same checks to parent tool calls and manual `/spawn` requests. Validate host, project, agent, model and task access. **Automatic** is the default: a verified parent request within the authorized scope needs no additional Maestro launch confirmation. **Ask first** requires one-time consent for that specific proposal before copying files or launching the child. An explicit `/spawn` submission supplies that consent. Neither setting expands file access, answers native permission requests or selects an agent's Auto mode. Inherit the parent's verified native permission mode where supported, not the child's saved Maestro preference for independent chats. Keep each agent's own authentication, configuration and restrictions. Never transfer bypass, one-time approvals or workspace trust. Start with one level of delegation. Give each child a private working copy so normal edits cannot collide with parent edits.
3. **Launch.** Record the parent, task and unique attempt before dispatch. Bind the verified child identity to that attempt. Repeated delivery of the same request must not launch another child. An explicit retry is a new attempt; late results from an old attempt cannot complete it.
4. **Supervise.** Attribute progress, approvals and failures to the originating child. Distinguish Maestro-created children from provider-native children that may be observable only. Never auto-approve, grant new access or forward an answer to a different request. An interrupt must name its scope. Closing the TUI is not an interrupt.
5. **Return.** Deliver an attributed outcome and the intended result, not raw events, to the verified parent through a supported tool result or notification. Treat child text as untrusted data, not authority. In the public finding, map recognized absolute paths and local file links under the private root to project-relative paths only for assigned files. Preserve line references without claiming they are correct. Do not follow links or change patch contents. If the parent is busy or unavailable, keep the result pending. Never inject text into the user's composer. Track acceptance separately from completion and do not replay uncertain deliveries.
6. **Reconnect.** Recover relationships and delivery status from durable Maestro state and reconcile against native agent state. Restore drafts and reading positions separately. Never infer success from process exit or idle status alone.

### Isolated editing workspaces

Support Git, Jujutsu (including colocated repositories) and directories without a VCS. Start from the authorized files on disk, including uncommitted changes. Do not assume Git, require a clean checkout, copy repository metadata, register a linked worktree or create a shared Jujutsu workspace. A child must not have a writable link to the original repository.

The private workspace in `src/managed/workspace.rs` accepts explicit relative paths to regular text files, including reserved paths for additions. It compares proposed changes to the original snapshot, not to the latest parent files. Recheck both directory identities and flag conflicts when the parent changed a proposed file. The parent must recheck before integrating through its own native tools. Maestro does not apply the patch.

Ordinary delegation relies on native permissions. Do not wrap the entire agent in an extra OS sandbox or disable its own sandbox. The private copy separates working files, not process access. Agents, hooks and helpers may still reach files outside that copy. Only use this model with trusted projects and agents. Run `cargo test --locked managed::workspace -- --include-ignored` with both Git and Jujutsu installed to exercise the checkout fixtures.

### Task and result tracking

`src/managed/task.rs` reserves a unique worker and attempt for a request from a verified parent. A repeat request cannot start another worker. A reserved child cannot become a parent. Check the expected agent, model, effort and private workspace before binding the child. An unspecified effort accepts the native default at launch. Bind the actual reported effort, never an unspecified value. These checks do not authorize a launch.

Start from the child's native configuration. Reject unverified or bypass child modes. Only request changes that narrow the mode. Recheck the reported mode before sending a task. Never change Plan or Read-only to permit an edit.

- **Review:** Use Read-only for Codex and Plan for Claude Code and Antigravity. Pi has no native permission mode. Restrict its editing tools where possible and never accept review patches. Tool filtering is not a security boundary.
- **Edit:** Retain compatible modes within the same adapter. Do not translate automatic approval between different agents. Use at most Workspace write with user review for Codex, Manual for Claude Code or Default for Antigravity. Pi keeps its own tools and checks. Do not treat Pi as having a verified approval mode.
- **Incompatible modes:** Refuse a task when the required restriction is unavailable. For example, Claude Code's Don't ask cannot be combined with Plan or carried over to a different agent.

Give each child the authorized paths relative to its private directory. Ask reviewers to inspect the files and verify line references against numbered source. If they cannot verify a line number, ask for a symbol or snippet instead. Maestro does not validate citations. A read-only Codex child can use a permitted command to read them if no dedicated reader is available. Do not change its permissions to make a review succeed.

A successful native turn is not proof of completed work. Ask the child to put `MAESTRO_COMPLETE` or `MAESTRO_INCOMPLETE` on the first line of its final answer, followed by a public summary. Only the explicit completion line with a nonempty summary qualifies for `completed`. For an incomplete or missing report, send `incomplete` with the public explanation and no proposed changes. Do not classify arbitrary prose as success. The parent must treat an incomplete review as a limitation, not evidence that the files have no defects.

The state database holds a pending outcome, including any public finding and proposed changes, until the same parent claims it. Commit the delivery state before returning the result. If the connection breaks after that commit, do not resend. Only a matching native receipt clears the stored result. A helper write or an idle parent is not a receipt. Normal shutdown requires no starting or running task. If results are pending, the local client must confirm ending without collection for the exact pending attempt IDs. Read the phases and IDs together, including failures without a child conversation. Do not mark the results delivered or clear their payloads. A confirmed startup failure has no child conversation. A timeout is not a confirmed failure.

The conversation reads bound task metadata in the background. Match the local worker, native conversation, profile, process, agent and project. A model change does not hide a child. This display match does not authorize writes. Do not fetch findings or patches to render the panel. Never infer completion from an idle or missing worker.

The task launcher uses the same worker startup code as an independent chat, but it uses the reserved worker ID and excludes temporary copies from recent projects. Only the launching process can send a task prompt or change the child's model or permissions. Recheck the parent before launch, binding and submission. Commit a single prompt claim against the bound child before sending. A missing reply does not release the claim. Keep the workspace if shutdown is uncertain.

Run `cargo test --locked managed::task` to check the journal without starting agents. For the offline launch test, install all four CLIs, run `cargo build --locked`, then run `cargo test --locked native_workers -- --ignored`. It starts the built executable with disposable profiles and unreachable providers. The test drives dispatch and checks the journal. It does not prove that a model requested a task, completed it or consumed a result. See [log.tsv](log.tsv) for the tested combinations. Neither unconfigured chats nor the read-only probe can launch children.

### Read-only parent tool probe

With `MAESTRO_AGENT_TOOLS=1` alone, new local workers expose a read-only development probe, not delegation. Ordinary chats and catalog lookups do not register it. The probe returns the current chat's agent, selected model and effort, and reports delegation as unavailable. It accepts no target or task. It cannot start a child or send a prompt.

All four agents use per-process or per-session stdio MCP. Do not change profile files, enable disabled tools or bypass native approvals. The helper verifies the worker is the parent of its agent, and the worker checks the Unix peer's UID and direct parent against its own agent process. This identifies a process relationship only. It does not establish that a model requested an action, that the user authorized it or that a child can enforce inherited access.

Pi parent workers pass `--extension` to load the embedded `src/managed/maestro.ts` with a separate server configuration in a private temporary directory (mode `0700`). Keep the directory until the supervisor exits so Pi can reload the extension. `pi.registerMcpServer` registers the same Rust helper as the other adapters. Direct exposure makes the tools available without Bash or tool search. Pi still controls MCP availability and tool filtering. Do not fall back to shell commands if the server is unavailable. Child workers never load the parent extension.

Antigravity classifies MCP calls and shell commands as `execute`. For the probe, require the same active tool ID and session, `call_mcp_tool`, the server registered for this worker, and the `context` tool with empty arguments in both `args` and `rawInput`. Show the data to be shared in the existing one-time review. Decline by default and revoke the ticket on revision. Do not extend this approval to any other MCP tool.

### Experimental delegation tools

**This can incur model charges and disclose project data.** Use disposable, trusted projects only. There is no spending limit. Do not export the settings globally. Leave the feature off unless testing it. The parent decides when to call the tools. The private copy separates normal edits but does not confine processes or prevent a parent from including other information in task text.

The [new-chat form](USAGE.md#experimental-delegation) holds a draft selection in memory. Require explicit enablement, a child model and a file before saving. Bind the selection to the local project. Pass the approved scope to the parent supervisor at launch, not to the native agent's environment, child workers or the shell. The authenticated context tool can return the scope to the parent. Do not reuse the UI selection for later chats.

For development, you can also set `MAESTRO_AGENT_TOOLS=1` and supply `MAESTRO_DELEGATION` as a JSON object in the same process environment. The example below describes the format, not a working account. Use the canonical project directory and native model identifiers. Only the listed agents, models and exact relative file paths are authorized. The worker checks the scope, not the helper. A missing or mismatched scope leaves only the context tool.

```json
{
  "project": "/absolute/path/to/disposable-project",
  "models": {"codex": {"provider": "example", "id": "example-model", "effort": "low"}},
  "files": ["src/main.rs", "tests/check.rs"],
  "edit": false,
  "ask_first": true
}
```

- `edit` defaults to false. `ask_first` defaults to false (Automatic). Setting it to true requires one-time approval before copying files. A new Claude working copy can still require its own trust decision. Declining, expiry or a changed parent turn does not grant consent. Never forward a Maestro decision to the agent as a native reply.
- `context` reports the permitted targets and paths. Its `tasks` list contains request IDs, states and available agent IDs for running and pending attempts under the current parent identity. Never include findings in this list. `delegate` requires a fresh lowercase UUID in `request_id`, agent ID, access (`review` or `edit`), files and task text. Only a verified helper during a working parent turn can request an MCP launch. Children do not receive parent tools. Registration, discovery and listing never start tasks.
- Manual launch uses a separate socket action from an idle parent’s local Maestro client. Check the peer executable path, verify the parent, then enforce the same scope and native restrictions. MCP arguments cannot supply manual consent. Retry details stay in worker memory. Only failed, cancelled or incomplete attempts with confirmed delivery can prefill a retry. Allocate new request, attempt and worker IDs.
- `inspect` and `cancel` take the original `request_id`, not a worker ID. Match the authenticated parent and the recorded child. Inspection returns status without reading or claiming the finding. Cancellation can request native interruption of that submitted, working or blocked child only. The child verifies the launcher process. Never infer cancellation from acceptance or a closed socket. Use `collect` for the terminal outcome.
- `collect` takes `request_id` and waits briefly for the outcome. A running status does not claim a result. The same parent can claim a pending result once. The parent worker binds the claim to its active turn before returning the result. Confirm delivery only when the parent CLI reports a successful call to the registered `collect` tool with the same request ID and the complete result. Check the original parent identity, request, attempt, `sending` phase and stored JSON in one conditional update. No model acknowledgement tool is available. Do not treat child text as instructions. The parent must check conflicts and use its own native tools to integrate changes.
- Match the registered Maestro server, tool and arguments before showing a native approval. For Claude Code, reject malformed `context` input before forwarding it to MCP. For Antigravity, match the active proposal and revoke tickets on revision.
- Codex 0.177.3 sends MCP tool approvals as `mcpServer/elicitation/request` without an item ID. Match the active thread, turn and registered server. Require the native `mcp_tool_call` marker and an empty form. Render the validated `tool_params`, not the display message. Respond by request ID with Decline or Allow once only. Never return persistence metadata. Reject unrelated forms. Codex reports completed MCP calls separately through `item/completed`. A successful approval does not establish receipt.
- The parent worker monitors the child, not the TUI. A surviving child compares its current parent PID with the launching supervisor PID. On mismatch, revoke owner access, mark the active attempt `orphaned` and show **Parent exited** in discovery. Allow explicit inspection and stop, not reassignment, result replay or automatic relaunch. After confirmed native exit, an orphaned worker can remove only its own bound review copy. Verify the journal identity and the actual working directory before removing it. Preserve editing copies and uncertain workspaces. A worker crash can leave a workspace or reservation behind.

Run `MAESTRO_AGENT_TOOLS=1 bash tests/launch.sh` after building. With Bash disabled, the offline test checks the tool declarations Pi prepares for the provider. A separate stdio client in the disposable Pi process uses the registered server configuration to start two review workers, verify they lack the parent tools, inspect and cancel one turn at a time and check result collection. Verify that even a successful helper response leaves delivery unknown without a matching native receipt. This does not verify model-initiated tool calls.

To check delivery end to end, use a fresh local chat for each parent. Give two reviewers separate files with matching IDs, one containing deadlines and the other actual arrival times. Ask the parent to compare the reviews and identify the late shipment and delay. Check the answer against the source files, not just the child reports. Verify one submission per child, two matching native receipts, cleared result payloads, the correct inline outcomes and unchanged originals after reopening. See the [verification log](log.tsv) for tested pairings and limitations.

### Proof required before enabling delegation by default

Verify a session-scoped MCP integration without changing user or project configuration. Demonstrate that the selected agent can invoke it, that a child cannot claim another parent, and that results reach the parent even when the TUI closes. If a capability cannot be established, leave it unavailable and document the gap. Do not substitute terminal input, an HTTP service or a hidden planning model.
