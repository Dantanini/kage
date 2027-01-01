
use std::collections::HashMap;

use teloxide::types::MessageEntity;

use crate::config::RoleSpec;

/// What kage should do with this inbound based on its mentions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MentionRouting {
    /// No mention or no special handling needed — pass through unchanged.
    Process,
    /// Mention includes a kage entity (agent name or bot) — pass through
    /// with the [`preamble`] prepended to the original text so the agent
    /// sees who was tagged.
    Enrich { preamble: String },
    /// All mentions point at non-kage users only — silently drop at the
    /// TG bot layer. Saves a full pipeline + LLM round-trip.
    Skip,
}

/// First line of the preamble [`analyze`] builds.
const PREAMBLE_HEADER: &str = "[Mentioned in this message]";
/// Line that closes the preamble; the member's own text starts after it.
const PREAMBLE_END: &str = "---";

/// The `@username` each registered member was last seen posting under.
///
/// `config.roles` only has a `username` where somebody typed one in; a member
/// registered by user id alone (every family member added before usernames
/// were stored) would otherwise look like a stranger when @-mentioned. Kept in
/// memory only: after a restart the member's next message fills it back in,
/// and a `username` written in the config keeps working throughout.
#[derive(Debug, Default)]
pub struct SeenUsernames {
    /// Lower-cased username → role key.
    by_username: std::sync::Mutex<HashMap<String, String>>,
}

impl SeenUsernames {
    /// Note the `@username` a message was sent under. Only a sender some role
    /// names by user id is remembered; a member has one username at a time,
    /// so the previous one (changed or removed) is dropped.
    pub fn observe(
        &self,
        roles: &HashMap<String, RoleSpec>,
        user_id: i64,
        username: Option<&str>,
    ) {
        // Same identity rule as a TextMention below: a role that names this
        // user id. The smallest key keeps it stable if two roles name one person.
        let Some(role_key) = roles
            .iter()
            .filter(|(_, r)| r.user_id == Some(user_id))
            .map(|(key, _)| key)
            .min()
        else {
            return;
        };
        let mut map = self.by_username.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, role| role != role_key);
        if let Some(name) = username.filter(|u| !u.is_empty()) {
            map.insert(name.to_ascii_lowercase(), role_key.clone());
        }
    }

    /// Role key of the member last seen posting as `username`, any case.
    pub fn role_of(&self, username: &str) -> Option<String> {
        self.by_username
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&username.to_ascii_lowercase())
            .cloned()
    }
}

/// `text` without any mention preamble kage put in front of it — what the
/// member actually wrote. A leading `/L<n>` effort prefix is kept.
///
/// Only a complete block is removed: the header line, `- …` lines, then the
/// closing line. Anything else that merely resembles one is left alone.
pub fn strip_preambles(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    // A block being read: its lines are held back until the closing line
    // proves it is one of ours; anything else puts them back untouched.
    let mut held: Option<String> = None;
    for line in text.split_inclusive('\n') {
        if let Some(block) = held.as_mut() {
            let body = line.strip_suffix('\n');
            if body == Some(PREAMBLE_END) {
                held = None;
                continue;
            }
            if body.is_some_and(|l| l.starts_with("- ")) {
                block.push_str(line);
                continue;
            }
            out.push_str(block);
            held = None;
        }
        match line
            .strip_suffix('\n')
            .and_then(|l| l.strip_suffix(PREAMBLE_HEADER))
        {
            Some(before) => {
                out.push_str(before);
                held = Some(line[before.len()..].to_string());
            }
            None => out.push_str(line),
        }
    }
    if let Some(block) = held {
        out.push_str(&block);
    }
    out
}

/// Whether `text` calls the bot by its `@username`: written out in the text,
/// or as a mention entity in any letter case, as Telegram matches usernames.
/// An agent's name alone is not a call. Always `false` when the bot's
/// username is not configured.
pub fn addresses_bot(text: &str, entities: &[MessageEntity], bot_username: &str) -> bool {
    if bot_username.is_empty() {
        return false;
    }
    text.contains(&format!("@{bot_username}"))
        || entities.iter().any(|ent| {
            matches!(ent.kind, teloxide::types::MessageEntityKind::Mention)
                && slice_text(text, ent.offset, ent.length)
                    .trim_start_matches('@')
                    .eq_ignore_ascii_case(bot_username)
        })
}

