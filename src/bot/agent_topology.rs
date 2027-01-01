
use crate::agents::LoadedAgent;

/// Build the agent-topology block injected into the current agent's
/// system prompt at session start.
///
/// Returns an empty string when there is only one agent (no siblings
/// to mention).
pub fn format_agent_topology_block(
    current_agent: &str,
    agents: &[LoadedAgent],
    is_supervisor: bool,
) -> String {
    let siblings: Vec<&LoadedAgent> = agents
        .iter()
        .filter(|a| a.handle.name != current_agent)
        .collect();
    if siblings.is_empty() {
        return String::new();
    }

    let mut s = String::with_capacity(1_024);
    s.push_str("== Sibling agents in this workspace ==\n");
    s.push_str(
        "Each agent owns one TG forum thread and one domain. Users \
         pick which thread to write in, but they don't always pick \
         right.\n\n",
    );

    for a in &siblings {
        let name = &a.handle.name;
        let hint = sibling_hint(a);
        if hint.is_empty() {
            s.push_str(&format!("- {name}\n"));
        } else {
            s.push_str(&format!("- {name} — {hint}\n"));
        }
    }
    s.push('\n');

    if is_supervisor {
        s.push_str(
            "You are the supervisor — you may answer any question or \
             delegate freely. No refusal rule applies to you.\n\n",
        );
    } else {
        s.push_str(&format!(
            "You are {current_agent}. If the user asks something \
             clearly outside your domain (e.g. a question one of the \
             siblings above owns), DO NOT answer it directly. Instead, \
             reply briefly:\n\n  \
             「這個比較適合去 [SIBLING] thread 問，要我幫你轉一下嗎？」\n\n\
             Replace `[SIBLING]` with the matching sibling name. \
             Borderline overlap (your domain + a sibling's) is fine to \
             answer; only redirect when the question is clearly theirs.\n\n",
            current_agent = current_agent
        ));
    }

    s
}

/// One-line "this is what they do" hint for a sibling agent. Derived
/// from `routing.keywords` (most descriptive thing in config); falls
/// back to the empty string when keywords are missing.
fn sibling_hint(agent: &LoadedAgent) -> String {
    if agent.routing.keywords.is_empty() {
        return String::new();
    }
    // Truncate at ~80 chars to keep the snippet compact.
    let joined = agent.routing.keywords.join(", ");
    if joined.chars().count() <= 80 {
        joined
    } else {
        let mut take = String::new();
        let mut n = 0;
        for c in joined.chars() {
            if n >= 77 {
                break;
            }
            take.push(c);
            n += 1;
        }
        take.push_str("...");
        take
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::AgentHandle;
    use crate::config::{AgentRouting, BoundarySpec};
    use std::path::PathBuf;

    fn agent(name: &str, keywords: &[&str]) -> LoadedAgent {
        LoadedAgent {
            handle: AgentHandle {
                name: name.to_string(),
                repo_path: PathBuf::from(format!("./agents/{name}")),
            },
            boundary: BoundarySpec::default(),
            persistent_session: false,
            routing: AgentRouting {
                keywords: keywords.iter().map(|s| s.to_string()).collect(),
                llm_classifier: true,
            },
            thread_id: 1,
        }
    }

    #[test]
    fn empty_when_only_one_agent() {
        let agents = vec![agent("alone", &[])];
        assert_eq!(format_agent_topology_block("alone", &agents, false), "");
    }

    #[test]
    fn lists_siblings_with_keyword_hints() {
        let agents = vec![
            agent("旅遊", &["trip", "packing", "hotel"]),
            agent("財務", &["finance", "budget", "investment"]),
            agent("幼兒", &["baby", "sleep", "feeding"]),
        ];
        let block = format_agent_topology_block("旅遊", &agents, false);
        // Current agent omitted from the sibling list.
        assert!(!block.contains("- 旅遊 — "));
        // Other agents present with hint.
        assert!(block.contains("- 財務 — finance, budget, investment"));
        assert!(block.contains("- 幼兒 — baby, sleep, feeding"));
    }

    #[test]
    fn includes_refusal_rule_for_non_supervisor() {
        let agents = vec![
            agent("旅遊", &["trip"]),
            agent("財務", &["finance"]),
        ];
        let block = format_agent_topology_block("旅遊", &agents, false);
        assert!(block.contains("DO NOT answer it directly"));
        assert!(block.contains("[SIBLING]"));
        assert!(block.contains("這個比較適合去"));
    }

    #[test]
    fn supervisor_gets_no_refusal_rule() {
        let agents = vec![
            agent("總管", &[]),
            agent("旅遊", &["trip"]),
            agent("財務", &["finance"]),
        ];
        let block = format_agent_topology_block("總管", &agents, true);
        // Supervisor sees siblings...
        assert!(block.contains("- 旅遊"));
        assert!(block.contains("- 財務"));
        // ...but no refusal rule.
        assert!(!block.contains("DO NOT answer"));
        assert!(block.contains("supervisor"));
    }

    #[test]
    fn falls_back_to_bare_name_when_no_keywords() {
        let agents = vec![
            agent("a", &[]),
            agent("b", &[]),
        ];
        let block = format_agent_topology_block("a", &agents, false);
        assert!(block.contains("- b\n"));
    }

    #[test]
    fn long_keyword_list_is_truncated() {
        let keywords: Vec<&str> = (0..50).map(|_| "longish").collect();
        let agents = vec![
            agent("a", &[]),
            agent("b", &keywords),
        ];
        let block = format_agent_topology_block("a", &agents, false);
        assert!(block.contains("..."));
    }
}
