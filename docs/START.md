# Your first reply

[Home](../README.md) · [繁體中文](START.zh-TW.md) · [Repository guide](../INDEX.md)

Start with a local message. Add a private Telegram topic only if you want to check delivery. Both paths use a fixed reply, **Demo received**. They require no paid model, model CLI, Python virtual environment or background service.

## Before installing Rust

Use a new folder containing a single preview archive. Verify its checksum against the value from the sender before extracting. Run the following once, then stay in the directory containing `Cargo.toml`. Skip extraction for a source checkout.

```bash
tar -xzf kage-*.tar.gz && cd kage-*/
```

For local tests alone, skip the isolation probe and continue to [Install the tools](#install-the-tools).

The helper supports x86-64 Linux only. ARM hosts need a separate compatible test machine. For Telegram, first install Python 3.10+ and Bubblewrap from your distribution. In the extracted directory, as the intended regular account, run:

```bash
python3 -I examples/first_run.py isolation
```

This runs only the isolated fixed reply, without Cargo, Telegram or credentials. If it fails at network loopback or mounting `/proc`, stop the pairing path. Use a fresh Debian 13 VM with its normal protections, or continue with just the local demo. The same OS version can behave differently under different host policies. This probe does not replace `check`.

## Install the tools

For the local checks, use Debian 13 or Ubuntu 24.04 on x86-64 with glibc, Python and Rust 1.96.0. For the Telegram preflight, try a fresh Debian 13 VM first. The isolation check passed there in a previous trial and failed on a default Ubuntu 24.04 VM. Host policy also matters inside containers. The helper requires Python 3.10 or later. Use an ordinary user on a fresh test host. Only the two package commands below need administrator privileges. Keep the project in a writable folder on an executable filesystem.

Budget 3 GiB for the fixed reply or 4 GiB total if you also run the worklist and streaming tests. These are estimates and usage varies by environment. A first run may take 5–15 minutes or longer. Check `df -h . "$HOME"` first. Avoid a small temporary filesystem. The helper builds in the project's `target/` directory. If `sudo` is unavailable, ask an administrator to install only the system packages. Use a regular account for everything else.

1. Install a C/C++ toolchain, Perl for the bundled OpenSSL build, and the remaining tools. Bubblewrap is only needed for the Telegram path.

```bash
sudo apt-get update
sudo apt-get install -y build-essential perl pkg-config libssl-dev git ca-certificates python3 curl bubblewrap
```

2. Install [rustup from the Rust project](https://rust-lang.org/tools/install/) as your regular user if you do not have it. Reopen the terminal or run `. "$HOME/.cargo/env"`. An alternate installer is below.

3. The source archive pins Rust 1.96.0 in `rust-toolchain.toml`. Install it explicitly to see any download errors before building. If rustup has no default yet (including after the alternate installation below), the first toolchain installation can set 1.96.0 as the account default. Run `rustup show` to check. The export below selects it for this shell.

```bash
rustup toolchain install 1.96.0 --profile minimal
export RUSTUP_TOOLCHAIN=1.96.0
rustc --version
cargo --version
```

If the Rust installer page is blocked, download the official x86-64 Linux installer and its checksum on a trusted network. In a new private directory run the commands below. Stop on any error.

```bash
base=https://static.rust-lang.org/rustup/dist/x86_64-unknown-linux-gnu/rustup-init
curl --proto '=https' -fsS "$base" -o rustup-init &&
curl --proto '=https' -fsS "$base.sha256" -o rustup-init.sha256 &&
sha256sum -c rustup-init.sha256 &&
chmod 700 rustup-init &&
./rustup-init -y --profile minimal --default-toolchain none &&
. "$HOME/.cargo/env"
```

Return to the extracted folder and repeat the toolchain step.

## Test without a token

Run `df -h . "$HOME"` in the extracted directory. A fresh build stops before fetching if the target volume has less than 1.5 GiB free. This is an early stop for small volumes, not a guarantee. Allow about 4 GiB for the complete set of local checks. After an interrupted build, the helper counts space already used by compiled dependency libraries toward this estimate. An existing debug binary permits a cached retry with a warning. To move, extract the archive on a larger volume. The helper uses the project's own `target/` even if `CARGO_TARGET_DIR` is set.

```bash
python3 -I examples/first_run.py demo
```

The first build can take several minutes and needs access to the Rust package registry unless the dependencies are cached. Every 20 seconds the helper prints elapsed time while it waits. Press Ctrl+C to stop and rerun to reuse finished work. The helper limits Cargo to two jobs and reuses the local debug build. The message itself stays on this computer.

Look for these two lines among the test results:

```text
Hello -> supervisor -> Demo received
Local demo passed. No real messages sent.
```

The [Rust test](../tests/first_run.rs) loads a temporary agent and reviewer, rejects an unregistered sender, routes a registered sender's message, checks the reply and verifies that the test marker is blocked. The test directory disappears on exit. No process stays running. **Stop here** if you just want to try the framework.

### Downloads behind a proxy

A working browser alone does not confirm Cargo can download packages. The helper passes HTTP(S), ALL and NO proxy variables (both cases), `CARGO_HTTP_PROXY`, `CARGO_HTTP_CAINFO` and `CARGO_HTTP_PROXY_CAINFO` to the fetch step. A custom `SSL_CERT_FILE` or `CURL_CA_BUNDLE` can supply the CA file if no Cargo CA is specified. Use only trusted settings. The helper excludes those environment variables from compilation and the fixed responder. Cargo's own configuration still applies. Use a clean account.

If the helper reports a registry error, check the clock, DNS, proxy and trusted CA. Run these commands in the same folder and shell. The first may show private details. Keep its output private. The second uses the downloaded cache.

```bash
cargo fetch --locked --target x86_64-unknown-linux-gnu &&
CARGO_NET_OFFLINE=true python3 -I examples/first_run.py demo
```

## Pair a test topic

Use a dedicated, unprivileged test account with an empty home and no real model logins or other bot installations. The Telegram fixture needs a merged `/usr` Linux layout and permission to create unprivileged user namespaces. Check those requirements before asking Telegram for any credentials.

```bash
python3 -I examples/first_run.py check
```

Look for `Isolated reply OK`. Pairing requires direct HTTPS access to `api.telegram.org`. The wizard skips Cargo's proxy settings. It refuses root for `setup` and `start`. Use an interactive terminal without inherited `TELEGRAM_BOT_TOKEN` or `KAGE_V3_DATA_DIR`. If the check fails, see [troubleshooting](#troubleshooting). The local demo remains available.

1. Open [@BotFather](https://t.me/BotFather) in Telegram. Use `/newbot`, choose a name and username, and keep the [test token](https://core.telegram.org/bots/tutorial#obtain-your-bot-token) private. Use a new bot with no webhook or other poller.
2. Create a private test group, enable topics in its settings, add the bot and create a named topic such as **Lab**. Keep group privacy enabled. Allow the bot to send messages. You do not need to make it an administrator. Use only synthetic text.
3. Run the wizard below from the same source folder. It tests the isolated fixture with the dispatcher before requesting any credentials. Enter the token at the hidden terminal prompt only. Never put it in chat, a command, a browser URL or a screenshot.

```bash
python3 -I examples/first_run.py setup
```

4. Copy the entire one-time command printed by the wizard, including its code. Send it once as yourself in **Lab**, outside General. Return to the terminal and press Enter. Do not forward the command or post as an anonymous administrator.
5. Check the displayed bot, group, sender and topic. Type `YES` only if this is your test message. Any other answer cancels. If you are unsure, cancel and retry with a dedicated group containing only you and the bot.

The wizard uses [getMe](https://core.telegram.org/bots/api#getme), [getWebhookInfo](https://core.telegram.org/bots/api#getwebhookinfo) and [getUpdates](https://core.telegram.org/bots/api#getupdates) over HTTPS. It reads up to 100 pending updates in memory to find one matching command. It never prints the update bodies, clears a webhook or advances the update offset. Polling can receive the pairing command again. The bot discards this command before logging or dispatch.

## Start and stop

```bash
python3 -I examples/first_run.py start
```

Keep that terminal open. In **Lab**, use Telegram's Reply action on the startup message and send `Hello`. Look for **Demo received** in the reply. This is a [privacy-mode interaction](https://core.telegram.org/bots/faq#what-messages-will-my-bot-get). Ordinary text posted on its own may be invisible to the bot. Telegram receives your test messages.

For a restart test, copy the addressed commands printed by the wizard. Send `/hello@ExampleBot A` in the paired topic using your actual bot username. Wait for the reply, stop with **Ctrl+C** and wait for the terminal prompt. Send `/hello@ExampleBot B` once while stopped. Run `start` again. Before polling, the wizard uses getMe and getUpdates without an offset to count matching B messages from your account in the first batch. This check leaves the messages pending.

Look for **Demo received** in reply to B. A count of zero means B was absent from the first batch. An unknown count means the check failed. If B gets no reply after 30 seconds, send `/hello@ExampleBot C` to check live delivery separately. A reply to C alone does not verify B.

Press **Ctrl+C** in the terminal to stop. To repeat, run `start` again from the same folder. Never run two polling processes with the same token. The wizard locks this data folder, which cannot detect consumers on another host. Check [Cargo.toml](../Cargo.toml) for the exported package. Development builds use the changelog. In this preview the version flag exits before bot startup. Avoid probing older binaries, where unknown flags can start a service.

### What stays on disk

- `target/` contains build artifacts. The wizard uses `target/debug/kage`.
- `~/kage-demo-data/` is a new, private directory outside the source folder. The wizard refuses to overwrite it. The directory uses mode `0700`. Its `.env` uses mode `0600` and contains the test token in plain text, readable by the account. Keep the whole directory out of Git, sync folders and shared logs.
- `config.yaml` maps one group, one owner and one topic. The owner has administrative access. `agents/supervisor/` holds the example workspace. Runtime data can include audit records, messages and session files.
- `reviewer/pii_patterns.yaml` blocks only a synthetic marker. The [reply fixture](../examples/demo-reply.sh) ignores input and runs with a cleared environment in Bubblewrap. The launcher disables the optional model classifier and model reviewer. Avoid model changes, administrative commands and integrations during the test.

To retire the demo, stop it, revoke the test token in BotFather and remove the bot from the test group. Keep any needed records private. For a new pairing, move the stopped demo folder to a private location outside the checkout or use another fresh account. Do not reuse a production data directory.

After revocation, remove only this test account's unneeded `~/kage-demo-data/` and extracted project folder (including `target/`) if you no longer want the demo. Check the paths first. Keep other projects, shared caches and system packages intact.

## Troubleshooting

| What you see | What to do |
| --- | --- |
| Missing tool, `cc`, Perl or OpenSSL error | Repeat the package step. Verify `rustc --version`, `cargo --version` and `pkg-config --exists openssl`. |
| Cargo fails to fetch a crate | Follow [proxy and offline recovery](#downloads-behind-a-proxy) with the lockfile intact. |
| A build is killed | Check available RAM and disk space. Retry with one job using the command below. |
| Bubblewrap fails | Check the executable mount, namespace policy and `/usr/bin/bwrap`. Use a compatible test VM or stay in local demo mode. Keep system protections enabled. |
| `loopback` or `NETLINK_ROUTE` | The environment blocked network isolation. Try a full VM. |
| `/proc` or `namespace` | The host restricted mounts or user namespaces. Use a compatible VM or stop at the local demo. |
| No matching command | Confirm it was sent as yourself in a new private group topic. Retry setup with the new code and exact bot username. Use a fresh bot if there is a backlog. |
| 401, webhook or polling conflict | Recheck the dedicated token. Stop any other test poller. Use a fresh test bot if the webhook belongs to another application. |
| No startup message or reply | Check the terminal, network and send permission. Reply directly to the startup message from the paired account. |
| Data already exists or settings changed | Use `start` for an intact demo. For a different setup, retire the previous bot first. Preserve the old files privately. |

For a smaller build, run the same integration test directly. It starts from an empty environment and compiles offline from the packages the helper already downloaded. Proxy settings and other variables in your shell stay out of the build and the tests. If your shell sets `CARGO_HOME`, `RUSTUP_HOME` or `RUSTUP_TOOLCHAIN`, add each one after `PATH` in the same `NAME="$NAME"` form. Success includes `Hello -> supervisor -> Demo received`.

```bash
env -i HOME="$HOME" PATH="$PATH" CARGO_PROFILE_DEV_DEBUG=0 \
  cargo test --locked --offline -j 1 --test first_run -- --nocapture
```

## Separate deployments

For an independent deployment, `init-agent <name> [roles...]` creates the agent workspace under `$KAGE_V3_DATA_DIR/agents/<name>`. Set the variable to that deployment's data root and configure its topic separately. The wizard already creates its own supervisor. Keep the variable unset for wizard setup and start.

In `examples/config.yaml`, `routing.classifier_model` (Gemini) names the routing classifier and `routing.reviewer_model` (`gpt-5-codex`) names the optional model reviewer. The fixed-reply launcher disables both. These labels do not sign in to any provider.

## Before connecting a model

Only the fixed responder runs in Bubblewrap. The bot itself needs network access and reads its token. An ordinary model CLI can inherit the service environment and read files available to the service user. The external directory keeps runtime files separate from the source. It cannot hide them from the same user. Claude tool approvals do not flow from the agent permissions file into Telegram.

Keep the demo separate. Before using live models, isolate each provider, classifier, reviewer and tool with an explicit environment allowlist, separate provider authentication, a dedicated workspace and no access to the bot secrets, runtime directories or host processes. Test the boundary with dummy credentials. Decide which inputs and notes can leave the machine. Define and test your own review patterns. Read the [agent guide](AGENT_AUTHORING.md) and [disk cleanup policy](DISK_CLEANUP.md).

### Sign in separately

Neither the local test nor Telegram pairing needs a model account. For a later deployment, install the chosen CLI inside its isolated environment. Sign in yourself as the user that will run that CLI, on a machine you control.

- [Claude Code](https://code.claude.com/docs/en/cli-reference) · Run `claude auth login`, complete subscription sign-in in the browser and check `claude auth status --text`.
- [Codex](https://developers.openai.com/codex/cli/reference/) · Run `codex login`, sign in with ChatGPT and check `codex login status`. Without a browser, use [device authentication](https://developers.openai.com/codex/auth/#login-on-headless-devices) with `codex login --device-auth` if enabled.

Enter one-time codes only on the provider's sign-in page. Never share login links, credentials or CLI session files. Signing in leaves the demo on fixed replies. Keep its configuration intact. Set up the chosen dispatcher separately in an isolated deployment and test each component before granting it access to real data.

For maintainers, the optimized build is separate from the guided demo. The following command compiles only. It does not install a service or launch one. It uses the same empty environment and the packages already downloaded.

```bash
env -i HOME="$HOME" PATH="$PATH" cargo build --locked --offline --release --bin kage
```
