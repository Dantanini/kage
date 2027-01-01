
/// Every vendor kage can dispatch to.
///
/// Adding a variant here is the entire onboarding checklist: the compiler
/// walks you through the rest.
/// Environment variable carrying the author vendor into an agent's process
/// tree — see [`Vendor::stamp_author`]. Same spelling as `AUTHOR_ENV` in
/// `scripts/pr_gate.py` (a pytest pins the two together).
pub const AUTHOR_ENV: &str = "KAGE_AUTHOR_VENDOR";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Vendor {
    /// Anthropic's `claude` CLI.
    Claude,
    /// OpenAI's `codex` CLI and its app-server.
    Codex,
    /// Google's `gemini` CLI.
    Gemini,
}

/// Explicit routing classifier support for every vendor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClassifierBackend {
    /// Tool-free Claude subscription call.
    ClaudeCli,
    /// Codex subscription CLI.
    CodexCli,
    /// Gemini subscription CLI.
    GeminiCli,
    /// A vendor without a classifier must provide a reason.
    NotApplicable(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversationScope {
    WholeInboundTurn { runner_entries: &'static [&'static str] },
    NotApplicable(&'static str),
}
/// Runner entries that dispatch to an agent outside the inbound pipeline and
/// so take the turn lease themselves. `/broadcast` is not one: its turns run
/// through the pipeline, which takes the lease.
const CONVERSATION_RUNNER_ENTRIES: &[&str] = &[
    "handle_job_command", "handle_dev_command",
    "handle_menu_click", "handle_xfer_click",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionSource {
    ItemStarted,
    ToolUse,
    NotApplicable(&'static str),
}

impl Vendor {
    pub fn action_source(kind: crate::config::DispatcherKind) -> ActionSource {
        use crate::config::DispatcherKind as K;
        match kind {
            K::Claude => ActionSource::ToolUse,
            K::CodexAppServer => ActionSource::ItemStarted,
            K::Codex => ActionSource::NotApplicable("CLI has no stable item stream"),
            K::Gemini => ActionSource::NotApplicable("no tool ID stream"),
        }
    }

    pub fn action_started(kind: crate::config::DispatcherKind, id: Option<&str>) -> Option<super::dispatcher::PhaseEvent> {
        let source = match Self::action_source(kind) {
            ActionSource::ToolUse => "tool",
            ActionSource::ItemStarted => "item",
            ActionSource::NotApplicable(_) => return None,
        };
        let id = id.filter(|s| !s.trim().is_empty())?;
        Some(super::dispatcher::PhaseEvent::Action(format!("{source}/{id}")))
    }

    /// Construction in router::factory must exhaustively handle this plan.
    pub fn classifier_backend(self) -> ClassifierBackend {
        match self {
            Self::Claude => ClassifierBackend::ClaudeCli,
            Self::Codex => ClassifierBackend::CodexCli,
            Self::Gemini => ClassifierBackend::GeminiCli,
        }
    }

    /// Every vendor uses the common pipeline lease, through retries and follow-ups.
    /// Maintenance takes the same lease non-blockingly before touching session/memory.
    pub fn conversation_scope(self) -> ConversationScope {
        match self {
            Vendor::Claude => ConversationScope::WholeInboundTurn { runner_entries: CONVERSATION_RUNNER_ENTRIES },
            Vendor::Codex => ConversationScope::WholeInboundTurn { runner_entries: CONVERSATION_RUNNER_ENTRIES },
            Vendor::Gemini => ConversationScope::WholeInboundTurn { runner_entries: CONVERSATION_RUNNER_ENTRIES },
        }
    }
    /// Every variant, in display order.
    ///
    /// The one hole the compiler cannot plug: a new variant that never gets
    /// added here would silently drop out of every sweep. `all_variants_are_listed`
    /// closes it.
    pub const ALL: &'static [Vendor] = &[
        Vendor::Claude,
        Vendor::Codex,
        Vendor::Gemini,
    ];

    /// The vendor behind a configured dispatcher.
    ///
    /// **This is the bridge that stops the rosters drifting apart.** kage has
    /// two enums by necessity — [`crate::config::DispatcherKind`] is the
    /// config-facing one (it is what `config.yaml` and `schedule.yaml`
    /// spell), `Vendor` is the capability-facing one (several kinds share a
    /// vendor: `Codex` and `CodexAppServer` are both OpenAI). Keeping them in
    /// sync by hand is how you end up with four parallel lists, so the link
    /// is one exhaustive match: add a `DispatcherKind` and this stops
    /// compiling until you say who is behind it.
    ///
    /// `None` only for kinds that are not a subscription CLI at all.
    pub fn of(kind: crate::config::DispatcherKind) -> Option<Vendor> {
        use crate::config::DispatcherKind as K;
        match kind {
            K::Claude => Some(Vendor::Claude),
            K::Codex | K::CodexAppServer => Some(Vendor::Codex),
            K::Gemini => Some(Vendor::Gemini),
        }
    }

    /// Kebab name used in `schedule.yaml` and log lines.
    ///
    /// Lives here rather than in `cron` so there is one spelling of each
    /// vendor, not one per module that happened to need a string.
    pub fn kind_label(kind: crate::config::DispatcherKind) -> &'static str {
        use crate::config::DispatcherKind as K;
        match kind {
            K::Claude => "claude",
            K::Codex => "codex",
            K::CodexAppServer => "codex-app-server",
            K::Gemini => "gemini",
        }
    }

    /// Name shown to the user and used as the quota cache key.
    pub fn key(self) -> &'static str {
        match self {
            Vendor::Claude => "claude",
            Vendor::Codex => "codex",
            Vendor::Gemini => "gemini",
        }
    }

    /// How to bring this vendor's CLI up to date.
    pub fn update_plan(self) -> UpdatePlan {
        match self {
            Vendor::Claude => UpdatePlan::Command {
                program: "claude",
                args: &["update"],
                restart_required: false,
            },
            Vendor::Codex => UpdatePlan::Command {
                program: "codex",
                args: &["update"],
                // Unlike claude, kage holds ONE long-lived `codex app-server`
                // process. Replacing the file does not touch it, so kage keeps
                // running the old version until it restarts — and the update
                // report has to say so, or he will think he is on the new one.
                restart_required: true,
            },
            // The gemini CLI is an npm global package with no update command
            // of its own, so npm is its updater. Every gemini turn starts a
            // fresh `node` process: the next turn runs the new version.
            Vendor::Gemini => UpdatePlan::Command {
                program: "npm",
                args: &["install", "-g", "@google/gemini-cli@latest"],
                restart_required: false,
            },
        }
    }

    /// Where the installed CLI's version can be read without starting a turn.
    ///
    /// Read by [`crate::bot::cli_version`] before every turn, so a version
    /// that changed between two turns is written down. Which program is asked
    /// is the dispatcher's (`AgentDispatcher::cli_run_for`), never a guess here.
    pub fn version_source(self) -> VersionSource {
        match self {
            // The installer keeps every version in its own folder and points
            // one link at the current one — reading the link costs no process.
            // Only when the dispatcher's program is that very link.
            Vendor::Claude => VersionSource::LinkedVersionDir { link: ".local/bin/claude" },
            // `codex-cli 0.172.0`, asked of the program the dispatcher starts.
            Vendor::Codex => VersionSource::Command { args: &["--version"] },
            // The dispatcher runs `node <script>` with a script path that
            // comes from `GEMINI_SCRIPT` or is derived from `APPDATA`;
            // asking its version would mean starting node on that script
            // every turn, and kage does not roll gemini back anyway.
            Vendor::Gemini => VersionSource::NotApplicable(
                "gemini 由 node 執行腳本，要問版本得每回合多開一個 node 行程；kage 也不替它退版，所以不追它的版本",
            ),
        }
    }

    /// What kage does when the first turn on a new version fails.
    pub fn rollback_plan(self) -> RollbackPlan {
        match self {
            Vendor::Claude => RollbackPlan::RelinkPreviousVersion { link: ".local/bin/claude" },
            Vendor::Codex => RollbackPlan::NotApplicable(
                "codex 是 npm 全域套件、而且 kage 長駐一個 app-server：退版要重裝套件再重啟，kage 只通知",
            ),
            Vendor::Gemini => RollbackPlan::NotApplicable(
                "gemini CLI 由 npm 全域套件管理，kage 不代為退版，只通知",
            ),
        }
    }

    /// Where remaining-quota figures come from.
    pub fn quota_source(self) -> QuotaSource {
        match self {
            Vendor::Claude => QuotaSource::StreamEvent {
                // Parsed in `claude_stream::parse_event`, cached by the
                // dispatcher. Arrives mid-turn, which is why the reply tag is
                // edited after the turn rather than only stamped before it.
                event: "rate_limit_event",
            },
            Vendor::Codex => QuotaSource::AppServerRequest {
                method: "account/rateLimits/read",
                notification: Some("account/rateLimits/updated"),
            },
            Vendor::Gemini => {
                QuotaSource::NotApplicable("gemini CLI 不回報剩餘額度，標籤那一段留空")
            }
        }
    }

    /// How a used-up (or nearly used-up) limit is reported, and where the
    /// account's owner can look at it.
    pub fn usage_limit_signal(self) -> UsageLimitSignal {
        match self {
            Vendor::Claude => UsageLimitSignal::TurnStream {
                // The page the CLI itself names in its refusal.
                settings_page: "https://claude.ai/settings/usage",
            },
            Vendor::Codex => UsageLimitSignal::NotApplicable(
                "codex 只給剩餘百分比，回合被額度擋下時沒有 kage 認得的專屬訊號",
            ),
            Vendor::Gemini => UsageLimitSignal::NotApplicable("gemini CLI 不回報額度狀態"),
        }
    }

    /// Where the list of selectable models comes from.
    pub fn model_source(self) -> ModelSource {
        match self {
            Vendor::Claude => ModelSource::Aliases(&["fable", "opus", "sonnet", "haiku"]),
            Vendor::Codex => ModelSource::AppServerRequest {
                method: "model/list",
            },
            // Google's `-latest` aliases can hot-swap to a preview build, so
            // these stay pinned and get bumped by hand (see `model_catalog`).
            Vendor::Gemini => ModelSource::PinnedInCatalog,
        }
    }

    /// Which live speech-to-speech model the phone gateway
    /// ([`crate::voice_call`]) may call.
    ///
    /// Real-time voice is a separate channel, not a turn vendor: the answer
    /// here does not change how turns are routed. The gateway picks its
    /// vendor and model from this question only (`voice_call::live_model`).
    pub fn realtime_voice(self) -> RealtimeVoice {
        match self {
            Vendor::Claude => RealtimeVoice::NotApplicable(
                "Claude API 只收文字與圖片、只輸出文字，沒有即時語音",
            ),
            Vendor::Codex => RealtimeVoice::NotApplicable(
                "訂閱的 codex CLI 沒有即時語音；OpenAI 的即時語音要另一把 API 金鑰",
            ),
            // Server-to-server with the paid API key read from its key file
            // (`voice_call.api_key_file`), never the environment.
            Vendor::Gemini => RealtimeVoice::GeminiLive { default_model: "gemini-4-live" },
        }
    }

    /// The file under `src/bot/` that implements this kind.
    ///
    /// Exists so [`TurnFeatures`] does not repeat a filename nine times per
    /// arm, and so the tests have one place to look up "where would the
    /// override be". A new kind must name its file here.
    pub fn dispatcher_file(kind: crate::config::DispatcherKind) -> &'static str {
        use crate::config::DispatcherKind as K;
        match kind {
            K::Claude => "claude_cli_dispatcher.rs",
            K::Codex => "codex_cli_dispatcher.rs",
            K::CodexAppServer => "codex_app_server.rs",
            K::Gemini => "gemini_cli_dispatcher.rs",
        }
    }

    /// How a dispatcher writes the per-turn usage line (PR-G, [`crate::usage`]).
    ///
    /// Exhaustive on purpose: a new dispatcher kind does not compile until it
    /// says whether it records usage and where, or why it cannot. `calls` are
    /// fragments that must appear in that dispatcher's non-test, non-comment
    /// source (`every_usage_report_is_wired`).
    pub fn usage_report(kind: crate::config::DispatcherKind) -> UsageReport {
        use crate::config::DispatcherKind as K;
        match kind {
            // stream-json `result` line: usage object + total_cost_usd.
            K::Claude => UsageReport::Recorded {
                reports: "輸入含快取寫、快取讀、輸出及本輪模型費用；續聊不採用整段累計金額",
                calls: &["crate::usage::ClaudeTurn::default()", "meter.finish(", "crate::usage::from_claude_usage", "crate::usage::record("],
            },
            // `codex exec` prints `tokens used\n<N>` on stderr.
            K::Codex => UsageReport::Recorded {
                reports: "只有總 token（stderr 的 tokens used）",
                calls: &["crate::usage::from_codex_exec_stderr(", "crate::usage::record("],
            },
            // Cumulative `thread/tokenUsage/updated` totals, closed at
            // `turn/completed` on the shared reader.
            K::CodexAppServer => UsageReport::Recorded {
                reports: "input／快取讀／輸出／總 token（前後累計差或同輪首次更新重建起點），無費用",
                calls: &[
                    "crate::usage::codex_thread_model(",
                    "crate::usage::codex_bind_turn(",
                    "crate::usage::codex_rerouted(",
                    "crate::usage::codex_note_total(",
                    "crate::usage::codex_thread_fresh(",
                    "crate::usage::codex_thread_forget(",
                    "crate::usage::codex_turn_started(",
                    "crate::usage::codex_turn_completed(",
                ],
            },
            // `--output-format json` → stats.models.*.tokens.
            K::Gemini => UsageReport::Recorded {
                reports: "各模型 prompt／cached／candidates／total 加總，無費用",
                calls: &["crate::usage::from_gemini_stats", "crate::usage::record("],
            },
        }
    }

    pub fn timeout_stop(kind: crate::config::DispatcherKind) -> TimeoutStop {
        use crate::config::DispatcherKind as K;
        match kind {
            K::Claude | K::Codex | K::Gemini => TimeoutStop::KillsTree {
                calls: &["crate::bot::proc_tree::wait_or_kill_tree(", ".kill_on_drop(true)"],
            },
            K::CodexAppServer => TimeoutStop::NativeInterrupt { calls: &["self.interrupt_turn(", "self.controlled_start("] },
        }
    }

    /// How long one turn of this kind may run before kage asks whether to go
    /// on. The same number for every kind on purpose, so switching an agent's
    /// model never changes how long it may work; exhaustive, so a new kind has
    /// to say. A deployment can still override it (`CLAUDE_TIMEOUT_SECS`,
    /// `KAGE_TURN_TIMEOUT_SECS`).
    pub fn turn_limit(kind: crate::config::DispatcherKind) -> std::time::Duration {
        use crate::config::DispatcherKind as K;
        match kind {
            K::Claude | K::Codex | K::CodexAppServer | K::Gemini => crate::bot::turn_control::TURN_LIMIT,
        }
    }

    /// Where this kind starts a turn's clock, and so has to ask for the time
    /// limit a scheduled job gave its turn (`bot::job_limit`) before it uses
    /// its own: `turn_control::limit_or`. Exhaustive, so a new kind has to say
    /// where. `by` names every such function; one that does not ask, or a clock
    /// started anywhere else, fails `every_clock_asks_for_the_jobs_limit`.
    pub fn job_limit(kind: crate::config::DispatcherKind) -> JobLimit {
        use crate::config::DispatcherKind as K;
        match kind {
            K::Claude => JobLimit::Asked { by: &["dispatch_inner", "dispatch_streaming"] },
            K::Codex => JobLimit::Asked { by: &["dispatch_with_effort"] },
            K::CodexAppServer => JobLimit::Asked {
                by: &["lock_conversation", "compact", "dispatch_ephemeral", "dispatch_streaming"],
            },
            K::Gemini => JobLimit::Asked { by: &["dispatch"] },
        }
    }

    /// Foreground/scheduled turn controls, with provider-specific stop semantics.
    /// Stream consumers share StreamingHandle::finish before recovery; the
    /// ordinary agent/reviewer pipeline checks cancellation before marker effects
    /// for every provider; the separate topic-isolated path is not covered here.
    /// Reviewed primary text survives an interrupted follow-up. Cancellation
    /// or unconfirmed stop discards pending effects with a visible status;
    /// an optional follow-up failure alone preserves primary reply effects.
    /// Follow-ups retain the provider's batch entrypoint (including its quota
    /// classification and existing retry policy). The pipeline does not add
    /// another retry: stream-busy alone does not prove no tools ran.
    /// These lifecycle fences do not depend on the native stop mechanism.
    pub fn turn_control(kind: crate::config::DispatcherKind) -> TurnControlSupport {
        use crate::config::DispatcherKind as K;
        match kind {
            K::Claude => TurnControlSupport::Supported { calls: &["turn_control::check(", "turn_control::Budget::new(", "proc_tree::watch_process(", "claude_stream::is_activity(", "turn_control::stop_error("] },
            K::Codex | K::Gemini => TurnControlSupport::Supported { calls: &["turn_control::check(", "proc_tree::wait_or_kill_tree(", "turn_control::stop_error("] },
            K::CodexAppServer => TurnControlSupport::Supported { calls: &["turn_control::Budget::new(", "self.send_request(\"turn/interrupt\"", "self.controlled_start(", "control: crate::bot::turn_control::current()", "c.activity()", "turn_control::CURRENT.scope(control, ask)"] },
        }
    }

    /// Recovery from a rejected input while a native compaction is active.
    pub fn compaction_retry(kind: crate::config::DispatcherKind) -> TurnControlSupport {
        use crate::config::DispatcherKind as K;
        match kind {
            K::CodexAppServer => TurnControlSupport::Supported { calls: &[
                "Self::observe_compaction(&compactions_for_reader",
                "self.watch_compaction(", "self.wait_compaction(", "self.start_input(",
                "Self::compact_busy(&message)",
            ] },
            K::Claude => TurnControlSupport::NotApplicable("CLI owns compaction inside its process; no concurrent app-server turn/start"),
            K::Codex | K::Gemini => TurnControlSupport::NotApplicable("one CLI process per call; no shared active compaction RPC"),
        }
    }

    /// Who decides when a turn wants to do something it may not just do, with
    /// nobody at the chat. A permission card is no answer: an unpressed one
    /// holds the turn, and for a scheduled turn every job behind it. `calls`
    /// must appear in that dispatcher's non-test, non-comment source
    /// (`every_permission_judge_is_wired`).
    pub fn permission_judge(kind: crate::config::DispatcherKind) -> PermissionJudge {
        use crate::config::DispatcherKind as K;
        match kind {
            // Auto mode: a classifier judges each action, and never prompts.
            K::Claude => PermissionJudge::OwnReviewer { calls: &[".arg(\"--permission-mode\")", ".arg(&self.permission_mode)"] },
            // `approvalsReviewer: auto_review`: a reviewer model judges each request.
            K::CodexAppServer => PermissionJudge::OwnReviewer { calls: &["\"approvalsReviewer\":self.reviewer_for(&agent.handle.name).await"] },
            K::Codex => PermissionJudge::NotApplicable("codex exec 不會停下來問：沙盒擋下的動作直接失敗，回給模型自己處理"),
            K::Gemini => PermissionJudge::NotApplicable("gemini CLI 在 kage 裡沒有可攔截的工具通道，沒有東西要問"),
        }
    }

    /// How a turn of this kind is kept from the actions listed in
    /// [`crate::bot::merge_lock`] — merging a pull request, pushing straight
    /// to a protected branch — whatever the agent's own permissions are.
    /// Exhaustive: a kind kage cannot hold back says so, with what is missing,
    /// instead of passing for covered. `calls` must appear in that
    /// dispatcher's non-test, non-comment source (`every_merge_lock_is_wired`).
    pub fn merge_lock(kind: crate::config::DispatcherKind) -> MergeLock {
        use crate::config::DispatcherKind as K;
        match kind {
            // Deny rules are checked by the CLI before its permission mode
            // has a say, so they hold in auto and bypass modes alike.
            K::Claude => MergeLock::DenyRulesAtLaunch {
                calls: &[
                    ".arg(\"--disallowedTools\")",
                    ".args(crate::bot::merge_lock::deny_rules_for_bash_tool())",
                ],
            },
            K::CodexAppServer => MergeLock::GateWhenAsked {
                calls: &["gate.check_and_approve(req)"],
                gap: "只有 codex 把這個動作交給 kage 決定時才擋得到（審核者設為 user，或這個 agent 在 kage 留有「永不」的答案）；\
                      由 codex 自己的自動審核決定的回合，請求不會到 kage，這份清單擋不到",
            },
            K::Codex => MergeLock::NotApplicable(
                "codex exec 啟動時沒有可以帶進去的拒絕規則，執行中也不會把動作交給 kage 決定；這份清單擋不到，只靠固定說明告知",
            ),
            K::Gemini => MergeLock::NotApplicable(
                "kage 啟動 gemini CLI 時沒有帶拒絕規則（它的規則檔還沒接上），執行中也沒有動作會交給 kage 決定；這份清單擋不到，只靠固定說明告知",
            ),
        }
    }

    /// Evidence of model progress on a batch CLI's stdout. Diagnostic stderr
    /// never extends a lease; native app-server uses structured notifications.
    pub fn batch_activity(kind: crate::config::DispatcherKind) -> BatchActivity {
        use crate::config::DispatcherKind as K;
        match kind {
            K::Claude => BatchActivity::ClaudeEvents,
            K::Codex | K::Gemini => BatchActivity::Stdout,
            K::CodexAppServer => BatchActivity::NotApplicable("native notification activity"),
        }
    }

    pub fn partial_output(kind: crate::config::DispatcherKind) -> PartialOutput {
        use crate::config::DispatcherKind as K;
        match kind {
            // Both claude paths: json now runs stream-json so tool calls and
            // text arrive per message; the streaming path writes each delta.
            K::Claude => PartialOutput::Written {
                calls: &[
                    "crate::bot::partial_output::PartialLog::open(",
                    "crate::bot::partial_output::claude_stream_json_tee",
                    "p.append(&d)",
                    "p.finish_ok()",
                ],
            },
            K::Codex => PartialOutput::Written {
                calls: &[
                    "crate::bot::partial_output::PartialLog::open(",
                    "crate::bot::partial_output::codex_exec_tee",
                    "p.finish_ok()",
                ],
            },
            // Review round 1: gemini runs `--output-format json`, which prints
            // the answer only at exit — the log gets stderr, not the answer.
            K::Gemini => PartialOutput::NotYet(
                "gemini 用 --output-format json，回答到結束才一次印出；中途只收得到 stderr。\
                 改 stream-json 要重寫信封解析（事件格式不同），另案",
            ),
            K::CodexAppServer => PartialOutput::NotYet(
                "app-server 的輸出是共用常駐程序的通知流，按回合分流後才進 kage；\
                 這支 PR 沒接，回合被停時做到一半的文字不會落檔",
            ),
        }
    }

    /// Whether a scheduled turn can hand finished pieces to the scheduler
    /// while it is still running (`bot::midway`): the text up to a lone
    /// `[KAGE_SPLIT]` line goes out at once, the rest when the turn ends.
    /// Exhaustive; a kind that cannot read its own text mid-turn says why and
    /// keeps delivering everything at the end. `calls` must appear in that
    /// dispatcher's non-test, non-comment source (`every_midway_send_is_wired`).
    pub fn midway_send(kind: crate::config::DispatcherKind) -> MidwaySend {
        use crate::config::DispatcherKind as K;
        match kind {
            K::Claude => MidwaySend::Supported {
                calls: &[
                    "crate::bot::midway::current_outlet",
                    "crate::bot::midway::claude_midway_tee(",
                    "crate::bot::midway::both(",
                ],
            },
            K::Codex => MidwaySend::NotApplicable(
                "codex exec 的回答要到結束才進 stdout（中途只有 stderr 逐字稿），沒有可切段的文字；回合末一次送",
            ),
            K::Gemini => MidwaySend::NotApplicable(
                "gemini 用 --output-format json，回答到結束才一次印出；回合末一次送",
            ),
            K::CodexAppServer => MidwaySend::NotApplicable(
                "app-server 是共用常駐程序的通知流，排程回合走批次收集（CollectStreaming）而不是逐段轉送；回合末一次送",
            ),
        }
    }

    pub fn stamp_author(cmd: &mut tokio::process::Command, kind: crate::config::DispatcherKind) {
        match Vendor::of(kind) {
            Some(v) => cmd.env(AUTHOR_ENV, v.key()),
            None => cmd.env_remove(AUTHOR_ENV),
        };
    }

    /// How to run one prompt-only call that must not be able to use any
    /// tool — no reading files, running commands or reaching a connector —
    /// for a model that only judges text kage hands it (the mail pick).
    /// Enforced by how the CLI is started, not by asking in the prompt; a
    /// vendor that cannot switch every tool off says why, and the caller
    /// falls back instead of running with tools. Read in one place,
    /// `judge::ask`, which every such call goes through.
    pub fn toolless_turn(kind: crate::config::DispatcherKind) -> ToollessTurn {
        use crate::config::DispatcherKind as K;
        match kind {
            K::Claude => ToollessTurn::ClaudeCli,
            K::Codex | K::CodexAppServer => ToollessTurn::NotApplicable(
                "codex 沒有能關掉所有工具的旗標；唯讀沙箱仍可讀檔與執行指令",
            ),
            K::Gemini => ToollessTurn::NotApplicable("gemini CLI 沒有能關掉所有工具的旗標"),
        }
    }

    /// How a live turn gets mail it asked kage for (`mail::ask`): kage calls
    /// Gmail and resumes the agent with the result as an ordinary turn that
    /// carries the question and the draft, so it reads the same whether or
    /// not the dispatcher keeps a session. No kind reads the mailbox through
    /// a connector of its own; a new kind has to answer here before it can
    /// be handed mail any other way.
    pub fn mail_in_turn(kind: crate::config::DispatcherKind) -> MailInTurn {
        use crate::config::DispatcherKind as K;
        match kind {
            K::Claude => MailInTurn::FollowUpTurn,
            K::Codex => MailInTurn::FollowUpTurn,
            K::CodexAppServer => MailInTurn::FollowUpTurn,
            K::Gemini => MailInTurn::FollowUpTurn,
        }
    }

    /// Batch callers must either use a native complete response or collect
    /// every stream safely. New dispatcher kinds must answer this question;
    /// there is no wildcard arm or silently inherited delivery policy.
    pub fn batch_delivery(kind: crate::config::DispatcherKind) -> BatchDelivery {
        use crate::config::DispatcherKind as K;
        match kind {
            K::Claude => BatchDelivery::DirectResponse { entrypoint: "dispatch_with_effort" },
            K::Codex => BatchDelivery::DirectResponse { entrypoint: "dispatch_with_effort" },
            K::CodexAppServer => BatchDelivery::CollectStreaming,
            K::Gemini => BatchDelivery::DirectResponse { entrypoint: "dispatch" },
        }
    }

    /// What 輕／中／重 means on this dispatcher: the built-in table, with what
    /// `schedule_tiers:` in config.yaml says instead. Asked at the moment a
    /// job fires, of the dispatcher the agent is on *then* — a tier is
    /// vendor-neutral, a model id is not.
    ///
    /// The settings are an argument, and the table on its own is private, so
    /// no caller can resolve a tier without them. An effort written for a
    /// vendor that has none changes nothing here; loading the config refuses
    /// it ([`crate::bot::job_tier::TierSettings::problems`]).
    pub fn tier_plan(
        kind: crate::config::DispatcherKind,
        tier: crate::bot::job_tier::JobTier,
        settings: &crate::bot::job_tier::TierSettings,
    ) -> TierPlan {
        let built_in = Self::built_in_tier_plan(kind, tier);
        let Some(vendor) = Vendor::of(kind) else { return built_in };
        let set = settings.get(vendor, tier);
        let model = match set.model.as_deref() {
            None => built_in.model,
            Some(id) if crate::bot::job_tier::is_same(id) => TierModel::Keep,
            Some(id) => TierModel::Pinned(id.to_string()),
        };
        let effort = match (built_in.effort, set.effort.and_then(crate::bot::effort::EffortLevel::from_u8)) {
            (TierEffort::Level(_), Some(level)) => TierEffort::Level(level),
            (built_in, _) => built_in,
        };
        TierPlan { model, effort }
    }

    fn built_in_tier_plan(
        kind: crate::config::DispatcherKind,
        tier: crate::bot::job_tier::JobTier,
    ) -> TierPlan {
        use crate::bot::effort::EffortLevel as L;
        use crate::bot::job_tier::JobTier as T;
        use crate::config::DispatcherKind as K;
        use TierEffort::{Level, NotApplicable};
        use TierModel::Keep;
        let pinned = |id: &str| TierModel::Pinned(id.to_string());
        let (model, effort) = match kind {
            K::Claude => match tier {
                T::Light => (pinned("sonnet"), Level(L::L2)),
                T::Normal => (Keep, Level(L::L3)),
                T::Heavy => (Keep, Level(L::L5)),
            },
            K::Codex | K::CodexAppServer => match tier {
                T::Light => (pinned("gpt-6-luna"), Level(L::L2)),
                T::Normal => (Keep, Level(L::L3)),
                T::Heavy => (Keep, Level(L::L5)),
            },
            K::Gemini => {
                const NO_KNOB: &str = "gemini 沒有 reasoning effort 這個旋鈕，照排程預設";
                match tier {
                    T::Light => (pinned("gemini-3.5-flash"), NotApplicable(NO_KNOB)),
                    T::Normal => (Keep, NotApplicable(NO_KNOB)),
                    T::Heavy => (Keep, NotApplicable(NO_KNOB)),
                }
            }
        };
        TierPlan { model, effort }
    }

    /// What this vendor's model ids look like, for checking one that a person
    /// wrote in the config before any turn runs on it.
    pub fn model_id_shape(self) -> ModelIdShape {
        match self {
            Vendor::Claude => ModelIdShape::Prefix("claude-"),
            Vendor::Codex => ModelIdShape::Prefix("gpt-"),
            Vendor::Gemini => ModelIdShape::Prefix("gemini-"),
        }
    }

    /// Can `id` be a model of this vendor? Yes for what the catalog lists
    /// (with or without a `[…]` suffix), for an id of the vendor's own shape,
    /// for `latest` and for `same`. Otherwise the reason: a misspelt alias, or
    /// a model of another vendor. An id of the right shape that the vendor
    /// does not offer passes — only a turn on it can tell.
    pub fn check_model_id(self, id: &str) -> Result<(), String> {
        use crate::bot::{job_tier, model_catalog};
        let prefix = match self.model_id_shape() {
            ModelIdShape::Prefix(prefix) => prefix,
            ModelIdShape::NotApplicable(_) => return Ok(()),
        };
        let listed: Vec<&str> = crate::config::DispatcherKind::ALL
            .iter()
            .filter(|kind| Vendor::of(**kind) == Some(self))
            .flat_map(|kind| model_catalog::model_ids(*kind))
            .collect();
        let bare = id.split('[').next().unwrap_or(id);
        if job_tier::is_same(id) || id == model_catalog::LATEST || listed.contains(&bare) || id.starts_with(prefix) {
            return Ok(());
        }
        Err(format!(
            "{id:?} is not a {} model: write one of {}, an id that starts with {prefix:?}, {:?}, or {:?} (the model of the agent's conversation)",
            self.key(),
            listed.join(" / "),
            model_catalog::LATEST,
            job_tier::SAME,
        ))
    }

    pub fn turn_features(kind: crate::config::DispatcherKind) -> TurnFeatures {
        use crate::config::DispatcherKind as K;
        match kind {
            // `claude --print`, re-spawned every turn.
            K::Claude => TurnFeatures {
                dispatch_streaming: Support::Overridden {
                    signature: "async fn dispatch_streaming(",
                },
                dispatch_ephemeral: Support::Overridden {
                    signature: "async fn dispatch_ephemeral(",
                },
                session_state_for: Support::Overridden {
                    signature: "fn session_state_for(&self, agent: &LoadedAgent)",
                },
                context_status: Support::NotApplicable(
                    "claude CLI 不回報 session 還剩多少 context，沒有東西可以快取",
                ),
                compact: Support::NotApplicable(
                    "claude 的 /compact 只能在互動模式打，--print 模式沒有對應開關",
                ),
                reset_session: Support::Overridden {
                    signature: "async fn reset_session(&self, agent: &LoadedAgent)",
                },
                reinject_startup_context: Support::DefaultIsCorrect(
                    "每輪重開行程、啟動脈絡本來就會重送一次，沒有需要補打的洞",
                ),
                set_approval_gate: Support::NotApplicable(
                    "工具許可走 --settings 指的設定檔，不是 kage 行程內的 gate",
                ),
                effort_token: Support::Overridden {
                    signature: "fn effort_token(&self, level: EffortLevel)",
                },
                subagent_wait_tail: Support::Overridden {
                    signature: "fn subagent_wait_tail(",
                },
                subagent_activity: Support::Overridden {
                    signature: "SubagentTracker::default()",
                },
            },

            // `codex exec`, one process per call — nothing survives the call.
            K::Codex => TurnFeatures {
                dispatch_streaming: Support::DefaultIsCorrect(
                    "codex exec 一次吐完，沒有可轉送的 token 增量，用預設的單塊假串流",
                ),
                dispatch_ephemeral: Support::DefaultIsCorrect(
                    "本來就是 spawn-per-call，每一輪都已經是全新對話",
                ),
                session_state_for: Support::DefaultIsCorrect(
                    "預設的 Stateless 正好是實情",
                ),
                context_status: Support::NotApplicable(
                    "沒有跨輪 session，沒有會累積的 context 可以測量",
                ),
                compact: Support::NotApplicable("沒有累積就沒有東西要壓縮"),
                reset_session: Support::NotApplicable("沒有 session 可以重設"),
                reinject_startup_context: Support::NotApplicable(
                    "沒有壓縮，也就沒有壓縮後要補回的啟動脈絡",
                ),
                set_approval_gate: Support::NotApplicable(
                    "沒有常駐的工具通道可以攔",
                ),
                effort_token: Support::Overridden {
                    signature: "fn effort_token(&self, level: EffortLevel)",
                },
                subagent_wait_tail: Support::NotApplicable(
                    "codex 沒有「回合結束後仍在背景跑、並被 CLI 等待上限掃掉」的子代理機制，沒有未回報的子代理可以數",
                ),
                subagent_activity: Support::NotApplicable(
                    "codex 沒有會在回合內長時間安靜執行的子代理事件，沒有可追蹤的子代理活動",
                ),
            },

            // The long-lived JSON-RPC app-server — the only kind that does
            // everything that is not claude-only.
            K::CodexAppServer => TurnFeatures {
                dispatch_streaming: Support::Overridden {
                    signature: "async fn dispatch_streaming(",
                },
                dispatch_ephemeral: Support::Overridden {
                    signature: "async fn dispatch_ephemeral(",
                },
                session_state_for: Support::Overridden {
                    signature: "fn session_state_for(&self, _agent: &crate::agents::LoadedAgent)",
                },
                context_status: Support::Overridden {
                    signature: "fn context_status(&self, agent: &LoadedAgent)",
                },
                compact: Support::Overridden {
                    signature: "async fn compact(&self, agent: &LoadedAgent)",
                },
                reset_session: Support::Overridden {
                    signature: "async fn reset_session(&self, agent: &LoadedAgent)",
                },
                reinject_startup_context: Support::Overridden {
                    signature: "async fn reinject_startup_context(",
                },
                set_approval_gate: Support::Overridden {
                    signature: "async fn set_approval_gate(&self, gate: Arc<dyn ApprovalGate>)",
                },
                effort_token: Support::Overridden {
                    signature: "fn effort_token(&self, level: EffortLevel)",
                },
                subagent_wait_tail: Support::NotApplicable(
                    "codex 沒有「回合結束後仍在背景跑、並被 CLI 等待上限掃掉」的子代理機制，沒有未回報的子代理可以數",
                ),
                subagent_activity: Support::NotApplicable(
                    "codex 沒有會在回合內長時間安靜執行的子代理事件，沒有可追蹤的子代理活動",
                ),
            },

            K::Gemini => TurnFeatures {
                dispatch_streaming: Support::NotApplicable(
                    "gemini CLI 的 --prompt 模式不吐增量，只有跑完的整份輸出",
                ),
                dispatch_ephemeral: Support::DefaultIsCorrect(
                    "spawn-per-call，每輪已經是乾淨的一次對話",
                ),
                session_state_for: Support::DefaultIsCorrect(
                    "預設的 Stateless 正好是實情",
                ),
                context_status: Support::NotApplicable("CLI 不回報 context 用量"),
                compact: Support::NotApplicable("沒有跨輪 session 會脹大"),
                reset_session: Support::NotApplicable("沒有 session 可以重設"),
                reinject_startup_context: Support::NotApplicable("沒有壓縮就沒有要補的東西"),
                set_approval_gate: Support::NotApplicable("沒有可攔截的工具通道"),
                effort_token: Support::NotApplicable(
                    "gemini 沒有 reasoning effort 這個旋鈕",
                ),
                subagent_wait_tail: Support::NotApplicable(
                    "gemini 沒有背景子代理機制，回合結束時沒有未回報的子代理可以數",
                ),
                subagent_activity: Support::NotApplicable(
                    "gemini 沒有背景子代理機制，沒有可追蹤的子代理活動",
                ),
            },

        }
    }
}

