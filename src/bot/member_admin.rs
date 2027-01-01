//! Owner-driven onboarding from a reply: no unknown user's message is sent to an LLM.
use crate::config::{Config, RoleSpec};

pub fn add_member(
    cfg: &mut Config,
    chat: i64,
    actor: i64,
    uid: i64,
    role: &str,
    thread: i64,
    username: Option<&str>,
) -> Result<String, String> {
    if chat >= 0
        || cfg.roles.get("owner").map(|r| (r.chat_id, r.user_id)) != Some((chat, Some(actor)))
    {
        return Err("只有此群組的 owner 可以登記成員".into());
    }
    if uid <= 0
        || uid == actor
        || role == "owner"
        || role.is_empty()
        || role.chars().count() > 40
        || !role
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
        || !role.chars().any(char::is_alphabetic)
        || ["yes", "no", "on", "off", "true", "false", "null"]
            .contains(&role.to_ascii_lowercase().as_str())
    {
        return Err("需要有效成員與稱呼，不能覆寫 owner".into());
    }
    let index = cfg
        .agents
        .iter()
        .position(|a| a.thread_id == thread)
        .ok_or("請在要開放的已登記話題執行")?;
    if cfg.agents[index]
        .boundary
        .cannot_share_with
        .contains(&role.to_string())
    {
        return Err("此話題明確禁止向該角色開放，請先檢查設定".into());
    }
    if let Some(existing) = cfg.roles.get(role) {
        if existing.chat_id != chat || existing.user_id != Some(uid) || existing.full_access {
            return Err("這個稱呼已綁定其他帳號或管理角色".into());
        }
    }
    if cfg
        .roles
        .iter()
        .any(|(key, r)| key != role && r.chat_id == chat && r.user_id == Some(uid))
    {
        return Err("此帳號已用其他稱呼登記".into());
    }
    // `cross_domain_unrestricted` auto-approves the supervisor's tools whoever
    // asks, and the guest start guard refuses it beside any non-owner role.
    // Writing a new member here would leave an instance that cannot restart.
    if cfg.routing.cross_domain_unrestricted && !cfg.roles.contains_key(role) {
        return Err(
            "此實例開著主 agent 跨話題免審（cross_domain_unrestricted），不能再登記新成員；請先關閉該設定"
                .into(),
        );
    }
    cfg.roles.entry(role.into()).or_insert(RoleSpec {
        chat_id: chat,
        user_id: Some(uid),
        full_access: false,
        scope: vec![],
        display_name: Some(role.into()),
        username: telegram_username(username),
    });
    let allowed = &mut cfg.agents[index].boundary.allowed_roles;
    if !allowed.iter().any(|r| r == role) {
        allowed.push(role.into());
    }
    Ok(cfg.agents[index].name.clone())
}

