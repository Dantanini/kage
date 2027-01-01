# Kage · 影

[繁體中文](README.zh-TW.md) · [Setup](docs/START.md) · [Source map](INDEX.md) · [Data handling](PRIVACY.md)

Kage is a self-hosted Telegram group assistant. It routes each topic to a configured agent that can pick up work from its own notes. In a project group, for example, an agent can summarize meeting decisions and post a follow-up reminder in the same topic.

**Rust source preview · v0.0.370-rc2 · x86-64 Linux**

## What it can do

Each item is optional and has its own setup. The local checks below cover routing, sender access, one reviewer rule, checkpoint resume and message boundaries with a fixed reply. Everything else on this list is outside those checks.

- **One agent per topic.** A forum topic maps to an agent with its own folder of instructions, skills and layered notes. An optional classifier can route messages in the General topic. [Agent guide](docs/AGENT_AUTHORING.md) · [Router](src/router/)
- **Three model clients.** Claude Code, Codex and Gemini command-line clients, set per agent or switched with `/model`. Where the client supports it, a reply appears while it is being written. [Provider capabilities](src/bot/vendor.rs)
- **Reminders and recurring jobs.** One-off reminders carry done, later and drop buttons. An agent proposes a recurring job and a person confirms it. A one-off job can wait for a file, an idle agent or another job. [Scheduling guide · 中文](docs/SCHEDULING.zh-TW.md) · [Scheduler](src/cron/)
- **Calendar and mail.** Agents see upcoming Google Calendar events, and a change is written only after someone presses a button. Gmail access is read-only: a digest for the owner and search on request. [Calendar](src/calendar/) · [Mail](src/mail/)
- **Step cards and menus.** An agent can hand out a task one step at a time with buttons. `/menu` opens an agent's own menu or a shared operator panel. [Step cards](src/bot/step_cards.rs) · [Action panel](docs/QUICK_PANEL.md)
- **Search over notes.** `kage-search` looks through an agent's notes and conversation log, and one lookup can run before a turn. Local vectors are optional. [Search and recall](docs/local-recall.md)
- **Voice.** Voice messages are transcribed on the host, and replies can be spoken through an online text-to-speech service. A phone page for live calls is off by default and needs a paid API key. [Voice messages](src/bot/voice.rs) · [Voice calls](src/voice_call/)
- **Boundaries and review.** Roles and per-agent boundaries decide who can call an agent. A reviewer scans replies against operator-defined patterns, and an audit log records operational decisions. [Boundaries](src/router/boundary.rs) · [Reviewer](src/reviewer/) · [Audit](src/audit/)
- **Follow-ups and upkeep.** Follow-ups on open questions are off by default. A nightly job can rotate logs, sync repositories, tidy notes and post one report, with a warning when disk space runs low. [Follow-ups](src/proactive/) · [Maintenance](src/cron/maintenance.rs) · [Disk cleanup](docs/DISK_CLEANUP.md)

## Choose a starting point

- **Read the code.** Follow the diagram below or start with the [streaming case study](docs/guide/streaming.md). No installation required.
- **Check a local build.** Follow [setup](docs/START.md) and run the [local checks](docs/guide/demo.md). These use synthetic inputs and fixed responses without accounts or tokens.
- **Check Telegram delivery.** Pair a disposable bot with a private test group using the [pairing guide](docs/START.md#pair-a-test-topic). This path still uses a fixed reply.
- **Use a model and scheduled jobs.** Configure [agent workspaces](docs/AGENT_AUTHORING.md), [provider access](docs/START.md#before-connecting-a-model), tools and [scheduling](docs/SCHEDULING.zh-TW.md) separately. Test each integration with synthetic data first.

## From a message to a reply

![A Telegram topic reaches the Rust router, agent workspace, model client and reply handler.](docs/guide/flow.svg)

The diagram shows a connected model. The local check passes a synthetic message to the router and uses a fixed reply, skipping Telegram and the model. Pairing a test group adds Telegram delivery while keeping the fixed reply.

The [pipeline](src/bot/pipeline.rs) identifies the sender and topic. The [dispatcher](src/bot/dispatcher.rs) handles the request according to the [provider capabilities](src/bot/vendor.rs). [Streaming](src/bot/stream.rs) tracks text already sent and [turn status](src/bot/turn_status.rs) keeps progress on the latest message.

Roles control who can invoke an agent. Other chat members may see the conversation, and streamed text can appear before final review. Processes under the same OS account may read across workspaces. Before enabling a model client, check which files it can read and which data can leave the host.

## Two engineering decisions

**Preserve the segments readers received.** Removing a control line after delivery can shift the boundaries between messages. Kage compares the proposed text with the delivered segments and their message IDs. A mismatch skips the final formatting edit. [Failure case and regression tests](docs/guide/streaming.md)

**Resume work from a checkpoint.** The [worklist engine](src/cron/worklist.rs) saves outcomes and failure counts. For items with acceptance checks, it marks an item blocked after exhausting retries and moves on. An external action can repeat if work stops after that action but before the next save. [Test scope and expected results](docs/guide/demo.md)

## Maintenance

The maintainer sets the architecture, agent behavior and acceptance criteria, reviews changes and decides what ships. AI coding tools write much of the implementation and assist with testing and review. This project provides source for self-hosting. It offers no hosted service or fixed support schedule.

[Support](SUPPORT.md) · [Private reporting](SECURITY.md) · [Contributing](CONTRIBUTING.md) · [Code of conduct](CODE_OF_CONDUCT.md) · [Release notes](CHANGELOG.md)

## License and acknowledgments

[MIT](LICENSE-MIT) OR [Apache-2.0](LICENSE-APACHE) for Kage, as declared in [Cargo.toml](Cargo.toml). [Third-party dependencies](docs/guide/dependencies.md) carry their own terms.

The skill layout draws on [Claude Code Skills](https://docs.anthropic.com/en/docs/claude-code). The Codex adapter uses the [Codex](https://github.com/openai/codex) app-server protocol. The supervisor and specialist pattern draws on CrewAI and AutoGen.
