# Merging a pull request from a card

Agents started by kage cannot merge pull requests themselves (the merge lock).
This feature gives the owner a button instead: an agent asks, kage posts a
card, and only the owner's press merges — carried out by kage, not by the
agent.

It is **off by default**.

## Turning it on

List the repositories whose pull requests may be merged this way in
`config.yaml`, then restart:

```yaml
merge_requests:
  repos:
    - example/project
```

kage runs `gh` as the account it runs under, so that account must be logged
in to `gh` and allowed to merge in those repositories.

## How an agent asks

In a turn where the owner is asking, the agent writes one line by itself:

```
[KAGE_MERGE: pr=12, repo=example/project]
```

`repo=` may be left out when exactly one repository is listed. kage removes
the line, reads the pull request from GitHub, and posts a card under the
reply. In scheduled turns, hand-offs and review follow-ups the line is
removed and nothing is posted. The same goes for a turn where someone other
than the owner is asking: nothing is looked up, so a pull request's title,
branch and link never reach a chat the owner is not in.

When a request cannot be kept, the reason is posted as a notice after the
reply.

## What can be merged

- a repository on the list;
- an open, non-draft pull request into `develop`;
- the commit that was the head of the pull request when the card was posted.

Anything else is refused in the reply, with the reason.

## Pressing

- Only the owner's press does anything.
- ✅ merges with a merge commit, pinned to the commit shown on the card
  (`gh pr merge <n> --repo <repo> --merge --match-head-commit <commit>`).
  Before that kage reads the pull request again; if it has new commits, was
  closed, became a draft or was pointed at another branch, nothing is merged
  and the card says why.
- After the merge is sent kage reads the pull request once more and the card
  says only what GitHub then shows: merged; or "check the pull request page"
  when the command was accepted but the pull request is still open (queued
  behind checks) or could not be read again; or failed.
- Pressing twice merges once. A card not pressed within 12 hours expires.
- Asking again for the same pull request posts a new card. Cards asked for
  before it are voided once the new one is in the chat; if the new card
  could not be posted, the earlier one can still be pressed.

## What it does not do

- It does not check CI or review state; branch rules on GitHub decide whether
  the merge is accepted.
- It does not merge into `main`.
