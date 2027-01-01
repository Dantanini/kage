# Family member registration and subscription routing

An owner can reply to a real member's message in a registered topic and send
`/allow Father` (or a local-language label). The source message need not have
passed the allowlist: Telegram includes its sender in the owner's reply.
Anonymous senders, bots, owner reassignment, conflicting labels and IDs are
rejected. Only the current topic is granted. Repeat in other intended topics.
The command saves explicit roles and boundaries; run the existing guarded
`/restart` to load them. It never enables a whole-group catch-all, administrator
access or automatic restarts. An unknown member still cannot invoke the model.
The member's Telegram username, when there is one, is saved with the role so a
later @-mention of that person is recognised as a registered member. An instance
with `cross_domain_unrestricted` enabled refuses new members (an existing member
can still be given another topic): that setting auto-approves the supervisor's
tools whoever asks, and the family start guard would refuse the result.

Unknown account mentions in an authorized message now preserve their metadata
for the agent. This supplies identity evidence; it does not grant permissions.
The Bot API does not enumerate all ordinary members. Reply-based registration
avoids needing either a member directory or repeated unknown-user messages.

## Router

Existing General-topic classifier-first routing is retained. Bound topics still
select their own agent directly. No same-topic delivery redesign is included.
Use `KAGE_CLASSIFIER=codex` and `CODEX_CLASSIFIER_MODEL=<available model>` for
Codex, or `KAGE_CLASSIFIER=claude` and `CLAUDE_CLASSIFIER_MODEL=sonnet` for Claude.
Both use the instance's independent subscription login. The family guard accepts
these installed CLIs; the optional reviewer remains disabled.

The owner can also switch the classifier from Telegram: `/model` → 🧭 分流模型
lists the vendors whose CLI this machine actually has (a vendor whose program is
missing is named with the reason instead of offered), plus "off" and, once a
pick exists, "back to startup settings". A pick takes effect on the next
message, is saved to `<data_dir>/classifier_choice.json`, and from then on wins
over `KAGE_CLASSIFIER` at every start until it is cleared. The button chooses
the vendor only; the model each vendor uses still comes from
`CLAUDE_CLASSIFIER_MODEL` / `CODEX_CLASSIFIER_MODEL` / `GEMINI_CLASSIFIER_MODEL`
or the built-in default. The screen and its callbacks are owner-only. "Available"
means the program exists; it does not prove that CLI is logged in.

The classifier receives the current loaded names, topic IDs and keyword hints,
filtered by the requesting member's boundaries. A registered directory change
(addition, rename, disable or boundary change) is detected before routing: the
owner must use `/restart` so dispatch and authorization reload together. This is
not a hot-reload implementation. Obsolete names are never sent to the classifier
when that comparison detects a change. A failed classifier falls back to the
configured supervisor. Live Telegram delivery must be verified after deployment.

An explicit family-instance supervisor may opt into cross-domain requests only
when `supervisor_agent`, `fallback_agent`, and the registered memory root identify
the same agent, and the owner is the only registered role. The same setting
auto-approves every supervisor tool call by agent name, whoever asked, so the
startup check refuses it as soon as any other member is registered; leave it off
for a shared family instance. This does not grant access to another kage instance
or the host.
Member registration preserves comments, blank lines, role order and file modes.
Compact inline roles/agents or aliased boundaries are rejected without writing;
expand those fields to ordinary YAML blocks before using `/allow`.

Catalog freshness is a separate precondition from classifier availability. A changed registered directory intentionally stops General classification until `/restart`; this also applies to the main instance when a classifier is enabled. Bound topics remain available. This prevents routing using stale names or permissions; it does not automatically synchronize manual Telegram topic renames into config.yaml.