/// Answer to [`Vendor::toolless_turn`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToollessTurn {
    /// `router::claude_classifier::run_toolless`: `claude --print --tools ""`
    /// with no settings, MCP servers or saved session; the prompt on stdin.
    /// Its result envelope says what the call used
    /// (`router::claude_classifier::toolless_use`); `judge::ask` puts that
    /// in the usage log for every caller.
    ClaudeCli,
    /// No way to switch every tool off, with a non-empty explanation.
    NotApplicable(&'static str),
}

/// How a live turn is handed the mail it asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailInTurn {
    /// kage reads Gmail and resumes the agent with a self-contained
    /// follow-up turn through the shared dispatch.
    FollowUpTurn,
    /// This kind cannot be handed mail, and why.
    NotApplicable(&'static str),
}

/// How a dispatcher delivers a complete answer without a live stream UI.
/// Checked against the real batch entrypoint, including the collector call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchDelivery {
    /// The backend reads a complete response without creating side channels.
    DirectResponse {
        /// Real method implementing batch dispatch (Gemini uses the trait's
        /// effort-aware delegation to `dispatch`).
        entrypoint: &'static str,
    },
    /// Native streaming adapted through `StreamingHandle::collect_response`.
    CollectStreaming,
    /// Explicitly unsupported, with a non-empty explanation.
    NotApplicable(&'static str),
}

