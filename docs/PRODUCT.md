# Maestro: product direction

**Start a conversation, choose the agent and model, and ask that agent to bring in help.** The user should not need to know which terminal, process or protocol runs the work.

The agreed direction is agent-led orchestration. [UX.md](UX.md) proposes the interaction for review. [README.md](../README.md) describes what works today.

## One task, one parent chat

A developer opens `ma` in a project and starts writing. They choose Pi and a configured model, ask for a plan, then change models for the next turn. They ask, “Have Codex check the tests and Claude review the API. Compare their findings.” The parent assigns the tasks. The developer can inspect either child, respond to a question and return to the same draft. The parent presents the combined answer and identifies anything still unresolved.

| Decision | Owner |
| --- | --- |
| Goal, primary agent, model, limits and approvals | User |
| How to divide work, when to delegate, what to ask and how to interpret results | Selected parent agent, subject to the user's instructions |
| Which launches are allowed, where they run, which child belongs to which task, and where results go | Maestro |
| Authentication, model access, native tools, permission checks and transcript | Each coding agent |

Changing the **model** changes how the same agent answers. **Delegation** creates a child without replacing the parent. Changing the **agent** after a conversation starts is a separate handoff problem, not a model change. Do not silently transfer history.

## Acceptance criteria

1. **Start.** With zero running agents, the user can type immediately. They see the host, project, agent and model before sending. If launch fails, the draft survives and nothing falls back to another agent.
2. **Change model.** The same native conversation answers the next turn with the confirmed model. An unavailable or rejected selection leaves the prior choice intact. A model change does not alter a running child.
3. **Delegate.** A natural-language request in the parent chat leads to a real tool call, a visible child and a result the parent can use without copy and paste. A manual launch shortcut alone does not meet this criterion.
4. **Supervise.** The user can distinguish working, waiting for approval, failed and complete. They can inspect the child and return without losing their parent draft. Stopping one child does not stop its siblings.
5. **Recover.** Closing and reopening Maestro during a task preserves the relationship and delivery status. A stale target or uncertain delivery never causes an automatic retry.

## Delivery order

- First prove the composer, selection, real reply and in-chat model change with a managed local Pi conversation. Show unavailable choices honestly.
- Prove delegation with one local child, including result delivery, cancellation and reconnection. A second Pi can test the mechanism. It does not prove cross-agent support.
- Repeat with a different coding agent, then demonstrate the two-reviewer journey above. Expand the supported combinations only as their capabilities are verified.

## Not the starting point

No session dashboard as the default screen, required task graph editor, automatic agent substitution or separate Maestro inference loop. Existing sessions remain accessible through an explicit picker. A Maestro-led planner is a possible later mode, not a requirement for this design.
