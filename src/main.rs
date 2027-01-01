//! kage daemon entry point.
//!
//! Boot order:
//! 1. Init tracing.
//! 2. Resolve `KAGE_V3_DATA_DIR` (env, fail loud if unset/missing).
//! 3. Load `<data_dir>/.env` (KEY=value, # comments). Sets process env vars.
//! 4. Load + validate `<data_dir>/config.yaml`.
//! 5. Load every agent (reads each agent's `boundary.yaml`).
//! 6. Build reviewer from `<data_dir>/reviewer/pii_patterns.yaml`.
//! 7. Build the configured dispatcher.
//! 8. Build audit writer at `<data_dir>/audit/`.
//! 9. Build BotServices, build teloxide Bot from `TELEGRAM_BOT_TOKEN`.
//! 10. `run_teloxide()` until process exit.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context, Result};
use teloxide::Bot;
use tracing::{debug, error, info, warn};

use kage::agents::{AgentLoader, FilesystemAgentLoader};
use kage::audit::FileAuditWriter;
use kage::bot::{
    run_teloxide, AgentDispatcher, BotServices, ClaudeCliDispatcher, CodexCliDispatcher,
    EffortLevel, GeminiCliDispatcher,
};
use kage::config::{ConfigSource, DispatcherKind, YamlConfigSource};
use kage::hooks::{HookRegistry, IdleWatcher};
use kage::reviewer::{CodexLlmReviewer, GeminiLlmReviewer, LlmReviewer, Reviewer};
use kage::topics::Registry as TopicsRegistry;
use tokio::sync::Mutex;

mod cli;
use cli::Command;

#[tokio::main]
async fn main() -> ExitCode {
    kage::http::install_tls_provider();
    init_tracing();

    let args: Vec<String> = std::env::args().skip(1).collect();
    match cli::parse(&args) {
        Command::Version => {
            println!("kage v{}", env!("KAGE_BUILD_LABEL"));
            ExitCode::SUCCESS
        }
        Command::Invalid => {
            eprintln!("Unknown command or invalid options. Try kage --help.");
            ExitCode::from(2)
        }
        Command::InitAgent => {
            match run_init_agent(&args[1..]) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    error!("init-agent failed: {e:#}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::Eval => {
            match run_eval(&args[1..]).await {
                Ok(all_passed) => {
                    if all_passed {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::FAILURE
                    }
                }
                Err(e) => {
                    error!("eval failed: {e:#}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::Backup => {
            match run_backup(&args[1..]) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    error!("backup failed: {e:#}");
                    ExitCode::FAILURE
                }
            }
        }
        Command::Help => {
            println!("kage — multi-agent Telegram bot");
            println!();
            println!("Usage:");
            println!("  kage                                # run the bot daemon");
            println!("  kage --version | -V                 # show this build and exit");
            println!("  kage init-agent <name> [roles...]   # scaffold a new agent");
            println!("  kage eval <agent> | all             # run golden evals");
            println!("  kage backup [<target_dir>]          # snapshot data dir contents");
            println!();
            println!(
                "Example:\n  kage init-agent finance owner partner\n  \
                 # creates $KAGE_V3_DATA_DIR/agents/finance/ with 4-layer memory,\n  \
                 # permissions.yaml, skills/, evals/.\n\n\
                 kage eval finance\n  \
                 # runs every $KAGE_V3_DATA_DIR/agents/finance/evals/*.yaml,\n  \
                 # exit 0 = all pass, 1 = any failure."
            );
            ExitCode::SUCCESS
        }
        Command::Serve => match run().await {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                error!("kage exited with error: {e:#}");
                ExitCode::FAILURE
            }
        }
    }
}

/// `kage init-agent <name> [roles...]` — scaffold a fresh agent repo
/// under `$KAGE_V3_DATA_DIR/agents/<name>/`. `roles` defaults to
/// `["owner"]` when omitted (most agents are owner-only by default;
/// see the R24 permission middleware for finer-grained per-call
/// gating).
/// `kage eval <agent>` — run every YAML eval under
/// `$KAGE_V3_DATA_DIR/agents/<agent>/evals/`, print a pass/fail table,
/// and return whether everything passed. Pass `all` to run every loaded
/// agent's evals back-to-back; the bool result is AND of all agents.
///
/// Reuses the daemon's dispatcher build path so evals exercise the same
/// backend that production traffic hits. `KAGE_DISPATCHER` env (claude
/// / codex / gemini / local / openai) selects which.
async fn run_eval(args: &[String]) -> Result<bool> {
    let target = args
        .first()
        .ok_or_else(|| anyhow::anyhow!("usage: kage eval <agent_name> | all"))?
        .to_string();

    let data_dir = resolve_data_dir().context("resolving KAGE_V3_DATA_DIR")?;
    if !data_dir.exists() {
        anyhow::bail!(
            "KAGE_V3_DATA_DIR does not exist: {} (create it first)",
            data_dir.display()
        );
    }
    load_dotenv(&data_dir).context("loading .env")?;
    let cfg = YamlConfigSource::from_data_dir(&data_dir)
        .load()
        .context("loading config.yaml")?;
    let agents = FilesystemAgentLoader::new(&data_dir, cfg.agents.clone())
        .load_all()
        .context("loading agents")?;


    let selected: Vec<&kage::agents::LoadedAgent> = if target == "all" {
        agents.iter().collect()
    } else {
        let found = agents
            .iter()
            .find(|a| a.handle.name == target)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "agent {target:?} not found in config.yaml (loaded: {})",
                    agents
                        .iter()
                        .map(|a| a.handle.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })?;
        vec![found]
    };

    let dispatcher = build_dispatcher(
        &cfg.roles,
        std::sync::Arc::new(Vec::new()),
        None,
        cfg.routing.main_agent(),
    )
    .await
    .context("building dispatcher")?;
    let mut all_passed = true;
    for agent in selected {
        // Each agent runs its own evals. Per-agent errors (no evals dir,
        // bad YAML) bail with a clear message; assertion failures are
        // captured in the report and counted as `failed`.
        match kage::eval::run_evals_for_agent(
            agent,
            "owner",
            EffortLevel::default(),
            dispatcher.as_ref(),
        )
        .await
        {
            Ok(report) => {
                let ok = kage::eval::runner::print_report(&report);
                if !ok {
                    all_passed = false;
                }
            }
            Err(kage::eval::EvalError::NoEvals { agent: name, path }) => {
                warn!(
                    "skipping {name}: no evals at {} — create *.yaml files to add coverage",
                    path.display()
                );
            }
            Err(e) => {
                error!("agent {}: {e:#}", agent.handle.name);
                all_passed = false;
            }
        }
    }
    Ok(all_passed)
}

/// `kage backup [<target_dir>]` — snapshot the relevant subdirs of
/// `$KAGE_V3_DATA_DIR` into a timestamped folder. Default target is
/// `<data_dir>/backups/kage-YYYY-MM-DDTHH-MM-SS/`. Copies are not
/// compressed; operator can tar/zip the resulting folder. Excludes
/// `kage.log*`, `*.tmp`, and `.env` (to avoid leaking secrets).
fn run_backup(args: &[String]) -> Result<()> {
    let data_dir = resolve_data_dir().context("resolving KAGE_V3_DATA_DIR")?;
    if !data_dir.exists() {
        anyhow::bail!(
            "KAGE_V3_DATA_DIR does not exist: {} (nothing to back up)",
            data_dir.display()
        );
    }
    let stamp = chrono::Utc::now()
        .with_timezone(&chrono::FixedOffset::east_opt(8 * 3600).unwrap())
        .format("%Y-%m-%dT%H-%M-%S");
    let target = match args.first() {
        Some(p) => PathBuf::from(p),
        None => data_dir.join("backups").join(format!("kage-{stamp}")),
    };
    if target.exists() {
        anyhow::bail!(
            "target {} already exists — remove it or pick another path",
            target.display()
        );
    }
    std::fs::create_dir_all(&target).context("creating backup target")?;
    info!("backing up {} → {}", data_dir.display(), target.display());

    // Subdirs we copy. Order matters only for the log readout. We
    // never copy `kage.log*` (volatile, large) or `.env` (secret).
    let subdirs = [
        "agents", "audit", "cron", "kokoro", "permissions", "reviewer",
        "skills", "topics", "dev-agent",
    ];
    let files = ["config.yaml", "effort_overrides.json", "model_overrides.json"];

    let mut total_files = 0usize;
    let mut total_bytes = 0u64;
    for sub in subdirs {
        let src = data_dir.join(sub);
        if !src.exists() {
            continue;
        }
        let dst = target.join(sub);
        let (n_files, bytes) = copy_dir_recursive(&src, &dst)
            .with_context(|| format!("copying {}", src.display()))?;
        info!("  {sub}/: {n_files} files, {bytes} bytes");
        total_files += n_files;
        total_bytes += bytes;
    }
    for f in files {
        let src = data_dir.join(f);
        if !src.exists() {
            continue;
        }
        let dst = target.join(f);
        let bytes = std::fs::copy(&src, &dst)
            .with_context(|| format!("copying {}", src.display()))?;
        info!("  {f}: {bytes} bytes");
        total_files += 1;
        total_bytes += bytes;
    }
    info!(
        "backup complete: {total_files} files, {total_bytes} bytes at {}",
        target.display()
    );
    Ok(())
}