/// Analyze the text + TG entities + role table + agent name list, then
/// return the routing decision.
///
/// `seen` is what kage has learned from members' own messages
/// ([`SeenUsernames`]); it is consulted after the usernames in `roles`.
/// `current_agent_name` is the agent owning the thread this message
/// landed in (priority-1 thread → agent mapping from `config.yaml`), or
/// `None` in General / any topic no agent is bound to.
/// `all_agent_names` is every loaded agent (so "@客服" in 旅遊 thread
/// still counts as a kage mention).
/// `bot_username` is the kage TG bot's `@username` (e.g. `ExampleBot`)
/// without the leading `@`. May be empty when not configured — then bot
/// mention detection only relies on agent names.
pub fn analyze(
    text: &str,
    entities: &[MessageEntity],
    roles: &HashMap<String, RoleSpec>,
    seen: &SeenUsernames,
    current_agent_name: Option<&str>,
    all_agent_names: &[String],
    bot_username: &str,
) -> MentionRouting {
    // (2) bot @username — `@ExampleBot` in the text or as a mention entity.
    // STRONG: explicit address.
    let bot_mentioned = addresses_bot(text, entities, bot_username);
    let mut agent_named = false;
    let mut user_mentions: Vec<(String, &RoleSpec)> = Vec::new();
    let mut raw_unknown: Vec<String> = Vec::new();

    // (1) Agent name as a bare substring — WEAK. Case-sensitive substring
    // match (kage's agents are Chinese display names).
    for name in all_agent_names {
        if !name.is_empty() && text.contains(name.as_str()) {
            agent_named = true;
        }
    }

    // (3) Walk TG entities for both kinds of mentions.
    for ent in entities {
        match &ent.kind {
            teloxide::types::MessageEntityKind::Mention => {
                // `@username` in text — slice the entity range to read it.
                let mention = slice_text(text, ent.offset, ent.length);
                let uname = mention.trim_start_matches('@');
                // The bot itself is not one of the people tagged.
                // Telegram usernames are case-insensitive.
                if !bot_username.is_empty() && uname.eq_ignore_ascii_case(bot_username) {
                    continue;
                }
                // A username written in the config first, then one a member
                // was seen posting under.
                let known = roles
                    .iter()
                    .find(|(_, r)| {
                        r.username
                            .as_deref()
                            .is_some_and(|u| u.eq_ignore_ascii_case(uname))
                    })
                    .or_else(|| {
                        seen.role_of(uname)
                            .and_then(|key| roles.get_key_value(&key))
                    });
                if let Some((rk, rs)) = known {
                    user_mentions.push((rk.clone(), rs));
                } else {
                    raw_unknown.push(mention);
                }
            }
            teloxide::types::MessageEntityKind::TextMention { user } => {
                // No `@` typed — TG resolved a user picker. The User
                // struct carries the user_id directly. Look it up.
                let uid = user.id.0 as i64;
                if let Some((rk, rs)) = roles
                    .iter()
                    .find(|(_, r)| r.user_id == Some(uid))
                {
                    user_mentions.push((rk.clone(), rs));
                } else {
                    raw_unknown.push(format!("user_id={uid}"));
                }
            }
            _ => {}
        }
    }

    if bot_mentioned {
        let preamble = build_preamble(&user_mentions, &raw_unknown, current_agent_name);
        return MentionRouting::Enrich { preamble };
    }
    if !user_mentions.is_empty() {
        return MentionRouting::Skip;
    }
    if agent_named || !raw_unknown.is_empty() {
        let preamble = build_preamble(&user_mentions, &raw_unknown, current_agent_name);
        return MentionRouting::Enrich { preamble };
    }
    MentionRouting::Process
}

