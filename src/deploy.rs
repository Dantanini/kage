
/// unit 檔存在與否＝kage 是不是以「系統服務」安裝。
///
/// shell 那邊用同一個判斷（`scripts/lib/kage-service.sh`）。之所以看檔案而不是
/// 問 systemd 哪個 active：遷移途中兩邊可能都在、也可能都不在，那時 active 狀態
/// 會給出錯誤答案，unit 檔的位置才是唯一可靠的事實。
pub const SYSTEM_UNIT_PATH: &str = "/etc/systemd/system/kage.service";

/// Where the systemd cgroup lists every process kage owns.
///
/// `/deploy` restarts kage, and systemd's default `KillMode=control-group` takes
/// down the WHOLE cgroup — so anything an agent is running right now dies too.
const KAGE_CGROUP_PROCS: &str = "/sys/fs/cgroup/system.slice/kage.service/cgroup.procs";

pub fn in_flight_turns<'a>(
    procs: impl IntoIterator<Item = (&'a str, &'a [String])>,
) -> Vec<String> {
    let mut out = Vec::new();
    for (exe, args) in procs {
        let is_turn = match exe {
            "claude" => args.iter().any(|a| a == "--print"),
            // `codex exec …` is a one-shot turn; `codex … app-server` is the
            // long-lived connection that is always there.
            "codex" => args.iter().any(|a| a == "exec") && !args.iter().any(|a| a == "app-server"),
            _ => false,
        };
        if !is_turn {
            continue;
        }
        out.push(agent_name_from_args(args).unwrap_or_else(|| exe.to_string()));
    }
    out
}