/// Skip rules for backup. Returns true when the file should be omitted.
fn should_skip_backup(name: &str) -> bool {
    name == ".env"
        || name.starts_with("kage.log")
        || name.ends_with(".tmp")
        || name.ends_with(".lock")
}

/// Recursive directory copy. Skips files matching [`should_skip_backup`].
/// Returns `(file_count, byte_count)` for the readout.
fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(usize, u64)> {
    std::fs::create_dir_all(dst)
        .with_context(|| format!("creating {}", dst.display()))?;
    let mut total_files = 0usize;
    let mut total_bytes = 0u64;
    for entry in std::fs::read_dir(src)
        .with_context(|| format!("reading {}", src.display()))?
    {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if should_skip_backup(&name) {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        let ft = entry.file_type()?;
        if ft.is_dir() {
            let (n, b) = copy_dir_recursive(&from, &to)?;
            total_files += n;
            total_bytes += b;
        } else if ft.is_file() {
            let bytes = std::fs::copy(&from, &to)
                .with_context(|| format!("copying {}", from.display()))?;
            total_files += 1;
            total_bytes += bytes;
        }
        // Symlinks intentionally skipped — backup is a snapshot, not
        // an exact mirror of the running filesystem.
    }
    Ok((total_files, total_bytes))
}

fn run_init_agent(args: &[String]) -> Result<()> {
    let name = args
        .first()
        .ok_or_else(|| anyhow::anyhow!("usage: kage init-agent <name> [roles...]"))?
        .to_string();
    let allowed_roles = if args.len() > 1 {
        args[1..].to_vec()
    } else {
        vec!["owner".to_string()]
    };
    let data_dir = resolve_data_dir().context("resolving KAGE_V3_DATA_DIR")?;
    if !data_dir.exists() {
        anyhow::bail!(
            "KAGE_V3_DATA_DIR does not exist: {} (create it first)",
            data_dir.display()
        );
    }
    let agents_root = data_dir.join("agents");
    std::fs::create_dir_all(&agents_root).context("creating agents/ dir")?;
    let spec = kage::meta::NewAgentSpec {
        name: name.clone(),
        allowed_roles,
        persistent_session: false,
    };
    let agent_dir = kage::meta::write_scaffold(&spec, &agents_root).map_err(|e| anyhow::anyhow!("{e}"))?;
    info!(
        "agent {} scaffolded at {}",
        name,
        agent_dir.display()
    );
    info!("next: edit permissions.yaml + TLDR/SUMMARY/CONTEXT, then register in config.yaml (boundary lives there, not in the agent dir)");
    Ok(())
}

fn init_tracing() {
    use tracing_subscriber::EnvFilter;
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(true)
        // Bot tokens ride inside `reqwest` error Display output; scrub every
        // line on the way out rather than trusting ~20 `error = %e` sites to
        // remember. See `kage::log_redact`.
        .with_writer(kage::log_redact::MakeRedacting)
        .init();
}

async fn run() -> Result<()> {
    info!("kage v{} starting", env!("KAGE_BUILD_LABEL"));

    let data_dir = resolve_data_dir().context("resolving KAGE_V3_DATA_DIR")?;
    debug!("data dir: {}", data_dir.display());
    if !data_dir.exists() {
        anyhow::bail!(
            "KAGE_V3_DATA_DIR does not exist: {} (create it before running kage)",
            data_dir.display()
        );
    }

    load_dotenv(&data_dir).context("loading .env")?;

    // Land the shared HTML-report skeleton where every agent's grounding points
    // at it. Best-effort: a read-only data dir degrades to agents writing HTML
    // from the structural rules alone — worse-looking, but not a reason to
    // refuse to boot.
    //
    // This MUST live in the daemon path. v0.0.49 shipped it inside `run_eval`
    // (the `kage eval` subcommand) by mistake, so it never ran: no template on
    // disk, and not even the warn line to say so — the grounding pointed every
    // agent at a file that did not exist. `reports.rs` now has a source-level
    // test asserting this call is inside `run()`.
    match kage::reports::install_template(&data_dir) {
        Ok(p) => {
            info!("report template installed");
            debug!("report template: {}", p.display());
        }
        Err(e) => warn!(
            "could not install report template ({e}) — agents fall back to the structural rules only"
        ),
    }

    // The memory-search command agents are told about: the `kage-search`
    // built beside this executable. Without it the rule is simply not given.
    match std::env::current_exe() {
        Ok(exe) if kage::bot::startup_context::install_search_command(&exe, &data_dir) => {
            info!("memory search command installed")
        }
        _ => warn!("no kage-search beside the executable — agents are not told about memory search"),
    }

    let people = kage::bot::person_notes::install(&data_dir);
    debug!("person notes: {}", people.display());

    let cfg = YamlConfigSource::from_data_dir(&data_dir)
        .load()
        .context("loading config.yaml")?;
    info!(
        "config: {} roles, {} agents, fallback_agent={}",
        cfg.roles.len(),
        cfg.agents.len(),
        cfg.routing.fallback_agent
    );

    let agents = FilesystemAgentLoader::new(&data_dir, cfg.agents.clone())
        .load_all()
        .context("loading agents")?;

    let proactive = match kage::proactive::Runtime::install(&data_dir, cfg.proactive.clone()) {
        Ok(runtime) => runtime,
        Err(err) => {
            warn!("proactive follow-up state could not be loaded: {err}");
            None
        }
    };

    kage::calendar::init(
        &data_dir,
        cfg.calendars.clone(),
        cfg.calendar_check.clone(),
        cfg.calendar_reminders.clone(),
    );
    // Recurring-job proposals agents made and nobody has answered yet survive
    // a restart, so a card still on screen keeps working.
    kage::bot::job_proposal::init(&data_dir);
    // Step cards in progress keep their place over a restart: the content
    // kage copied and the step each one is on.
    kage::bot::step_cards::init(&data_dir);
    // Merge cards still on screen keep working across a restart, and the
    // list of repositories that may be merged from one is taken from config.
    kage::bot::merge_request::init(&data_dir, &cfg.merge_requests);
    kage::bot::rules_sync::init(&data_dir, cfg.routing.main_agent());

    // The usage guide is generated from this build's command table and this
    // instance's agents, then offered to every agent as a built-in skill. It is
    // written before the registry loads so the registry picks up this version.
    {
        let guide_agents: Vec<kage::bot::guide::GuideAgent> = agents
            .iter()
            .map(|a| kage::bot::guide::GuideAgent { name: a.handle.name.as_str() })
            .collect();
        let ctx = kage::bot::guide::GuideContext {
            version: kage::VERSION,
            agents: &guide_agents,
            main_agent: kage::bot::guide::main_agent_name(
                cfg.routing.supervisor_agent.as_deref(),
                &cfg.routing.fallback_agent,
            ),
        };
        match kage::bot::guide::write_builtin_skill(&data_dir, &ctx) {
            Ok(path) => {
                info!("usage guide written");
                debug!("usage guide: {}", path.display());
            }
            Err(e) => warn!("usage guide not written ({e}) — agents keep whatever copy was there"),
        }
    }

    let skills_registry = kage::skills::SkillsRegistry::load_all(
        &data_dir,
        &agents
            .iter()
            .map(|a| (a.handle.name.clone(), a.handle.repo_path.clone()))
            .collect::<Vec<_>>(),
    )
    .with_default_allowed_skills(cfg.agent_defaults.allowed_skills.clone());
    for a in &agents {
        info!("agent loaded: {}", a.handle.name);
        debug!("agent repo: {} → {}", a.handle.name, a.handle.repo_path.display());
    }

    let pii_path = data_dir.join(&cfg.reviewer.pii_patterns_file);
    let reviewer = Arc::new(
        Reviewer::from_patterns_file(&pii_path)
            .with_context(|| format!("loading pii_patterns.yaml at {}", pii_path.display()))?,
    );

    // R30 Phase C: apply persisted /model overrides on top of the
    // config.yaml AgentSpec list. Missing override file = no-op so
    // legacy configs keep working. Override wins over config.yaml's
    // `dispatcher` / `model` for the matching agent; unmatched specs
    // pass through unchanged.
    let overrides_path = data_dir.join("model_overrides.json");
    let overrides = kage::bot::model_admin::ModelOverrides::from_file(&overrides_path);
    let snapshot: std::collections::HashMap<String, kage::bot::model_admin::ModelOverride> =
        overrides
            .snapshot()
            .await
            .into_iter()
            .collect();
    if !snapshot.is_empty() {
        info!("model_overrides.json applied: {} agent override(s)", snapshot.len());
        debug!("model overrides file: {}", overrides_path.display());
    }
    let agent_specs_after =
        kage::bot::model_admin::apply_overrides_to_specs(cfg.agents.clone(), &snapshot);

    // R29: build per-agent dispatcher map. Agents that declare
    // `dispatcher:` and/or `model:` in config.yaml get a dedicated
    // instance; everyone else inherits the env-driven fallback (the
    // legacy "single global dispatcher" behaviour). Result is wrapped
    // in a `DispatcherRouter` that the rest of kage sees as a single
    // `Arc<dyn AgentDispatcher>`.
    // #71: share one Arc<Vec<LoadedAgent>> across every dispatcher
    // so each agent's prompt can list its siblings + their domains.
    let sibling_agents_arc = std::sync::Arc::new(agents.clone());
    let supervisor_agent_name = cfg.routing.supervisor_agent.clone();
    // The instance's main agent: supervisor if set, else the fallback agent.
    // Prompts and defaults name this, never a literal.
    let main_agent_name = cfg.routing.main_agent().to_string();
    let fallback_dispatcher = build_dispatcher(
        &cfg.roles,
        sibling_agents_arc.clone(),
        supervisor_agent_name.clone(),
        &main_agent_name,
    )
    .await
    .context("building env-driven fallback dispatcher")?;
    let dispatcher_factory: kage::cron::scheduler::DispatcherFactory = {
        let roles = cfg.roles.clone();
        let siblings = sibling_agents_arc.clone();
        let supervisor = supervisor_agent_name.clone();
        let main_agent = main_agent_name.clone();
        Arc::new(move |kind: DispatcherKind, model: Option<String>| {
            let roles = roles.clone();
            let siblings = siblings.clone();
            let supervisor = supervisor.clone();
            let main_agent = main_agent.clone();
            Box::pin(async move {
                // `None` = omit the model override (e.g. the `latest` sentinel
                // for codex → codex's own auto-updated default decides).
                build_dispatcher_for_kind(kind, model.as_deref(), &roles, siblings, supervisor, &main_agent)
                    .await
                    .map_err(|e| format!("{e:#}"))
            })
        })
    };
    let mut per_agent_dispatchers: HashMap<String, Arc<dyn AgentDispatcher>> =
        HashMap::new();
    for spec in &agent_specs_after {
        if let Some(kind) = spec.dispatcher {
            let d = build_dispatcher_for_kind(
                kind,
                spec.model.as_deref(),
                &cfg.roles,
                sibling_agents_arc.clone(),
                supervisor_agent_name.clone(),
                &main_agent_name,
            )
            .await
            .with_context(|| format!("building dispatcher for agent {}", spec.name))?;
            info!(
                "agent {}: dispatcher = {:?}, model = {}",
                spec.name,
                kind,
                spec.model.as_deref().unwrap_or("(vendor default)")
            );
            per_agent_dispatchers.insert(spec.name.clone(), d);
        }
    }
    // Every turn reads the installed CLI version first and writes a change
    // down (<data>/cli-versions.jsonl); the notifier is set once the owner's
    // topic is known, below.
    let cli_versions = kage::bot::cli_version::install(&data_dir);
    let dispatcher_router = Arc::new(
        kage::bot::DispatcherRouter::new(per_agent_dispatchers, fallback_dispatcher)
            .with_cli_versions(cli_versions.clone()),
    );
    let dispatcher: Arc<dyn AgentDispatcher> = dispatcher_router.clone();
    let model_baseline: HashMap<String, kage::bot::model_admin::BaselineSpec> = cfg
        .agents
        .iter()
        .map(|spec| (spec.name.clone(), (spec.dispatcher, spec.model.clone())))
        .collect();
    // Which vendor the main agent is on at the moment of asking: its `/model`
    // override, else config.yaml, else KAGE_DISPATCHER — the same live answer
    // scheduled jobs get. The routing classifier follows it when the backend
    // the startup settings name keeps failing.
    let main_agent_vendor: kage::router::follow::MainVendor = {
        let overrides = overrides.clone();
        let baseline = std::sync::Arc::new(model_baseline.clone());
        let fallback = kage::bot::model_admin::env_fallback_kind(
            std::env::var("KAGE_DISPATCHER").ok().as_deref(),
        );
        let agent = main_agent_name.clone();
        Arc::new(move || {
            let overrides = overrides.clone();
            let baseline = baseline.clone();
            let agent = agent.clone();
            Box::pin(async move {
                kage::bot::model_admin::current_kind(&overrides, &baseline, fallback, &agent)
                    .await
                    .and_then(kage::bot::vendor::Vendor::of)
            })
        })
    };
    let model_reload = std::sync::Arc::new(kage::bot::model_admin::ModelHotReload::new(
        dispatcher_router,
        dispatcher_factory.clone(),
        overrides.clone(),
        model_baseline,
    ));
    let llm_reviewer = build_llm_reviewer(&data_dir).context("building LLM reviewer")?;
    // The owner's `/model` → 分流 pick (classifier_choice.json) wins over
    // KAGE_CLASSIFIER; without a pick the environment decides as before, and
    // if that backend keeps failing the main agent's vendor stands in until
    // the next restart. A pick is never replaced.
    let classifier = kage::router::selection::ClassifierSlot::boot(&data_dir)
        .context("building classifier")?
        .following(main_agent_vendor);

    let audit = Arc::new(
        FileAuditWriter::new(data_dir.join("audit"))
            .context("creating audit/raw directory")?,
    );
    // PR-G: every dispatcher writes one usage line per turn through this same
    // writer (one writer → one mutex → no interleaved lines).
    kage::usage::install(audit.clone());
    kage::bot::partial_output::install(&data_dir);

    let topics = TopicsRegistry::load(&data_dir).context("loading topics/active.yaml")?;
    info!("topics: {} active", topics.list().len());

    // Construct the teloxide Bot here (was at line 517) so we can
    // hand a clone to BotServices.tg_sender during construction.
    // The teloxide `Bot` type is `Arc`-backed internally — clones
    // share connection state, no extra cost.
    let token = std::env::var("TELEGRAM_BOT_TOKEN")
        .context("TELEGRAM_BOT_TOKEN env var missing — set it in .env or shell")?;
    // The only place a raw `Bot` exists. From here on everything holds a
    // `Tg`, which keeps it private — so no other code can build a send.
    let bot = kage::bot::outbound::Tg::new(Bot::new(token.clone()));

    // #87 inbound mention router: fetch the bot's own @username once so
    // the skip-or-enrich logic can tell "@ExampleBot" (a kage mention →
    // process) apart from "@somehuman" (→ skip). Non-fatal — on failure
    // we store "" and fall back to agent display-names + role usernames.
    let bot_username = match bot.get_me().await {
        Ok(me) => me.username.clone().unwrap_or_default(),
        Err(e) => {
            tracing::warn!(error = %e, "get_me failed — mention router relies on agent names only");
            String::new()
        }
    };

    let cron_flying = kage::cron::lanes::FlyingBoard::default();
    // K6：重啟／重新建置期間的閘門。訊息入口和排程共用同一個，門關著時兩邊
    // 一起停止開新回合。
    let restart_gate = kage::bot::restart_gate::RestartGate::new(
        data_dir.join(kage::bot::restart_gate::DIR_REL),
    );
    let mut services = Arc::new(BotServices {
        cron_flying: cron_flying.clone(),
        restart_gate: restart_gate.clone(),
        roles: cfg.roles.clone(),
        bot_username,
        seen_usernames: Default::default(),
        agents,
        routing_config: cfg.routing.clone(),
        reviewer,
        llm_reviewer,
        dispatcher,
        audit,
        idle: IdleWatcher::default_threshold(),
        in_flight: kage::bot::in_flight::InFlightRegistry::new(),
        hooks: Arc::new(HookRegistry::new()),
        topics: Arc::new(Mutex::new(topics)),
        data_dir: data_dir.clone(),
        voice: cfg.voice.clone(),
        video: cfg.video.clone(),
        classifier,
        // R22: per-thread FIFO serialization. Lazily populated on first
        // inbound per thread_id (or per chat_id for DM / general).
        thread_locks: Arc::new(Mutex::new(HashMap::new())),
        // Per-lane inbound queue, same keying as thread_locks. Lets one turn
        // answer the whole burst that arrived while the previous turn ran.
        lane_queues: Arc::new(Mutex::new(HashMap::new())),
        inflight_journal: kage::bot::inflight_journal::InflightJournal::new(&data_dir),
        multimsg: kage::bot::multimsg::MultiMsgStore::new(&data_dir),
        implicit_carriers: std::sync::Mutex::new(std::collections::HashMap::new()),
        // R22 admin button UX: loaded from `<data_dir>/effort_overrides.json`
        // (empty on first boot). Every owner click writes the snapshot back
        // so restarts no longer wipe the map.
        effort_overrides: kage::bot::EffortOverrides::from_file(
            data_dir.join("effort_overrides.json"),
        ),
        // `/model` hot reload — the SAME store instance loaded at boot
        // (never a second from_file: that would fork the truth) plus the
        // live-swap handle.
        model_overrides: overrides.clone(),
        model_reload: Some(model_reload),
        // R24 permission middleware: per-agent + per-vendor tool
        // gate. YAML at <data_dir>/permissions/{agent}.yaml.
        permissions: kage::permissions::PermissionStore::from_data_dir(&data_dir),
        // R24 in-flight approval registry — pending TG button-click
        // promises. Empty at boot, populated when a dispatcher hits an
        // `Ask` rule and we surface a 4-button prompt.
        approval_pool: kage::bot::ApprovalPool::new(),
        // R25 skill registry — pre-loaded from <data_dir>/skills/. Missing
        // directory = empty registry, so kage still boots on fresh dirs.
        // Shared skills from <data_dir>/skills/, plus each agent's own from
        // <repo>/skills/ — the only place an agent has write access, so the
        // only place its own skills can ever appear.
        skills: skills_registry,
        // R32: in-memory store for multi-turn admin commands (/rename
        // is the first; /model picker uses a different one-shot
        // pattern so doesn't touch this).
        pending_prompts: kage::bot::pending::PendingPrompts::new(),
        // Provider-neutral subscription login. Claude is the first adapter;
        // future vendors only register another ModelAuthProvider.
        model_auth: {
            let claude_binary = std::env::var("CLAUDE_BIN")
                .ok()
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "claude".to_string());
            kage::bot::model_auth::manager_with_claude(claude_binary)
        },
        // R30+ #5: dev / self-repair agent. None when config.yaml
        // omits the dev_agent block or sets enabled: false. Loaded
        // here so the /dev handler can reach it without re-reading
        // config.
        dev_agent: kage::dev_agent::load_dev_agent(&data_dir, &cfg.dev_agent)
            .context("loading dev_agent")?
            .map(Arc::new),
        broadcast_errors: kage::bot::broadcast_errors::BroadcastErrorPool::new(),
        tg_sender: kage::bot::tg_sender::TgSender::new(bot.clone()),
        media_groups: kage::bot::media_group::MediaGroupBuffer::new(),
        xfer_pool: kage::bot::xfer::XferPool::new(),
        // Wired after cron_store_arc is built below — see the comment
        // at the CronScheduler construction site for why.
        cron_store: None,
        cron_scheduler: None,
    });

    let scope_target = services
        .roles
        .values()
        .find(|r| r.full_access)
        .and_then(|r| r.user_id.map(|uid| (r.chat_id, uid)));
    let partner_target = services
        .roles
        .values()
        .find(|r| !r.full_access)
        .and_then(|r| r.user_id.map(|uid| (r.chat_id, uid)));
    register_bot_commands(&bot, scope_target, partner_target).await;

    // R24 Phase 3.1: wire the approval gate into every dispatcher that
    // supports server-initiated tool approvals (codex app-server today;
    // claude / gemini are no-ops by trait default). Picks the owner's
    // chat_id from config.roles for the approval prompt destination.
    let owner_chat_id = services
        .roles
        .values()
        .find(|r| r.full_access)
        .map(|r| r.chat_id)
        .unwrap_or(0);
    let agent_targets: std::collections::HashMap<String, Option<i32>> = services
        .agents
        .iter()
        .map(|a| {
            let tid = if a.thread_id == 0 || a.thread_id > i32::MAX as i64 {
                None
            } else {
                Some(a.thread_id as i32)
            };
            (a.handle.name.clone(), tid)
        })
        .collect();
    let agent_cwd: std::collections::HashMap<String, std::path::PathBuf> = services
        .agents
        .iter()
        .map(|a| (a.handle.name.clone(), a.handle.repo_path.clone()))
        .chain(
            services
                .dev_agent
                .as_ref()
                .map(|d| (d.agent.handle.name.clone(), d.agent.handle.repo_path.clone())),
        )
        .collect();
    let mut unrestricted_names: Vec<String> = Vec::new();
    if cfg.routing.cross_domain_unrestricted {
        if let Some(name) = cfg.routing.supervisor_agent.clone() {
            unrestricted_names.push(name);
        }
    }
    if let Some(dev) = services.dev_agent.as_ref() {
        unrestricted_names.push(dev.agent.handle.name.clone());
    }
    let unrestricted = kage::bot::permissions::UnrestrictedAgents::from_names(unrestricted_names);
    let gate = std::sync::Arc::new(kage::bot::DefaultApprovalGate::new(
        services.approval_pool.clone(),
        services.permissions.clone(),
        bot.clone(),
        owner_chat_id,
        agent_targets,
        agent_cwd,
        unrestricted,
    ));
    services.dispatcher.set_approval_gate(gate.clone()).await;

    // R27 Phase B: spin up the cron scheduler. Empty schedule.yaml =
    // empty job list = scheduler stays in heartbeat sleep, free. Same
    // dispatcher + audit so per-agent model + reply tag is consistent.
    let cron_store_loaded = kage::cron::CronStore::load(&data_dir)
        .context("loading cron schedule.yaml")?;
    kage::cron::set_live_root(&data_dir);
    info!(
        "cron: {} job(s) loaded ({} enabled)",
        cron_store_loaded.jobs.len(),
        cron_store_loaded.jobs.iter().filter(|j| j.enabled).count()
    );
    // Pre-wrap in Arc<Mutex> so the same store is shared between the
    // scheduler and BotServices (/job + /joblist). This lets the /job
    // handler call store.reload_jobs() immediately after the agent writes
    // schedule.yaml, without waiting for a restart.
    let cron_store_arc = Arc::new(Mutex::new(cron_store_loaded));

    {
        // Boot-time half-spec warnings (a lone dispatcher/model is ignored).
        let jobs_snapshot = { cron_store_arc.lock().await.jobs.clone() };
        let (_specs, warnings) = kage::cron::plan_job_dispatchers(&jobs_snapshot);
        for w in &warnings {
            warn!("cron per-job dispatcher: {w}");
        }
    }
    // Nightly maintenance summary lands in the supervisor agent's forum thread
    // (routing.supervisor_agent → LoadedAgent.thread_id). None → General topic.
    let supervisor_thread_id = supervisor_agent_name.as_ref().and_then(|name| {
        services
            .agents
            .iter()
            .find(|a| &a.handle.name == name)
            .map(|a| a.thread_id)
    });
    let agent_kind_resolver: kage::cron::scheduler::AgentKindResolver = {
        let overrides = overrides.clone();
        let baseline: std::sync::Arc<HashMap<String, kage::bot::model_admin::BaselineSpec>> =
            std::sync::Arc::new(
                cfg.agents
                    .iter()
                    .map(|spec| (spec.name.clone(), (spec.dispatcher, spec.model.clone())))
                    .collect(),
            );
        let fallback = kage::bot::model_admin::env_fallback_kind(
            std::env::var("KAGE_DISPATCHER").ok().as_deref(),
        );
        Arc::new(move |agent: String| {
            let overrides = overrides.clone();
            let baseline = baseline.clone();
            Box::pin(async move {
                kage::bot::model_admin::current_kind(&overrides, &baseline, fallback, &agent).await
            })
        })
    };
    let proactive = proactive.map(|runtime| kage::cron::scheduler::ProactiveSchedule::new(
        runtime, data_dir.clone(), kage::proactive::owner_dm(&services.roles),
    ));
    let scheduler = Arc::new(
        kage::cron::CronScheduler::from_store_arc(
            cron_store_arc.clone(),
            services.dispatcher.clone(),
            services.audit.clone(),
            services.agents.clone(),
            bot.clone(),
            owner_chat_id,
        )
        .with_dispatcher_factory(kage::cron::scheduler::with_gate(dispatcher_factory, gate))
        .with_flying_board(cron_flying)
        .with_turn_registry(services.in_flight.clone())
        .with_capacity_gate("/proc")
        .with_restart_gate(restart_gate)
        .with_main_agent(main_agent_name.clone())
        .with_supervisor_thread(supervisor_thread_id)
        .with_agent_kind_resolver(agent_kind_resolver)
        .with_tier_settings(cfg.schedule_tiers.clone())
        .with_proactive(proactive)
        .with_reply_language(kage::cron::reply_language::ReplyLanguageCheck::configured(cfg.reply_language)),
    );
    let svc = Arc::get_mut(&mut services).expect("services are not shared until startup finishes");
    svc.cron_store = Some(cron_store_arc);
    svc.cron_scheduler = Some(scheduler.clone());
    // Settled calendar changes are checked by the scheduler: it owns the
    // dispatcher (with per-job model overrides) and the forum-thread sender.
    {
        let sched = scheduler.clone();
        kage::calendar::set_check_runner(Arc::new(move |batch| {
            let sched = sched.clone();
            Box::pin(async move { sched.run_calendar_check(batch).await })
        }));
    }
    // Calendar reminders and the evening digest are plain text kage composes
    // itself; the scheduler only posts them into the configured topic.
    {
        let sched = scheduler.clone();
        kage::calendar::set_notify_runner(Arc::new(move |agent, text| {
            let sched = sched.clone();
            Box::pin(async move { sched.post_notice(&agent, &text).await })
        }));
    }
    {
        let sched = scheduler.clone();
        kage::calendar::set_cover_lister(Arc::new(move || {
            let sched = sched.clone();
            Box::pin(async move { sched.agent_reminders().await })
        }));
    }
    {
        let sched = scheduler.clone();
        kage::calendar::set_link_runner(Arc::new(move || {
            let sched = sched.clone();
            Box::pin(async move { sched.reconcile_linked().await })
        }));
    }
    // K6：上一個行程是照流程重啟的 → 先把等待清單接回來、門維持關著，再啟動
    // 排程和工作清單：它們看到重啟還在進行就先不開新回合，等清單重放完才跑
    // （審查第 2 輪 ③）。實際重放由 run_teloxide 在開始收 Telegram 更新前交出去。
    let resumed = services.restart_gate.resume_after_boot(chrono::Utc::now());

    scheduler.resume_worklists().await;
    // Screen self-check: anomalies are kept under the data dir (a restart does
    // not lose them) and a one-line summary goes to the main agent's topic at
    // 07:00 Taipei; a quiet day posts nothing.
    kage::bot::ui_check::install_global(&data_dir);
    kage::bot::usage_limit::global().keep_in(&data_dir);
    {
        let sched = scheduler.clone();
        let agent = main_agent_name.clone();
        let post: kage::bot::ui_check::Poster = Arc::new(move |text| {
            let (sched, agent) = (sched.clone(), agent.clone());
            Box::pin(async move { sched.post_notice_checked(&agent, &text).await })
        });
        tokio::spawn(kage::bot::ui_check::run(data_dir.clone(), post));
    }
    // Free-space watch: the moment free space on the data disk drops below
    // the threshold, one notice goes to the main agent's topic; the next one
    // waits until space has recovered. `disk_watch.warn_free_gib: 0` = off.
    // The watch repeats the notice until Telegram has taken it, so it asks
    // for a send that reports exactly that.
    {
        let sched = scheduler.clone();
        let agent = main_agent_name.clone();
        let post: kage::cron::disk_watch::Poster = Arc::new(move |text| {
            let (sched, agent) = (sched.clone(), agent.clone());
            Box::pin(async move { sched.post_notice_delivered(&agent, &text).await })
        });
        tokio::spawn(kage::cron::disk_watch::run(data_dir.clone(), cfg.disk_watch.clone(), post));
    }
    tokio::spawn(scheduler.run());

    match kage::bot::mail_digest::owner_dm(&services.roles) {
        Some(dm) => {
            let agent = main_agent_name.clone();
            tokio::spawn(kage::bot::mail_digest::run(
                bot.clone(),
                data_dir.clone(),
                dm,
                agent,
                kage::router::factory::claude_binary(),
            ));
        }
        None => info!("mail digest: owner role has no user_id — not started"),
    }

    // Startup notification: send to 總管 topic with version + release notes.
    // Non-fatal — any error is warn-logged inside `send()`.
    {
        let owner_chat = services.roles.values().find(|r| r.full_access).map(|r| r.chat_id);
        let main_thread = kage::startup_notify::main_agent_thread(&services.agents, &main_agent_name);
        match (owner_chat, main_thread) {
            (None, _) => warn!("startup_notify: no owner role with full_access — check config.yaml"),
            (_, None) => warn!("startup_notify: no main agent — check config.yaml"),
            (Some(chat_id), Some(thread_id)) => {
                info!("startup_notify: sending to the main agent topic");
                debug!("startup_notify: chat_id={chat_id} thread_id={thread_id}");
                // A CLI whose first turn on a new version failed is reported
                // in the same topic.
                {
                    let bot = bot.clone();
                    cli_versions.set_notifier(Arc::new(move |text: String| {
                        let bot = bot.clone();
                        tokio::spawn(async move {
                            kage::startup_notify::send(&bot, chat_id, thread_id, &text).await;
                        });
                    }));
                }
                // So is a usage limit that is running out, once per limit and
                // reset period. Tried again until Telegram has taken it.
                {
                    let bot = bot.clone();
                    kage::bot::usage_limit::global().set_notifier(Arc::new(move |notice| {
                        let bot = bot.clone();
                        tokio::spawn(async move {
                            let pause = kage::bot::router_admin::hand_over_retry_pause;
                            let text = notice.text.clone();
                            let send = || async {
                                kage::startup_notify::send_once(&bot, chat_id, thread_id, &text).await
                            };
                            kage::bot::usage_limit::global().post(&notice, pause, send).await;
                        });
                    }));
                }
                // So is the routing classifier handing over to another
                // vendor. A refused send is tried again: a backend tends to
                // stop answering just when sends fail too, and this is said
                // once.
                {
                    let bot = bot.clone();
                    services.classifier.on_hand_over(Arc::new(move |event, in_force| {
                        let bot = bot.clone();
                        let text = kage::bot::router_admin::hand_over_notice(&event);
                        tokio::spawn(async move {
                            let pause = kage::bot::router_admin::hand_over_retry_pause;
                            // On purpose one plain attempt per try, not the shared
                            // sender: its own rate-limit waits and on-disk queue would
                            // post this after the routing changed or after a restart.
                            let send = || async {
                                kage::startup_notify::send_once(&bot, chat_id, thread_id, &text).await
                            };
                            kage::bot::router_admin::post_hand_over(&in_force, pause, send).await;
                        });
                    }));
                }
                let journal_for_sweep = services.inflight_journal.clone();
                let current_version = kage::VERSION;
                let last_version = kage::startup_notify::read_last_version(&data_dir);
                let notes = {
                    let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
                    let from = last_version.as_deref().unwrap_or("0.0.0");
                    kage::startup_notify::load_changelog(repo).and_then(|text| {
                        kage::startup_notify::parse_changelog_between(&text, from, current_version)
                    })
                };
                let msg = kage::startup_notify::build_message(
                    current_version,
                    last_version.as_deref(),
                    notes.as_deref(),
                );
                kage::startup_notify::send(&bot, chat_id, thread_id, &msg).await;
                kage::startup_notify::write_last_version(&data_dir, current_version);

                // Anything still recorded as in flight died before its reply
                // was confirmed — a reboot, an OOM kill, a dropped network, a
                // quota refusal. Report it in the same breath as the restart
                // notice, because "kage restarted" and "and here is what it
                // dropped on the way down" are one piece of news, not two.
                let relay_store = kage::bot::relay_tasks::Store::new(&data_dir);
                let lost: Vec<_> = journal_for_sweep.scan().into_iter().filter(|e| {
                    let id = format!("{}-{}",e.chat_id,e.message_id);
                    // The relay ledger owns these continuations; do not tell
                    // the user to ask again while its recovery is in progress.
                    !matches!(relay_store.load(&id), Ok(Some(t)) if t.stage != kage::bot::relay_tasks::Stage::Parked)
                }).collect();
                if !lost.is_empty() {
                    let body = kage::bot::inflight_journal::describe_lost_turns(&lost);
                    kage::startup_notify::send(&bot, chat_id, thread_id, &body).await;
                    // Reported once. Without this the same losses reappear at
                    // every restart and the notice stops being read.
                    if let Err(e) = journal_for_sweep.clear() {
                        warn!("in-flight journal clear failed: {e}");
                    }
                }
            }
        }
    }

    // On boot the network may not be ready yet even with After=network-online.target
    // in the user systemd unit. teloxide's Dispatcher panics immediately if getMe
    // fails, so we poll here until TG API responds before handing off.
    {
        use tokio::time::{sleep, Duration};
        let mut attempt = 0u32;
        loop {
            match bot.get_me().await {
                Ok(_) => break,
                Err(e) => {
                    attempt += 1;
                    warn!("TG API not reachable yet (attempt {attempt}): {e} — retrying in 3s");
                    sleep(Duration::from_secs(3)).await;
                }
            }
        }
    }

    // Phone calls: a loopback-only page and relay to a live speech model
    // (see kage::voice_call). Off unless configured; failing to bind is
    // logged, never fatal to the bot.
    if cfg.voice_call.enabled {
        match kage::voice_call::start(&cfg.voice_call, bot.clone(), services.clone()).await {
            Ok(addr) => info!("voice call gateway listening on {addr}"),
            Err(err) => warn!("voice call gateway not started: {err:#}"),
        }
    }

    // Pages that open inside Telegram: a loopback-only service that checks
    // Telegram's sign-in and hands what a page reports to the main agent
    // (see kage::miniapp). Off unless configured; failing to bind is
    // logged, never fatal to the bot.
    if cfg.miniapp.enabled {
        match kage::miniapp::start(&cfg.miniapp, &token, bot.clone(), services.clone()).await {
            Ok(addr) => info!("mini app service listening on {addr}"),
            Err(err) => warn!("mini app service not started: {err:#}"),
        }
    }

    info!("kage daemon ready, entering teloxide loop");
    run_teloxide(bot, services, resumed).await;

    Ok(())
}

