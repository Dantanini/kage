//! Cross-field validation beyond what serde catches.
//!
//! Catches:
//! - duplicate agent names
//! - empty roles map
//! - agent.boundary references undefined role names
//! - routing.fallback_agent references undefined agent
//! - confidence_high < confidence_medium
//! - agent.thread_id == 0 or duplicated

use std::collections::{HashMap, HashSet};

use super::schema::Config;

/// One validation problem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationError {
    /// Where the problem is (e.g. `"agents[0].boundary.allowed_roles"`).
    pub path: String,
    /// Human-readable message.
    pub message: String,
}

impl std::fmt::Display for ValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} — {}", self.path, self.message)
    }
}

/// Run all validation rules. Returns empty Vec if config is valid.
pub fn validate_config(cfg: &Config) -> Vec<ValidationError> {
    let mut errors = Vec::new();

    if cfg.roles.is_empty() {
        errors.push(ValidationError {
            path: "roles".into(),
            message: "must define at least one role".into(),
        });
    }

    // Multi-user constraint: roles sharing the same chat_id must each pin a
    // distinct user_id, with at most one catch-all (user_id None) per chat_id.
    // Without this, two roles in the same supergroup are indistinguishable
    // and resolve_role()'s ordering becomes a coin flip.
    let mut by_chat: HashMap<i64, Vec<&str>> = HashMap::new();
    for (name, spec) in &cfg.roles {
        by_chat.entry(spec.chat_id).or_default().push(name.as_str());
    }
    for (chat_id, names) in &by_chat {
        if names.len() < 2 {
            continue;
        }
        let mut catchalls: Vec<&str> = Vec::new();
        let mut user_ids: HashMap<i64, &str> = HashMap::new();
        for name in names {
            let spec = &cfg.roles[*name];
            match spec.user_id {
                None => catchalls.push(name),
                Some(uid) => {
                    if let Some(prev) = user_ids.insert(uid, name) {
                        errors.push(ValidationError {
                            path: format!("roles.{name}.user_id"),
                            message: format!(
                                "user_id {uid} duplicates role {prev:?} (both target chat_id {chat_id})",
                            ),
                        });
                    }
                }
            }
        }
        if catchalls.len() > 1 {
            errors.push(ValidationError {
                path: format!("roles (chat_id {chat_id})"),
                message: format!(
                    "multiple catch-all roles share this chat_id: {catchalls:?}. \
                     At most one role per chat_id may omit user_id.",
                ),
            });
        }
    }

    let role_names: HashSet<&str> = cfg.roles.keys().map(|s| s.as_str()).collect();
    let agent_names: HashSet<&str> = cfg.agents.iter().map(|a| a.name.as_str()).collect();

    // duplicate agent names
    if agent_names.len() < cfg.agents.len() {
        errors.push(ValidationError {
            path: "agents".into(),
            message: "agent names must be unique".into(),
        });
    }

    // thread_id uniqueness (zero is also invalid)
    let mut thread_seen: HashMap<i64, usize> = HashMap::new();

    for (i, agent) in cfg.agents.iter().enumerate() {
        if agent.name.trim().is_empty() {
            errors.push(ValidationError {
                path: format!("agents[{i}].name"),
                message: "name must not be empty".into(),
            });
        }

        if agent.thread_id == 0 {
            errors.push(ValidationError {
                path: format!("agents[{i}].thread_id"),
                message: format!(
                    "agent {:?} thread_id must be set (forum supergroup thread ID)",
                    agent.name
                ),
            });
        } else if let Some(&prev) = thread_seen.get(&agent.thread_id) {
            errors.push(ValidationError {
                path: format!("agents[{i}].thread_id"),
                message: format!(
                    "thread_id {} duplicates agents[{}]",
                    agent.thread_id, prev
                ),
            });
        } else {
            thread_seen.insert(agent.thread_id, i);
        }

        for role in &agent.boundary.allowed_roles {
            if !role_names.contains(role.as_str()) {
                errors.push(ValidationError {
                    path: format!("agents[{i}].boundary.allowed_roles"),
                    message: format!("undefined role: {role:?}"),
                });
            }
        }

        for role in &agent.boundary.cannot_share_with {
            if !role_names.contains(role.as_str()) {
                errors.push(ValidationError {
                    path: format!("agents[{i}].boundary.cannot_share_with"),
                    message: format!("undefined role: {role:?}"),
                });
            }
        }

        if agent.boundary.allowed_roles.is_empty() {
            errors.push(ValidationError {
                path: format!("agents[{i}].boundary.allowed_roles"),
                message: format!(
                    "agent {:?} has no allowed_roles — effectively disabled. Add at least one role.",
                    agent.name,
                ),
            });
        }
    }

    if !agent_names.contains(cfg.routing.fallback_agent.as_str()) {
        errors.push(ValidationError {
            path: "routing.fallback_agent".into(),
            message: format!(
                "fallback agent {:?} not defined in agents",
                cfg.routing.fallback_agent,
            ),
        });
    }

    if let Some(sup) = &cfg.routing.supervisor_agent {
        if !agent_names.contains(sup.as_str()) {
            errors.push(ValidationError {
                path: "routing.supervisor_agent".into(),
                message: format!("supervisor agent {sup:?} not defined in agents"),
            });
        }
    }

    if cfg.routing.confidence_high < cfg.routing.confidence_medium {
        errors.push(ValidationError {
            path: "routing".into(),
            message: format!(
                "confidence_high ({}) must be >= confidence_medium ({})",
                cfg.routing.confidence_high, cfg.routing.confidence_medium
            ),
        });
    }

    if !(0.0..=1.0).contains(&cfg.routing.confidence_high) {
        errors.push(ValidationError {
            path: "routing.confidence_high".into(),
            message: "must be in [0.0, 1.0]".into(),
        });
    }
    if !(0.0..=1.0).contains(&cfg.routing.confidence_medium) {
        errors.push(ValidationError {
            path: "routing.confidence_medium".into(),
            message: "must be in [0.0, 1.0]".into(),
        });
    }

    let mut calendar_names: HashSet<&str> = HashSet::new();
    for (i, cal) in cfg.calendars.iter().enumerate() {
        if cal.name.trim().is_empty() || cal.id.trim().is_empty() {
            errors.push(ValidationError {
                path: format!("calendars[{i}]"),
                message: "name and id are both required".into(),
            });
        }
        if !calendar_names.insert(cal.name.as_str()) {
            errors.push(ValidationError {
                path: format!("calendars[{i}].name"),
                message: format!("duplicate calendar name {:?}", cal.name),
            });
        }
        for (j, agent) in cal.agents.iter().enumerate() {
            if !agent_names.contains(agent.as_str()) {
                errors.push(ValidationError {
                    path: format!("calendars[{i}].agents[{j}]"),
                    message: format!("agent {agent:?} not defined in agents"),
                });
            }
        }
    }

    // Calendar check: both agents must exist, and a model override must name
    // both halves — a lone one would be silently ignored at fire time.
    if let Some(check) = &cfg.calendar_check {
        for (field, name) in [("agent", &check.agent), ("post_to", &check.post_to)] {
            if !agent_names.contains(name.as_str()) {
                errors.push(ValidationError {
                    path: format!("calendar_check.{field}"),
                    message: format!("agent {name:?} not defined in agents"),
                });
            }
        }
        if check.dispatcher.is_some() != check.model.is_some() {
            errors.push(ValidationError {
                path: "calendar_check".into(),
                message: "dispatcher and model must be set together".into(),
            });
        }
        if !(1..=5).contains(&check.effort) {
            errors.push(ValidationError {
                path: "calendar_check.effort".into(),
                message: "must be 1..=5".into(),
            });
        }
    }

    if let Some(rem) = &cfg.calendar_reminders {
        if !agent_names.contains(rem.post_to.as_str()) {
            errors.push(ValidationError {
                path: "calendar_reminders.post_to".into(),
                message: format!("agent {:?} not defined in agents", rem.post_to),
            });
        }
        if chrono::NaiveTime::parse_from_str(&rem.digest_at, "%H:%M").is_err() {
            errors.push(ValidationError {
                path: "calendar_reminders.digest_at".into(),
                message: format!("{:?} is not HH:MM", rem.digest_at),
            });
        }
        if !(1..=1440).contains(&rem.before_minutes) {
            errors.push(ValidationError {
                path: "calendar_reminders.before_minutes".into(),
                message: "must be 1..=1440".into(),
            });
        }
    }

    errors.extend(cfg.proactive.problems().into_iter().map(|(key, message)| ValidationError {
        path: format!("proactive.{key}"),
        message: message.into(),
    }));
    errors.extend(cfg.voice_call.problems(&cfg.roles).into_iter().map(|(key, message)| {
        ValidationError { path: format!("voice_call.{key}"), message }
    }));
    let other_listener = cfg.voice_call.enabled.then_some(cfg.voice_call.port);
    errors.extend(cfg.miniapp.problems(other_listener).into_iter().map(|(key, message)| {
        ValidationError { path: format!("miniapp.{key}"), message }
    }));
    errors.extend(cfg.schedule_tiers.problems().into_iter().map(|(key, message)| {
        ValidationError { path: format!("schedule_tiers.{key}"), message }
    }));
    errors
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::schema::*;
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn base_cfg() -> Config {
        let mut roles = HashMap::new();
        roles.insert(
            "owner".to_string(),
            RoleSpec {
                chat_id: 1,
                user_id: None,
                full_access: true,
                scope: vec![],
                ..Default::default()
            },
        );
        Config {
            version: 1,
            roles,
            agent_defaults: AgentDefaults::default(),
            agents: vec![AgentSpec {
                name: "finance".into(),
                repo_path: PathBuf::from("./agents/finance"),
                thread_id: 12,
                persistent_session: false,
                default_effort: 3,
                dispatcher: None,
                model: None,
                routing: AgentRouting::default(),
                boundary: BoundarySpec {
                    allowed_roles: vec!["owner".into()],
                    cannot_share_with: vec![],
                    allowed_skills: None,
                },
            }],
            kokoro: KokoroConfig {
                path: PathBuf::from("./kokoro"),
                consolidation_cron: None,
                graph_rebuild_cron: None,
                origin_field_required: true,
            },
            routing: RoutingConfig {
                classifier_model: "gpt-5-mini".into(),
                reviewer_model: "o3".into(),
                confidence_high: 0.85,
                confidence_medium: 0.60,
                fallback_agent: "finance".into(),
                supervisor_agent: None,
                cross_domain_unrestricted: false,
                debounce_seconds: 5,
            },
            reviewer: ReviewerConfig {
                pii_patterns_file: PathBuf::from("./reviewer/pii_patterns.yaml"),
                llm_review_enabled: false,
                blocking_categories: vec![],
            },
            audit: AuditConfig::default(),
            admin: AdminConfig {
                command_prefix: "/admin".into(),
                enabled_actions: vec![],
            },
            dev_agent: None,
            calendars: vec![],
            calendar_check: None,
            calendar_reminders: None,
            voice: Default::default(),
            video: Default::default(),
            proactive: Default::default(),
            voice_call: Default::default(),
            miniapp: Default::default(),
            schedule_tiers: Default::default(),
            disk_watch: Default::default(),
            merge_requests: Default::default(),
            reply_language: Default::default(),
        }
    }

    #[test]
    fn base_cfg_is_valid() {
        assert_eq!(validate_config(&base_cfg()), Vec::new());
    }

    #[test]
    fn calendars_must_name_real_agents_and_be_unique() {
        let mut cfg = base_cfg();
        cfg.calendars = vec![
            CalendarSpec {
                name: "家族".into(),
                id: "x@group.calendar.google.com".into(),
                agents: vec!["finance".into(), "nobody".into()],
                holidays: false,
            },
            CalendarSpec {
                name: "家族".into(),
                id: "y@group.calendar.google.com".into(),
                agents: vec![],
                holidays: false,
            },
            CalendarSpec {
                name: "".into(),
                id: "".into(),
                agents: vec![],
                holidays: false,
            },
        ];
        let errs = validate_config(&cfg);
        let paths: Vec<&str> = errs.iter().map(|e| e.path.as_str()).collect();
        assert!(paths.contains(&"calendars[0].agents[1]"), "{paths:?}");
        assert!(paths.contains(&"calendars[1].name"), "{paths:?}");
        assert!(paths.contains(&"calendars[2]"), "{paths:?}");
        assert!(!paths.contains(&"calendars[0].agents[0]"), "a real agent is fine: {paths:?}");

        // A well-formed calendar section adds no error.
        cfg.calendars = vec![CalendarSpec {
            name: "家族".into(),
            id: "x@group.calendar.google.com".into(),
            agents: vec!["finance".into()],
            holidays: false,
        }];
        assert_eq!(validate_config(&cfg), Vec::new());
    }

    #[test]
    fn calendar_check_names_real_agents_and_a_whole_model_override() {
        let mut cfg = base_cfg();
        cfg.calendar_check = Some(CalendarCheckSpec {
            agent: "finance".into(),
            post_to: "nobody".into(),
            dispatcher: Some(DispatcherKind::Claude),
            model: None,
            effort: 9,
        });
        let paths: Vec<String> = validate_config(&cfg).into_iter().map(|e| e.path).collect();
        assert!(paths.contains(&"calendar_check.post_to".to_string()), "{paths:?}");
        assert!(paths.contains(&"calendar_check".to_string()), "lone dispatcher: {paths:?}");
        assert!(paths.contains(&"calendar_check.effort".to_string()), "{paths:?}");
        assert!(!paths.contains(&"calendar_check.agent".to_string()), "{paths:?}");

        let spec: CalendarCheckSpec = serde_yaml::from_str(
            "agent: finance\npost_to: finance\ndispatcher: claude\nmodel: sonnet\n",
        )
        .unwrap();
        assert_eq!(spec.effort, 2, "effort defaults low");
        cfg.calendar_check = Some(spec);
        assert_eq!(validate_config(&cfg), Vec::new());
    }

    #[test]
    fn calendar_reminders_need_a_real_topic_a_time_and_a_sane_lead() {
        let mut cfg = base_cfg();
        let spec: CalendarRemindersSpec = serde_yaml::from_str("post_to: finance\n").unwrap();
        assert_eq!((spec.digest_at.as_str(), spec.before_minutes), ("21:00", 60), "defaults");
        cfg.calendar_reminders = Some(spec);
        assert_eq!(validate_config(&cfg), Vec::new());
        cfg.calendar_reminders = Some(CalendarRemindersSpec {
            post_to: "nobody".into(),
            digest_at: "9pm".into(),
            before_minutes: 0,
        });
        let paths: Vec<String> = validate_config(&cfg).into_iter().map(|e| e.path).collect();
        assert_eq!(
            paths,
            ["calendar_reminders.post_to", "calendar_reminders.digest_at", "calendar_reminders.before_minutes"]
        );
    }

    #[test]
    fn calendars_section_is_optional_in_yaml() {
        let spec: CalendarSpec =
            serde_yaml::from_str("name: 家族\nid: x@group.calendar.google.com\n").unwrap();
        assert_eq!(spec.agents, Vec::<String>::new(), "agents defaults to empty");
        let spec: CalendarSpec = serde_yaml::from_str(
            "name: 家族\nid: x@group.calendar.google.com\nagents: [總管, 小綠隊]\n",
        )
        .unwrap();
        assert_eq!(spec.agents, vec!["總管", "小綠隊"]);
    }

    #[test]
    fn empty_roles_errors() {
        let mut cfg = base_cfg();
        cfg.roles.clear();
        let errs = validate_config(&cfg);
        assert!(errs.iter().any(|e| e.path == "roles"));
    }

    #[test]
    fn agent_referencing_undefined_role_errors() {
        let mut cfg = base_cfg();
        cfg.agents[0].boundary.allowed_roles.push("ghost_role".into());
        let errs = validate_config(&cfg);
        assert!(errs.iter().any(|e| e.message.contains("ghost_role")));
    }

    #[test]
    fn cannot_share_with_undefined_role_errors() {
        let mut cfg = base_cfg();
        cfg.agents[0].boundary.cannot_share_with.push("ghost".into());
        let errs = validate_config(&cfg);
        assert!(errs.iter().any(|e| {
            e.path.contains("cannot_share_with") && e.message.contains("ghost")
        }));
    }

    #[test]
    fn agent_with_no_allowed_roles_errors() {
        let mut cfg = base_cfg();
        cfg.agents[0].boundary.allowed_roles.clear();
        let errs = validate_config(&cfg);
        assert!(errs.iter().any(|e| e.message.contains("no allowed_roles")));
    }

    #[test]
    fn fallback_agent_not_defined_errors() {
        let mut cfg = base_cfg();
        cfg.routing.fallback_agent = "ghost_agent".into();
        let errs = validate_config(&cfg);
        assert!(errs.iter().any(|e| e.path == "routing.fallback_agent"));
    }

    #[test]
    fn confidence_inverted_errors() {
        let mut cfg = base_cfg();
        cfg.routing.confidence_high = 0.5;
        cfg.routing.confidence_medium = 0.7;
        let errs = validate_config(&cfg);
        assert!(errs.iter().any(|e| e.message.contains("confidence_high")));
    }

    #[test]
    fn confidence_out_of_range_errors() {
        let mut cfg = base_cfg();
        cfg.routing.confidence_high = 1.5;
        let errs = validate_config(&cfg);
        assert!(errs.iter().any(|e| e.path == "routing.confidence_high"));
    }

    #[test]
    fn duplicate_agent_names_errors() {
        let mut cfg = base_cfg();
        let dup = cfg.agents[0].clone();
        cfg.agents.push(dup);
        let errs = validate_config(&cfg);
        assert!(errs.iter().any(|e| e.message.contains("unique")));
    }

    #[test]
    fn zero_thread_id_errors() {
        let mut cfg = base_cfg();
        cfg.agents[0].thread_id = 0;
        let errs = validate_config(&cfg);
        assert!(errs.iter().any(|e| e.path.contains("thread_id")
            && e.message.contains("must be set")));
    }

    #[test]
    fn duplicate_thread_id_errors() {
        let mut cfg = base_cfg();
        let mut dup = cfg.agents[0].clone();
        dup.name = "other".into();
        dup.thread_id = cfg.agents[0].thread_id; // same as finance
        cfg.agents.push(dup);
        let errs = validate_config(&cfg);
        assert!(errs.iter().any(|e| e.path.contains("thread_id")
            && e.message.contains("duplicates")));
    }

    #[test]
    fn supervisor_agent_missing_errors() {
        let mut cfg = base_cfg();
        cfg.routing.supervisor_agent = Some("ghost".into());
        let errs = validate_config(&cfg);
        assert!(errs.iter().any(|e| e.path == "routing.supervisor_agent"
            && e.message.contains("ghost")));
    }

    #[test]
    fn supervisor_agent_present_validates() {
        let mut cfg = base_cfg();
        cfg.routing.supervisor_agent = Some("finance".into()); // exists
        let errs = validate_config(&cfg);
        assert!(errs.is_empty());
    }

    #[test]
    fn supergroup_two_roles_with_distinct_user_ids_ok() {
        let mut cfg = base_cfg();
        let group_id = -1001234567890i64;
        cfg.roles.clear();
        cfg.roles.insert(
            "owner".into(),
            RoleSpec {
                chat_id: group_id,
                user_id: Some(100000001),
                full_access: true,
                scope: vec![],
                ..Default::default()
            },
        );
        cfg.roles.insert(
            "partner".into(),
            RoleSpec {
                chat_id: group_id,
                user_id: Some(100000002),
                full_access: false,
                scope: vec![],
                ..Default::default()
            },
        );
        cfg.agents[0].boundary.allowed_roles = vec!["owner".into()];
        let errs = validate_config(&cfg);
        assert_eq!(errs, Vec::new(), "supergroup with distinct user_ids should validate");
    }

    #[test]
    fn supergroup_duplicate_user_id_errors() {
        let mut cfg = base_cfg();
        let group_id = -1001234567890i64;
        cfg.roles.clear();
        cfg.roles.insert(
            "owner".into(),
            RoleSpec {
                chat_id: group_id,
                user_id: Some(100000001),
                full_access: true,
                scope: vec![],
                ..Default::default()
            },
        );
        cfg.roles.insert(
            "imposter".into(),
            RoleSpec {
                chat_id: group_id,
                user_id: Some(100000001), // same user_id as owner
                full_access: false,
                scope: vec![],
                ..Default::default()
            },
        );
        cfg.agents[0].boundary.allowed_roles = vec!["owner".into()];
        let errs = validate_config(&cfg);
        assert!(
            errs.iter().any(|e| e.message.contains("duplicates role")),
            "expected duplicate user_id error, got {errs:?}"
        );
    }

    #[test]
    fn supergroup_two_catchalls_errors() {
        let mut cfg = base_cfg();
        let group_id = -1001234567890i64;
        cfg.roles.clear();
        cfg.roles.insert(
            "guest_a".into(),
            RoleSpec {
                chat_id: group_id,
                user_id: None,
                full_access: false,
                scope: vec![],
                ..Default::default()
            },
        );
        cfg.roles.insert(
            "guest_b".into(),
            RoleSpec {
                chat_id: group_id,
                user_id: None,
                full_access: false,
                scope: vec![],
                ..Default::default()
            },
        );
        cfg.agents[0].boundary.allowed_roles = vec!["guest_a".into()];
        let errs = validate_config(&cfg);
        assert!(
            errs.iter().any(|e| e.message.contains("multiple catch-all")),
            "expected multiple catch-all error, got {errs:?}"
        );
    }

    #[test]
    fn supergroup_one_catchall_plus_named_users_ok() {
        let mut cfg = base_cfg();
        let group_id = -1001234567890i64;
        cfg.roles.clear();
        cfg.roles.insert(
            "owner".into(),
            RoleSpec {
                chat_id: group_id,
                user_id: Some(100000001),
                full_access: true,
                scope: vec![],
                ..Default::default()
            },
        );
        cfg.roles.insert(
            "guest".into(),
            RoleSpec {
                chat_id: group_id,
                user_id: None, // catch-all, ok with named owner
                full_access: false,
                scope: vec![],
                ..Default::default()
            },
        );
        cfg.agents[0].boundary.allowed_roles = vec!["owner".into()];
        let errs = validate_config(&cfg);
        assert_eq!(errs, Vec::new(), "owner + catch-all guest should validate");
    }

    #[test]
    fn debounce_seconds_defaults_to_five_and_zero_is_expressible() {
        let yaml = r#"
classifier_model: gpt-5-mini
reviewer_model: o3
fallback_agent: finance
"#;
        let r: RoutingConfig = serde_yaml::from_str(yaml).expect("舊 config 必須照樣讀得動");
        assert_eq!(r.debounce_seconds, 5, "凍結 spec：default 5 秒");

        let yaml_off = r#"
classifier_model: gpt-5-mini
reviewer_model: o3
fallback_agent: finance
debounce_seconds: 0
"#;
        let r: RoutingConfig = serde_yaml::from_str(yaml_off).unwrap();
        assert_eq!(r.debounce_seconds, 0, "0 = 關，要能明確寫出來");
    }

    #[test]
    fn voice_call_problems_reach_validation() {
        let mut cfg = base_cfg();
        cfg.roles.insert(
            "member".to_string(),
            RoleSpec { chat_id: 1, user_id: Some(2), full_access: false, ..Default::default() },
        );
        let paths = |cfg: &Config| validate_config(cfg).into_iter().map(|e| e.path).collect::<Vec<_>>();
        assert!(paths(&cfg).is_empty(), "沒寫 voice_call＝關，不該有錯");
        cfg.voice_call.enabled = true;
        assert_eq!(paths(&cfg), vec!["voice_call.allowed_logins"], "開了卻沒有人能打");
        cfg.voice_call.allowed_logins.insert("someone@example.com".into(), "member".into());
        assert_eq!(paths(&cfg), vec!["voice_call.allowed_logins"], "沒有 full_access 的角色不准打");
        cfg.voice_call.allowed_logins.insert("someone@example.com".into(), "owner".into());
        assert!(paths(&cfg).is_empty());
        cfg.voice_call.max_minutes = 16;
        assert_eq!(paths(&cfg), vec!["voice_call.max_minutes"], "Live 純語音一段最長 15 分");
    }

    #[test]
    fn miniapp_problems_reach_validation() {
        let mut cfg = base_cfg();
        let paths = |cfg: &Config| validate_config(cfg).into_iter().map(|e| e.path).collect::<Vec<_>>();
        assert!(paths(&cfg).is_empty(), "沒寫 miniapp＝關，不該有錯");
        cfg.miniapp.enabled = true;
        assert!(paths(&cfg).is_empty(), "預設值開起來就能用");
        cfg.miniapp.checklist_file = Some("../outside.md".into());
        assert_eq!(paths(&cfg), vec!["miniapp.checklist_file"], "清單檔不能指到主助手資料夾外面");
        cfg.miniapp.checklist_file = Some("memory/list.md".into());
        assert!(paths(&cfg).is_empty());
        // 兩個本機服務不能搶同一個埠；另一個沒開就不算。
        cfg.voice_call.port = cfg.miniapp.port;
        assert!(paths(&cfg).is_empty());
        cfg.voice_call.enabled = true;
        cfg.voice_call.allowed_logins.insert("someone@example.com".into(), "owner".into());
        assert_eq!(paths(&cfg), vec!["miniapp.port"]);
    }
}