/// Whether one dispatcher implements one of the overridable
/// [`crate::bot::dispatcher::AgentDispatcher`] methods — and if not, why not.
///
/// Three states on purpose, the same three the quota tag uses: it does it /
/// the vendor cannot / the default happens to be right. Collapsing the last
/// two into one silent "no" is what lets a real gap look like normal
/// behaviour.
/// Answer to [`Vendor::midway_send`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MidwaySend {
    /// The dispatcher feeds the turn's text to the mid-turn outlet as it runs.
    Supported {
        /// Call fragments that must exist in the dispatcher source.
        calls: &'static [&'static str],
    },
    /// Cannot, and why; the whole reply is delivered when the turn ends.
    NotApplicable(&'static str),
}

/// Answer to [`Vendor::partial_output`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PartialOutput {
    /// The dispatcher writes the turn's output to the partial log as it runs.
    Written {
        /// Call fragments that must exist in the dispatcher source.
        calls: &'static [&'static str],
    },
    /// Not written yet, and why.
    NotYet(&'static str),
}

/// Activity/cancellation implementation required from every provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnControlSupport {
    Supported { calls: &'static [&'static str] },
    NotApplicable(&'static str),
}

/// How a CLI exposes model output separately from retries/diagnostics.
#[derive(Debug, Clone, Copy)]
pub enum BatchActivity {
    /// Claude's stream-json requires semantic event classification.
    ClaudeEvents,
    /// Codex/Gemini stdout carries answer output; diagnostics use stderr.
    Stdout,
    /// Native backends have no CLI pipe to classify.
    NotApplicable(&'static str),
}

/// Answer to [`Vendor::permission_judge`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionJudge {
    /// The vendor's own reviewer decides; nobody has to be there.
    OwnReviewer {
        /// Call fragments that must exist in the dispatcher source.
        calls: &'static [&'static str],
    },
    /// Nothing is ever asked on this kind, and why.
    NotApplicable(&'static str),
}