async fn register_bot_commands(
    bot: &kage::bot::outbound::Tg,
    scope_target: Option<(i64, i64)>,
    partner_target: Option<(i64, i64)>,
) {
    use teloxide::payloads::SetMyCommandsSetters;
    use teloxide::types::{BotCommand, BotCommandScope, Recipient, UserId};
    let cmds: Vec<BotCommand> = kage::bot::commands::owner_menu()
        .into_iter()
        .map(|(name, description)| BotCommand::new(name, description))
        .collect();
    // Snapshot the names before `cmds` is moved into the request — the log
    // below reports what was actually registered.
    let listed: Vec<String> = cmds.iter().map(|c| format!("/{}", c.command)).collect();
    let mut req = bot.set_my_commands(cmds);
    let target_label = match scope_target {
        Some((chat_id, user_id)) => {
            req = req.scope(BotCommandScope::ChatMember {
                chat_id: Recipient::Id(teloxide::types::ChatId(chat_id)),
                user_id: UserId(user_id as u64),
            });
            debug!("command scope: chat={chat_id} user={user_id}");
            "one member of one chat".to_string()
        }
        None => "default (no scope target — partner-only deploys see /effort too)".to_string(),
    };
    match req.await {
        // Derived from the real command list rather than a hardcoded string:
        // the old literal silently omitted /deploy after v0.0.33 added it,
        // which read as "the command failed to register" while debugging.
        Ok(_) => info!("registered bot commands {} → {target_label}", listed.join(" ")),
        Err(e) => warn!("setMyCommands failed (non-fatal): {e}"),
    }

    // Partner subset: /job + thread-scoped /joblist. Server-side both
    // handlers gate by registered role + thread boundary, so this changes
    // discovery, not auth. Distinct ChatMember scopes coexist — TG stores
    // command lists per scope, so this never touches the owner's menu.
    if let Some((chat_id, user_id)) = partner_target {
        let partner_cmds: Vec<BotCommand> = kage::bot::commands::member_menu()
            .into_iter()
            .map(|(name, description)| BotCommand::new(name, description))
            .collect();

        let req = bot
            .set_my_commands(partner_cmds)
            .scope(BotCommandScope::ChatMember {
                chat_id: Recipient::Id(teloxide::types::ChatId(chat_id)),
                user_id: UserId(user_id as u64),
            });
        match req.await {
            Ok(_) => {
                info!("registered partner bot commands /job → one member of one chat");
                debug!("partner command scope: chat={chat_id} user={user_id}");
            }
            Err(e) => warn!("partner setMyCommands failed (non-fatal): {e}"),
        }
    }
}

