# How we research Media Core

We want to be able to leave active development for months, come back, and still
enjoy using Media Core every evening. Our films and progress should be safe.
We should be able to understand a design decision and fix a bug without having
to reconstruct the whole project.

AI makes it easy to add code in an afternoon. We still have to own that code
for years. Before recommending a change, ask **will this make Media Core easier
to live with over the next five years, including the work of maintaining it?**

## Two ways to look after the project

**Maintenance** starts with something broken or annoying. Fix it, check the
affected behavior, and keep the change small. A bug fix doesn't need a research
project attached to it.

**Research** starts when the owner asks. “Let's do some Media Core research”
is a complete request. Choose one useful question, investigate it, and come
back with a recommendation. Follow the owner's topic if they give one.
There is no schedule, feature quota, or obligation to act on the findings.
Quiet months are fine.

## How to choose a question

Read earlier briefs here, then check the [roadmap](../ROADMAP.md),
[recent changes](../CHANGELOG.md), relevant code and tests. Verify that the
problem still exists. Handbooks and past audits describe a point in time.
Reopen an old decision when something material has changed, and say what.

Give priority to a recurring problem someone experiences, a credible risk of
irreversible loss, or work the owner keeps having to do. Consider how many
evenings it affects, how hard recovery would be, and what a better answer
would save. A rare restore failure can matter more than a routine delay.

When playback is healthy, look elsewhere. Can we recover after a failed
upgrade? Will a platform change strand a client? Could we remove a dependency
or make a confusing piece of code easier to return to? Pick the question
whose answer would most influence a decision. Explain the choice briefly
and carry on without asking the owner to pick from a list.

## How to investigate

1. **Trace the current behavior.** Follow one real path through the system.
   Cite the files and tests that support the account. Separate observations,
   plausible explanations and missing evidence.
2. **Look outside the project.** Seek original papers, upstream documentation,
   source code, incident reports and engineering write-ups. Link directly to
   the evidence. Check dates and versions, and look for cases where the idea
   failed. Keep private diagnostics, titles and household details out of searches.
3. **Bring it home.** Explain which assumptions hold on a single home server
   with native clients. Compare keeping the current design, simplifying it,
   and adopting the proposed change. Count dependencies, migration and
   rollback work, privacy, and future debugging time.
4. **Describe the smallest useful test.** State what result would change the
   recommendation and what must stay healthy. Match the test to the risk.
   For recovery, for example, describe how to restore disposable state and
   verify that a profile can resume the right edition at the right position.

For playback, use anonymized Journal evidence when available. A scenario
from `core-engine diag --scenario` can reproduce the sequence of actions.
Network conditions are comments, so account for them separately. For a
proposed pacing change, specify matched before and after `rehearsal` runs,
the metric that should improve, and checks for freezes, request pressure and
household fairness. A proposed experiment is still a hypothesis. Claim a
win only with measurements, and identify what needs confirmation on a real device.

## What to bring back

Write a short brief in chat. Lead with the decision so the owner can stop
reading there if they have five minutes.

- **Recommendation.** Adopt, experiment, monitor, or leave alone. Give the main reason.
- **Why now.** The question, the evidence that prompted it, and who would notice.
- **Findings.** What Media Core does today, what the sources show, and where the comparison breaks down.
- **Cost of ownership.** What gets simpler, what new work remains, and the strongest reason to disagree.
- **What would change the decision.** A small test with a clear outcome or a specific event worth revisiting.

“Leave it alone” is a successful result. Explain why the existing choice
holds up so the next person can benefit from the investigation.

Stop at the brief unless asked to go further. Leave the repository and live
system untouched. The owner decides whether to experiment, implement or
schedule anything.

## Keeping the reasoning

When asked to save a brief, put it beside this guide as
`YYYY-MM-DD-short-topic.md`. Include the revision examined, sources,
alternatives ruled out and the reason to revisit. Keep it safe for a public
repository. Distinguish a recommendation from a decision the owner has made.
An archived brief creates no work by itself.
