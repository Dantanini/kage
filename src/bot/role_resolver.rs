//! Resolve a Telegram (chat_id, user_id) pair to a role name (defined in
//! `config.roles`).
//!
//! The router and reviewer both work in terms of role names, never raw IDs —
//! this module is the only place that crosses that boundary.
//!
//! **Forum supergroup multi-user**: in a forum supergroup every member shares
//! the same negative `chat_id`; the only way to tell users apart is the
//! per-message `user_id` (`msg.from.id`). The resolver runs two passes:
//!
//!   1. **Exact match**: a `RoleSpec` whose `chat_id` AND `user_id` both
//!      equal the inbound message. Wins immediately if present.
//!   2. **Catch-all**: a `RoleSpec` whose `chat_id` matches and whose
//!      `user_id` is `None`. Used for DMs (one user per chat) or as an
//!      "anyone in this group who isn't named explicitly" fallback.
//!
//! No match → `Unknown` (bot must refuse).

use std::collections::HashMap;

use crate::config::RoleSpec;

/// Outcome of a role lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoleResolution {
    /// Found a role for this (chat_id, user_id) pair.
    Known {
        /// Role name (key from `config.roles`).
        name: String,
        /// Whether the role has full access.
        full_access: bool,
    },
    /// (chat_id, user_id) has no matching role — bot must refuse.
    Unknown,
}

/// Resolve `(chat_id, user_id)` against the `roles` map.
///
/// `user_id` is `None` when the inbound message has no `from` field
/// (extremely rare on user-sent messages — channel posts can lack one).
/// In that case only catch-all entries (`user_id: None` in RoleSpec) match.
pub fn resolve_role(
    chat_id: i64,
    user_id: Option<i64>,
    roles: &HashMap<String, RoleSpec>,
) -> RoleResolution {
    // Pass 1: exact match (chat_id AND user_id both specified and equal).
    if let Some(uid) = user_id {
        for (name, spec) in roles {
            if spec.chat_id == chat_id && spec.user_id == Some(uid) {
                return RoleResolution::Known {
                    name: name.clone(),
                    full_access: spec.full_access,
                };
            }
        }
    }

    // Pass 2: catch-all match (chat_id matches, RoleSpec.user_id is None).
    for (name, spec) in roles {
        if spec.chat_id == chat_id && spec.user_id.is_none() {
            return RoleResolution::Known {
                name: name.clone(),
                full_access: spec.full_access,
            };
        }
    }

    RoleResolution::Unknown
}