fn resolve_data_dir() -> Result<PathBuf> {
    match std::env::var("KAGE_V3_DATA_DIR") {
        Ok(p) => Ok(PathBuf::from(p)),
        Err(_) => anyhow::bail!(
            "KAGE_V3_DATA_DIR env var not set. Set it to your kage data directory \
             (see docs/START.md)."
        ),
    }
}

/// Hand-rolled .env loader. Supports `KEY=value` and `KEY="value with spaces"`.
/// Comment lines start with `#`. Missing file is non-fatal (env may be set
/// some other way, e.g. shell or systemd).
fn load_dotenv(data_dir: &Path) -> Result<()> {
    let path = data_dir.join(".env");
    if !path.exists() {
        warn!("no .env in the data folder — relying on process env only");
        debug!("looked for the env file at {}", path.display());
        return Ok(());
    }
    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("reading {}", path.display()))?;
    let mut count = 0;
    for (line_no, line) in raw.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some(eq) = trimmed.find('=') else {
            warn!(".env line {}: skipping non-KEY=VALUE line", line_no + 1);
            continue;
        };
        let key = trimmed[..eq].trim();
        let mut value = trimmed[eq + 1..].trim().to_string();
        // Strip surrounding quotes (single or double).
        if (value.starts_with('"') && value.ends_with('"') && value.len() >= 2)
            || (value.starts_with('\'') && value.ends_with('\'') && value.len() >= 2)
        {
            value = value[1..value.len() - 1].to_string();
        }
        // Don't override variables already set in the actual env (so shell
        // wins over .env — useful for one-shot overrides).
        if std::env::var(key).is_err() {
            // Safety: env mutation is racy under concurrent threads; we only
            // call this single-threaded at boot before tokio spawns workers.
            unsafe {
                std::env::set_var(key, &value);
            }
            count += 1;
        }
    }
    info!("loaded {count} env vars");
    debug!("env file: {}", path.display());
    Ok(())
}

