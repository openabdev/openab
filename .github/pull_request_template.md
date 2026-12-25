## What problem does this solve?

<!-- Describe the pain point or requirement in plain language. Link the related issue if one exists. -->

Closes #

Discord Discussion URL: <!-- Strongly recommended. Link the Discord thread where this was discussed. -->

## Review Contract

<!--
The contract is the review boundary for this PR. Read docs/review-contract.md.
Every subsection must contain meaningful content; template comments and empty
checkboxes do not count. Use "None — [reason]" for a genuinely empty section.
-->

### Goal

<!-- What user problem must this PR solve? -->

### Non-goals

<!-- What does this PR intentionally not attempt to solve? -->

### Accepted Residual Risks

<!--
List known failure modes or trade-offs accepted for this version, including
mitigations and recovery procedures. Maintainer/owner approval is required.
-->

### Acceptance Criteria

<!-- Concrete, testable conditions required for LGTM. -->

- [ ]

### Follow-ups

<!-- Hardening or broader designs explicitly deferred and non-blocking. -->

## At a Glance

<!-- ASCII diagram showing the high-level flow or where this change fits in the system. For docs-only or trivial changes, write "N/A". -->

```
(your diagram here)
```

## Prior Art & Industry Research

<!--
Required for architectural, runtime, agent, scheduling, delivery, or persistence changes.
For docs-only, chore, CI, release, or trivial bug fixes, write "Not applicable — [reason]".

Research how at least OpenClaw and Hermes Agent handle this problem.
Include links to relevant docs, source code, or discussions.
-->

**OpenClaw:**
<!-- How does OpenClaw solve this? Link to relevant code/docs. -->

**Hermes Agent:**
<!-- How does Hermes Agent solve this? Link to relevant code/docs. -->

**Other references (optional):**

## Proposed Solution

<!-- Describe your technical approach, architecture decisions, and key implementation details. -->

## Why this approach?

<!--
Explain why you chose this approach over the alternatives found in your research.
What are the tradeoffs? What are the known limitations?
-->

## Alternatives Considered

<!-- List approaches you evaluated but did not choose, and why. -->

## Validation

<!--
Show that your change works. Pick the checks relevant to your PR type:

Rust changes:
- [ ] `cargo check` passes
- [ ] `cargo test` passes (including new tests)
- [ ] `cargo clippy` clean

Helm chart changes:
- [ ] `helm lint charts/openab` passes
- [ ] `helm template` renders correctly

CI/workflow changes:
- [ ] Workflow syntax is valid
- [ ] Tested with act or dry-run where possible

Docs-only changes:
- [ ] Links are valid
- [ ] Renders correctly in GitHub preview

All PRs:
- [ ] Manual testing — describe the steps you took and what you observed
-->

### End-to-end evidence (your own environment)

<!--
Required for behavior changes. CI and unit tests alone do not satisfy this
section: proving that a change runs end to end is the contributor's
responsibility, not the maintainer's. For docs-only or trivial changes with
no runtime behavior change, write "Not applicable — [reason]".
-->

- **Environment used:** <!-- adapter / provider / runtime and versions -->
- **Scenarios run and observed results:** <!-- happy path plus the error / rejection paths this PR touches -->
- **Not run (with reason):** <!-- anything relevant that was not tested end to end, and why -->