/// Pull the agent name out of a dispatch's arguments.
///
/// Both dispatchers embed `You are agent "<name>"` at the top of the prompt they
/// pass, so the name is recoverable without kage having to track it separately.
/// Best-effort by design: an unrecognised shape still counts as an in-flight
/// turn, it just gets a generic label — refusing to deploy is the important part,
/// naming who is working is the courtesy.
fn agent_name_from_args(args: &[String]) -> Option<String> {
    for a in args {
        if let Some(i) = a.find("You are agent \"") {
            let rest = &a[i + "You are agent \"".len()..];
            if let Some(end) = rest.find('"') {
                return Some(rest[..end].to_string());
            }
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpcomingJob {
    pub agent: String,
    /// Minutes from now until it fires (rounded down).
    pub in_minutes: i64,
}

/// How far ahead `/deploy` looks for scheduled jobs.
///
/// A redeploy takes ~6 minutes, so anything inside this window will visibly
/// fire late. Beyond it the delay is noise.
pub const UPCOMING_WINDOW_MINUTES: i64 = 10;

/// Pick the jobs firing within [`UPCOMING_WINDOW_MINUTES`], soonest first.
///
/// Pure over `(agent, next_due)` pairs so it can be tested without a store,
/// a clock, or a schedule file. `next_due` is `None` for a disabled job or
/// one that has already fired — the caller passes whatever
/// [`crate::cron::CronStore::next_due`] returned.
pub fn upcoming_within<'a>(
    jobs: impl IntoIterator<Item = (&'a str, Option<chrono::DateTime<chrono::Utc>>)>,
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<UpcomingJob> {
    let mut out: Vec<UpcomingJob> = jobs
        .into_iter()
        .filter_map(|(agent, due)| {
            let due = due?;
            let mins = (due - now).num_minutes();
            // Negative = overdue and about to run; treat as 0 rather than
            // dropping it, otherwise a job the scheduler is already firing
            // becomes invisible at exactly the wrong moment.
            (mins <= UPCOMING_WINDOW_MINUTES).then(|| UpcomingJob {
                agent: agent.to_string(),
                in_minutes: mins.max(0),
            })
        })
        .collect();
    out.sort_by_key(|j| j.in_minutes);
    out
}

/// Everything `/deploy` needs to answer the only question the operator is
/// actually asking: **"if I press this now, do I break anything?"**
///
/// Three tiers, deliberately not collapsed into one boolean:
///
/// - `working` / `stray_processes` — **blocking**. Killed work is gone; a
///   40-minute video render has no intermediate file to resume from.
/// - `upcoming` — **informational**. The job survives the restart, it just
///   runs late.
#[derive(Debug, Clone, Default)]
pub struct PreflightReport {
    /// Agent turns in flight, longest-running first, as `(agent, minutes)`.
    pub working: Vec<(String, u64)>,
    /// Names from the cgroup scan that the turn registry did not already
    /// account for — an agent's shell-out can outlive its own turn.
    pub stray_processes: Vec<String>,
    pub draining: Vec<String>,
    /// Jobs firing within the warning window.
    pub upcoming: Vec<UpcomingJob>,
    pub collecting: Vec<(i64, usize)>,
    /// Agents with nothing in flight.
    pub idle_count: usize,
}

impl PreflightReport {
    /// Only the blocking tiers stop a deploy. An upcoming job never does.
    pub fn should_block(&self) -> bool {
        !self.working.is_empty()
            || !self.stray_processes.is_empty()
            || !self.collecting.is_empty()
    }

    /// Render the operator-facing message. Pure so it can be asserted without
    /// a live system.
    pub fn render(&self) -> String {
        let mut s = String::new();
        if self.should_block() {
            s.push_str("⏸ 先不部署\n");
        } else {
            s.push_str("✅ 起飛前檢查通過\n");
        }
        if !self.working.is_empty() {
            s.push_str("\n🔴 正在工作：\n");
            for (agent, mins) in &self.working {
                s.push_str(&format!("   {agent} — 已跑 {mins} 分鐘\n"));
            }
        }
        if !self.stray_processes.is_empty() {
            s.push_str(&format!(
                "\n🔴 kage 底下還有程序在跑：{}\n   （壓片、產圖這類沒有中繼檔，被殺就是整段重來）\n",
                self.stray_processes.join("、")
            ));
        }
        if !self.draining.is_empty() {
            s.push_str(&format!(
                "\nℹ️ 收尾中（回覆已送達，重啟安全）：{}\n",
                self.draining.join("、")
            ));
        }
        if !self.collecting.is_empty() {
            s.push_str("\n📥 有人正在用 /multimsg 收集訊息：\n");
            for (lane, count) in &self.collecting {
                s.push_str(&format!("・thread {lane}：已收 {count} 則（尚未送出）\n"));
            }
            s.push_str("重啟不會弄丟它們（存在磁碟），但會打斷正在打字的人。\n");
        }

        if !self.upcoming.is_empty() {
            s.push_str("\n🟡 即將觸發（不影響，只是會晚幾分鐘）：\n");
            for j in &self.upcoming {
                s.push_str(&format!("   {} — 再 {} 分鐘\n", j.agent, j.in_minutes));
            }
        }
        if self.idle_count > 0 {
            s.push_str(&format!("\n⚪ 其他 {} 個 agent 閒置\n", self.idle_count));
        }
        s
    }
}

/// Read kage's cgroup and report which agent turns are running.
///
/// Returns an empty vec when the cgroup file is unreadable (a user-service
/// install, a different init) — an unknown state must not block deploys, since
/// the check is a courtesy and `/deploy` is sometimes the only way in.
pub fn agents_currently_working() -> Vec<String> {
    let Ok(pids) = std::fs::read_to_string(KAGE_CGROUP_PROCS) else {
        return Vec::new();
    };
    let mut procs: Vec<(String, Vec<String>)> = Vec::new();
    for pid in pids.split_whitespace() {
        let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        let mut parts = raw
            .split(|b| *b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned());
        let Some(argv0) = parts.next() else { continue };
        let exe = std::path::Path::new(&argv0)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or(argv0);
        procs.push((exe, parts.collect()));
    }
    in_flight_turns(procs.iter().map(|(e, a)| (e.as_str(), a.as_slice())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn repo_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    }

    pub(super) fn read_script(rel: &str) -> String {
        let p = repo_root().join(rel);
        std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("讀不到 {}: {e}", p.display()))
    }

    /// 會控制 kage 服務的腳本。每一支都必須走共用偵測，不可以自己寫死 scope。
    const SERVICE_CONTROL_SCRIPTS: &[&str] = &[
        "scripts/restart.sh",
        "scripts/restart-kage.sh",
        "scripts/redeploy-ubuntu.sh",
        "scripts/deploy-from-develop.sh",
    ];

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_preflight_report_is_actually_fed_by_the_cron_store() {
        let src = include_str!("bot/teloxide_runner.rs");
        let tests_start = src.find("#[cfg(test)]").unwrap_or(src.len());
        let body = &src[..tests_start];

        assert!(
            !body.contains("upcoming: Vec::new()"),
            "the upcoming tier is hard-coded empty again — it renders and \
             tests fine while showing the operator nothing"
        );
        assert!(
            body.contains("upcoming: upcoming_jobs(services)"),
            "the report must be fed from the cron store"
        );
        assert!(
            body.contains("crate::deploy::upcoming_within"),
            "upcoming_jobs must go through the tested pure function rather \
             than reimplementing the window logic"
        );
    }

    fn t(mins: i64) -> chrono::DateTime<chrono::Utc> {
        chrono::Utc::now() + chrono::Duration::minutes(mins)
    }

    #[test]
    fn only_jobs_inside_the_window_are_reported() {
        let now = chrono::Utc::now();
        let got = upcoming_within(
            [
                ("財務", Some(t(4))),
                ("健康", Some(t(60))),   // outside — noise
                ("旅遊", Some(t(9))),    // inside
            ],
            now,
        );
        let names: Vec<&str> = got.iter().map(|j| j.agent.as_str()).collect();
        assert_eq!(names, vec!["財務", "旅遊"], "soonest first, far ones dropped");
    }

    /// A job the scheduler is already firing has a due time in the past.
    /// Dropping it would hide a job at exactly the moment it matters most.
    #[test]
    fn an_overdue_job_is_reported_as_zero_minutes_not_dropped() {
        let now = chrono::Utc::now();
        let got = upcoming_within([("財務", Some(t(-3)))], now);
        assert_eq!(got.len(), 1, "overdue job must still be reported: {got:?}");
        assert_eq!(got[0].in_minutes, 0, "clamped, not negative");
    }

    /// `next_due` returns `None` for a disabled or already-fired job — those
    /// are not upcoming and must not appear.
    #[test]
    fn a_job_with_no_next_due_is_not_upcoming() {
        assert!(upcoming_within([("財務", None)], chrono::Utc::now()).is_empty());
    }

    /// Boundary: exactly at the window edge counts as inside. A job firing in
    /// exactly 10 minutes is still worth mentioning for a ~6 minute deploy.
    #[test]
    fn the_window_edge_is_inclusive() {
        let now = chrono::Utc::now();
        // +10min minus a second of test-execution slack.
        let got = upcoming_within([("財務", Some(t(UPCOMING_WINDOW_MINUTES)))], now);
        assert_eq!(got.len(), 1, "10 分鐘整要算在內: {got:?}");
    }

    /// The tier that matters most: an upcoming job must NOT stop a deploy.
    ///
    /// Jobs are persisted in `cron/schedule.yaml` and re-read on boot, so a
    /// restart delays them (~6 min) but never loses them. Blocking on one
    /// would make `/deploy` harder to use for no safety gain — and `/deploy`
    /// is sometimes the only way in when kage itself is broken.
    #[test]
    fn an_upcoming_job_warns_but_never_blocks() {
        let r = PreflightReport {
            upcoming: vec![UpcomingJob {
                agent: "財務".into(),
                in_minutes: 4,
            }],
            idle_count: 9,
            ..Default::default()
        };
        assert!(
            !r.should_block(),
            "a scheduled job survives the restart — warning only"
        );
        let out = r.render();
        assert!(out.contains("✅ 起飛前檢查通過"), "{out}");
        assert!(out.contains("財務") && out.contains("再 4 分鐘"), "{out}");
        assert!(out.contains("🟡"), "must be shown as informational: {out}");
    }

    #[test]
    fn a_turn_in_flight_blocks_and_says_who_and_how_long() {
        let r = PreflightReport {
            working: vec![("故事編輯室".into(), 41)],
            idle_count: 9,
            ..Default::default()
        };
        assert!(r.should_block());
        let out = r.render();
        assert!(out.contains("⏸ 先不部署"), "{out}");
        assert!(out.contains("故事編輯室 — 已跑 41 分鐘"), "{out}");
    }

    /// The case that started all of this: the turn had returned but ffmpeg
    /// was still rendering inside kage's cgroup. The registry cannot see it;
    /// the cgroup scan can. Losing this tier reintroduces the original bug.
    #[test]
    fn a_stray_process_blocks_even_with_no_turn_in_flight() {
        let r = PreflightReport {
            working: Vec::new(),
            stray_processes: vec!["故事編輯室".into()],
            ..Default::default()
        };
        assert!(
            r.should_block(),
            "a child process can outlive its turn"
        );
        assert!(r.render().contains("kage 底下還有程序在跑"));
    }

    /// Nothing running and nothing imminent → the message must say so plainly
    /// rather than being empty, so the operator knows the check actually ran.
    #[test]
    fn an_all_clear_still_reports_something() {
        let r = PreflightReport {
            idle_count: 11,
            ..Default::default()
        };
        assert!(!r.should_block());
        let out = r.render();
        assert!(out.contains("✅ 起飛前檢查通過"), "{out}");
        assert!(out.contains("11 個 agent 閒置"), "{out}");
    }

    #[test]
    fn a_dispatching_agent_counts_as_in_flight() {
        let a = args(&[
            "--print",
            "--system-prompt",
            "You are agent \"故事編輯室\" in the kage…",
        ]);
        let names = in_flight_turns([("claude", a.as_slice())]);
        assert_eq!(names, vec!["故事編輯室"], "要認得出是誰在工作");
    }

    #[test]
    fn the_persistent_codex_connection_is_not_a_turn() {
        // 這條是整個檢查的關鍵。codex app-server 是 kage 的常駐連線，閒著也在，
        // 把它算成「有人在工作」的話 /deploy 就永遠不能跑了。
        let a = args(&[
            "-c",
            "sandbox_mode=danger-full-access",
            "app-server",
            "--listen",
            "stdio://",
        ]);
        assert!(in_flight_turns([("codex", a.as_slice())]).is_empty());
    }

    #[test]
    fn a_codex_exec_turn_does_count() {
        let a = args(&["exec", "--ephemeral", "You are agent \"旅遊\" in the kage…"]);
        assert_eq!(in_flight_turns([("codex", a.as_slice())]), vec!["旅遊"]);
    }

    #[test]
    fn an_unrecognised_prompt_shape_still_blocks_the_deploy() {
        // 認不出名字不是放行的理由——擋下部署才是重點，講出是誰只是禮貌。
        let a = args(&["--print", "some prompt with no agent line"]);
        assert_eq!(in_flight_turns([("claude", a.as_slice())]).len(), 1);
    }

    #[test]
    fn unrelated_processes_are_ignored() {
        // kage 的 cgroup 裡還有 node、ffmpeg、python 之類的子行程。它們是
        // agent 工作的一部分，但「有沒有人在工作」要看那個 dispatch 行程本身，
        // 否則同一輪會被重複計算成好幾個 agent。
        for (exe, a) in [
            ("node", args(&["/tmp/x/.npm-global/bin/codex"])),
            ("ffmpeg", args(&["-i", "in.mp4"])),
            ("python3", args(&["scripts/make_video.py"])),
            ("claude", args(&["--channels", "plugin:telegram"])),
        ] {
            assert!(
                in_flight_turns([(exe, a.as_slice())]).is_empty(),
                "{exe} 不該被算成一輪 agent 工作"
            );
        }
    }

    #[test]
    fn no_control_script_hardcodes_a_systemd_scope() {
        for rel in SERVICE_CONTROL_SCRIPTS {
            let body = read_script(rel);
            for (i, line) in body.lines().enumerate() {
                let code = line.split('#').next().unwrap_or("");
                assert!(
                    !code.contains("systemctl --user") && !code.contains("systemctl "),
                    "{rel}:{} 直接呼叫 systemctl。服務型態（系統/使用者）只能由 \
                     scripts/lib/kage-service.sh 決定。\n  {line}",
                    i + 1
                );
            }
        }
    }

    #[test]
    fn every_control_script_sources_the_shared_detection() {
        // 上一條只禁止寫死；這條要求真的接上共用邏輯。少了它，一支腳本可以靠
        // 「完全不控制服務」通過上一條，然後在別處悄悄退化。
        for rel in SERVICE_CONTROL_SCRIPTS {
            let body = read_script(rel);
            assert!(
                body.contains("lib/kage-service.sh"),
                "{rel} 沒有 source scripts/lib/kage-service.sh"
            );
            assert!(
                body.contains("$KAGE_SYSTEMCTL"),
                "{rel} source 了共用偵測卻沒用 $KAGE_SYSTEMCTL"
            );
        }
    }

    #[test]
    fn shared_detection_keys_off_the_unit_file_not_active_state() {
        let body = read_script("scripts/lib/kage-service.sh");
        assert!(
            body.contains(super::SYSTEM_UNIT_PATH),
            "共用偵測必須以系統 unit 檔的存在為準，且路徑要跟 Rust 端的 \
             SYSTEM_UNIT_PATH 一致（現在是 {}）",
            super::SYSTEM_UNIT_PATH
        );
        assert!(
            !body.contains("is-active"),
            "不可以用 is-active 判斷 scope：遷移途中兩邊可能都在或都不在，\
             那時 active 狀態會給出錯誤答案"
        );
    }

    /// 從 install-system-service.sh 裡把 heredoc 產生的 kage.service 內容挖出來。
    fn generated_kage_unit() -> String {
        let body = read_script("scripts/install-system-service.sh");
        let start = body
            .find("<<UNIT")
            .expect("install-system-service.sh 應該用 <<UNIT heredoc 產生 unit");
        let rest = &body[start..];
        let end = rest.find("\nUNIT\n").expect("heredoc 沒有結束標記");
        rest[..end].to_string()
    }

    #[test]
    fn generated_unit_declares_an_explicit_path_with_every_cli_dir() {
        let unit = generated_kage_unit();
        let path_line = unit
            .lines()
            .find(|l| l.trim_start().starts_with("Environment=PATH="))
            .expect("unit 必須明寫 PATH，不可以靠繼承")
            .to_string();

        // PATH 可能直接寫死，也可能指向腳本前面定義的 shell 變數（目前是
        // $SERVICE_PATH，那樣「檢查用的 PATH」和「寫進 unit 的 PATH」才會是同一個
        // 字串）。要斷言的是「unit 最後拿到的 PATH 含這些目錄」，所以跟著解一層。
        let effective = if let Some(var) = path_line
            .trim()
            .strip_prefix("Environment=PATH=$")
            .map(|v| v.trim().to_string())
        {
            let body = read_script("scripts/install-system-service.sh");
            body.lines()
                .find(|l| l.trim_start().starts_with(&format!("{var}=")))
                .unwrap_or_else(|| panic!("unit 的 PATH 指向 ${var}，但腳本裡找不到它的定義"))
                .to_string()
        } else {
            path_line.clone()
        };

        for dir in [".local/bin", ".npm-global/bin"] {
            assert!(
                effective.contains(dir),
                "PATH 少了 {dir}：claude 在 ~/.local/bin，codex 和 gemini 在 \
                 ~/.npm-global/bin。少任何一個，對應的 agent 就會 spawn 失敗。\n  {effective}"
            );
        }
    }

    #[test]
    fn preflight_check_uses_the_same_path_the_service_will_get() {
        let body = read_script("scripts/install-system-service.sh");
        assert!(
            body.contains(r#"PATH="$SERVICE_PATH" command -v"#),
            "CLI 檢查必須照服務實際會用的 $SERVICE_PATH 去找"
        );
        for (i, line) in body.lines().enumerate() {
            let code = line.split('#').next().unwrap_or("");
            assert!(
                !code.contains("bash -lc"),
                "install-system-service.sh:{} 用 login shell 找執行檔。\
                 ~/.bashrc 對非互動 shell 會提早 return，所以那樣找不到 \
                 ~/.npm-global/bin 裡的 codex 和 gemini。\n  {line}",
                i + 1
            );
        }
    }

    #[test]
    fn a_restart_always_unit_must_declare_the_supervisor_flag() {
        let unit = generated_kage_unit();
        if unit.contains("Restart=always") {
            assert!(
                unit.contains("KAGE_WATCHDOG=1"),
                "unit 設了 Restart=always（systemd 會重啟它），就必須設 \
                 KAGE_WATCHDOG=1 告訴 kage 不要自己生替身，否則 /restart 會產生兩個 daemon"
            );
        }
    }

    #[test]
    fn generated_unit_keeps_the_memory_guardrails() {
        let unit = generated_kage_unit();
        for (needle, why) in [
            (
                "OOMPolicy=continue",
                "預設的 stop 會讓整個 unit 陪一個肥子行程一起死",
            ),
            (
                "MemoryMax=",
                "沒有上限＝允許 kage 一個人把整台機器逼進全域 OOM",
            ),
            (
                "ManagedOOMPreference=avoid",
                "systemd-oomd 真要殺人時 kage 應該排最後",
            ),
        ] {
            assert!(unit.contains(needle), "unit 少了 {needle}：{why}");
        }
    }

    #[test]
    fn installer_stops_both_scopes_so_it_can_be_re_run() {
        // 安裝腳本一定會被重跑（改了 unit 或 polkit 規則之後）。原本它只停使用者
        // 服務，第二次執行時跑著的已經是系統服務，於是被自己的雙實例檢查擋下來。
        let body = read_script("scripts/install-system-service.sh");
        assert!(
            body.contains("systemctl --user disable --now kage.service"),
            "安裝腳本必須停掉舊的使用者服務"
        );
        assert!(
            body.contains("systemctl stop kage.service"),
            "安裝腳本也必須停掉系統服務，否則重跑時會被自己的雙實例檢查擋住"
        );
    }

    #[test]
    fn polkit_rule_covers_both_named_units_and_nothing_transient() {
        let body = read_script("scripts/install-system-service.sh");
        assert!(
            body.contains(r#"unit == "kage.service""#),
            "polkit 規則必須放行 kage.service"
        );
        assert!(
            body.contains(r#"unit == "kage-deploy.service""#),
            "polkit 規則必須放行部署用的具名 unit"
        );
        assert!(
            !body.contains("kage-deploy-["),
            "不可以用樣式比對臨時 unit：建立臨時 unit 時 polkit 拿不到 unit 名，\
             規則永遠比不到，會靜靜掉進人工授權然後超時"
        );
    }

    #[test]
    fn installer_creates_the_named_deploy_unit() {
        let body = read_script("scripts/install-system-service.sh");
        assert!(
            body.contains("/etc/systemd/system/kage-deploy.service"),
            "安裝腳本必須建立部署用的具名 unit"
        );
        // 沒有 [Install] 就不會開機自啟——它只該在被叫的時候跑一次。
        let unit = {
            let s = body
                .find("<<DEPLOYUNIT")
                .expect("找不到 DEPLOYUNIT heredoc");
            let rest = &body[s..];
            let e = rest.find("\nDEPLOYUNIT\n").expect("heredoc 沒有結束標記");
            rest[..e].to_string()
        };
        assert!(unit.contains("Type=oneshot"), "部署 unit 應該是 oneshot");
        assert!(
            !unit.contains("[Install]"),
            "部署 unit 不可以有 [Install]，否則會變成開機自啟"
        );
        assert!(
            unit.contains("EnvironmentFile=-"),
            "回報對象要從 env 檔讀，前面的 `-` 讓手動執行（沒有那個檔案）不算失敗"
        );
        // cargo 的 LTO 連結階段動輒好幾分鐘，systemd 預設 90 秒會把它砍在半路。
        assert!(
            unit.contains("TimeoutStartSec="),
            "build 會跑很久，必須放寬啟動逾時"
        );
        assert!(unit.contains("MemoryMax="), "部署行程要有自己的記憶體上限");
    }

    // ── 一組 token 只能有一個消費者 ──────────────────────────────────────

    #[test]
    fn channel_service_refuses_to_start_beside_another_consumer() {
        let body = read_script("scripts/install-claude-channel.sh");
        let pre = body
            .lines()
            .find(|l| l.trim_start().starts_with("ExecStartPre="))
            .unwrap_or_else(|| {
                panic!(
                    "channel 服務必須在啟動前確認沒有別的消費者。ExecStartPre 失敗時 \
                     systemd 不會啟動 unit——寧可不起來，也不要擠掉現有的那條"
                )
            })
            .to_string();

        // 腳本路徑放在 $GUARD 變數裡，所以要跟著解一層才知道它指到哪。
        // （第一版測試在這裡就錯過：直接找字面上的 assert-single-consumer，
        // 而 ExecStartPre 那行只有 $GUARD。跟 PATH 抽成 $SERVICE_PATH 是同一個
        // 陷阱——斷言要對「最後生效的值」，不是對「原始碼長相」。）
        assert!(
            pre.contains("$GUARD"),
            "ExecStartPre 應該呼叫 $GUARD：\n  {pre}"
        );
        let guard_def = body
            .lines()
            .find(|l| l.trim_start().starts_with("GUARD="))
            .expect("腳本要定義 GUARD=");
        assert!(
            guard_def.contains("assert-single-consumer.sh"),
            "$GUARD 必須指向單一消費者守衛：\n  {guard_def}"
        );

        // 光有 ExecStartPre 不夠——參數順序錯了守衛就永遠 match 不到任何東西，
        // 於是一路放行，看起來有防護實際上沒有。這個 bug 真的發生過：守衛改成
        // <執行檔> <參數片段> <名稱> 三段介面之後，unit 裡還留著舊的
        // `"claude --channels"` 一整串當第一個參數，等於在找一個名叫
        // "claude --channels" 的執行檔，永遠找不到 → 永遠放行。
        let guard_src = read_script("scripts/lib/assert-single-consumer.sh");
        assert!(
            guard_src.contains(r#"EXE="${1:"#) && guard_src.contains(r#"NEEDLE="${2:"#),
            "守衛的介面是 $1=執行檔名、$2=參數片段；改介面就要同步改這裡的斷言"
        );
        let args: Vec<&str> = pre
            .split_once("$GUARD")
            .map(|(_, rest)| rest.split_whitespace().collect())
            .unwrap_or_default();
        assert_eq!(
            args.first().copied(),
            Some("claude"),
            "守衛的第一個參數必須是執行檔名 `claude`（不是整條命令列），\
             否則它會去找一個叫那串字的執行檔，永遠找不到 → 永遠放行。\n  {pre}"
        );
        assert_eq!(
            args.get(1).copied(),
            Some("--channels"),
            "守衛的第二個參數必須是 `--channels`，用來區分 channel session 和 \
             `claude -p` 那種不搶 token 的呼叫。\n  {pre}"
        );
    }

    #[test]
    fn single_consumer_guard_matches_the_executable_not_the_command_line() {
        // 這條鎖住守衛自己的一個真實 bug。第一版用 `pgrep -f`，結果它會抓到
        // 「命令列裡剛好提到那個字串」的 shell，包括呼叫守衛的那一行本身。
        // 實測 `pgrep -f "definitely-not-running-xyz"` 會 match 到包著它的 bash
        // ——也就是說用 pgrep 寫的守衛會永遠誤報，服務永遠起不來。
        let body = read_script("scripts/lib/assert-single-consumer.sh");
        for (i, line) in body.lines().enumerate() {
            let code = line.split('#').next().unwrap_or("");
            assert!(
                !code.contains("pgrep"),
                "assert-single-consumer.sh:{} 用了 pgrep。它會把提到該字串的 shell \
                 也算進去，讓守衛永遠誤報。要掃 /proc 並比對 argv[0] 的檔名。\n  {line}",
                i + 1
            );
        }
        assert!(
            body.contains("/proc/"),
            "守衛必須掃 /proc 才能取得真正的 argv[0]"
        );
        assert!(
            body.contains("basename"),
            "守衛必須比對 argv[0] 的檔名，否則 `bash -c '... claude --channels ...'` \
             會被誤認成 claude 本人"
        );
    }

    #[test]
    fn channel_service_caps_its_own_memory() {
        let body = read_script("scripts/install-claude-channel.sh");
        assert!(
            body.contains("MemoryMax="),
            "channel 服務必須有自己的記憶體上限"
        );
    }

    #[test]
    fn collecting_messages_blocks_a_restart() {
        let r = PreflightReport {
            working: vec![],
            stray_processes: vec![],
            draining: vec![],
            upcoming: vec![],
            collecting: vec![(3, 7)],
            idle_count: 9,
        };
        assert!(r.should_block(), "有人打到一半就不該直接重啟");
        let out = r.render();
        assert!(out.contains('7'), "要說清楚收了幾則: {out}");
        assert!(out.contains("不會弄丟"), "也要說明訊息不會消失: {out}");
    }

    #[test]
    fn nothing_collecting_does_not_block_on_its_own() {
        let r = PreflightReport {
            working: vec![],
            stray_processes: vec![],
            draining: vec![],
            upcoming: vec![],
            collecting: vec![],
            idle_count: 9,
        };
        assert!(!r.should_block());
    }

    #[test]
    fn a_blocked_deploy_offers_a_way_through() {
        let src = include_str!("bot/teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        assert!(
            body.contains(r#"InlineKeyboardButton::callback("⚠️ 仍要部署", "dep_force")"#),
            "擋下來的訊息要附強制執行的按鈕"
        );
        assert!(
            body.contains(r#"if data == "dep_force""#),
            "按鈕要有對應的處理，否則按下去沒反應"
        );
        assert!(
            body.contains("if !is_owner(chat_id, user_id, &services)"),
            "強制部署會重啟全家在用的服務，必須限 owner"
        );
    }
}

#[cfg(test)]
mod pull_failure_tells_you_why {
    use super::tests::read_script;

    #[test]
    fn a_failed_pull_reports_the_state_that_caused_it() {
        let s = read_script("scripts/deploy-from-develop.sh");
        let at = s
            .find("git pull --ff-only")
            .expect("the deploy must still pull");
        let rest = &s[at..];
        let end = rest.find("cargo build").unwrap_or(rest.len());
        let branch = &rest[..end];

        for (needle, why) in [
            ("git status --porcelain", "要說出是哪個檔案髒了"),
            ("rev-list --count HEAD..origin/develop", "要說出落後幾個 commit"),
            ("rev-parse --abbrev-ref HEAD", "要說出現在在哪個分支"),
        ] {
            assert!(
                branch.contains(needle),
                "pull 失敗時沒有收集狀態（缺 {needle}）—— {why}"
            );
        }
        assert!(
            branch.contains("Cargo.lock"),
            "Cargo.lock 是 build 產物，它擋住部署是最常見的一種，要直接給出解法"
        );
        assert!(
            branch.contains("checkout -- Cargo.lock"),
            "只說哪裡卡住還不夠 —— 要給他能直接貼上去的那一行"
        );
    }

    /// The notice still has to reach Telegram, not just the log.
    #[test]
    fn the_reason_is_sent_not_only_logged() {
        let s = read_script("scripts/deploy-from-develop.sh");
        let at = s.find("git pull --ff-only").expect("checked above");
        let rest = &s[at..];
        let end = rest.find("cargo build").unwrap_or(rest.len());
        assert!(
            rest[..end].contains("tg_notify \"$MSG\""),
            "收集了狀態卻只寫進 deploy.log，等於沒做"
        );
    }
}

#[cfg(test)]
mod draining_tier_tests {
    use super::*;

    #[test]
    fn a_draining_turn_reports_but_never_blocks() {
        let r = PreflightReport {
            draining: vec!["故事編輯室".into()],
            idle_count: 9,
            ..Default::default()
        };
        assert!(!r.should_block(), "a delivered turn's teardown must not block deploys");
        let out = r.render();
        assert!(out.contains("✅ 起飛前檢查通過"), "{out}");
        assert!(out.contains("收尾中") && out.contains("故事編輯室"), "{out}");
        assert!(out.contains("重啟安全"), "{out}");
    }

    #[test]
    fn the_runner_routes_unregistered_turns_to_draining() {
        let src = include_str!("bot/teloxide_runner.rs");
        let body = &src[..src.find("#[cfg(test)]").unwrap_or(src.len())];
        assert!(
            body.contains("let unregistered_model_turns"),
            "the drain partition is gone from the runner"
        );
        assert!(
            body.contains("draining: unregistered_model_turns"),
            "unregistered turns must feed the informational tier"
        );
    }
    #[test]
    fn the_version_gate_wants_a_new_fragment_and_picks_by_number() {
        fn code(src: &str) -> String {
            src.lines()
                .filter(|l| !l.trim_start().starts_with('#'))
                .collect::<Vec<_>>()
                .join("\n")
        }
        let gate = code(include_str!("../scripts/check_version_bump.sh"));
        let lib = code(include_str!("../scripts/lib/versions.sh"));
        assert!(
            gate.contains("--diff-filter=A") && gate.contains("max_version_at_ref"),
            "check_version_bump.sh 沒有在找新增的碎片、或沒跟 base 的最大版號比"
        );
        assert!(
            lib.contains("sort -V | tail -1"),
            "lib/versions.sh 沒有用版號大小取最大"
        );
        let bets_on_position = lib
            .lines()
            .chain(gate.lines())
            .filter(|l| l.contains("CHANGELOG.md"))
            .any(|l| l.contains("grep -m1") || (l.contains("tail -1") && !l.contains("sort")));
        assert!(!bets_on_position, "版號閘門又回去賭 CHANGELOG 的位置了");
    }

}

#[cfg(test)]
mod built_version_matches_the_checkout {
    use super::tests::read_script;

    fn script_body() -> String {
        // 剝掉註解行：守衛要打在指令上，不是打在說明文字上。
        read_script("scripts/deploy-from-develop.sh")
            .lines()
            .filter(|l| !l.trim_start().starts_with('#'))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn build_at(s: &str) -> usize {
        let needle = ["cargo build", " --release"].concat();
        s.find(&needle).expect("deploy 還是要編 release")
    }

    /// cargo 只拿「這份 checkout」的檔案 mtime 判斷 build.rs 要不要重跑；別的
    /// 資料夾剛跑過，這裡的檔案都比它舊 → 沿用。建置前碰一下 build.rs 就一定重跑。
    #[test]
    fn the_build_script_is_forced_to_rerun_before_the_release_build() {
        let s = script_body();
        let touch = s
            .find(&["touch", " build.rs"].concat())
            .expect("deploy 沒有在建置前讓 build.rs 重跑——版號可能是別的資料夾算的");
        assert!(touch < build_at(&s), "touch build.rs 要在 cargo build 之前");
    }

    /// 建置後、重啟前比對；不一致就停，而且要送到 TG，不只寫 log。
    #[test]
    fn the_built_version_is_checked_between_build_and_restart() {
        let s = script_body();
        let build = build_at(&s);
        let check = s
            .find(&["check_built", "_version.sh"].concat())
            .expect("deploy 建置後沒有核對版號");
        let restart = s
            .find(&["$KAGE_SYSTEMCTL", " restart kage"].concat())
            .expect("deploy 還是要重啟");
        assert!(build < check && check < restart, "順序必須是 建置 → 核對 → 重啟");
        let between = &s[check..restart];
        assert!(between.contains("exit 1"), "版號不一致必須停下、不重啟");
        assert!(between.contains("tg_notify"), "只寫進 deploy.log 等於沒人看見");
    }
}