/// R29 — build a dispatcher for a specific (`kind`, `model`) pair.
/// Returns `Ok(dispatcher)`. The env-driven fallback path
/// [`build_dispatcher`] re-uses this with `kind` parsed from
/// `KAGE_DISPATCHER`.
///
/// `model_override`: when `Some`, replaces the env-/vendor-default
/// model for this dispatcher. `None` keeps the existing defaults.
///
/// `roles`: passed to dispatchers that surface the `{{mention:role}}`
/// pipeline (#56) so the per-agent system prompt teaches the mention
/// syntax + lists known users. Currently only [`DispatcherKind::CodexAppServer`]
/// consumes it; other variants ignore the argument.
async fn build_dispatcher_for_kind(
    kind: DispatcherKind,
    model_override: Option<&str>,
    roles: &std::collections::HashMap<String, kage::config::RoleSpec>,
    sibling_agents: std::sync::Arc<Vec<kage::agents::LoadedAgent>>,
    supervisor_agent_name: Option<String>,
    main_agent: &str,
) -> Result<Arc<dyn kage::bot::AgentDispatcher>> {
    match kind {
        DispatcherKind::Claude => {
            // Per-agent claude session_id persistence. Each persistent agent
            // resumes its OWN session via `--resume <id>` keyed by agent
            // name — replaces the old `-c` (continue-last-in-cwd), whose
            // non-ASCII-stripping CWD→projects-folder mapping collapsed all
            // six Chinese-named agents onto one folder and leaked
            // conversation across them. Mirrors the CodexAppServer arm's
            // `with_threads_persist_dir`.
            let mut d = ClaudeCliDispatcher::new()
                .with_sessions_persist_dir(
                    resolve_data_dir()?.join("sessions").join("claude_cli"),
                )
                .with_roles(roles.clone())
                .with_main_agent(main_agent);
            if let Ok(bin) = std::env::var("CLAUDE_BIN") {
                if !bin.is_empty() {
                    d = d.with_binary(bin);
                }
            }
            if let Some(m) = model_override {
                d = d.with_model(m.to_string());
            } else if let Ok(m) = std::env::var("CLAUDE_MODEL") {
                if !m.is_empty() {
                    d = d.with_model(m);
                }
            }
            if let Ok(secs) = std::env::var("CLAUDE_TIMEOUT_SECS") {
                if let Ok(secs) = secs.parse::<u64>() {
                    if secs > 0 {
                        d = d.with_timeout(std::time::Duration::from_secs(secs));
                    }
                }
            }
            if let Ok(s) = std::env::var("CLAUDE_SETTINGS") {
                if !s.is_empty() {
                    d = d.with_settings(s);
                }
            }
            if let Ok(m) = std::env::var("CLAUDE_PERMISSION_MODE") {
                d = d.with_permission_mode(m);
            }
            Ok(Arc::new(d))
        }
        DispatcherKind::Codex => {
            let mut d = CodexCliDispatcher::new();
            if let Ok(bin) = std::env::var("CODEX_BIN") {
                if !bin.is_empty() {
                    d = d.with_binary(bin);
                }
            }
            if let Some(m) = model_override {
                d = d.with_model(m.to_string());
            } else if let Ok(m) = std::env::var("CODEX_MODEL") {
                if !m.is_empty() {
                    d = d.with_model(m);
                }
            }
            // #56 mention pipeline: inject roles so the agent's combined
            // prompt teaches `{{mention:role}}` syntax + lists known users.
            d = d.with_roles(roles.clone());
            // #71 topology block: teach agent who else exists +
            // off-topic refusal rule (skipped for supervisor).
            d = d.with_topology(sibling_agents.clone(), supervisor_agent_name.clone());
            Ok(Arc::new(d))
        }
        DispatcherKind::CodexAppServer => {
            let binary = std::env::var("CODEX_BIN")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "codex".to_string());
            let mut d = kage::bot::codex_app_server::CodexAppServerDispatcher::new(&binary)
                .await
                .map_err(|e| anyhow::anyhow!("codex-app-server init: {e}"))?
                .with_threads_persist_dir(
                    resolve_data_dir()?
                        .join("threads")
                        .join("codex_app_server"),
                )
                .with_roles(roles.clone())
                .with_topology(sibling_agents.clone(), supervisor_agent_name.clone())
                .with_main_agent(main_agent);
            if let Some(m) = model_override {
                d = d.with_model(m.to_string());
            } else if let Ok(m) = std::env::var("CODEX_MODEL") {
                if !m.is_empty() {
                    d = d.with_model(m);
                }
            }
            Ok(Arc::new(d))
        }
        DispatcherKind::Gemini => {
            let mut d = GeminiCliDispatcher::new().with_roles(roles.clone());
            if let Ok(b) = std::env::var("GEMINI_NODE_BIN") {
                if !b.is_empty() {
                    d = d.with_node_bin(b);
                }
            }
            if let Ok(s) = std::env::var("GEMINI_SCRIPT") {
                if !s.is_empty() {
                    d = d.with_script(s);
                }
            }
            if let Some(m) = model_override {
                d = d.with_model(m.to_string());
            } else if let Ok(m) = std::env::var("GEMINI_MODEL") {
                if !m.is_empty() {
                    d = d.with_model(m);
                }
            }
            Ok(Arc::new(d))
        }
    }
}

