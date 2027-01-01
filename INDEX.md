# Repository guide

[Home](README.md) · [Setup](docs/START.md) · [中文導覽](docs/START.zh-TW.md)

## Pick a starting point

| Goal | Read first | Then inspect |
| --- | --- | --- |
| Start on a clean Linux host | [Build tools](docs/START.md#install-the-tools) | [Local routing check](docs/START.md#test-without-a-token) |
| Connect one test topic | [Pair and launch](docs/START.md#pair-a-test-topic) | [Guided setup](examples/first_run.py) · [Example configuration](examples/config.yaml) |
| Diagnose a failed start | [Recovery](docs/START.md#troubleshooting) | [Fixed response](examples/demo-reply.sh) · [Smoke test](tests/first_run.rs) |
| Separate model access from the fixed reply | [Provider sign-in](docs/START.md#before-connecting-a-model) | [Runtime guidance](docs/AGENT_AUTHORING.md) |
| Check the preview version | [Package](Cargo.toml) | [Command routing](src/cli.rs) |
| Define an assistant | [Agent guide](docs/AGENT_AUTHORING.md) | [Agent loader](src/agents/loader.rs) |
| Plan recurring work | [Scheduling guide · 中文](docs/SCHEDULING.zh-TW.md) | [Scheduler](src/cron/scheduler.rs) |
| Add a shared menu | [Action panel](docs/QUICK_PANEL.md) | [Tool adapters](src/tools/) |
| Maintain a host | [Disk cleanup](docs/DISK_CLEANUP.md) | [Maintenance routines](src/cron/maintenance.rs) |

## Follow a request

1. [Startup](src/main.rs) loads the external [configuration schema](src/config/schema.rs), agent directories and reviewer.
2. [Telegram handlers](src/bot/) receive an update. [Routing](src/router/) and [topic management](src/topics/) associate it with an agent.
3. [Permissions](src/permissions/) and the [agent loader](src/agents/) supply the policy and working context.
4. The [turn pipeline](src/bot/pipeline.rs) coordinates a [dispatcher](src/bot/dispatcher.rs). [Vendor capabilities](src/bot/vendor.rs) describe provider-specific behavior.
5. [Reply review](src/reviewer/) checks output. [Audit events](src/audit/) record operational decisions.

## Optional components

- **Tools and prompts** · [Skills](src/skills/) · [Evaluation](src/eval/) · [Hooks](src/hooks/)
- **Integrations** · [Calendar](src/calendar/) · [Mail](src/mail/) · [Voice calls](src/voice_call/)
- **Background work** · [Job execution](src/cron/) · [Follow-ups](src/proactive/) · [Task detection draft, unimplemented](docs/task-pattern-detector.md)
- **Separate instances** · [Onboarding notes](docs/family-onboarding-router.md) · [Network bootstrap example](docs/instance/network-bootstrap.md)

## Optional notification scripts

`scripts/notify.py`, `scripts/task_done.py` and the legacy `auto_deploy.py` no longer read a checkout-local `.env`. For a separately configured installation, move notification settings to a private directory outside the checkout (directory mode 0700, file mode 0600). Set `KAGE_V3_DATA_DIR` to that directory for these tools. They read only `TELEGRAM_BOT_TOKEN` and `TELEGRAM_ADMIN_ID` from its `.env`. Explicit arguments and existing environment variables take precedence. Do not set these variables for the first-run demo.

## Test locally

Use Rust 1.96.0 with Cargo, a C compiler and linker, Make, Perl (including core modules), pkg-config and OpenSSL development files on Linux. The [vendored OpenSSL build](https://docs.rs/openssl/latest/openssl/) uses both Make and Perl. This is the reference toolchain for the preview. Older Rust releases are unverified. For the Python suite, use Python 3.12 with venv and pip. Start in a clean checkout with no live credentials. Use a disposable environment for tests. Some tests create local state files. Live integrations require separate configuration.

```sh
cargo test --locked
cargo check --locked --release --bin kage
python3 -m venv .venv
. .venv/bin/activate
python -m pip install -r requirements.txt
python -m pytest tests/ -q
```

Rust unit tests live alongside the implementation. [Integration and Python tests](tests/) exercise the boundaries between components. The [CI workflow](.github/workflows/ci.yml) runs Python checks. Run Rust checks locally as well.

## Release files

[Release history](CHANGELOG.md) · [Version fragments](changelog.d/README.md) · [Build script](build.rs) · [Rust dependencies](Cargo.toml) · [Python dependencies](requirements.txt)

Keep local bot tokens, role mappings, agent memory and audit logs in the external data directory. Review any scripts under [scripts/](scripts/) before using them on a host.