/// Answer to [`Vendor::merge_lock`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeLock {
    /// The CLI is started with the list as deny rules, which it applies
    /// itself to every shell command in every permission mode.
    DenyRulesAtLaunch {
        /// Call fragments that must exist in the dispatcher source.
        calls: &'static [&'static str],
    },
    /// kage's approval gate refuses a listed action as its first step, ahead
    /// of every auto-allow — for the requests the vendor hands to kage.
    GateWhenAsked {
        /// Call fragments that must exist in the dispatcher source.
        calls: &'static [&'static str],
        /// The requests that never reach the gate.
        gap: &'static str,
    },
    /// Nothing kage controls on this kind can refuse the action, and why.
    NotApplicable(&'static str),
}

/// Answer to [`Vendor::timeout_stop`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimeoutStop {
    /// Timeout kills the CLI and every process it started
    /// ([`crate::bot::proc_tree`]).
    KillsTree {
        /// Call fragments that must exist in the dispatcher source.
        calls: &'static [&'static str],
    },
    /// Protocol interruption confirmed by a completion event; uncertainty is a backend error.
    NativeInterrupt { calls: &'static [&'static str] },
    /// Timeout does not stop the vendor-side work yet, and why.
    NotYet(&'static str),
}

/// Answer to [`Vendor::job_limit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobLimit {
    /// These functions start a turn's clock, each after asking for the job's
    /// limit.
    Asked {
        /// Function names in the dispatcher source.
        by: &'static [&'static str],
    },
    /// No scheduled turn can run on this kind, and why.
    NotApplicable(&'static str),
}

/// Answer to [`Vendor::usage_report`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsageReport {
    /// The dispatcher writes a usage line every turn.
    Recorded {
        /// What the vendor's numbers cover (for the PR / reader).
        reports: &'static str,
        /// Call fragments that must exist in the dispatcher source.
        calls: &'static [&'static str],
    },
    /// The vendor reports nothing usable, and why.
    NotApplicable(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Support {
    /// The dispatcher overrides the trait default.
    ///
    /// `signature` is checked by `declaring_it_means_writing_it` against
    /// [`Vendor::dispatcher_file`]'s source *with comment lines stripped
    /// first*, so a doc comment mentioning the method cannot stand in for
    /// the method. It must be a fragment of the real `fn` line, not prose.
    Overridden {
        /// A fragment of the actual `fn` line.
        signature: &'static str,
    },
    /// The trait default is the correct behaviour here, and why.
    ///
    /// Distinct from [`Self::NotApplicable`]: this is "we looked, and doing
    /// nothing is right", not "this vendor cannot".
    DefaultIsCorrect(&'static str),
    /// The vendor cannot do it at all, and why.
    NotApplicable(&'static str),
}

impl Support {
    /// The stated reason, for the arms that carry one.
    pub fn reason(&self) -> Option<&'static str> {
        match self {
            Support::Overridden { .. } => None,
            Support::DefaultIsCorrect(why) | Support::NotApplicable(why) => Some(why),
        }
    }
}

/// Every per-turn behaviour a dispatcher can choose to implement.
///
/// One field per overridable trait method. Adding a method to
/// [`crate::bot::dispatcher::AgentDispatcher`] means adding a field here;
/// every arm of [`Vendor::turn_features`] then fails to compile until it
/// answers for that method.
///
/// Deliberately **not** `Default` and deliberately not `#[non_exhaustive]`:
/// both would let a new vendor skip questions with `..Default::default()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnFeatures {
    /// Forward per-token deltas as the model generates.
    pub dispatch_streaming: Support,
    /// Run a turn on a throwaway thread (cron tool calls).
    pub dispatch_ephemeral: Support,
    /// Report whether an agent's conversation survives a kage restart.
    pub session_state_for: Support,
    /// Cheap cached read of how full the context window is.
    pub context_status: Support,
    /// Trigger the vendor's native compaction.
    pub compact: Support,
    /// Drop the session so the next turn starts fresh.
    pub reset_session: Support,
    /// Re-send startup context on the same session after a compaction.
    pub reinject_startup_context: Support,
    /// Route tool requests through the TG approval flow.
    pub set_approval_gate: Support,
    /// Map an effort level onto a vendor-specific flag.
    pub effort_token: Support,
    /// Say so when a turn ends with background subagents that never
    /// reported back (and keep the CLI from giving up on them early).
    pub subagent_wait_tail: Support,
    /// Count running subagents as turn activity, so a silent stream with
    /// subagents at work is not asked about or stopped as idle.
    pub subagent_activity: Support,
}

impl TurnFeatures {
    /// Every field, paired with the trait method it answers for.
    ///
    /// Written as a destructuring `let` with **no `..`** on purpose: add a
    /// field to the struct and this stops compiling with
    /// `error[E0027]: pattern does not mention field`. That is the same hole
    /// `Vendor::ALL` has, closed the same way — a field missing from here
    /// would drop out of every sweep below without a word.
    pub fn named(&self) -> [(&'static str, &Support); 11] {
        let TurnFeatures {
            dispatch_streaming,
            dispatch_ephemeral,
            session_state_for,
            context_status,
            compact,
            reset_session,
            reinject_startup_context,
            set_approval_gate,
            effort_token,
            subagent_wait_tail,
            subagent_activity,
        } = self;
        [
            ("dispatch_streaming", dispatch_streaming),
            ("dispatch_ephemeral", dispatch_ephemeral),
            ("session_state_for", session_state_for),
            ("context_status", context_status),
            ("compact", compact),
            ("reset_session", reset_session),
            ("reinject_startup_context", reinject_startup_context),
            ("set_approval_gate", set_approval_gate),
            ("effort_token", effort_token),
            ("subagent_wait_tail", subagent_wait_tail),
            ("subagent_activity", subagent_activity),
        ]
    }
}

/// How a vendor's CLI is updated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdatePlan {
    /// Run `program args…`.
    Command {
        /// Executable name, resolved on `PATH`.
        program: &'static str,
        /// Arguments.
        args: &'static [&'static str],
        /// Whether kage must restart before the new binary is actually in
        /// use. True for any vendor kage keeps a long-lived process for.
        restart_required: bool,
    },
    /// Nothing for kage to run, and why.
    NotApplicable(&'static str),
}

/// Where a vendor's installed CLI version is read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionSource {
    /// A link under the home folder points at `<versions folder>/<version>`:
    /// the version is the name of what it points at. Only when the program
    /// the dispatcher starts is that link.
    LinkedVersionDir {
        /// Path of the link, relative to the home folder.
        link: &'static str,
    },
    /// Run the dispatcher's program with `args` and take the version out of
    /// the first line of its output.
    Command {
        /// Arguments.
        args: &'static [&'static str],
    },
    /// Not tracked, and why.
    NotApplicable(&'static str),
}

/// How a vendor's CLI goes back to the version before.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RollbackPlan {
    /// Point the link back at the previous version's folder, next to the
    /// current one — done only while that folder is still there.
    RelinkPreviousVersion {
        /// Path of the link, relative to the home folder.
        link: &'static str,
    },
    NotApplicable(&'static str),
}

/// Where remaining quota is read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuotaSource {
    /// Pushed on the dispatch stream as `event`.
    StreamEvent {
        /// Event `type` to look for.
        event: &'static str,
    },
    /// Fetched over the app-server JSON-RPC connection.
    AppServerRequest {
        /// Request method kage can call at any time.
        method: &'static str,
        /// Notification the vendor pushes unprompted, when there is one.
        notification: Option<&'static str>,
    },
    /// This vendor reports nothing, and why.
    NotApplicable(&'static str),
}

/// How kage learns that a usage limit is near or reached — see
/// [`Vendor::usage_limit_signal`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsageLimitSignal {
    /// Pushed on the turn's own stream: the dispatcher reports it to
    /// [`crate::bot::usage_limit`] and fails a refused turn as `RateLimited`.
    TurnStream {
        /// Where the account's limits are shown.
        settings_page: &'static str,
    },
    /// This vendor gives no such signal, and why.
    NotApplicable(&'static str),
}

/// What a [`crate::bot::job_tier::JobTier`] resolves to on one dispatcher —
/// see [`Vendor::tier_plan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TierPlan {
    /// Which model to run.
    pub model: TierModel,
    /// At what reasoning effort.
    pub effort: TierEffort,
}

/// The model half of a [`TierPlan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TierModel {
    /// Whatever the agent is on now (its `/model` choice or config).
    Keep,
    /// This id, built as a per-job dispatcher override of the same kind.
    Pinned(String),
}