/// Build the dispatcher per `KAGE_DISPATCHER` env var:
///   - `claude` (default): spawn `claude --print` per turn (uses Pro/Max
///     subscription; no API key cost).
///   - `codex`: spawn `codex exec` per turn (uses ChatGPT subscription;
///     no API key cost). `CODEX_BIN` / `CODEX_MODEL` overrides.
///   - `gemini`: spawn `node bundle/gemini.js --prompt …` per turn (uses
///     Google account OAuth; free-tier or AI Pro). `GEMINI_NODE_BIN` /
///     `GEMINI_SCRIPT` / `GEMINI_MODEL` overrides.
///   - `local`: HTTP to a local LLM runtime (Ollama by default) — fully
///     offline, no API key, no subscription. `LOCAL_MODEL_HOST` /
///     `LOCAL_MODEL_NAME` / `LOCAL_MODEL_TIMEOUT_SECS` overrides.
///   - `openai`: HTTP to OpenAI-compatible chat-completions endpoint
///     (`OPENAI_API_KEY` required) — only when subscription is unavailable.
async fn build_dispatcher(
    roles: &std::collections::HashMap<String, kage::config::RoleSpec>,
    sibling_agents: std::sync::Arc<Vec<kage::agents::LoadedAgent>>,
    supervisor_agent_name: Option<String>,
    main_agent: &str,
) -> Result<Arc<dyn kage::bot::AgentDispatcher>> {
    let backend = std::env::var("KAGE_DISPATCHER")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "claude".to_string());

    match backend.as_str() {
        "claude" => {
            // Per-agent claude session_id persistence (see the identical
            // wiring in `build_dispatcher_for_kind`). This env-driven default
            // is the LIVE path: one shared ClaudeCliDispatcher serves every
            // agent through the router, so the per-agent-name session file is
            // what stops 財務 / 旅遊 / … from resuming each other's session.
            let mut d = ClaudeCliDispatcher::new()
                .with_sessions_persist_dir(
                    resolve_data_dir()?.join("sessions").join("claude_cli"),
                )
                .with_roles(roles.clone())
                .with_main_agent(main_agent);
            if let Ok(bin) = std::env::var("CLAUDE_BIN") {
                if !bin.is_empty() {
                    d = d.with_binary(bin);
                }
            }
            if let Ok(model) = std::env::var("CLAUDE_MODEL") {
                if !model.is_empty() {
                    d = d.with_model(model);
                }
            }
            // Per-call timeout override (see build_dispatcher_for_kind).
            if let Ok(secs) = std::env::var("CLAUDE_TIMEOUT_SECS") {
                if let Ok(secs) = secs.parse::<u64>() {
                    if secs > 0 {
                        d = d.with_timeout(std::time::Duration::from_secs(secs));
                    }
                }
            }
            if let Ok(s) = std::env::var("CLAUDE_SETTINGS") {
                if !s.is_empty() {
                    d = d.with_settings(s);
                }
            }
            // Permission mode — see build_dispatcher_for_kind for the rationale
            // and the revert path.
            if let Ok(m) = std::env::var("CLAUDE_PERMISSION_MODE") {
                d = d.with_permission_mode(m);
            }
            info!(
                "dispatcher: claude CLI ({}) — using Pro/Max subscription, permission-mode {}",
                d.binary.display(),
                d.permission_mode
            );
            Ok(Arc::new(d))
        }
        "codex" => {
            let mut d = CodexCliDispatcher::new();
            if let Ok(bin) = std::env::var("CODEX_BIN") {
                if !bin.is_empty() {
                    d = d.with_binary(bin);
                }
            }
            if let Ok(model) = std::env::var("CODEX_MODEL") {
                if !model.is_empty() {
                    d = d.with_model(model);
                }
            }
            // #56 mention pipeline: same as build_dispatcher_for_kind branch.
            d = d.with_roles(roles.clone());
            // #71 topology block: same as build_dispatcher_for_kind branch.
            d = d.with_topology(sibling_agents.clone(), supervisor_agent_name.clone());
            // R22 probe — log the model_label that will appear in every
            // reply tag, plus the L3 (default) effort_name. Helps catch
            // misconfigured ~/.codex/config.toml at startup instead of in
            // the first user-facing reply.
            let probe_label = d.model_label();
            let probe_effort = d.effort_name(EffortLevel::default());
            info!(
                "dispatcher: codex CLI ({}) — using ChatGPT subscription, reply tag = [agent#{probe_label}/{probe_effort}/3]",
                d.binary.display()
            );
            Ok(Arc::new(d))
        }
        "codex-app-server" => {
            // R22 Phase 2e: persistent JSON-RPC codex backend. Per-agent
            // threads stay warm across turns (prompt cache reuse) and
            // AgentMessageDeltaNotification gives real per-token streaming.
            let binary = std::env::var("CODEX_BIN")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "codex".to_string());
            info!(
                "dispatcher: codex app-server ({}) — persistent JSON-RPC, native streaming",
                binary
            );
            let mut d = kage::bot::codex_app_server::CodexAppServerDispatcher::new(&binary)
                .await
                .map_err(|e| anyhow::anyhow!("codex-app-server init: {e}"))?
                .with_threads_persist_dir(
                    resolve_data_dir()?
                        .join("threads")
                        .join("codex_app_server"),
                )
                // #56: same roles injection as build_dispatcher_for_kind.
                .with_roles(roles.clone())
                // #71: same topology injection as build_dispatcher_for_kind.
                .with_topology(sibling_agents.clone(), supervisor_agent_name.clone())
                .with_main_agent(main_agent);
            // #51: env-driven fallback also honours CODEX_MODEL when set
            // so a `KAGE_DISPATCHER=codex-app-server CODEX_MODEL=gpt-5.5`
            // launch picks the right model without needing /model picker.
            if let Ok(m) = std::env::var("CODEX_MODEL") {
                if !m.is_empty() {
                    d = d.with_model(m);
                }
            }
            Ok(Arc::new(d))
        }
        "gemini" => {
            let mut d = GeminiCliDispatcher::new().with_roles(roles.clone());
            if let Ok(bin) = std::env::var("GEMINI_NODE_BIN") {
                if !bin.is_empty() {
                    d = d.with_node_bin(bin);
                }
            }
            if let Ok(script) = std::env::var("GEMINI_SCRIPT") {
                if !script.is_empty() {
                    d = d.with_script(script);
                }
            }
            if let Ok(model) = std::env::var("GEMINI_MODEL") {
                if !model.is_empty() {
                    d = d.with_model(model);
                }
            }
            info!(
                "dispatcher: gemini CLI ({} {}) — using Google OAuth",
                d.node_bin.display(),
                d.script.display()
            );
            Ok(Arc::new(d))
        }
        other => anyhow::bail!(
            "unknown KAGE_DISPATCHER {other:?}. Valid: 'claude' (default), 'codex', 'gemini', 'local', 'openai'."
        ),
    }
}

