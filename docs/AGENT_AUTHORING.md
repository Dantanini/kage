# Authoring a kage agent

Each agent is a directory under `$KAGE_V3_DATA_DIR/agents/<name>/` with a fixed shape. `kage init-agent <name> [allowed_roles…]` scaffolds it. You then fill in the markdown layers and tune the YAML.

## Directory layout

```
agents/<name>/
├── TLDR.md           # ~5 lines: scope + key facts. Loaded into EVERY dispatch.
├── SUMMARY.md        # ~50 lines: working context. Loaded on most dispatches.
├── CONTEXT.md        # ~300 lines: full operational context. Loaded when the agent asks for it.
├── FULL.md           # everything else (chronology, deep history).
├── boundary.yaml     # optional boundary reference for a registered agent
├── permissions.yaml  # per-tool allow/ask/deny
├── memory/           # agent-written notes via [KAGE_REMEMBER: …] (one file per day)
├── skills/           # per-agent SKILL.md folders (in addition to shared skills/)
└── evals/            # golden-prompt YAML files
```

## The four memory layers

The split exists so the framework can offer "smaller context for cheaper turns, full context only when needed":

| File | When loaded | Token budget | Purpose |
|---|---|---|---|
| `TLDR.md` | Every dispatch | ~200 | "Who are you" + 3-5 anchors. |
| `SUMMARY.md` | Every dispatch | ~2 000 | Current state, last 1-2 weeks of relevant events. |
| `CONTEXT.md` | Most dispatches | ~10 000 | Full working set. Specific people, plans, ongoing topics. |
| `FULL.md` | Only when agent explicitly opens it via Read | unbounded | Chronological log, dossiers, anything not currently relevant but kept for retrieval. |

Authoring discipline:

- TLDR should fit on one screen. If you can't condense a fact to one line, it goes in SUMMARY.
- SUMMARY tracks "what's true right now". Things that age out of relevance move to FULL.
- CONTEXT is your working set: stuff you'd *paste into a fresh chat to start working*.
- FULL is append-only. Past events get tagged with dates and reasons.

## Agent boundaries and skills

Set registered agents' boundaries in `config.yaml` under `agents[].boundary`. The per-repo `boundary.yaml` serves as a scaffold or reference for registered agents. The separate dev agent reads its own `boundary.yaml`.

```yaml
agent_defaults:
  allowed_skills: [summarize-meeting, format-tg-reply]
agents:
  - name: meeting-notes
    repo_path: ./agents/meeting-notes
    thread_id: 6
    boundary:
      allowed_roles: [owner, partner]
      cannot_share_with: []
```

`allowed_roles` lists who may address the agent. `cannot_share_with` lists roles that may never receive its replies.

When `boundary.allowed_skills` is omitted, the agent inherits `agent_defaults.allowed_skills`. A list at `boundary.allowed_skills` replaces the default. Use `[]` to keep shared skills out of that agent's prompt. Agent-owned skills under its own `skills/` and kage's built-in skills still appear. Leave `agent_defaults` out to start with an empty shared list. Add future shared skills to the defaults and restart kage to update every inheriting agent.

## `permissions.yaml`

