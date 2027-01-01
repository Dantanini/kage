use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{runtime, ConversationActivity, Kind, OpenLoop, Runtime, Source, Status, Topic};
use crate::calendar::{self, Event};
use crate::config::{schema::CalendarSpec, RoleSpec};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum EvidenceKind {
    Telegram,
    Mail,
    Calendar,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Reference {
    pub id: String,
    pub kind: EvidenceKind,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Scope {
    Telegram {
        chat_id: i64,
        thread_id: Option<i32>,
        #[serde(default)]
        reply_to: Option<i32>,
    },
    Mail,
    Calendar {
        agents: Vec<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Change {
    pub reference: Reference,
    pub text: String,
    scope: Scope,
}

// An explicit work title is usable only when it names one unambiguous case.
fn title(text: &str) -> Option<&str> {
    let (_, rest) = text.split_once('《')?;
    let (name, tail) = rest.split_once('》')?;
    let name = name.trim();
    (!name.is_empty() && !name.contains('《') && !tail.contains('《')).then_some(name)
}

impl Change {
    pub(super) fn telegram(
        source: &Source,
        at: DateTime<Utc>,
        text: &str,
        reply_to: Option<i32>,
    ) -> Self {
        Self {
            reference: Reference {
                id: format!("telegram:{}:{}", source.chat_id, source.message_id),
                kind: EvidenceKind::Telegram,
                at,
            },
            text: text.chars().take(4096).collect(),
            scope: Scope::Telegram {
                chat_id: source.chat_id,
                thread_id: source.thread_id,
                reply_to,
            },
        }
    }

    pub(super) fn mail(item: crate::mail::MailItem) -> Option<Self> {
        Some(Self {
            reference: Reference {
                id: format!("mail:{}", item.id),
                kind: EvidenceKind::Mail,
                at: DateTime::from_timestamp_millis(item.received_ms)?,
            },
            text: format!("{}: {} — {}", item.from, item.subject, item.snippet),
            scope: Scope::Mail,
        })
    }

    fn calendar(
        spec: &CalendarSpec,
        at: DateTime<Utc>,
        event: &Event,
        change: &str,
        suffix: usize,
    ) -> Self {
        let tz = crate::cron::taipei_offset();
        let event_id = event.id.as_deref().map(calendar::event_ref);
        let key = event_id.as_deref().unwrap_or("unidentified");
        Self {
            reference: Reference {
                id: format!(
                    "calendar:{}:{key}:{}:{suffix}",
                    spec.name,
                    at.timestamp_millis()
                ),
                kind: EvidenceKind::Calendar,
                at,
            },
            text: format!("{change}: {}", calendar::event_line_ref(event, &tz)),
            scope: Scope::Calendar {
                agents: spec.agents.clone(),
            },
        }
    }

    pub(super) fn visible_to(&self, item: &OpenLoop, owner_dm: Option<i64>) -> bool {
        match &self.scope {
            Scope::Telegram {
                chat_id, thread_id, ..
            } => (item.source.chat_id, item.source.thread_id) == (*chat_id, *thread_id),
            Scope::Mail => item.source.owner_asked(owner_dm),
            Scope::Calendar { agents } => agents.is_empty() || agents.contains(&item.agent),
        }
    }

    pub(super) fn matches(&self, item: &OpenLoop, owner_dm: Option<i64>) -> bool {
        self.reference.at >= item.created_at
            && self.visible_to(item, owner_dm)
            && calendar::same_thing(&item.about, &self.text)
            && self.same_case(item)
    }

    fn same_case(&self, item: &OpenLoop) -> bool {
        let Scope::Telegram { reply_to, .. } = self.scope else {
            return true;
        };
        if item.kind != Kind::Decision {
            return true;
        }
        // A forum post may implicitly reply to its topic root.
        let reply = reply_to.filter(|id| Some(*id) != item.source.thread_id);
        if reply.is_some_and(|id| id != item.source.message_id) {
            return false;
        }
        if item.about.contains('《') && self.text.contains('《') {
            return title(&item.about).is_some_and(|name| title(&self.text) == Some(name));
        }
        reply.is_some()
    }
}

impl Runtime {
    #[cfg(test)]
    pub(super) fn observe(&self, change: Change) -> std::io::Result<()> {
        let activity = match change.scope {
            Scope::Telegram {
                chat_id, thread_id, ..
            } => Some((Topic { chat_id, thread_id }, change.reference.at)),
            _ => None,
        };
        self.observe_batch(activity, vec![change])
    }

    fn observe_batch(
        &self,
        activity: Option<(Topic, DateTime<Utc>)>,
        changes: Vec<Change>,
    ) -> std::io::Result<()> {
        self.update(|state| {
            if let Some((topic, last_message)) = activity {
                let last_change_id = changes.first().map(|c| c.reference.id.clone());
                if let Some(existing) = state
                    .activity
                    .iter_mut()
                    .find(|activity| activity.topic == topic)
                {
                    if last_message >= existing.last_message {
                        existing.last_message = last_message;
                        existing.last_change_id = last_change_id;
                    }
                } else {
                    state.activity.push(ConversationActivity {
                        topic,
                        last_message,
                        swept_through: None,
                        last_change_id,
                    });
                }
            }
            // Retain text only while there is something it could answer.
            if state.loops.iter().any(|item| item.status == Status::Open) {
                for change in changes {
                    if let Some(existing) = state
                        .changes
                        .iter_mut()
                        .find(|entry| entry.reference.id == change.reference.id)
                    {
                        *existing = change;
                    } else {
                        state.changes.push(change);
                    }
                }
            }
        })
    }

    pub(crate) fn mail_since(
        &self,
        now: DateTime<Utc>,
        owner_dm: Option<i64>,
    ) -> Option<DateTime<Utc>> {
        let state = self.lock();
        state
            .loops
            .iter()
            .filter(|item| {
                item.status == Status::Open
                    && item.expires_at > now
                    && item.source.owner_asked(owner_dm)
                    && !state.receipts.contains_key(&item.dedup_key)
            })
            .map(|item| item.created_at)
            .min()
            .map(|created| state.mail_watermark.max(created))
    }
}

pub(crate) fn observe_telegram(msg: &teloxide::types::Message) {
    let Some(runtime) = runtime() else { return };
    let at = Utc::now();
    let source = Source {
        chat_id: msg.chat.id.0,
        thread_id: msg.thread_id,
        message_id: msg.id.0,
        user_id: None,
        role: String::new(),
        owner: false,
    };
    let changes = msg
        .text()
        .or_else(|| msg.caption())
        .filter(|text| !text.trim().is_empty())
        .map(|text| {
            Change::telegram(
                &source,
                msg.date,
                text,
                msg.reply_to_message().map(|reply| reply.id.0),
            )
        })
        .into_iter()
        .collect();
    if let Err(err) = runtime.observe_batch(Some((source.topic(), at)), changes) {
        tracing::warn!(target: "kage::proactive", "could not save Telegram activity: {err}");
    }
}

pub(crate) fn observe_calendar(
    spec: &CalendarSpec,
    old: &calendar::CalendarCache,
    new: &[Event],
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    now: DateTime<Utc>,
) {
    let Some(runtime) = runtime() else { return };
    let changes = calendar_changes(spec, old, new, from, to, now);
    if !changes.is_empty() {
        if let Err(err) = runtime.observe_batch(None, changes) {
            tracing::warn!(target: "kage::proactive", "could not save calendar changes: {err}");
        }
    }
}

pub(super) fn calendar_changes(
    spec: &CalendarSpec,
    old: &calendar::CalendarCache,
    new: &[Event],
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Vec<Change> {
    let (Some(old_from), Some(old_to)) = (old.window_from, old.window_to) else {
        return Vec::new();
    };
    let tz = crate::cron::taipei_offset();
    let earlier_by_id: HashMap<&str, &Event> = old
        .events
        .iter()
        .filter_map(|event| Some((event.id.as_deref()?, event)))
        .collect();
    let current_by_id: HashMap<&str, &Event> = new
        .iter()
        .filter_map(|event| Some((event.id.as_deref()?, event)))
        .collect();
    let mut changes = Vec::new();
    for event in calendar::collect_changes(&old.events, new, None) {
        if let Some(previous) = event.id.as_deref().and_then(|id| earlier_by_id.get(id)) {
            let mut change =
                Change::calendar(spec, now, &event, "Updated calendar event", changes.len());
            change.text.push_str(&format!(
                "; previously {}",
                calendar::event_line_ref(previous, &tz)
            ));
            changes.push(change);
        } else if calendar::overlaps(&event, old_from, old_to, &tz) {
            changes.push(Change::calendar(
                spec,
                now,
                &event,
                "Added calendar event",
                changes.len(),
            ));
        }
    }
    for event in &old.events {
        if calendar::overlaps(event, from, to, &tz)
            && !event
                .id
                .as_deref()
                .is_some_and(|id| current_by_id.contains_key(id))
            && !new.iter().any(|other| calendar::same_content(event, other))
        {
            changes.push(Change::calendar(
                spec,
                now,
                event,
                "Removed calendar event",
                changes.len(),
            ));
        }
    }
    changes
}

/// Use the mail digest's owner identity; DM-only deployments may identify the
/// owner by the private chat id in the existing role configuration.
pub fn owner_dm(roles: &HashMap<String, RoleSpec>) -> Option<i64> {
    crate::bot::mail_digest::owner_dm(roles).or_else(|| {
        roles
            .values()
            .find(|role| role.full_access && role.chat_id > 0)
            .map(|role| role.chat_id)
    })
}