/// Build the LLM reviewer per `KAGE_REVIEWER` env var:
///   - unset / `none`: no second pass (regex only)
///   - `codex` (recommended): spawn `codex exec` per blocked candidate reply
///   - `gemini`: spawn `node bundle/gemini.js --prompt …` per reply
///     (free-tier Google OAuth — no Anthropic / OpenAI quota consumed)
///
/// Always Optional — None = skip the second pass entirely.
fn build_llm_reviewer(data_dir: &Path) -> Result<Option<Arc<dyn LlmReviewer>>> {
    let backend = std::env::var("KAGE_REVIEWER")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "none".to_string());

    match backend.as_str() {
        "none" => {
            info!("llm reviewer: disabled (regex review only)");
            Ok(None)
        }
        "codex" => {
            // Per-agent rule files live under <data_dir>/reviewer/agents/.
            let mut r = CodexLlmReviewer::new().with_data_dir(data_dir);
            if let Ok(bin) = std::env::var("CODEX_BIN") {
                if !bin.is_empty() {
                    r = r.with_binary(bin);
                }
            }
            if let Ok(model) = std::env::var("CODEX_REVIEWER_MODEL") {
                if !model.is_empty() {
                    r = r.with_model(model);
                }
            }
            if let Ok(eff) = std::env::var("CODEX_REVIEWER_EFFORT") {
                if let Some(mapped) = kage::reviewer::llm::map_reviewer_effort(&eff) {
                    r = r.with_reasoning_effort(mapped);
                }
            }
            info!(
                "llm reviewer: codex CLI ({}) model={:?} effort={:?} — semantic 2nd pass enabled",
                r.binary.display(),
                r.model,
                r.reasoning_effort,
            );
            Ok(Some(Arc::new(r)))
        }
        "gemini" => {
            let mut r = GeminiLlmReviewer::new();
            if let Ok(bin) = std::env::var("GEMINI_NODE_BIN") {
                if !bin.is_empty() {
                    r = r.with_node_bin(bin);
                }
            }
            if let Ok(script) = std::env::var("GEMINI_SCRIPT") {
                if !script.is_empty() {
                    r = r.with_script(script);
                }
            }
            if let Ok(model) = std::env::var("GEMINI_REVIEWER_MODEL") {
                if !model.is_empty() {
                    r = r.with_model(model);
                }
            }
            info!(
                "llm reviewer: gemini CLI ({} {}) — semantic 2nd pass enabled",
                r.node_bin.display(),
                r.script.display()
            );
            Ok(Some(Arc::new(r)))
        }
        other => anyhow::bail!(
            "unknown KAGE_REVIEWER {other:?}. Valid: 'none' (default), 'codex', 'gemini'."
        ),
    }
}

fn _unused(_: HashMap<String, String>) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn eval_without_an_agent_name_is_a_usage_error() {
        let err = run_eval(&[]).await.expect_err("no agent name must be an error");
        assert!(err.to_string().contains("usage"), "got: {err}");
    }
}