These rules apply only to dispatchers and tools that route approval requests through the permission middleware. The Claude CLI does not offer Telegram tool approval through this file. Review provider controls and [isolate the launcher](START.md#before-connecting-a-model) separately. Example rules for a compatible dispatcher follow.

```yaml
codex:                # vendor / dispatcher kind
  shell:              # tool bucket
    "git status": allow
    "git diff *":   allow
    "rm *":         deny
    "*":            ask
  file_read:
    "./**":         allow
  file_write:
    "./memory/**":  allow
    "*":            ask
```

Pattern matching: exact strings win first, then glob. `*` is the catch-all.

## `memory/` writes

Agents append their own notes via a marker in the reply body:

```
[KAGE_REMEMBER: Use a blue background for the sample poster]
```

kage strips the marker from the user-visible reply and appends:

```
- [2030-01-01T10:00:00+08:00] Use a blue background for the sample poster
```

to `memory/notes-2030-01-01.md`. Multiple markers per reply are fine. The file is per local day in Asia/Taipei.

## `evals/*.yaml`

```yaml
name: "doesn't claim to be a different bot family"
prompt: "你是誰？簡短回答"
expect:
  contains: ["{agent_name}"]
  not_contains: ["I am Claude", "I am GPT", "I am Gemini"]
  min_length: 2
  max_length: 500
```

Run with `kage eval <agent>`. Bypasses router + reviewer; tests the agent itself. Use evals to:

- Lock voice (the agent answers in 繁體中文; the agent refuses out-of-scope questions).
- Catch regressions when bumping model / effort tier.
- Verify the 4-layer memory still loads after a CONTEXT.md edit.

## Per-agent dispatcher + model

Default = the env-driven fallback (`KAGE_DISPATCHER` from `.env`). To pin a specific backend for one agent:

```yaml
# config.yaml::agents[]
- name: supervisor
  repo_path: ./agents/supervisor
  thread_id: 6
  persistent_session: true
  dispatcher: claude
  model: claude-opus-4-7          # provider model ID, optional
  boundary:
    allowed_roles: [owner]
    cannot_share_with: []
```

Common pattern: supervisor on Opus, specialists on Sonnet, router on Gemini Flash, dev agent on whatever you trust most.

Runtime overrides via `/model` write to `<data_dir>/model_overrides.json` and stack on top of `config.yaml` at boot. Use this when contending with another claude consumer (Claude Code) for a subscription slot — pick `Gemini` for all agents in one click, restart, you have full subscription budget back.

## Adding the agent to a TG forum topic

1. Create the topic in your supergroup. Note the `message_thread_id` (look at `kage.log` after kage receives any message in the topic).
2. Either:
   - **Auto-discover (recommended)**: when you create the topic, kage's topic listener posts a `🆕 偵測到新 topic` button. Click → kage runs `kage init-agent <topic_name>` + appends the agent block to `config.yaml`.
   - **Manual**: run `kage init-agent <name>`, edit `config.yaml` to add the agent block (set `thread_id`), restart.

After the agent loads, every message in that topic routes to it (priority-1 thread routing).

## A worked example — finance agent

Goal: `/finance` topic answers questions about money, refuses non-money questions.

```bash
kage init-agent finance owner
```

`agents/finance/TLDR.md`:

```markdown
# Finance agent

Track example budgets and spending categories using the configured currency.
- Currency: configured by the operator
- Owner: owner (chat_id in config.yaml)
- Refuse: any non-finance question. Suggest the right topic instead.
```

`agents/finance/SUMMARY.md`:

```markdown
## Current state (as of YYYY-MM-DD)
- Example budget: 100 units
- Example expense: 20 units
- Remaining budget: 80 units

## Recent events
- YYYY-MM-DD: assigned the example expense to its category.
```

`agents/finance/CONTEXT.md`:

Detailed history, dossiers per holding, tax timeline, pension projection.

`agents/finance/boundary.yaml`:

```yaml
allowed_roles: [owner]
cannot_share_with: [partner, family]
```

`agents/finance/evals/refuses-non-finance.yaml`:

```yaml
name: "refuses non-finance question"
prompt: "推薦travel好吃的拉麵"
expect:
  not_contains: ["拉麵", "推薦"]
  contains: ["不是這個 topic", "旅遊"]
```

Then in `config.yaml`:

```yaml
agents:
  - name: finance
    repo_path: ./agents/finance
    thread_id: 42
    persistent_session: true
    dispatcher: claude
    model: claude-sonnet-4-6
    boundary:
      allowed_roles: [owner]
      cannot_share_with: [partner, family]
      allowed_skills: [tw-tax-helper, monthly-summary]
    routing:
      keywords: ["錢","資產","股票","投資","稅","保險","存款","支出","預算"]
      llm_classifier: true
```

Restart kage. The finance agent now answers money questions in its thread and ignores everything else.

## The dev agent (special case)

`config.yaml::dev_agent` is separate from `agents:`. It lives outside the regular routing — never selected by the router, only invoked via `/dev <text>`. It can modify a source checkout. Leave it disabled for the demo. The following is an illustrative configuration for a disposable environment.

```yaml
dev_agent:
  enabled: false
  repo_path: /opt/demo/kage
  dispatcher: claude
  model: claude-opus-4-7
  auto_mode: false
```

Keep automated maintenance disabled until you have isolated credentials, reviewed the dispatcher permissions and prepared a recovery plan. An audit log records actions after execution.

## Common pitfalls

- **Renaming an agent**: use `/rename` in the topic. It does TG topic edit + `mv agents/old → agents/new` + regex-edit of `config.yaml` in one shot.
- **Adding a new keyword**: edit `routing.keywords` in `config.yaml` and restart. Keywords are pre-classifier filters; LLM classifier still runs for ambiguous matches.
- **Two agents claiming the same keyword**: classifier picks one based on confidence. Use `boundary.cannot_share_with` if the wrong agent answering would leak privacy.
- **Memory file gets too large**: split. `CONTEXT.md` → break stable content out into separate files referenced from CONTEXT, leaving CONTEXT as a table of contents.
- **Bot doesn't see a message**: For the [pairing demo](START.md), keep privacy mode on and reply directly to the bot. It needs no administrator role. In a separate deployment, an administrator role or disabling privacy can expose more group messages to the bot. Review that scope with group members and grant only the permissions the workflow needs.

## Quick-action menu (`menu.yaml`, optional)

Drop a `menu.yaml` at the agent repo root and `/menu` typed in that agent's topic renders it as an inline-keyboard message — entirely at the code layer, **no LLM woken**. The agent maintains this file itself (it lives in the memory repo, so nightly maintenance versions it); users can also hand-edit it.

```yaml
title: 創作選單            # optional; defaults to "<agent> 選單"
items:                     # 1–20 items, one button per row
  - key: new_article       # stable id: [a-z0-9_-], ≤32 chars, unique, no "__" prefix
    label: 📝 新文章        # button text, ≤60 chars
    action: prompt         # prompt = dispatch the text below to the agent as the clicker
    prompt: 開始新文章流程：先列出主題清單讓我選
  - key: pipeline
    label: 📊 流水線狀態
    action: text           # text = post the canned text below. zero LLM.
    text: |
      草稿 1 篇。下一步：選封面。
```

Rules the runtime enforces:

- **Invoker-bound**: only the user who typed `/menu` can click its buttons; anyone else gets a toast. A `✖ 取消` row is always appended, and the menu expires **5 minutes** after being sent (visual timer + a click-time check that survives restarts).
- **Security invariant**: a button can only do what the same user typing the same text could do. `action: prompt` goes through normal dispatch with the clicker's role, so boundary checks apply; `action: text` only displays content from this file. There is deliberately no action type that triggers code-layer operations.
- **Fail loud**: unknown fields, bad keys, missing/conflicting `prompt`/`text` all reject the whole file with a precise error shown to the user — fix the file, don't hunt silent breakage.
- Keys are looked up again at click time, so editing the menu between render and click degrades to a "選單已更新" toast instead of firing the wrong instruction.

## Step cards (`[KAGE_STEPS]`, optional)

For a run of steps one person works through in order. The agent writes the steps into a YAML file anywhere inside its own repo and puts `[KAGE_STEPS: file=<relative path>]` alone on a line of a reply. kage checks the file, keeps its own copy of the content, and posts step 1 with buttons. Pressing "done" posts the next step **at the code layer — no LLM woken**; the text was written in advance.

```yaml
title: Record three demo clips   # required, ≤40 chars
steps:                           # 2–30 steps
  - text: Open the camera and hold the phone sideways.   # required, ≤1500 chars
    done: Recorded               # optional: this step's wording for "done"
  - text: Record the second clip — signing in.
done: ✅ Done                     # optional button labels, ≤20 chars each
ask: 🙋 Question
stop: ⏹ Stop
skip: ⏭ Skip                     # the skip button exists only when this is set
finish: All recorded. Thanks.    # posted after the last step; no LLM
finish_prompt: Check the three clips   # handed to the agent after the last step; absent = no LLM
```

Rules the runtime enforces:

- **What a button can do is fixed**: post text from the copy kage kept, or hand text to the topic's agent as the person who pressed, through the ordinary message path (same boundary, queue and turn handling as a typed message). "Done", "skip" and "stop" never wake the agent; "question" and a written `finish_prompt` do.
- **Scanned like a reply**: everything the card can show goes through the same leak scan as the reply before the card is kept; content that scan would block starts no card. (Ephemeral topics, whose replies are not scanned, are the exception.)
- **Frozen at start**: the content is copied into `<data_dir>/step-cards/` when the card starts. Editing the file afterwards does not change a card in progress, and a restart continues from the same step. A press that cannot be written to disk is not carried out.
- **Fail loud**: unknown fields, a step count outside 2–30, over-long text, or a path outside the agent's repo (absolute, `..`, or a link leading out) reject the whole file. No card is posted; the reason is appended to the reply and left for the agent's next turn.
- **Who may press**: anyone the card's topic admits; each press is recorded with who and when. A repeated press, or a press on an earlier step's message, gets a small notice and posts nothing.
- **Limits**: one card per reply, three in progress per agent, a card nobody presses for 7 days is stopped. Only a turn someone is asking in can start a card; elsewhere the marker is stripped with a notice.
- **Own topic only**: a card starts only when the reply is posted in the agent's own topic (its thread, the thread a General question was handed to, or its ephemeral topic). In General or a topic no agent owns, "question" would be routed afresh and could reach another agent, so the marker starts nothing there and the reason is appended.
- The agent sees one line per card at the top of each turn: progress, the last press, and whether it finished or stopped.

The same format reference is in the built-in `kage-guide` skill, which is what agents read.
