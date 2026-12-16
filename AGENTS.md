# Working on Maestro

Maestro is a chat-first terminal app. The user chooses a coding agent and a model, then asks that agent to delegate work from the same conversation. Session discovery supports that conversation. It is not the home screen.

## Before changing behavior

1. Read [PRODUCT.md](docs/PRODUCT.md) for the goal, [UX.md](docs/UX.md) for the proposed interaction, and [CONTRACT.md](docs/CONTRACT.md) for integration and safety rules. [README.md](README.md) describes the current executable. Read [the architecture guide](docs/archetecture.md) for the current implementation. Check [log.tsv](docs/log.tsv) for verified progress and gaps.
2. Name the user action this change enables and what the user will see. For a new flow, show a terminal sketch and get agreement before implementing it. Ask if the documents conflict or a decision is still open.
3. Build the smallest complete path from input to visible outcome, including failure and recovery. Do not expand an underlying subsystem just because it is available.
4. At each milestone, demonstrate the path against the acceptance criteria. Record what you verified and what remains unproven in `docs/log.tsv`. A passing test suite alone does not establish that the product flow works.

## Every change

Check [the architecture guide](docs/archetecture.md) against the implementation before finishing any change, including documentation and configuration changes. Update affected text, Mermaid diagrams and source links in the same commit. Distinguish implemented behavior from experiments and proposals.

## Boundaries

- The selected agent plans and delegates. Maestro provides controls, enforces scope, tracks children and delivers results. Do not add a separate planning model without an explicit product decision.
- Every Maestro feature must work with Pi, Claude Code, Codex and Antigravity. Share controls and rendering. Adapt native protocols at the agent boundary. Do not mark a feature complete until the same user action and visible outcome have been verified on all four agents and recorded in `docs/log.tsv`. Discovery alone does not count. If a native capability is missing, report the gap and ask before changing scope.
- Keep the composer primary. A session picker, sidebar or transport failure must not become a prerequisite to writing a prompt. Preserve unfinished text, reading position and focus.
- Rust, terminal only, macOS and Linux. No browser, web stack or HTTP server. Keep transport details out of the conversation model.
- Never send input to, interrupt, resume or change an existing user agent during development. Exercise writes only on disposable test-owned sessions with isolated state. Never use terminal captures as agent history.
- Keep user-facing instructions in `README.md` accurate for the shipped behavior. Do not present proposals as working commands.