pub fn is_registered_user(
    chat_id: i64,
    user_id: Option<i64>,
    roles: &HashMap<String, RoleSpec>,
) -> bool {
    !matches!(resolve_role(chat_id, user_id, roles), RoleResolution::Unknown)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn role(chat_id: i64, full_access: bool) -> RoleSpec {
        RoleSpec {
            chat_id,
            user_id: None,
            full_access,
            scope: vec![],
            ..Default::default()
        }
    }

    fn role_with_user(chat_id: i64, user_id: i64, full_access: bool) -> RoleSpec {
        RoleSpec {
            chat_id,
            user_id: Some(user_id),
            full_access,
            scope: vec![],
            ..Default::default()
        }
    }

    fn map(entries: Vec<(&str, RoleSpec)>) -> HashMap<String, RoleSpec> {
        entries.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
    }

    #[test]
    fn dm_known_chat_returns_role_name() {
        // DM: chat_id == user_id, RoleSpec has user_id == None (catch-all).
        let roles = map(vec![
            ("owner", role(100000001, true)),
            ("partner", role(100000002, false)),
        ]);
        let r = resolve_role(100000001, Some(100000001), &roles);
        assert_eq!(
            r,
            RoleResolution::Known {
                name: "owner".into(),
                full_access: true,
            }
        );
    }

    #[test]
    fn supergroup_distinguishes_users_by_user_id() {
        // Forum supergroup: chat_id is shared (negative), user_id distinguishes.
        let group_id = -1001234567890i64;
        let roles = map(vec![
            ("owner", role_with_user(group_id, 100000001, true)),
            ("partner", role_with_user(group_id, 100000002, false)),
        ]);

        // Owner's message in the supergroup
        let r = resolve_role(group_id, Some(100000001), &roles);
        assert_eq!(
            r,
            RoleResolution::Known {
                name: "owner".into(),
                full_access: true,
            }
        );

        // Partner's message in the same supergroup
        let r = resolve_role(group_id, Some(100000002), &roles);
        assert_eq!(
            r,
            RoleResolution::Known {
                name: "partner".into(),
                full_access: false,
            }
        );
    }

    #[test]
    fn supergroup_unknown_user_falls_through_to_unknown() {
        let group_id = -1001234567890i64;
        let roles = map(vec![
            ("owner", role_with_user(group_id, 100000001, true)),
        ]);
        // Some random uninvited user_id in the same chat
        let r = resolve_role(group_id, Some(99999), &roles);
        assert_eq!(r, RoleResolution::Unknown);
    }

    #[test]
    fn supergroup_with_catchall_role() {
        // Useful for "treat any unidentified group member as guest" pattern.
        let group_id = -1001234567890i64;
        let roles = map(vec![
            ("owner", role_with_user(group_id, 100000001, true)),
            ("guest", role(group_id, false)), // user_id None = catch-all
        ]);

        // Owner still wins via exact match
        let r = resolve_role(group_id, Some(100000001), &roles);
        assert!(matches!(
            r,
            RoleResolution::Known { ref name, .. } if name == "owner"
        ));

        // Some random user falls through to guest
        let r = resolve_role(group_id, Some(99999), &roles);
        assert!(matches!(
            r,
            RoleResolution::Known { ref name, .. } if name == "guest"
        ));
    }

    #[test]
    fn exact_match_beats_catchall() {
        let group_id = -1001234567890i64;
        let roles = map(vec![
            ("owner", role_with_user(group_id, 100000001, true)),
            ("guest", role(group_id, false)),
        ]);
        let r = resolve_role(group_id, Some(100000001), &roles);
        match r {
            RoleResolution::Known { name, full_access } => {
                assert_eq!(name, "owner");
                assert!(full_access);
            }
            _ => panic!("expected exact match to win over catch-all"),
        }
    }

    #[test]
    fn unknown_chat_returns_unknown() {
        let roles = map(vec![("owner", role(100000001, true))]);
        assert_eq!(resolve_role(99999, Some(99999), &roles), RoleResolution::Unknown);
    }

    #[test]
    fn empty_role_map_unknown() {
        let roles = HashMap::new();
        assert_eq!(resolve_role(123, Some(123), &roles), RoleResolution::Unknown);
    }

    #[test]
    fn full_access_flag_propagates() {
        let roles = map(vec![("owner", role(1, true)), ("guest", role(2, false))]);
        match resolve_role(2, Some(2), &roles) {
            RoleResolution::Known { full_access, .. } => assert!(!full_access),
            _ => panic!(),
        }
    }

    #[test]
    fn missing_user_id_only_matches_catchall() {
        // Channel post or other message without `from` — user_id is None.
        let group_id = -1001234567890i64;
        let roles = map(vec![
            ("owner", role_with_user(group_id, 100000001, true)),
            ("any", role(group_id, false)),
        ]);
        // Only the catch-all matches when user_id is None
        let r = resolve_role(group_id, None, &roles);
        assert!(matches!(
            r,
            RoleResolution::Known { ref name, .. } if name == "any"
        ));
    }

    #[test]
    fn missing_user_id_no_catchall_returns_unknown() {
        let group_id = -1001234567890i64;
        let roles = map(vec![
            ("owner", role_with_user(group_id, 100000001, true)),
        ]);
        let r = resolve_role(group_id, None, &roles);
        assert_eq!(r, RoleResolution::Unknown);
    }


    #[test]
    fn allowlist_owner_passes() {
        let group_id = -1001234567890i64;
        let roles = map(vec![
            ("owner", role_with_user(group_id, 100000001, true)),
            ("partner", role_with_user(group_id, 100000002, false)),
        ]);
        assert!(is_registered_user(group_id, Some(100000001), &roles));
    }

    #[test]
    fn allowlist_partner_passes() {
        let group_id = -1001234567890i64;
        let roles = map(vec![
            ("owner", role_with_user(group_id, 100000001, true)),
            ("partner", role_with_user(group_id, 100000002, false)),
        ]);
        assert!(is_registered_user(group_id, Some(100000002), &roles));
    }

    #[test]
    fn allowlist_unknown_user_in_same_chat_blocked() {
        let group_id = -1001234567890i64;
        let roles = map(vec![
            ("owner", role_with_user(group_id, 100000001, true)),
            ("partner", role_with_user(group_id, 100000002, false)),
        ]);
        // Random stranger who somehow ended up in the supergroup
        assert!(!is_registered_user(group_id, Some(999_999), &roles));
    }

    #[test]
    fn allowlist_completely_unknown_chat_blocked() {
        let group_id = -1001234567890i64;
        let roles = map(vec![
            ("owner", role_with_user(group_id, 100000001, true)),
        ]);
        // Bot added to a different group → chat_id mismatch
        assert!(!is_registered_user(-1009999999999i64, Some(100000001), &roles));
    }

    #[test]
    fn allowlist_catchall_role_admits_anyone_in_chat() {
        // Forward-compat: if a deployment adds a catch-all role for the
        // group, any member in that group satisfies the gate.
        let group_id = -1001234567890i64;
        let roles = map(vec![
            ("owner", role_with_user(group_id, 100000001, true)),
            ("guest", role(group_id, false)),
        ]);
        assert!(is_registered_user(group_id, Some(7777), &roles));
    }

    #[test]
    fn allowlist_missing_user_id_no_catchall_blocked() {
        // Channel post without `from` field, no catch-all → blocked.
        let group_id = -1001234567890i64;
        let roles = map(vec![
            ("owner", role_with_user(group_id, 100000001, true)),
        ]);
        assert!(!is_registered_user(group_id, None, &roles));
    }
}