/// The sender's public handle, kept so a later @-mention of this member is
/// matched to the role instead of being treated as an unregistered account.
fn telegram_username(raw: Option<&str>) -> Option<String> {
    raw.filter(|u| {
        (4..=32).contains(&u.len()) && u.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
    .map(str::to_string)
}

/// Parse the owner command before mention routing. Arguments are a display role, not an ID.
pub fn parse(text: &str) -> Option<&str> {
    let text = text.trim();
    let (head, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    (head.split('@').next() == Some(crate::bot::commands::CommandId::Allow.keyword())).then_some(rest.trim())
}

/// Write only after validating the actor and exact identity. New permissions require /restart.
pub fn register(
    data: &std::path::Path,
    chat: i64,
    actor: i64,
    uid: i64,
    role: &str,
    thread: i64,
    username: Option<&str>,
) -> Result<String, String> {
    use std::io::Write;
    // Serialize concurrent /allow requests in this process. Other config editors
    // are detected immediately before replacement instead of silently overwriting them.
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _lock = LOCK.lock().map_err(|_| "成員設定鎖失敗")?;
    let path = data.join("config.yaml");
    if path.is_symlink() {
        return Err("設定檔不能是符號連結".into());
    }
    let original = std::fs::read(&path).map_err(|_| "讀取設定失敗")?;
    let mut cfg: Config = serde_yaml::from_slice(&original).map_err(|_| "設定解析失敗")?;
    if !crate::config::validate_config(&cfg).is_empty() {
        return Err("設定驗證失敗".into());
    }
    let before = cfg.clone();
    let name = add_member(&mut cfg, chat, actor, uid, role, thread, username)?;
    if !crate::config::validate_config(&cfg).is_empty() {
        return Err("成員設定驗證失敗".into());
    }
    let original_text = std::str::from_utf8(&original).map_err(|_| "設定不是 UTF-8")?;
    let bytes = patch_config(original_text, &before, &cfg, role, thread)?;
    let permissions = std::fs::metadata(&path)
        .map_err(|_| "讀取設定權限失敗")?
        .permissions();
    let mut tmp = tempfile::NamedTempFile::new_in(data).map_err(|_| "無法建立暫存設定")?;
    tmp.as_file()
        .set_permissions(permissions)
        .map_err(|_| "保留設定權限失敗")?;
    tmp.write_all(bytes.as_bytes())
        .map_err(|_| "寫入設定失敗")?;
    tmp.as_file().sync_all().map_err(|_| "同步設定失敗")?;
    if std::fs::read(&path).map_err(|_| "重讀設定失敗")? != original {
        return Err("設定已被其他操作更動，請重試".into());
    }
    tmp.persist(&path).map_err(|_| "替換設定失敗")?;
    Ok(name)
}

/// Patch only the member entry and one allowlist, preserving comments and other bytes.
fn patch_config(
    original: &str,
    before: &Config,
    after: &Config,
    role: &str,
    thread: i64,
) -> Result<String, String> {
    fn section(lines: &[String], key: &str) -> Result<(usize, usize), String> {
        let prefix = format!("{key}:");
        let start = lines
            .iter()
            .position(|l| l.starts_with(&prefix))
            .ok_or("找不到設定區塊")?;
        let tail = lines[start][prefix.len()..].trim();
        if !tail.is_empty() && !tail.starts_with('#') {
            return Err("請先將 roles／agents 展開為 YAML 區塊格式".into());
        }
        let end = (start + 1..lines.len())
            .find(|&i| {
                let l = &lines[i];
                !l.trim().is_empty()
                    && !l.starts_with(char::is_whitespace)
                    && !l.starts_with('#')
                    && !l.starts_with('-')
            })
            .unwrap_or(lines.len());
        Ok((start, end))
    }
    fn scalar(s: &str) -> Result<String, String> {
        Ok(serde_yaml::to_string(s)
            .map_err(|_| "無法編碼角色名稱")?
            .trim()
            .to_string())
    }
    fn flow_end(s: &str) -> Option<usize> {
        let mut quote = None;
        let mut escape = false;
        for (i, c) in s.char_indices() {
            if escape {
                escape = false;
                continue;
            }
            if quote == Some('"') && c == '\\' {
                escape = true;
                continue;
            }
            if let Some(q) = quote {
                if c == q {
                    quote = None;
                }
                continue;
            }
            if c == '\'' || c == '"' {
                quote = Some(c);
            } else if c == ']' {
                return Some(i);
            }
        }
        None
    }
    let mut lines: Vec<String> = original.split('\n').map(String::from).collect();
    let (start, end) = section(&lines, "agents")?;
    let indent = (start + 1..end)
        .filter(|&i| lines[i].trim_start().starts_with("- "))
        .map(|i| lines[i].len() - lines[i].trim_start().len())
        .min()
        .ok_or("找不到話題清單")?;
    let starts: Vec<usize> = (start + 1..end)
        .filter(|&i| {
            lines[i].len() - lines[i].trim_start().len() == indent
                && lines[i].trim_start().starts_with("- ")
        })
        .collect();
    let mut target = None;
    for (n, &a) in starts.iter().enumerate() {
        let b = starts.get(n + 1).copied().unwrap_or(end);
        let raw = lines[a..b]
            .iter()
            .map(|l| {
                if l.starts_with(&" ".repeat(indent)) {
                    &l[indent..]
                } else {
                    l.as_str()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let parsed: Vec<crate::config::AgentSpec> =
            serde_yaml::from_str(&raw).map_err(|_| "無法定位話題區塊")?;
        if parsed.len() == 1 && parsed[0].thread_id == thread {
            target = Some((a, b));
            break;
        }
    }
    let (a, b) = target.ok_or("找不到指定話題區塊")?;
    let wanted = after
        .agents
        .iter()
        .find(|a| a.thread_id == thread)
        .ok_or("找不到話題")?;
    let old = before
        .agents
        .iter()
        .find(|a| a.thread_id == thread)
        .ok_or("找不到原話題")?;
    if old.boundary.allowed_roles != wanted.boundary.allowed_roles {
        let fields: Vec<_> = (a..b)
            .filter(|&i| lines[i].trim_start().starts_with("allowed_roles:"))
            .collect();
        if fields.len() != 1 {
            return Err("請先將 boundary.allowed_roles 展開為獨立 YAML 欄位".into());
        }
        let i = fields[0];
        let (prefix, value) = lines[i].split_once(':').unwrap();
        let value = value.trim_start();
        if value.starts_with('[') {
            let close = flow_end(value).ok_or("無法定位權限清單結尾")?;
            let suffix = &value[close + 1..];
            if !suffix.trim().is_empty() && !suffix.trim().starts_with('#') {
                return Err("不支援此權限清單格式".into());
            }
            let values = wanted
                .boundary
                .allowed_roles
                .iter()
                .map(|r| scalar(r))
                .collect::<Result<Vec<_>, _>>()?;
            lines[i] = format!("{prefix}: [{}]{suffix}", values.join(", "));
        } else if value.is_empty() || value.starts_with('#') {
            let level = lines[i].len() - lines[i].trim_start().len();
            let end = (i + 1..b)
                .find(|&j| {
                    let t = lines[j].trim();
                    !t.is_empty()
                        && !t.starts_with('#')
                        && !t.starts_with("- ")
                        && lines[j].len() - lines[j].trim_start().len() <= level
                })
                .unwrap_or(b);
            let last = (i + 1..end)
                .filter(|&j| lines[j].trim_start().starts_with("- "))
                .last()
                .ok_or("無法定位角色清單")?;
            let padding = lines[last].len() - lines[last].trim_start().len();
            lines.insert(
                last + 1,
                format!("{}- {}", " ".repeat(padding), scalar(role)?),
            );
        } else {
            return Err("請先將權限別名展開為明確清單".into());
        }
    }
    if !before.roles.contains_key(role) {
        let (_, end) = section(&lines, "roles")?;
        let member = serde_yaml::to_string(after.roles.get(role).ok_or("找不到新成員")?)
            .map_err(|_| "無法編碼成員")?;
        let mut block = vec![format!("  {}:", scalar(role)?)];
        block.extend(member.lines().map(|l| format!("    {l}")));
        lines.splice(end..end, block);
    }
    let output = lines.join("\n");
    let parsed: Config =
        serde_yaml::from_str(&output).map_err(|_| "修改後的設定無法解析，未寫入")?;
    if serde_yaml::to_value(&parsed).map_err(|_| "驗證失敗")?
        != serde_yaml::to_value(after).map_err(|_| "驗證失敗")?
    {
        return Err("修改後的設定與預期不符，未寫入".into());
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn config() -> Config {
        serde_yaml::from_str(
            r#"
version: 1
roles:
  owner: {chat_id: -100000001, user_id: 100000001, full_access: true}
agents:
  - name: Family
    repo_path: ./agents/family
    thread_id: 4
    boundary: {allowed_roles: [owner]}
  - name: Money
    repo_path: ./agents/money
    thread_id: 5
    boundary: {allowed_roles: [owner]}
kokoro: {path: ./agents/family}
routing: {classifier_model: unused, reviewer_model: unused, fallback_agent: Family}
reviewer: {pii_patterns_file: ./reviewer/pii.yaml}
audit: {}
admin: {enabled_actions: []}
"#,
        )
        .unwrap()
    }
    #[test]
    fn owner_adds_exact_user_to_current_topic_only() {
        let mut c = config();
        assert_eq!(
            add_member(&mut c, -100000001, 100000001, 100000002, "小青", 4, None).unwrap(),
            "Family"
        );
        assert_eq!(c.roles["小青"].user_id, Some(100000002));
        assert!(!c.roles["小青"].full_access);
        assert_eq!(c.agents[0].boundary.allowed_roles, vec!["owner", "小青"]);
        assert_eq!(c.agents[1].boundary.allowed_roles, vec!["owner"]);
        add_member(&mut c, -100000001, 100000001, 100000002, "小青", 5, None).unwrap();
        assert!(c.agents[1].boundary.allowed_roles.contains(&"小青".into()));
    }
    #[test]
    fn denies_wrong_actor_group_identity_role_and_topic_without_mutation() {
        for (chat, actor, uid, role, thread) in [
            (-100000001, 100000099, 100000002, "小青", 4),
            (-100000099, 100000001, 100000002, "小青", 4),
            (-100000001, 100000001, 0, "小青", 4),
            (-100000001, 100000001, 100000001, "小青", 4),
            (-100000001, 100000001, 100000002, "owner", 4),
            (-100000001, 100000001, 100000002, "bad role", 4),
            (-100000001, 100000001, 100000002, "on", 4),
            (-100000001, 100000001, 100000002, "2026-11-11", 4),
            (-100000001, 100000001, 100000002, "小青", 99),
        ] {
            let mut c = config();
            let before = serde_yaml::to_string(&c).unwrap();
            assert!(add_member(&mut c, chat, actor, uid, role, thread, None).is_err());
            assert_eq!(before, serde_yaml::to_string(&c).unwrap());
        }
    }
    #[test]
    fn cannot_overwrite_role_or_duplicate_existing_identity() {
        let mut c = config();
        add_member(&mut c, -100000001, 100000001, 100000002, "小青", 4, None).unwrap();
        assert!(add_member(&mut c, -100000001, 100000001, 100000003, "小青", 4, None).is_err());
        assert!(add_member(&mut c, -100000001, 100000001, 100000002, "小紫", 4, None).is_err());
    }
    #[test]
    fn disk_registration_preserves_extensions_and_discovery_layout() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let mut raw = serde_yaml::to_string(&config()).unwrap();
        let mut inside = false;
        raw = raw
            .lines()
            .map(|line| {
                if inside && !line.starts_with(' ') && !line.starts_with('-') && !line.is_empty() {
                    inside = false;
                }
                let out = if inside {
                    format!("  {line}")
                } else {
                    line.to_string()
                };
                if line == "agents:" {
                    inside = true;
                }
                out
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        raw = raw.replace("roles:\n", "roles: # keep roles comment\n");
        raw.push_str("\n# keep footer comment\ncustom_extension: keep\n");
        std::fs::write(&path, &raw).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        }
        register(dir.path(), -100000001, 100000001, 100000002, "小青", 4, None).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o640
            );
        }
        assert!(saved.contains("custom_extension: keep"));
        assert!(saved.contains("roles: # keep roles comment"));
        assert!(saved.contains("\n\n# keep footer comment\n"));
        let block="  - name: New\n    repo_path: ./agents/new\n    thread_id: 6\n    boundary: {allowed_roles: [owner]}\n";
        let added = crate::bot::discover::inject_into_agents_section(&saved, block);
        let cfg: Config = serde_yaml::from_str(&added).unwrap();
        assert_eq!(cfg.agents.len(), 3);
        assert_eq!(cfg.roles["小青"].user_id, Some(100000002));
        let before = std::fs::read(&path).unwrap();
        assert!(register(dir.path(), -100000001, 100000009, 100000002, "小紫", 4, None).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
    #[test]
    fn flow_allowlist_keeps_inline_comments_and_role_order() {
        let before = config();
        let mut after = before.clone();
        add_member(&mut after, -100000001, 100000001, 100000002, "小青", 4, None).unwrap();
        let raw = serde_yaml::to_string(&before).unwrap();
        let pattern = regex::Regex::new(r"(?m)^(\s*)allowed_roles:\n\s*- owner").unwrap();
        let raw = pattern
            .replace_all(&raw, "${1}allowed_roles: [owner] # preserve-inline")
            .to_string();
        assert!(raw.contains("# preserve-inline"));
        let output = patch_config(&raw, &before, &after, "小青", 4).unwrap();
        assert!(output.contains("[owner, 小青] # preserve-inline"));
        assert!(output.find("  owner:").unwrap() < output.find("  小青:").unwrap());
    }
    #[test]
    fn unrestricted_supervisor_instances_refuse_new_members_without_mutation() {
        // That flag auto-approves the supervisor's tools whoever asks, and the
        // guest start guard refuses it beside any non-owner role: writing the
        // member would leave an instance that cannot start again.
        let mut c = config();
        add_member(&mut c, -100000001, 100000001, 100000002, "小青", 4, None).unwrap();
        c.routing.cross_domain_unrestricted = true;
        let before = serde_yaml::to_string(&c).unwrap();
        let err = add_member(&mut c, -100000001, 100000001, 100000003, "小紫", 4, None)
            .unwrap_err();
        assert!(err.contains("cross_domain_unrestricted"), "{err}");
        assert_eq!(before, serde_yaml::to_string(&c).unwrap());
        // An already-registered member can still be given another topic.
        add_member(&mut c, -100000001, 100000001, 100000002, "小青", 5, None).unwrap();
        assert!(c.agents[1].boundary.allowed_roles.contains(&"小青".into()));
    }
    #[test]
    fn disk_registration_refuses_new_members_beside_unrestricted_supervisor_tools() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let mut c = config();
        c.routing.cross_domain_unrestricted = true;
        std::fs::write(&path, serde_yaml::to_string(&c).unwrap()).unwrap();
        let before = std::fs::read(&path).unwrap();
        let err = register(dir.path(), -100000001, 100000001, 100000002, "小青", 4, None)
            .unwrap_err();
        assert!(err.contains("cross_domain_unrestricted"), "{err}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
    #[test]
    fn registration_keeps_only_a_well_formed_telegram_username() {
        let mut c = config();
        add_member(&mut c, -100000001, 100000001, 100000002, "小青", 4, Some("sample")).unwrap();
        assert_eq!(c.roles["小青"].username.as_deref(), Some("sample"));
        let long = "a".repeat(33);
        for (uid, role, bad) in [
            (100000003, "小紫", "bad name"),
            (100000004, "阿靛", ""),
            (100000005, "小黃", "x: y"),
            (100000006, "阿姨", long.as_str()),
        ] {
            add_member(&mut c, -100000001, 100000001, uid, role, 4, Some(bad)).unwrap();
            assert_eq!(c.roles[role].username, None, "{bad:?}");
        }
    }
    #[test]
    fn a_registered_username_mention_is_a_known_person_not_an_unknown_account() {
        use crate::bot::mention_detect::{analyze, MentionRouting, SeenUsernames};
        let mut c = config();
        add_member(&mut c, -100000001, 100000001, 100000002, "小青", 4, Some("sample")).unwrap();
        let text = "@sample 明天幾點到？";
        let entities = vec![teloxide::types::MessageEntity {
            kind: teloxide::types::MessageEntityKind::Mention,
            offset: 0,
            length: 7, // "@sample"
        }];
        let agents = ["Family".to_string(), "Money".to_string()];
        // People talking to each other: kage stays out of it.
        assert_eq!(
            analyze(text, &entities, &c.roles, &SeenUsernames::default(), Some("Family"), &agents, "FamilyBot"),
            MentionRouting::Skip
        );
    }
    #[test]
    fn disk_registration_writes_the_username_into_the_member_block() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let mut raw = serde_yaml::to_string(&config()).unwrap();
        let mut inside = false;
        raw = raw
            .lines()
            .map(|line| {
                if inside && !line.starts_with(' ') && !line.starts_with('-') && !line.is_empty() {
                    inside = false;
                }
                let out = if inside { format!("  {line}") } else { line.to_string() };
                if line == "agents:" {
                    inside = true;
                }
                out
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(&path, &raw).unwrap();
        register(dir.path(), -100000001, 100000001, 100000002, "小青", 4, Some("sample")).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("username: sample"), "{saved}");
        let cfg: Config = serde_yaml::from_str(&saved).unwrap();
        assert_eq!(cfg.roles["小青"].username.as_deref(), Some("sample"));
    }
}