fn build_preamble(
    user_mentions: &[(String, &RoleSpec)],
    raw_unknown: &[String],
    current_agent_name: Option<&str>,
) -> String {
    let mut s = String::with_capacity(192);
    s.push_str(PREAMBLE_HEADER);
    s.push('\n');
    for (role_key, spec) in user_mentions {
        let display = spec
            .display_name
            .as_deref()
            .unwrap_or(role_key.as_str());
        let uid_str = spec
            .user_id
            .map(|i| format!(", user_id={i}"))
            .unwrap_or_default();
        s.push_str(&format!("- {display} (role={role_key}{uid_str})\n"));
    }
    for raw in raw_unknown {
        s.push_str(&format!("- {raw} (unknown — not in roles map)\n"));
    }
    if let Some(name) = current_agent_name {
        s.push_str(&format!("- {name} (this agent)\n"));
    }
    s.push_str(PREAMBLE_END);
    s.push('\n');
    s
}

/// The part of `text` an entity covers. Telegram counts `offset` and
/// `length` in UTF-16 code units, so an emoji before a mention takes two.
fn slice_text(text: &str, offset: usize, length: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().skip(offset).take(length).collect();
    String::from_utf16_lossy(&units)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RoleSpec;

    fn roles() -> HashMap<String, RoleSpec> {
        let mut m = HashMap::new();
        m.insert(
            "owner".into(),
            RoleSpec {
                chat_id: -1,
                user_id: Some(100000001),
                full_access: true,
                scope: vec![],
                display_name: Some("Alice".into()),
                username: Some("alice_owner".into()),
            },
        );
        m.insert(
            "partner".into(),
            RoleSpec {
                chat_id: -1,
                user_id: Some(100000002),
                full_access: false,
                scope: vec![],
                display_name: Some("Bob".into()),
                username: Some("bob_partner".into()),
            },
        );
        m
    }

    fn agents() -> Vec<String> {
        vec!["旅遊".into(), "客服".into(), "財務".into()]
    }

    #[test]
    fn only_the_bot_username_counts_as_calling_the_bot() {
        let mention = |length| {
            vec![MessageEntity { kind: teloxide::types::MessageEntityKind::Mention, offset: 0, length }]
        };
        assert!(addresses_bot("@ExampleBot 看這段", &mention(11), "ExampleBot"));
        // Telegram usernames are case-insensitive.
        assert!(addresses_bot("@examplebot 看這段", &mention(11), "ExampleBot"));
        assert!(addresses_bot("幫我看 @ExampleBot", &[], "ExampleBot"));
        assert!(!addresses_bot("@alice_owner 看這段", &mention(12), "ExampleBot"));
        // An agent's name in the text is a reference, not a call.
        assert!(!addresses_bot("旅遊 幫我看", &[], "ExampleBot"));
        assert!(!addresses_bot("@ 看這段", &mention(1), ""));
    }

    /// Telegram counts a mention's place in UTF-16 units: an emoji before it
    /// takes two, a Chinese character one.
    #[test]
    fn a_mention_after_an_emoji_is_read_at_its_place() {
        let at = |offset, length| {
            vec![MessageEntity { kind: teloxide::types::MessageEntityKind::Mention, offset, length }]
        };
        assert_eq!(slice_text("😀😀 @examplebot 幫我看", 5, 11), "@examplebot");
        assert_eq!(slice_text("請 @examplebot 幫我看", 2, 11), "@examplebot");
        assert_eq!(slice_text("@a", 5, 3), "", "a place past the end reads as nothing");
        assert!(addresses_bot("😀😀 @examplebot 幫我看", &at(5, 11), "ExampleBot"));
        // A member tagged after an emoji is still that member.
        let r = analyze("😀 @alice_owner 你看一下", &at(3, 12), &roles(), &SeenUsernames::default(), Some("旅遊"), &agents(), "ExampleBot");
        assert_eq!(r, MentionRouting::Skip);
    }

    /// `analyze` decides "the bot was called" through the one definition.
    #[test]
    fn analyze_asks_the_shared_definition_whether_the_bot_was_called() {
        let src = include_str!("mention_detect.rs").split("#[cfg(test)]").next().unwrap();
        let at = src.find("pub fn analyze(").expect("analyze");
        let body = &src[at..];
        assert!(body.contains(&format!("let bot_mentioned = {}(text, entities, bot_username);", "addresses_bot")));
        assert!(!body.contains(&format!("bot_mentioned = {};", "true")));
    }

    #[test]
    fn no_mention_processes_normally() {
        let r = analyze("好的，我等等寄", &[], &roles(), &SeenUsernames::default(), Some("旅遊"), &agents(), "ExampleBot");
        assert_eq!(r, MentionRouting::Process);
    }

    #[test]
    fn only_non_kage_username_mention_skips() {
        let text = "@alice_owner 你看一下";
        let ents = vec![MessageEntity {
            kind: teloxide::types::MessageEntityKind::Mention,
            offset: 0,
            length: 12, // "@alice_owner"
        }];
        let r = analyze(text, &ents, &roles(), &SeenUsernames::default(), Some("旅遊"), &agents(), "ExampleBot");
        assert_eq!(r, MentionRouting::Skip);
    }

    #[test]
    fn agent_name_in_text_enriches() {
        let text = "客服幫我整理今天的觀察";
        let r = analyze(text, &[], &roles(), &SeenUsernames::default(), Some("客服"), &agents(), "ExampleBot");
        match r {
            MentionRouting::Enrich { preamble } => {
                assert!(preamble.contains("客服 (this agent)"));
                assert!(preamble.contains("---\n"));
            }
            other => panic!("expected Enrich, got {other:?}"),
        }
    }

    #[test]
    fn other_agent_name_also_enriches() {
        // mention 客服 from 旅遊 thread — agent知道有 sibling mention
        let text = "我要去問客服";
        let r = analyze(text, &[], &roles(), &SeenUsernames::default(), Some("旅遊"), &agents(), "ExampleBot");
        assert!(matches!(r, MentionRouting::Enrich { .. }));
    }

    #[test]
    fn bot_username_at_mention_enriches() {
        let text = "@ExampleBot 跑一下 status";
        let ents = vec![MessageEntity {
            kind: teloxide::types::MessageEntityKind::Mention,
            offset: 0,
            length: 11,
        }];
        let r = analyze(text, &ents, &roles(), &SeenUsernames::default(), Some("旅遊"), &agents(), "ExampleBot");
        assert!(matches!(r, MentionRouting::Enrich { .. }));
    }

    #[test]
    fn person_at_mention_skips_even_when_agent_named() {
        let text = "@alice_owner 你看一下，客服幫我整理";
        let ents = vec![MessageEntity {
            kind: teloxide::types::MessageEntityKind::Mention,
            offset: 0,
            length: 12,
        }];
        let r = analyze(text, &ents, &roles(), &SeenUsernames::default(), Some("客服"), &agents(), "ExampleBot");
        assert_eq!(r, MentionRouting::Skip);
    }

    #[test]
    fn explicit_bot_mention_wins_over_person() {
        // @bot + @alice → an explicit kage address → Enrich (respond, note the
        // person), even though a person is also @-mentioned.
        let text = "@ExampleBot @alice_owner 一起看一下";
        let ents = vec![
            MessageEntity {
                kind: teloxide::types::MessageEntityKind::Mention,
                offset: 0,
                length: 11, // "@ExampleBot"
            },
            MessageEntity {
                kind: teloxide::types::MessageEntityKind::Mention,
                offset: 12,
                length: 12, // "@alice_owner"
            },
        ];
        let r = analyze(text, &ents, &roles(), &SeenUsernames::default(), Some("客服"), &agents(), "ExampleBot");
        assert!(matches!(r, MentionRouting::Enrich { .. }));
    }

    #[test]
    fn text_mention_entity_resolves_by_user_id() {
        let text = "Bob 你看";
        let ents = vec![MessageEntity {
            kind: teloxide::types::MessageEntityKind::TextMention {
                user: teloxide::types::User {
                    id: teloxide::types::UserId(100000002),
                    is_bot: false,
                    first_name: "Bob".into(),
                    last_name: None,
                    username: None,
                    language_code: None,
                    is_premium: false,
                    added_to_attachment_menu: false,
                },
            },
            offset: 0,
            length: 3,
        }];
        let r = analyze(text, &ents, &roles(), &SeenUsernames::default(), Some("旅遊"), &agents(), "ExampleBot");
        // Bob (partner role) was mentioned, no kage → skip
        assert_eq!(r, MentionRouting::Skip);
    }

    #[test]
    fn unknown_username_does_not_skip_alone() {
        // Random @someone_we_dont_know → no Skip (because we don't know
        // if it's "another human" or just a typo). Process normally.
        let text = "@strangerXYZ ok";
        let ents = vec![MessageEntity {
            kind: teloxide::types::MessageEntityKind::Mention,
            offset: 0,
            length: 12,
        }];
        let r = analyze(text, &ents, &roles(), &SeenUsernames::default(), Some("旅遊"), &agents(), "ExampleBot");
        // Unknown mentions are not enough to skip — defer to default
        // (Process). Erring toward over-responding instead of swallowing
        // real questions.
        assert!(matches!(r, MentionRouting::Enrich { .. }));
    }

    #[test]
    fn empty_bot_username_still_works_via_agent_name() {
        let text = "客服 update";
        let r = analyze(text, &[], &roles(), &SeenUsernames::default(), Some("客服"), &agents(), "");
        assert!(matches!(r, MentionRouting::Enrich { .. }));
    }
    #[test]
    fn unknown_text_mention_keeps_the_exact_id_without_bot_tag() {
        let entities=vec![MessageEntity {
            kind:teloxide::types::MessageEntityKind::TextMention { user:teloxide::types::User {
                id:teloxide::types::UserId(100000099),is_bot:false,first_name:"Dad".into(),
                last_name:None,username:None,language_code:None,is_premium:false,added_to_attachment_menu:false,
            }},offset:0,length:3,
        }];
        let result=analyze("Dad is father",&entities,&roles(),&SeenUsernames::default(),Some("Family"),&[],"FamilyBot");
        match result {
            MentionRouting::Enrich {preamble} => assert!(preamble.contains("user_id=100000099")),
            _=>panic!("identity was dropped"),
        }
    }


    fn mention(offset: usize, length: usize) -> MessageEntity {
        MessageEntity {
            kind: teloxide::types::MessageEntityKind::Mention,
            offset,
            length,
        }
    }

    /// The family instance as it is today: registered by user id, no username.
    fn roles_without_usernames() -> HashMap<String, RoleSpec> {
        let mut m = roles();
        for spec in m.values_mut() {
            spec.username = None;
        }
        m
    }

    #[test]
    fn a_member_username_matches_in_any_case() {
        // Telegram usernames are case-insensitive: @Alice_Owner is alice_owner.
        let text = "@Alice_OWNER 你看一下";
        let r = analyze(text, &[mention(0, 12)], &roles(), &SeenUsernames::default(), Some("旅遊"), &agents(), "ExampleBot");
        assert_eq!(r, MentionRouting::Skip);
    }

    #[test]
    fn the_bot_username_matches_in_any_case() {
        // Calling the bot in lower case next to a member is still calling the
        // bot — it must not be dropped as members talking to each other.
        let text = "@examplebot @alice_owner 一起看一下";
        let ents = [mention(0, 11), mention(12, 12)];
        match analyze(text, &ents, &roles(), &SeenUsernames::default(), Some("客服"), &agents(), "ExampleBot") {
            MentionRouting::Enrich { preamble } => {
                assert!(preamble.contains("Alice (role=owner"), "{preamble}");
                assert!(!preamble.contains("unknown"), "the bot is not a stranger: {preamble}");
            }
            other => panic!("expected Enrich, got {other:?}"),
        }
    }

    #[test]
    fn a_member_registered_without_a_username_is_known_once_they_have_posted() {
        let roles = roles_without_usernames();
        let seen = SeenUsernames::default();
        let text = "@bob_partner 明天幾點到？";
        let ents = [mention(0, 12)];
        // Before Bob has said anything kage cannot tell him from a stranger.
        assert!(matches!(
            analyze(text, &ents, &roles, &seen, Some("旅遊"), &agents(), "ExampleBot"),
            MentionRouting::Enrich { .. }
        ));
        seen.observe(&roles, 100000002, Some("Bob_Partner"));
        assert_eq!(seen.role_of("BOB_partner").as_deref(), Some("partner"));
        assert_eq!(
            analyze(text, &ents, &roles, &seen, Some("旅遊"), &agents(), "ExampleBot"),
            MentionRouting::Skip,
            "member @ member with no bot → ignored"
        );
    }

    #[test]
    fn a_learned_member_is_named_in_the_preamble_when_the_bot_is_called() {
        let roles = roles_without_usernames();
        let seen = SeenUsernames::default();
        seen.observe(&roles, 100000002, Some("bob_partner"));
        let text = "@ExampleBot @bob_partner 一起看一下";
        let ents = [mention(0, 11), mention(12, 12)];
        match analyze(text, &ents, &roles, &seen, Some("旅遊"), &agents(), "ExampleBot") {
            MentionRouting::Enrich { preamble } => {
                assert!(preamble.contains("- Bob (role=partner, user_id=100000002)"), "{preamble}");
                assert!(!preamble.contains("unknown"), "{preamble}");
            }
            other => panic!("expected Enrich, got {other:?}"),
        }
    }

    #[test]
    fn only_registered_senders_are_remembered() {
        let roles = roles_without_usernames();
        let seen = SeenUsernames::default();
        // Not in the roles map at all.
        seen.observe(&roles, 100000777, Some("stranger_x"));
        assert_eq!(seen.role_of("stranger_x"), None);
        // A member with no username set teaches nothing.
        seen.observe(&roles, 100000002, None);
        seen.observe(&roles, 100000002, Some(""));
        assert_eq!(seen.role_of(""), None);
        let text = "@stranger_x 你好";
        assert!(matches!(
            analyze(text, &[mention(0, 11)], &roles, &seen, Some("旅遊"), &agents(), "ExampleBot"),
            MentionRouting::Enrich { .. }
        ));
    }

    #[test]
    fn a_member_has_one_username_at_a_time() {
        let roles = roles_without_usernames();
        let seen = SeenUsernames::default();
        seen.observe(&roles, 100000002, Some("bob_old"));
        seen.observe(&roles, 100000001, Some("alice_owner"));
        seen.observe(&roles, 100000002, Some("bob_new"));
        assert_eq!(seen.role_of("bob_old"), None, "the old handle may belong to someone else now");
        assert_eq!(seen.role_of("bob_new").as_deref(), Some("partner"));
        assert_eq!(seen.role_of("alice_owner").as_deref(), Some("owner"), "other members are untouched");
        // Dropping the username altogether forgets it.
        seen.observe(&roles, 100000002, None);
        assert_eq!(seen.role_of("bob_new"), None);
        // A handle that moved to another member follows the latest sender.
        seen.observe(&roles, 100000002, Some("alice_owner"));
        assert_eq!(seen.role_of("alice_owner").as_deref(), Some("partner"));
    }

    #[test]
    fn a_username_in_the_config_wins_over_a_learned_one() {
        let roles = roles();
        let seen = SeenUsernames::default();
        // Bob once posted under the handle the config gives to Alice.
        seen.observe(&roles, 100000002, Some("alice_owner"));
        let text = "@ExampleBot @alice_owner 看一下";
        let ents = [mention(0, 11), mention(12, 12)];
        match analyze(text, &ents, &roles, &seen, Some("旅遊"), &agents(), "ExampleBot") {
            MentionRouting::Enrich { preamble } => {
                assert!(preamble.contains("role=owner"), "{preamble}");
                assert!(!preamble.contains("role=partner"), "{preamble}");
            }
            other => panic!("expected Enrich, got {other:?}"),
        }
    }

    #[test]
    fn a_stranger_goes_to_the_agent_with_the_handle_spelled_out() {
        let text = "@strangerXYZ 可以幫我們訂位嗎";
        match analyze(text, &[mention(0, 12)], &roles(), &SeenUsernames::default(), Some("旅遊"), &agents(), "ExampleBot") {
            MentionRouting::Enrich { preamble } => {
                assert!(preamble.contains("- @strangerXYZ (unknown"), "{preamble}");
            }
            other => panic!("expected Enrich, got {other:?}"),
        }
    }

    #[test]
    fn a_member_and_a_stranger_together_is_still_people_talking() {
        // The member is being addressed, so kage stays out — same as any
        // member-to-member message — unless the bot is called too.
        let text = "@alice_owner @strangerXYZ 你們約幾點";
        let ents = [mention(0, 12), mention(13, 12)];
        let r = analyze(text, &ents, &roles(), &SeenUsernames::default(), Some("旅遊"), &agents(), "ExampleBot");
        assert_eq!(r, MentionRouting::Skip);
    }

    #[test]
    fn general_has_no_this_agent_line() {
        // In General nobody is "this agent" until the router has picked one;
        // naming the fallback there tells the picked agent it is someone else.
        let text = "@strangerXYZ 你好";
        match analyze(text, &[mention(0, 12)], &roles(), &SeenUsernames::default(), None, &agents(), "ExampleBot") {
            MentionRouting::Enrich { preamble } => {
                assert!(!preamble.contains("this agent"), "{preamble}");
                assert_eq!(
                    preamble,
                    "[Mentioned in this message]\n- @strangerXYZ (unknown — not in roles map)\n---\n"
                );
            }
            other => panic!("expected Enrich, got {other:?}"),
        }
        // A bound topic still says whose topic it is.
        match analyze(text, &[mention(0, 12)], &roles(), &SeenUsernames::default(), Some("旅遊"), &agents(), "ExampleBot") {
            MentionRouting::Enrich { preamble } => {
                assert!(preamble.ends_with("- 旅遊 (this agent)\n---\n"), "{preamble}");
            }
            other => panic!("expected Enrich, got {other:?}"),
        }
    }

    // ---- strip_preambles: the router reads the member's words, not kage's ----

    fn preamble_for(text: &str, ents: &[MessageEntity], current: Option<&str>) -> String {
        match analyze(text, ents, &roles(), &SeenUsernames::default(), current, &agents(), "ExampleBot") {
            MentionRouting::Enrich { preamble } => preamble,
            other => panic!("expected Enrich, got {other:?}"),
        }
    }

    #[test]
    fn stripping_gives_back_exactly_what_the_member_wrote() {
        let text = "@strangerXYZ 可以幫我們訂位嗎\n第二行";
        for current in [None, Some("客服")] {
            let preamble = preamble_for(text, &[mention(0, 12)], current);
            assert_eq!(strip_preambles(&format!("{preamble}{text}")), text);
        }
        // An effort prefix stays where the pipeline looks for it.
        let preamble = preamble_for(text, &[mention(0, 12)], None);
        assert_eq!(strip_preambles(&format!("/L5 {preamble}{text}")), format!("/L5 {text}"));
        // A preamble with nothing after it leaves nothing.
        assert_eq!(strip_preambles(&preamble), "");
    }

    #[test]
    fn stripping_removes_every_block_in_a_merged_batch() {
        let p = preamble_for("@strangerXYZ a", &[mention(0, 12)], None);
        let merged = format!("first\n{p}second\nthird\n{p}fourth");
        assert_eq!(strip_preambles(&merged), "first\nsecond\nthird\nfourth");
    }

    #[test]
    fn stripping_leaves_text_without_a_complete_block_alone() {
        for text in [
            "",
            "plain message",
            "line one\nline two\n",
            // Header look-alikes that are not a kage block.
            "[Mentioned in this message]",
            "[Mentioned in this message]\n- someone (unknown)\n",
            "[Mentioned in this message]\n- a\nnot a list line\n---\nrest",
            "[Mentioned in this message] trailing words\n- a\n---\nrest",
            "- a\n---\nrest",
            "---\nrest",
        ] {
            assert_eq!(strip_preambles(text), text, "{text:?}");
        }
    }

    #[test]
    fn stripping_resumes_after_a_look_alike() {
        // The false start is kept verbatim and a real block after it still goes.
        let text = "[Mentioned in this message]\nnot a list\n[Mentioned in this message]\n- @x (unknown — not in roles map)\n---\nrest";
        assert_eq!(strip_preambles(text), "[Mentioned in this message]\nnot a list\nrest");
    }
}