/// What a vendor's model ids look like — see [`Vendor::model_id_shape`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelIdShape {
    /// Outside the catalog's own entries, every id starts with this.
    Prefix(&'static str),
    /// This vendor's ids have no shape to check, and why.
    NotApplicable(&'static str),
}

/// The effort half of a [`TierPlan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TierEffort {
    /// Run at this level.
    Level(crate::bot::effort::EffortLevel),
    /// The vendor has no such knob; the scheduler default stands.
    NotApplicable(&'static str),
}

/// What the phone gateway can use from a vendor ([`Vendor::realtime_voice`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RealtimeVoice {
    /// Google's Live API (`BidiGenerateContent` over a websocket);
    /// `default_model` applies when `voice_call.model` is not set.
    GeminiLive {
        /// Model name without the `models/` prefix.
        default_model: &'static str,
    },
    /// This vendor cannot carry a call; the reason is required.
    NotApplicable(&'static str),
}

/// Where the selectable model list comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelSource {
    /// Stable aliases the CLI resolves to the current release — nothing for
    /// kage to refresh.
    Aliases(&'static [&'static str]),
    /// Asked for over the app-server.
    AppServerRequest {
        /// Request method.
        method: &'static str,
    },
    /// Hard-coded in `model_catalog` and bumped by hand.
    PinnedInCatalog,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The compiler forces every `match` to cover a new variant, but it
    /// cannot force the variant into `ALL`. This is that guard.
    #[test]
    fn all_variants_are_listed() {
        // Exhaustive match: adding a variant breaks the build here, and the
        // fix is to extend both this list and `Vendor::ALL`.
        fn assert_covered(v: Vendor) -> &'static str {
            match v {
                Vendor::Claude => "claude",
                Vendor::Codex => "codex",
                Vendor::Gemini => "gemini",
            }
        }
        assert_eq!(
            Vendor::ALL.len(),
            3,
            "新增 Vendor 之後也要加進 Vendor::ALL，否則所有掃描都會安靜地漏掉它"
        );
        for v in Vendor::ALL {
            assert_eq!(assert_covered(*v), v.key());
        }
    }

    #[test]
    fn every_vendor_answers_every_question() {
        for v in Vendor::ALL {
            // Not asserting *what* the answer is — only that asking does not
            // panic and the vendor has one. The compiler already guarantees
            // an arm exists; this catches a `todo!()` left behind.
            let _ = v.update_plan();
            let _ = v.quota_source();
            let _ = v.model_source();
            let _ = v.classifier_backend();
            let _ = v.realtime_voice();
            let _ = v.usage_limit_signal();
            assert!(!v.key().is_empty());
        }
    }

    /// 即時語音（通話閘道）這一題：每家都要答，不支援要寫理由，而且至少一家
    /// 接得起電話——否則閘道永遠開不起來。
    #[test]
    fn realtime_voice_is_answered_with_a_model_or_a_reason() {
        for v in Vendor::ALL {
            match v.realtime_voice() {
                RealtimeVoice::GeminiLive { default_model } => {
                    assert!(!default_model.trim().is_empty(), "{v:?} 宣告即時語音卻沒有模型名");
                    assert!(!default_model.starts_with("models/"), "模型名不帶 models/ 前綴，閘道自己加");
                }
                RealtimeVoice::NotApplicable(reason) => {
                    assert!(!reason.trim().is_empty(), "{v:?} 的即時語音不適用要寫理由");
                }
            }
        }
        assert!(
            Vendor::ALL.iter().any(|v| matches!(v.realtime_voice(), RealtimeVoice::GeminiLive { .. })),
            "沒有任何廠商能接即時語音，通話閘道開不起來"
        );
    }

    /// 通話閘道只能從契約挑模型，不准自己寫死一份。斷言打在閘道的正式程式碼上
    /// （切掉測試區、剝註解，needle 執行時拼）。
    #[test]
    fn the_phone_gateway_takes_its_model_from_the_contract() {
        let gateway = include_str!("../voice_call/mod.rs");
        let production = code_only(gateway.split("#[cfg(test)]\nmod tests").next().unwrap());
        let needle = [".realtime", "_voice()"].concat();
        assert!(
            production.contains(&needle),
            "voice_call/mod.rs 沒有呼叫 Vendor::realtime_voice——閘道自己決定廠商就繞過了窮盡契約"
        );
        let pinned = ["\"gemini", "-4-live\""].concat();
        assert!(
            !production.contains(&pinned),
            "voice_call/mod.rs 寫死了模型名；預設值只能來自 vendor.rs"
        );
    }

    #[test]
    fn a_vendor_with_an_updater_has_something_that_runs_it() {
        let runner = code_only(include_str!("vendor_update.rs"));
        let any_command = Vendor::ALL
            .iter()
            .any(|v| matches!(v.update_plan(), UpdatePlan::Command { .. }));
        if !any_command {
            return;
        }
        // 斷言在「真的生出一個行程」那幾行上，不是檔案裡有沒有出現
        // "update" 這個字——那串字在註解、在 doc、在型別名稱裡到處都是。
        for needle in ["Command::new(program)", ".args(args)", ".output()"] {
            assert!(
                runner.contains(needle),
                "有廠商宣告了更新指令，但 vendor_update.rs 裡找不到 `{needle}`——\
                 沒有人真的去跑它"
            );
        }
        // 而且它必須把 update_plan 當輸入，不是自己另外寫一份指令表。
        assert!(
            runner.contains("vendor.update_plan()"),
            "vendor_update.rs 沒有讀 update_plan，等於又開了第二份廠商對照表"
        );
    }

    /// And something has to be able to press it.
    ///
    /// A runner nobody can reach from TG is the same gap one layer out: he
    /// asked for a button, not a function.
    #[test]
    fn the_updater_is_reachable_from_the_model_menu() {
        let ui = code_only(include_str!("teloxide_runner.rs"));
        assert!(
            ui.contains("vendor_update::update_all().await"),
            "沒有任何按鈕會跑更新——/model 上要有一顆"
        );
        assert!(
            ui.contains("ModelCallback::UpdateClis.to_data()"),
            "更新按鈕沒有被放進 /model 的鍵盤，函式再對也按不到"
        );
    }

    /// A vendor says how its version is read and what going back means; every
    /// "not applicable" carries a reason. Claude and Codex are read today and
    /// Gemini is deliberately not (a change of that is a decision, not a drift).
    #[test]
    fn every_vendor_answers_how_its_version_is_read_and_whether_it_rolls_back() {
        for v in Vendor::ALL {
            match v.version_source() {
                VersionSource::LinkedVersionDir { link } => assert!(link.contains('/'), "{v:?} {link}"),
                VersionSource::Command { args } => assert!(!args.is_empty(), "{v:?}"),
                VersionSource::NotApplicable(why) => {
                    assert!(why.trim().len() > 5, "{v:?} 的 version_source 說不追卻沒給理由")
                }
            }
            match v.rollback_plan() {
                RollbackPlan::RelinkPreviousVersion { link } => {
                    // The link it moves back is the one the version is read from.
                    assert!(
                        matches!(v.version_source(), VersionSource::LinkedVersionDir { link: read } if read == link),
                        "{v:?} 退版改的連結要就是讀版本的那條"
                    );
                }
                RollbackPlan::NotApplicable(why) => {
                    assert!(why.trim().len() > 5, "{v:?} 的 rollback_plan 說不支援卻沒給理由")
                }
            }
        }
        assert!(matches!(Vendor::Claude.version_source(), VersionSource::LinkedVersionDir { .. }));
        assert!(matches!(Vendor::Codex.version_source(), VersionSource::Command { .. }));
        assert!(matches!(Vendor::Gemini.version_source(), VersionSource::NotApplicable(why) if !why.trim().is_empty()));
        assert!(matches!(Vendor::Claude.rollback_plan(), RollbackPlan::RelinkPreviousVersion { .. }));
        assert!(matches!(Vendor::Codex.rollback_plan(), RollbackPlan::NotApplicable(_)));
        assert!(matches!(Vendor::Gemini.rollback_plan(), RollbackPlan::NotApplicable(_)));
    }

    /// The contract is only worth something if the turn path asks it: the
    /// version tracker must read `version_source` and `rollback_plan`, and
    /// every dispatcher must say which vendor it is (a dispatcher that does
    /// not is never watched — the quiet default).
    #[test]
    fn the_version_contract_is_read_where_turns_are_watched() {
        let tracker = production(include_str!("cli_version.rs"));
        for needle in [".version_source()", ".rollback_plan()"] {
            assert!(tracker.contains(needle), "cli_version.rs 沒有真的讀 `{needle}`");
        }
        for &kind in crate::config::DispatcherKind::ALL {
            let file = Vendor::dispatcher_file(kind);
            let src = match file {
                "claude_cli_dispatcher.rs" => include_str!("claude_cli_dispatcher.rs"),
                "codex_cli_dispatcher.rs" => include_str!("codex_cli_dispatcher.rs"),
                "codex_app_server.rs" => include_str!("codex_app_server.rs"),
                "gemini_cli_dispatcher.rs" => include_str!("gemini_cli_dispatcher.rs"),
                other => panic!("{kind:?} 的實作檔 {other} 還沒登記進這條守衛"),
            };
            let code = production(src);
            let at = code
                .find(&["fn cli_run", "_for("].concat())
                .unwrap_or_else(|| panic!("{kind:?}（{file}）沒有回報自己是哪一家，回合不會被盯著換版"));
            let body = &code[at..code.len().min(at + 320)];
            assert!(
                body.contains(&["Vendor::of(", &format!("crate::config::DispatcherKind::{kind:?})")].concat())
                    || body.contains(&["Vendor::of(", &format!("DispatcherKind::{kind:?})")].concat()),
                "{kind:?}（{file}）要經 Vendor::of 回報，不自己寫廠商：{body}"
            );
        }
    }

    #[test]
    fn saying_no_requires_saying_why() {
        for v in Vendor::ALL {
            if let UpdatePlan::NotApplicable(why) = v.update_plan() {
                assert!(why.len() > 5, "{:?} 的 update_plan 說不支援卻沒給理由", v);
            }
            if let QuotaSource::NotApplicable(why) = v.quota_source() {
                assert!(why.len() > 5, "{:?} 的 quota_source 說不支援卻沒給理由", v);
            }
            if let Some(why) = classifier_refusal(v.classifier_backend()) {
                assert!(why.len() > 5, "{:?} 的 classifier_backend 說不支援卻沒給理由", v);
            }
        }
    }

    /// The reason a vendor gives for having no routing classifier, if it has
    /// none. Exhaustive on purpose: a new backend has to say which side it is on.
    fn classifier_refusal(backend: ClassifierBackend) -> Option<&'static str> {
        match backend {
            ClassifierBackend::ClaudeCli
            | ClassifierBackend::CodexCli
            | ClassifierBackend::GeminiCli => None,
            ClassifierBackend::NotApplicable(why) => Some(why),
        }
    }

    /// 兩條契約測試都要真的問到 `classifier_backend`：`NotApplicable` 這一臂
    /// 目前沒有廠商用，少了這條守衛，哪天有人填一個空理由不會有任何測試紅。
    #[test]
    fn the_classifier_backend_is_covered_by_both_contract_sweeps() {
        // 註解掉的呼叫不算數。
        let src = code_only(include_str!("vendor.rs"));
        let call = format!("v.{}()", "classifier_backend");
        for name in ["every_vendor_answers_every_question", "saying_no_requires_saying_why"] {
            let at = src.find(&format!("fn {name}()")).expect("contract test exists");
            let body = &src[at..];
            let body = &body[..body.find("\n    }\n").unwrap_or(body.len())];
            assert!(body.contains(&call), "{name} 沒有問 classifier_backend");
        }
        assert_eq!(classifier_refusal(ClassifierBackend::NotApplicable("沒有可用的分類器後端")), Some("沒有可用的分類器後端"));
        for v in Vendor::ALL {
            assert_eq!(classifier_refusal(v.classifier_backend()), None, "{v:?}");
        }
    }

    #[test]
    fn every_dispatcher_kind_declares_who_is_behind_it() {
        use crate::config::DispatcherKind as K;
        // 窮盡列出：新增 DispatcherKind 會讓這裡編不過，逼你同時回答
        // 「這一種是哪一家的」。這就是四份清單不再各走各的的那個扣環。
        for k in [K::Claude, K::Codex, K::CodexAppServer, K::Gemini] {
            let v = Vendor::of(k);
            assert!(
                !Vendor::kind_label(k).is_empty(),
                "{k:?} 沒有名字，log 和 schedule.yaml 會對不上"
            );
            assert!(v.is_some(), "{k:?} 對應不到任何 vendor");
        }
    }

    #[test]
    fn two_kinds_may_share_one_vendor() {
        use crate::config::DispatcherKind as K;
        assert_eq!(Vendor::of(K::Codex), Vendor::of(K::CodexAppServer));
        assert_eq!(Vendor::of(K::Codex), Some(Vendor::Codex));
    }

    #[test]
    fn every_vendor_is_reachable_from_some_kind() {
        use crate::config::DispatcherKind as K;
        let all_kinds = [K::Claude, K::Codex, K::CodexAppServer, K::Gemini];
        for v in Vendor::ALL {
            assert!(
                all_kinds.iter().any(|k| Vendor::of(*k) == Some(*v)),
                "{v:?} 在名冊裡卻沒有任何 DispatcherKind 會用到它 —— 不是漏設定就是該刪掉"
            );
        }
    }

    #[test]
    fn nobody_keeps_a_second_roster() {
        // 曾經有四份平行清單。cron 自己維護一份字串對照，是其中一份。
        let cron = include_str!("../cron/mod.rs");
        assert!(
            !cron.contains("fn dispatcher_kind_label"),
            "cron 又自己開了一份 vendor 名字對照 —— 用 Vendor::kind_label"
        );
    }

    #[test]
    fn keys_are_unique() {
        let mut keys: Vec<&str> = Vendor::ALL.iter().map(|v| v.key()).collect();
        keys.sort_unstable();
        let before = keys.len();
        keys.dedup();
        assert_eq!(before, keys.len(), "兩個 vendor 共用同一個 key，快取會互相覆蓋");
    }

    #[test]
    fn a_vendor_that_reports_quota_is_actually_wired_up() {
        for v in Vendor::ALL {
            match v.quota_source() {
                QuotaSource::StreamEvent { event } => {
                    let src = include_str!("claude_stream.rs");
                    assert!(
                        src.contains(event),
                        "{:?} 宣告從 {event} 讀額度，但解析器裡找不到那個事件名",
                        v
                    );
                }
                QuotaSource::AppServerRequest { method, .. } => {
                    let src = include_str!("codex_app_server.rs");
                    assert!(
                        src.contains(&format!(r#"send_request("{method}""#)),
                        "{:?} 宣告用 {method} 讀額度，但沒有任何一行真的送出這個請求",
                        v
                    );
                }
                QuotaSource::NotApplicable(_) => {}
            }
        }
    }

    /// 宣告「回合串流會說額度快用完／用完」的，那家的實作檔裡兩條路徑（串流、
    /// 收完再讀）都要真的回報並回 `RateLimited`；宣告沒有的，要寫理由。
    #[test]
    fn a_vendor_that_signals_usage_limits_reports_them_on_both_paths() {
        for v in Vendor::ALL {
            match v.usage_limit_signal() {
                UsageLimitSignal::TurnStream { settings_page } => {
                    assert!(settings_page.starts_with("https://"), "{v:?}");
                    let src: String = include_str!("claude_cli_dispatcher.rs")
                        .split(&["#[cfg(", "test)]"].concat())
                        .next()
                        .unwrap()
                        .lines()
                        .filter(|l| !l.trim_start().starts_with("//"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    for (call, times) in [
                        ("note_usage_limit(self.usage_board", 1),
                        ("note_usage_limit(usage_board", 1),
                        ("DispatchError::RateLimited {", 1),
                        ("usage_refused(", 5),
                    ] {
                        assert_eq!(src.matches(call).count(), times, "{v:?}: {call}");
                    }
                }
                UsageLimitSignal::NotApplicable(why) => assert!(why.len() > 5, "{v:?} 要寫理由"),
            }
        }
    }

    #[test]
    fn a_pull_based_vendor_must_have_something_that_pulls() {
        for v in Vendor::ALL {
            let QuotaSource::AppServerRequest { .. } = v.quota_source() else {
                continue;
            };
            let src = include_str!("codex_app_server.rs");
            assert!(
                src.contains("async fn refresh_quota(&self)"),
                "{:?} 宣告是拉取式，但沒有實作 refresh_quota，數字會永遠落後一輪",
                v
            );
        }
        // 而且 pipeline 必須真的在回合結束時呼叫它。
        let pipe = include_str!("pipeline.rs");
        assert!(
            pipe.contains("dispatcher.refresh_quota().await"),
            "實作了但沒人呼叫 —— 這個 repo 反覆出現的形狀"
        );
    }

    #[test]
    fn a_vendor_whose_models_are_fetched_has_a_fetcher() {
        for v in Vendor::ALL {
            let ModelSource::AppServerRequest { method } = v.model_source() else {
                continue;
            };
            let src = include_str!("codex_app_server.rs");
            assert!(
                src.contains(&format!(r#"send_request("{method}""#)),
                "{:?} 宣告型號清單要用 {method} 去問，卻沒有任何一行送出這個請求",
                v
            );
        }
        // 而且選單必須真的讀那份清單，不是繼續讀 catalog。
        let admin = include_str!("model_admin.rs");
        assert!(
            admin.contains("model_live::ids_for"),
            "抓回來了但選單沒用，等於沒抓"
        );
    }

    #[test]
    fn alias_vendors_are_not_given_a_pointless_fetcher() {
        let ModelSource::Aliases(_) = Vendor::Claude.model_source() else {
            panic!("claude 走 alias");
        };
        let src = include_str!("claude_cli_dispatcher.rs");
        assert!(
            !src.contains("refresh_model_list"),
            "claude 的 alias 由 CLI 自己解析，多一條抓取路徑只會多一個過期來源"
        );
    }

    #[test]
    fn a_push_based_vendor_needs_no_puller() {
        // claude 走串流事件，不該被硬塞一個 refresh 實作。
        matches!(Vendor::Claude.quota_source(), QuotaSource::StreamEvent { .. })
            .then_some(())
            .expect("claude 是推送式");
        let src = include_str!("claude_cli_dispatcher.rs");
        assert!(
            !src.contains("async fn refresh_quota"),
            "claude 不需要主動拉，多一個實作只是多一條會過期的路"
        );
    }

    #[test]
    fn only_long_lived_vendors_demand_a_restart() {
        let UpdatePlan::Command { restart_required, .. } = Vendor::Codex.update_plan() else {
            panic!("codex 必須有可執行的更新指令");
        };
        assert!(restart_required, "codex app-server 常駐，更新後要重啟才生效");

        let UpdatePlan::Command { restart_required, .. } = Vendor::Claude.update_plan() else {
            panic!("claude 必須有可執行的更新指令");
        };
        assert!(!restart_required, "claude 每輪重開新程序，不需要重啟 kage");
    }

    #[test]
    fn gemini_is_updated_through_npm_without_a_restart() {
        // The gemini CLI is an npm global package with no update command of
        // its own; npm is the updater. Every gemini turn starts a fresh node
        // process, so the next turn already runs the new version.
        let UpdatePlan::Command { program, args, restart_required } = Vendor::Gemini.update_plan()
        else {
            panic!("gemini 可以用 npm 更新，不該再是 NotApplicable");
        };
        assert_eq!(program, "npm");
        assert_eq!(args, ["install", "-g", "@google/gemini-cli@latest"]);
        assert!(!restart_required, "gemini 每輪新開 node，不需要重啟 kage");
    }

    #[test]
    fn claude_needs_no_model_refresh_and_says_so() {
        match Vendor::Claude.model_source() {
            ModelSource::Aliases(a) => {
                assert!(a.contains(&"opus") && a.contains(&"fable"));
            }
            other => panic!("claude 走 alias，不該變成要刷新的來源：{other:?}"),
        }
    }

    #[test]
    fn every_batch_delivery_plan_is_wired_to_its_real_entrypoint() {
        for kind in crate::config::DispatcherKind::ALL {
            let src = source_of(Vendor::dispatcher_file(*kind)).split("#[cfg(test)]").next().unwrap();
            let code = code_only(src);
            match Vendor::batch_delivery(*kind) {
                BatchDelivery::DirectResponse { entrypoint } => {
                    let signature = format!("async fn {entrypoint}(");
                    assert!(code.contains(&signature), "{kind:?} lacks native batch entrypoint");
                    let start = code.find(&signature).unwrap();
                    let body = code[start..].split("\n    async fn ").next().unwrap();
                    assert!(!body.contains(&[".dispatch_", "streaming("].concat()), "{kind:?} declared a direct response but creates an uncollected stream");
                }
                BatchDelivery::CollectStreaming => {
                    let start = code.find("async fn dispatch_with_effort(").expect("streaming batch adapter missing");
                    let body = code[start..].split("\n    async fn ").next().unwrap();
                    assert!(body.contains(&[".dispatch_", "streaming("].concat()));
                    assert!(body.contains(&[".collect_", "response("].concat()), "{kind:?} must use the common batch collector");
                }
                BatchDelivery::NotApplicable(why) => assert!(!why.trim().is_empty()),
            }
        }
    }

    #[test]
    fn every_usage_report_is_wired() {
        for kind in crate::config::DispatcherKind::ALL {
            let src = source_of(Vendor::dispatcher_file(*kind)).split("#[cfg(test)]").next().unwrap();
            let code = code_only(src);
            match Vendor::usage_report(*kind) {
                UsageReport::Recorded { reports, calls } => {
                    assert!(!reports.trim().is_empty());
                    assert!(!calls.is_empty(), "{kind:?} 宣告有記用量卻沒列呼叫點");
                    for c in calls {
                        assert!(code.contains(c), "{kind:?} 宣告有記用量，但 {} 裡沒有呼叫 {c}", Vendor::dispatcher_file(*kind));
                    }
                }
                UsageReport::NotApplicable(why) => assert!(!why.trim().is_empty()),
            }
        }
    }

    #[test]
    fn every_midway_send_is_wired() {
        for kind in crate::config::DispatcherKind::ALL {
            let src = source_of(Vendor::dispatcher_file(*kind)).split("#[cfg(test)]").next().unwrap();
            let code = code_only(src);
            match Vendor::midway_send(*kind) {
                MidwaySend::Supported { calls } => {
                    assert!(!calls.is_empty());
                    for c in calls {
                        assert!(code.contains(c), "{kind:?} 宣告會中途送出，但 {} 裡沒有 {c}", Vendor::dispatcher_file(*kind));
                    }
                }
                MidwaySend::NotApplicable(why) => {
                    assert!(!why.trim().is_empty());
                    // A kind that declines must not quietly use the outlet.
                    assert!(!code.contains(&["bot::midway", "::current_outlet"].concat()), "{kind:?} 說不支援卻在用出口");
                }
            }
        }
    }

    #[test]
    fn every_partial_output_is_wired() {
        for kind in crate::config::DispatcherKind::ALL {
            let src = source_of(Vendor::dispatcher_file(*kind)).split("#[cfg(test)]").next().unwrap();
            let code = code_only(src);
            match Vendor::partial_output(*kind) {
                PartialOutput::Written { calls } => {
                    assert!(!calls.is_empty());
                    for c in calls {
                        assert!(code.contains(c), "{kind:?} 宣告會邊收邊落檔，但 {} 裡沒有 {c}", Vendor::dispatcher_file(*kind));
                    }
                    // The tee must reach the wait, not just be built.
                    let tee_arg = ["partial.clone().map(", "crate::bot::partial_output::"].concat();
                    assert!(code.contains(&tee_arg), "{kind:?} 的 tee 沒傳進 wait_or_kill_tree");
                }
                PartialOutput::NotYet(why) => assert!(!why.trim().is_empty()),
            }
        }
    }

    #[test]
    fn every_merge_lock_is_wired() {
        let mut launch = 0;
        let mut gate = 0;
        for kind in crate::config::DispatcherKind::ALL {
            let file = Vendor::dispatcher_file(*kind);
            let code = production(source_of(file));
            match Vendor::merge_lock(*kind) {
                MergeLock::DenyRulesAtLaunch { calls } => {
                    launch += 1;
                    assert!(!calls.is_empty());
                    for c in calls {
                        assert!(code.contains(c), "{kind:?} 宣告啟動時帶拒絕規則，但 {file} 裡沒有 {c}");
                    }
                }
                MergeLock::GateWhenAsked { calls, gap } => {
                    gate += 1;
                    assert!(!calls.is_empty());
                    for c in calls {
                        assert!(code.contains(c), "{kind:?} 宣告交給審批關卡，但 {file} 裡沒有 {c}");
                    }
                    assert!(!gap.trim().is_empty(), "{kind:?} 要寫明哪些請求到不了關卡");
                }
                MergeLock::NotApplicable(why) => assert!(!why.trim().is_empty()),
            }
        }
        assert!(launch > 0 && gate > 0, "合併鎖至少要有一種接法真的接上");
    }

    /// The gate every `GateWhenAsked` kind relies on: the lock is the first
    /// thing it decides, ahead of the auto-allow for agents that are never
    /// asked. Read from the shipped source, comments removed.
    #[test]
    fn the_merge_lock_is_the_approval_gates_first_decision() {
        let code = production(include_str!("approval.rs"));
        let body = code
            .split("async fn check_and_approve(&self, req: ToolRequest) -> Decision {")
            .nth(1)
            .expect("the gate's decision function");
        let lock = body
            .find(&["crate::bot::merge_lock::", "controlled_in(&req.tool)"].concat())
            .expect("the gate does not ask the merge lock");
        let auto_allow = body
            .find(&["self.unrestricted", ".contains(&req.agent)"].concat())
            .expect("the gate's auto-allow for agents that are never asked");
        assert!(lock < auto_allow, "the merge lock must be decided before any auto-allow");
        let between = &body[lock..auto_allow];
        assert!(
            between.contains(&["return Decision::", "DenyOnce"].concat()),
            "a listed action must be refused right there, not merely noted"
        );
    }

    #[test]
    fn every_permission_judge_is_wired() {
        for kind in crate::config::DispatcherKind::ALL {
            let file = Vendor::dispatcher_file(*kind);
            let code = code_only(source_of(file).split("#[cfg(test)]").next().unwrap());
            match Vendor::permission_judge(*kind) {
                PermissionJudge::OwnReviewer { calls } => {
                    assert!(!calls.is_empty());
                    for c in calls {
                        assert!(code.contains(c), "{kind:?} 宣告由模型自己審核，但 {file} 裡沒有 {c}");
                    }
                }
                PermissionJudge::NotApplicable(why) => assert!(!why.trim().is_empty()),
            }
        }
    }

    fn assert_compaction_calls(code: &str, calls: &[&str]) {
        assert!(!calls.is_empty());
        for c in calls { assert!(code.contains(c), "missing compaction call: {c}"); }
        assert_eq!(code.matches(&["self.", "start_input("].concat()).count(), 2,
            "conversation and ephemeral paths must both use the bounded retry");
    }

    #[test]
    fn every_compaction_retry_is_wired() {
        for kind in crate::config::DispatcherKind::ALL {
            let src = source_of(Vendor::dispatcher_file(*kind)).split("#[cfg(test)]").next().unwrap();
            let code = code_only(src);
            match Vendor::compaction_retry(*kind) {
                TurnControlSupport::Supported { calls } => assert_compaction_calls(&code, calls),
                TurnControlSupport::NotApplicable(why) => assert!(!why.trim().is_empty()),
            }
        }
    }

    #[test]
    fn compaction_call_guard_rejects_removed_reader_or_wait_calls() {
        let src=source_of(Vendor::dispatcher_file(crate::config::DispatcherKind::CodexAppServer));
        let code=code_only(src.split("#[cfg(test)]").next().unwrap());
        let TurnControlSupport::Supported { calls } = Vendor::compaction_retry(crate::config::DispatcherKind::CodexAppServer)
            else { panic!("app-server must declare recovery") };
        assert_compaction_calls(&code,calls);
        for needle in [["Self::", "observe_compaction(&compactions_for_reader"].concat(),
                       ["self.", "wait_compaction("].concat()] {
            let mutated=code.replace(&needle,"");
            let error=std::panic::catch_unwind(|| assert_compaction_calls(&mutated,calls)).unwrap_err();
            let message=error.downcast_ref::<String>().unwrap();
            assert!(message.contains("missing compaction call:"));
            assert!(message.contains(&needle));
        }
    }

    #[test]
    fn every_timeout_stop_is_wired() {
        for kind in crate::config::DispatcherKind::ALL {
            let src = source_of(Vendor::dispatcher_file(*kind)).split("#[cfg(test)]").next().unwrap();
            let code = code_only(src);
            match Vendor::timeout_stop(*kind) {
                TimeoutStop::KillsTree { calls } | TimeoutStop::NativeInterrupt { calls } => {
                    assert!(!calls.is_empty());
                    for c in calls {
                        assert!(code.contains(c), "{kind:?} 宣告逾時會殺整棵程序樹，但 {} 裡沒有 {c}", Vendor::dispatcher_file(*kind));
                    }
                    assert!(
                        !code.contains("timeout(self.call_timeout, child.wait_with_output())"),
                        "{kind:?} 還有沒殺程序的逾時等待"
                    );
                }
                TimeoutStop::NotYet(why) => assert!(!why.trim().is_empty()),
            }
        }
    }

    /// The contract's number is the one a freshly built dispatcher uses — all
    /// kinds, read from the contract instead of a second constant.
    #[test]
    fn every_kind_starts_a_turn_with_the_shared_limit() {
        use crate::bot::{
            claude_cli_dispatcher::ClaudeCliDispatcher, codex_cli_dispatcher::CodexCliDispatcher,
            gemini_cli_dispatcher::GeminiCliDispatcher, turn_control::TURN_LIMIT,
        };
        assert_eq!(ClaudeCliDispatcher::new().call_timeout, TURN_LIMIT);
        assert_eq!(CodexCliDispatcher::new().call_timeout, TURN_LIMIT);
        assert_eq!(GeminiCliDispatcher::new().call_timeout, TURN_LIMIT);
        for kind in ALL_KINDS {
            assert_eq!(Vendor::turn_limit(*kind), TURN_LIMIT, "{kind:?}");
            let file = Vendor::dispatcher_file(*kind);
            let code = code_only(source_of(file).split("#[cfg(test)]").next().unwrap());
            let call = format!("Vendor::{}(DispatcherKind::{kind:?})", "turn_limit");
            assert!(code.contains(&call), "{file} 沒有用契約的時限（{call}）");
        }
        // The app-server reads it through the helper that also knows the
        // environment override; what it is built with has to be that helper.
        let app = code_only(source_of("codex_app_server.rs").split("#[cfg(test)]").next().unwrap());
        assert!(app.contains("turn_timeout: default_turn_timeout(),"), "the app-server is built with another limit");
    }

    /// No kind starts a turn's clock without asking for the job's limit: every
    /// function the contract names does, and there is no clock it does not name.
    #[test]
    fn every_clock_asks_for_the_jobs_limit() {
        let ask = ["crate::bot::turn_control::", "limit_or(self."].concat();
        let clocks = |text: &str, rest: &str| {
            // Arguments may sit on lines of their own.
            let flat: String = text.split_whitespace().collect();
            flat.matches(&format!("{}{rest}", ["Budget::", "new("].concat())).count()
                + flat.matches(&format!("{}{rest}", ["wait_or_", "kill_tree(child,"].concat())).count()
        };
        let mut wrong = Vec::new();
        for kind in ALL_KINDS {
            let file = Vendor::dispatcher_file(*kind);
            let code = code_only(source_of(file).split("#[cfg(test)]").next().unwrap());
            match Vendor::job_limit(*kind) {
                JobLimit::Asked { by } => {
                    for name in by {
                        let body = code.split(&format!("\n    async fn {name}(")).nth(1).unwrap_or("");
                        let body = body.split("\n    async fn ").next().unwrap();
                        if clocks(body, &ask) != 1 {
                            wrong.push(format!("{file}: {name} starts no clock that asks for the job's limit"));
                        }
                    }
                    if clocks(&code, "") != by.len() {
                        wrong.push(format!("{file}: {} clocks, the contract names {}", clocks(&code, ""), by.len()));
                    }
                }
                JobLimit::NotApplicable(why) => assert!(!why.trim().is_empty()),
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// An executable that a child `sh` puts in place, not this process: a fork
    /// on another test thread can inherit a write handle of ours, and the
    /// kernel then refuses to run the file ("Text file busy").
    fn executable(dir: &std::path::Path, name: &str, text: &str) -> std::path::PathBuf {
        let (source, target) = (dir.join(format!("{name}.src")), dir.join(name));
        std::fs::write(&source, text).unwrap();
        let installed = std::process::Command::new("sh")
            .args(["-c", r#"cp "$1" "$2" && chmod 755 "$2""#, "sh"])
            .args([&source, &target])
            .status()
            .unwrap();
        assert!(installed.success());
        target
    }

    /// A dispatcher of this kind with its own limit set to `own`, in front of
    /// a fake CLI that answers `done` after most of a second.
    async fn slow_dispatcher(
        kind: crate::config::DispatcherKind,
        dir: &std::path::Path,
        own: std::time::Duration,
    ) -> std::sync::Arc<dyn crate::bot::dispatcher::AgentDispatcher> {
        use crate::bot::{
            claude_cli_dispatcher::ClaudeCliDispatcher, codex_cli_dispatcher::CodexCliDispatcher,
            gemini_cli_dispatcher::GeminiCliDispatcher,
        };
        use crate::config::DispatcherKind as K;
        use std::sync::Arc;
        match kind {
            K::Claude => {
                let mut d = ClaudeCliDispatcher::new().with_timeout(own);
                d.binary = executable(dir, "claude", "#!/bin/sh\ncat >/dev/null\nsleep 0.7\necho '{\"type\":\"result\",\"result\":\"done\",\"session_id\":\"s\"}'\n");
                Arc::new(d)
            }
            K::Codex => {
                let mut d = CodexCliDispatcher::new().with_timeout(own);
                d.binary = executable(dir, "codex", "#!/bin/sh\nsleep 0.7\necho done\n");
                Arc::new(d)
            }
            K::CodexAppServer => {
                let server = executable(dir, "codex-app-server", r#"#!/usr/bin/python3
import sys,json,threading
lock=threading.Lock(); timer=None
def out(v):
    with lock: print(json.dumps(v),flush=True)
def event(m,p): out({'method':m,'params':p})
def finish(t):
    event('item/agentMessage/delta',{'threadId':t,'turnId':'u','itemId':'a','delta':'done'})
    event('turn/completed',{'threadId':t,'turn':{'id':'u','status':'completed'}})
for line in sys.stdin:
    r=json.loads(line)
    if 'id' not in r: continue
    m=r['method']; p=r.get('params',{}); v={}
    if m.startswith('thread/'): v={'thread':{'id':'t'}}
    if m=='turn/start': v={'turn':{'id':'u'}}
    out({'id':r['id'],'result':v})
    if m=='turn/start':
        timer=threading.Timer(0.7,finish,[p['threadId']]); timer.daemon=True; timer.start()
    if m=='turn/interrupt':
        timer.cancel()
        event('turn/completed',{'threadId':p['threadId'],'turn':{'id':p['turnId'],'status':'interrupted'}})
"#);
                Arc::new(crate::bot::codex_app_server::tests::with_own_limit(&server, own).await)
            }
            K::Gemini => {
                let mut d = GeminiCliDispatcher::new().with_timeout(own);
                d.node_bin = executable(dir, "node", "#!/bin/sh\nsleep 0.7\necho '{\"response\":\"done\"}'\n");
                d.script = dir.join("gemini.js");
                Arc::new(d)
            }
        }
    }

    /// A scheduled job's limit is the one in force on every kind, whichever way
    /// the turn is started — shorter than the dispatcher's own limit, and
    /// longer. Outside a job the dispatcher's own limit still holds.
    #[tokio::test]
    async fn a_jobs_limit_is_the_one_in_force_on_every_kind() {
        use crate::bot::{dispatcher::DispatchError, turn_control::with_limit, EffortLevel};
        use std::time::Duration;
        let (short, long) = (Duration::from_millis(150), Duration::from_secs(60));
        let one_kind = |kind: crate::config::DispatcherKind| async move {
            let dir = tempfile::tempdir().unwrap();
            let agent = crate::agents::LoadedAgent {
                handle: crate::agents::AgentHandle { name: "probe".into(), repo_path: dir.path().into() },
                boundary: Default::default(),
                persistent_session: false,
                routing: Default::default(),
                thread_id: 0,
            };
            for streaming in [false, true] {
                let turn = |d: std::sync::Arc<dyn crate::bot::dispatcher::AgentDispatcher>| {
                    let agent = agent.clone();
                    async move {
                        if streaming {
                            d.dispatch_streaming(&agent, "owner", "work", EffortLevel::default()).await?.collect_response("probe").await
                        } else {
                            d.dispatch_ephemeral(&agent, "owner", "work", EffortLevel::default()).await
                        }
                    }
                };
                let who = format!("{kind:?}, streaming: {streaming}");
                let d = slow_dispatcher(kind, dir.path(), long).await;
                let got = with_limit(short, turn(d)).await;
                assert!(matches!(got, Err(DispatchError::Timeout(_))), "{who}: the job's shorter limit is ignored: {got:?}");
                let d = slow_dispatcher(kind, dir.path(), short).await;
                let got = with_limit(long, turn(d.clone())).await;
                assert_eq!(got.as_ref().map(|r| r.text.as_str()).ok(), Some("done"), "{who}: the job's longer limit is ignored: {got:?}");
                let got = turn(d).await;
                assert!(matches!(got, Err(DispatchError::Timeout(_))), "{who}: its own limit is gone: {got:?}");
            }
        };
        let running: Vec<_> = ALL_KINDS.iter().map(|kind| tokio::spawn(one_kind(*kind))).collect();
        for kind in running {
            kind.await.unwrap();
        }
    }


    /// 每一種 kind 的實作檔原始碼。新增 kind 時 `dispatcher_file` 會回一個
    /// 這裡沒有的檔名，測試立刻 panic 並說要加哪一行。
    fn source_of(file: &str) -> &'static str {
        match file {
            "claude_cli_dispatcher.rs" => include_str!("claude_cli_dispatcher.rs"),
            "codex_cli_dispatcher.rs" => include_str!("codex_cli_dispatcher.rs"),
            "codex_app_server.rs" => include_str!("codex_app_server.rs"),
            "gemini_cli_dispatcher.rs" => include_str!("gemini_cli_dispatcher.rs"),
            other => panic!(
                "{other} 沒有登記原始碼；新增 dispatcher 時要在 source_of 補一行 include_str!"
            ),
        }
    }

    fn production(src: &str) -> String {
        let cut = src.find(&["#[cfg", "(test)]"].concat()).unwrap_or(src.len());
        code_only(&src[..cut])
    }

    fn code_only(src: &str) -> String {
        src.lines()
            .filter(|l| {
                let t = l.trim_start();
                !(t.starts_with("//") || t.starts_with("* ") || t == "*" || t.starts_with("/*"))
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    const ALL_KINDS: &[crate::config::DispatcherKind] = {
        use crate::config::DispatcherKind as K;
        &[K::Claude, K::Codex, K::CodexAppServer, K::Gemini]
    };

    /// `ALL_KINDS` 是手寫的，所以跟 `Vendor::ALL` 一樣需要一個守衛。
    #[test]
    fn all_kinds_are_listed() {
        use crate::config::DispatcherKind as K;
        // 窮盡 match：新增 kind 會讓這裡編不過。
        fn assert_covered(k: K) -> u8 {
            match k {
                K::Claude => 0,
                K::Codex => 1,
                K::CodexAppServer => 2,
                K::Gemini => 3,
            }
        }
        assert_eq!(
            ALL_KINDS.len(),
            4,
            "新增 DispatcherKind 之後也要加進 ALL_KINDS，否則下面每一條掃描都會漏掉它"
        );
        let mut seen: Vec<u8> = ALL_KINDS.iter().map(|k| assert_covered(*k)).collect();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), ALL_KINDS.len(), "ALL_KINDS 有重複");
    }

    #[test]
    fn every_kind_answers_every_turn_feature() {
        for k in ALL_KINDS {
            let f = Vendor::turn_features(*k);
            assert_eq!(
                f.named().len(),
                11,
                "TurnFeatures 多了欄位就要一起進 named()，否則它會從所有掃描裡消失"
            );
        }
    }

    #[test]
    fn saying_no_to_a_turn_feature_requires_saying_why() {
        for k in ALL_KINDS {
            for (name, support) in Vendor::turn_features(*k).named() {
                if let Some(why) = support.reason() {
                    assert!(
                        !why.trim().is_empty(),
                        "{k:?} 的 {name} 說不做，但沒寫理由——\
                         「不支援」必須寫得出原因，否則沒人看得出是壞了還是本來就沒有"
                    );
                }
            }
        }
    }

    #[test]
    fn comments_do_not_count_as_implementation() {
        let pretending = concat!(
            "/// async fn dispatch_streaming(\n",
            "// fn compact(&self, agent: &LoadedAgent)\n",
            "/*\n",
            " * fn set_approval_gate(\n",
            " */\n",
            "fn actually_here() {}\n",
        );
        let code = code_only(pretending);
        for ghost in [
            "async fn dispatch_streaming(",
            "fn compact(&self, agent: &LoadedAgent)",
            "fn set_approval_gate(",
        ] {
            assert!(
                !code.contains(ghost),
                "`{ghost}` 只出現在註解裡，卻通過了程式碼比對——這就是假守衛"
            );
        }
        assert!(
            code.contains("fn actually_here()"),
            "剝註解剝過頭了，真正的程式碼也被吃掉"
        );
    }

    #[test]
    fn stamp_author_sets_the_vendor_key() {
        for k in ALL_KINDS {
            let mut cmd = tokio::process::Command::new("true");
            Vendor::stamp_author(&mut cmd, *k);
            let got: Vec<_> = cmd
                .as_std()
                .get_envs()
                .filter(|(n, _)| *n == std::ffi::OsStr::new(AUTHOR_ENV))
                .map(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
                .collect();
            let want = Vendor::of(*k).map(|v| v.key().to_string());
            assert_eq!(got, vec![want], "{k:?} 的 {AUTHOR_ENV} 不對");
        }
    }

    #[test]
    fn every_dispatcher_stamps_its_author() {
        // 呼叫點斷言：stamp_author 寫得再好，dispatcher 沒呼叫，pr_gate 就
        // 拿不到作者、退回「看 commit trailer」——等於又回到靠 agent 自報。
        for k in ALL_KINDS {
            let file = Vendor::dispatcher_file(*k);
            let src = code_only(source_of(file).split("#[cfg(test)]").next().unwrap());
            let needle = format!("{}(&mut cmd, DispatcherKind::{k:?})", "Vendor::stamp_author");
            assert!(src.contains(&needle), "{file} 沒有 `{needle}`：作者廠商沒交給子行程");
        }
    }

    #[test]
    fn declaring_it_means_writing_it() {
        for k in ALL_KINDS {
            let src = code_only(source_of(Vendor::dispatcher_file(*k)));
            for (name, support) in Vendor::turn_features(*k).named() {
                if let Support::Overridden { signature } = support {
                    assert!(
                        src.contains(signature),
                        "{k:?} 宣告覆寫了 {name}，但 {} 裡找不到 `{signature}`",
                        Vendor::dispatcher_file(*k)
                    );
                }
            }
        }
    }

    #[test]
    fn an_override_nobody_declared_is_a_lie_too() {
        // 反向，而且是比較會發生的那一向：有人加了覆寫、忘了更新契約。
        // 沒有這一條的話，契約只會愈來愈舊，而且舊得無聲無息。
        for k in ALL_KINDS {
            let src = code_only(source_of(Vendor::dispatcher_file(*k)));
            for (name, support) in Vendor::turn_features(*k).named() {
                if matches!(support, Support::Overridden { .. }) {
                    continue;
                }
                assert!(
                    !src.contains(&format!("fn {name}(")),
                    "{} 裡有 `fn {name}(`，但契約說 {k:?} 沒有覆寫它——\
                     契約說謊了，去改 Vendor::turn_features",
                    Vendor::dispatcher_file(*k)
                );
            }
        }
    }

    #[test]
    fn only_a_vendor_that_declares_subagent_activity_tracks_it() {
        // Reverse of the contract: a dispatcher that builds its own tracker or
        // reports background work to the turn budget while the contract says
        // NotApplicable is a contract that lies.
        for k in ALL_KINDS {
            if matches!(Vendor::turn_features(*k).subagent_activity, Support::Overridden { .. }) {
                continue;
            }
            let src = code_only(source_of(Vendor::dispatcher_file(*k)));
            for needle in [["Subagent", "Tracker"].concat(), ["budget.", "background("].concat(), [".background(", "running"].concat()] {
                assert!(
                    !src.contains(&needle),
                    "{} 用了 `{needle}`，但契約說 {k:?} 的 subagent_activity 不適用——去改 Vendor::turn_features",
                    Vendor::dispatcher_file(*k)
                );
            }
        }
    }

    /// Mail reaches every kind the same way — a follow-up through the shared
    /// dispatch — and the pipeline's mail round is that dispatch, so no kind
    /// is left to a connector of its own.
    #[test]
    fn every_kind_is_handed_mail_by_a_follow_up_turn_through_the_shared_dispatch() {
        for kind in crate::config::DispatcherKind::ALL {
            match Vendor::mail_in_turn(*kind) {
                MailInTurn::FollowUpTurn => {}
                MailInTurn::NotApplicable(why) => panic!("{kind:?} is handed mail like the rest, not refused: {why}"),
            }
        }
        let src = include_str!("pipeline.rs");
        let prod: String = src[..src.find(&["#[cfg", "(test)]"].concat()).unwrap_or(src.len())]
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let at = prod.find(&["ask::", "build_followup("].concat()).expect("the pipeline builds the mail follow-up");
        let after = &prod[at..];
        let round = &after[..after.find(&["supersede", "_draft("].concat()).expect("the round ends by superseding the draft")];
        assert!(round.contains(&[".dispatch_with", "_effort(target, &role_name, &followup, effort)"].concat()), "{round}");
    }

    #[test]
    fn only_claude_runs_a_call_without_tools_and_the_rest_say_why() {
        use crate::config::DispatcherKind as K;
        for kind in crate::config::DispatcherKind::ALL {
            match Vendor::toolless_turn(*kind) {
                ToollessTurn::ClaudeCli => assert_eq!(*kind, K::Claude),
                ToollessTurn::NotApplicable(why) => {
                    assert_ne!(*kind, K::Claude, "claude has a tool-free mode");
                    assert!(!why.trim().is_empty(), "{kind:?} must say why");
                }
            }
        }
    }

    #[test]
    fn no_vendor_does_everything_since_the_subagent_tail_is_claude_only() {
        let full: Vec<_> = ALL_KINDS
            .iter()
            .filter(|k| {
                Vendor::turn_features(**k)
                    .named()
                    .iter()
                    .all(|(_, s)| matches!(s, Support::Overridden { .. }))
            })
            .copied()
            .collect();
        assert_eq!(full, Vec::<crate::config::DispatcherKind>::new());
    }


    /// The built-in table, for a config that says nothing about tiers.
    fn built_in(kind: crate::config::DispatcherKind, tier: crate::bot::job_tier::JobTier) -> TierPlan {
        Vendor::tier_plan(kind, tier, &crate::bot::job_tier::TierSettings::default())
    }

    /// The whole table. Changing what a tier runs on has to change this list.
    #[test]
    fn the_built_in_tiers_are_these() {
        use crate::bot::effort::EffortLevel as L;
        use crate::bot::job_tier::JobTier;
        use crate::config::DispatcherKind as K;
        use TierModel::Keep;
        for kind in K::ALL {
            let (light, levels) = match kind {
                K::Claude => ("sonnet", Some([L::L2, L::L3, L::L5])),
                K::Codex | K::CodexAppServer => ("gpt-6-luna", Some([L::L2, L::L3, L::L5])),
                K::Gemini => ("gemini-3.5-flash", None),
            };
            let models = [TierModel::Pinned(light.into()), Keep, Keep];
            for (i, tier) in JobTier::ALL.iter().enumerate() {
                let plan = built_in(*kind, *tier);
                assert_eq!(plan.model, models[i], "{kind:?} {tier:?}");
                match levels {
                    Some(levels) => assert_eq!(plan.effort, TierEffort::Level(levels[i]), "{kind:?} {tier:?}"),
                    None => assert!(matches!(plan.effort, TierEffort::NotApplicable(_)), "{kind:?} {tier:?}"),
                }
            }
        }
    }

    #[test]
    fn tier_models_are_in_the_catalog() {
        use crate::bot::job_tier::JobTier;
        for kind in crate::config::DispatcherKind::ALL {
            for tier in JobTier::ALL {
                if let TierModel::Pinned(id) = built_in(*kind, *tier).model {
                    assert!(
                        crate::bot::model_catalog::model_ids(*kind).contains(&id.as_str()),
                        "{kind:?} {tier:?} pins {id:?}, which is not in its catalog"
                    );
                }
            }
        }
    }

    #[test]
    fn effort_rises_with_the_tier_wherever_there_is_a_knob() {
        use crate::bot::job_tier::JobTier;
        for kind in crate::config::DispatcherKind::ALL {
            let levels: Vec<_> = JobTier::ALL.iter().map(|t| built_in(*kind, *t).effort).collect();
            match (levels[0], levels[1], levels[2]) {
                (TierEffort::Level(a), TierEffort::Level(b), TierEffort::Level(c)) => {
                    assert!(a.as_u8() < b.as_u8() && b.as_u8() < c.as_u8(), "{kind:?}: {levels:?}");
                    assert_eq!(b, crate::bot::effort::EffortLevel::L3, "{kind:?} 中 = L3");
                }
                (TierEffort::NotApplicable(a), TierEffort::NotApplicable(b), TierEffort::NotApplicable(c)) => {
                    assert!(!a.is_empty() && !b.is_empty() && !c.is_empty());
                }
                other => panic!("{kind:?}: a vendor either has the knob or not, got {other:?}"),
            }
        }
    }

    #[test]
    fn tier_effort_agrees_with_the_turn_feature_contract() {
        // A vendor that declares no effort knob must not claim a level per
        // tier, and one that has the knob must use it.
        use crate::bot::job_tier::JobTier;
        for kind in crate::config::DispatcherKind::ALL {
            let has_knob = !matches!(Vendor::turn_features(*kind).effort_token, Support::NotApplicable(_));
            for tier in JobTier::ALL {
                let level = matches!(built_in(*kind, *tier).effort, TierEffort::Level(_));
                assert_eq!(level, has_knob, "{kind:?} {tier:?}");
            }
        }
    }

    /// What the config says replaces the table, one field at a time, for that
    /// tier of that vendor and nothing else.
    #[test]
    fn the_config_replaces_only_what_it_names() {
        use crate::bot::effort::EffortLevel as L;
        use crate::bot::job_tier::{JobTier, TierSettings};
        use crate::config::DispatcherKind as K;
        let settings: TierSettings = serde_yaml::from_str(
            "claude:\n  heavy: { model: opus }\n  light: { model: same, effort: 1 }\n\
             codex:\n  normal: { effort: 4 }\n  heavy: { model: latest, effort: 4 }\n\
             gemini:\n  heavy: { model: gemini-3.1-pro }\n",
        )
        .unwrap();
        let plan = |kind, tier| {
            let plan = Vendor::tier_plan(kind, tier, &settings);
            (plan.model, plan.effort)
        };
        let pinned = |id: &str| TierModel::Pinned(id.to_string());
        assert_eq!(plan(K::Claude, JobTier::Heavy), (pinned("opus"), TierEffort::Level(L::L5)));
        assert_eq!(plan(K::Claude, JobTier::Light), (TierModel::Keep, TierEffort::Level(L::L1)));
        assert_eq!(plan(K::Claude, JobTier::Normal), (TierModel::Keep, TierEffort::Level(L::L3)));
        for codex in [K::Codex, K::CodexAppServer] {
            assert_eq!(plan(codex, JobTier::Normal), (TierModel::Keep, TierEffort::Level(L::L4)), "{codex:?}");
            assert_eq!(plan(codex, JobTier::Heavy), (pinned("latest"), TierEffort::Level(L::L4)), "{codex:?}");
            assert_eq!(plan(codex, JobTier::Light), (pinned("gpt-6-luna"), TierEffort::Level(L::L2)), "{codex:?}");
        }
        let (model, effort) = plan(K::Gemini, JobTier::Heavy);
        assert_eq!(model, pinned("gemini-3.1-pro"));
        assert!(matches!(effort, TierEffort::NotApplicable(_)));
    }

    #[test]
    fn a_model_id_is_checked_against_the_vendor_it_is_written_for() {
        for vendor in Vendor::ALL {
            for id in ["same", "跟對話一樣", "latest"] {
                assert_eq!(vendor.check_model_id(id), Ok(()), "{vendor:?} {id}");
            }
            for id in ["", " ", "sonet", "Opus", "strongest"] {
                let why = vendor.check_model_id(id).unwrap_err();
                assert!(why.contains(vendor.key()) && why.contains("same"), "{vendor:?} {id:?}: {why}");
            }
            // Its own models pass; another vendor's never do.
            for kind in crate::config::DispatcherKind::ALL {
                for id in crate::bot::model_catalog::model_ids(*kind) {
                    assert_eq!(vendor.check_model_id(id).is_ok(), Vendor::of(*kind) == Some(*vendor), "{vendor:?} {id}");
                }
            }
        }
        // Newer than the catalog, or with the CLI's context suffix.
        for (vendor, id) in [
            (Vendor::Claude, "claude-example-9"),
            (Vendor::Claude, "opus[1m]"),
            (Vendor::Codex, "gpt-99-example"),
            (Vendor::Gemini, "gemini-99-example"),
        ] {
            assert_eq!(vendor.check_model_id(id), Ok(()), "{id}");
        }
        assert!(Vendor::Codex.check_model_id("opus[1m]").is_err());
    }
}
