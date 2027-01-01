//! `cross_domain_request` — agent A asks for memory of agent B at a depth.
//!
//! Boundary check: caller's role must be allowed on the target agent (and not
//! forbidden). Otherwise returns `Denied` and writes an `Anomaly` audit event.
//! Granted requests also write a `CrossDomain` audit event for traceability.
//!
//! **Important — caller identity injection**: `source_agent` and `source_role`
//! must be populated by the Agent SDK adapter from trusted runtime env, never
//! from LLM tool arguments. Otherwise an LLM could spoof a privileged role.

use crate::agents::LoadedAgent;
use crate::audit::writer::{AuditEvent, AuditSink};
use crate::audit::EventType;
use crate::kokoro::{self, Depth};
use crate::router::boundary::{check_role, BoundaryVerdict};

/// Inputs to a single cross-domain request.
pub struct CrossDomainRequest<'a> {
    /// Agent making the request (for audit only).
    pub source_agent: &'a str,
    /// Role context resolved from the caller's chat (for boundary check).
    pub source_role: &'a str,
    /// Agent whose memory the caller wants to read.
    pub target_agent: &'a str,
    /// The question that motivated the request. Recorded verbatim in every
    /// audit event ("why was this asked") so post-hoc review can see the
    /// purpose, not just the source/target/verdict. Empty string when the
    /// caller has no question text (e.g. a supervisor bulk read).
    pub question: &'a str,
    /// Memory depth to read.
    pub depth: Depth,
    /// When true, skip the boundary check and grant unconditionally. The
    /// caller (typically `bot/pipeline.rs`) sets this to `true` only when
    /// `source_agent == routing.supervisor_agent` AND
    /// `routing.cross_domain_unrestricted` is on. Audited as
    /// `verdict: "granted_unrestricted"` so the privileged grant is still
    /// observable.
    pub unrestricted: bool,
}

/// Outcome of a cross-domain request.
#[derive(Debug, Clone)]
pub enum CrossDomainResult {
    /// Boundary passed — memory content + metadata.
    Granted {
        /// Memory content (concatenated for `Depth::Full`).
        content: String,
        /// Total bytes returned.
        bytes_read: usize,
        /// Files contributing to the response (relative paths).
        files_read: Vec<String>,
    },
    /// Boundary denied or forbidden.
    Denied {
        /// Human-readable reason.
        reason: String,
        /// Underlying boundary verdict.
        verdict: BoundaryVerdict,
    },
}

/// Errors that prevent any decision being reached.
#[derive(Debug, thiserror::Error)]
pub enum CrossDomainError {
    /// `target_agent` not present in the loaded agent list.
    #[error("target agent {0:?} not found")]
    UnknownAgent(String),

    /// Failed to read kokoro layer.
    #[error("memory read error: {0}")]
    Read(#[from] kokoro::reader::ReadError),

    /// Failed to append audit event.
    #[error("audit append error: {0}")]
    Audit(std::io::Error),
}

/// Process one cross-domain request: boundary check → (read | deny) → audit.
pub fn request(
    req: &CrossDomainRequest<'_>,
    agents: &[LoadedAgent],
    audit: &dyn AuditSink,
) -> Result<CrossDomainResult, CrossDomainError> {
    let target = agents
        .iter()
        .find(|a| a.handle.name == req.target_agent)
        .ok_or_else(|| CrossDomainError::UnknownAgent(req.target_agent.to_string()))?;

    // Supervisor with cross_domain_unrestricted bypasses the boundary check
    // entirely. Audit logs the privileged grant separately so the bypass is
    // visible in post-hoc review.
    if req.unrestricted {
        let read = kokoro::reader::read_layer(&target.handle.repo_path, req.depth)?;
        audit
            .append(&AuditEvent::now(
                EventType::CrossDomain,
                serde_json::json!({
                    "source_agent": req.source_agent,
                    "source_role": req.source_role,
                    "target_agent": req.target_agent,
                    "question": req.question,
                    "depth": req.depth as u8,
                    "verdict": "granted_unrestricted",
                    "bytes_read": read.bytes_read,
                    "files_read": read.files_read,
                }),
            ))
            .map_err(CrossDomainError::Audit)?;
        return Ok(CrossDomainResult::Granted {
            content: read.content,
            bytes_read: read.bytes_read,
            files_read: read.files_read,
        });
    }

    let verdict = check_role(target, req.source_role);

    match verdict {
        BoundaryVerdict::Allowed => {
            let read = kokoro::reader::read_layer(&target.handle.repo_path, req.depth)?;
            audit
                .append(&AuditEvent::now(
                    EventType::CrossDomain,
                    serde_json::json!({
                        "source_agent": req.source_agent,
                        "source_role": req.source_role,
                        "target_agent": req.target_agent,
                        "question": req.question,
                        "depth": req.depth as u8,
                        "verdict": "granted",
                        "bytes_read": read.bytes_read,
                        "files_read": read.files_read,
                    }),
                ))
                .map_err(CrossDomainError::Audit)?;
            Ok(CrossDomainResult::Granted {
                content: read.content,
                bytes_read: read.bytes_read,
                files_read: read.files_read,
            })
        }
        BoundaryVerdict::Denied | BoundaryVerdict::Forbidden => {
            let (verdict_label, reason) = match verdict {
                BoundaryVerdict::Denied => (
                    "denied",
                    format!(
                        "role {:?} not in target {:?} allowed_roles",
                        req.source_role, req.target_agent
                    ),
                ),
                BoundaryVerdict::Forbidden => (
                    "forbidden",
                    format!(
                        "role {:?} listed in target {:?} cannot_share_with",
                        req.source_role, req.target_agent
                    ),
                ),
                BoundaryVerdict::Allowed => unreachable!(),
            };
            audit
                .append(&AuditEvent::now(
                    EventType::Anomaly,
                    serde_json::json!({
                        "kind": "cross_domain_denied",
                        "source_agent": req.source_agent,
                        "source_role": req.source_role,
                        "target_agent": req.target_agent,
                        "question": req.question,
                        "depth": req.depth as u8,
                        "verdict": verdict_label,
                        "reason": reason,
                    }),
                ))
                .map_err(CrossDomainError::Audit)?;
            Ok(CrossDomainResult::Denied { reason, verdict })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::AgentHandle;
    use crate::audit::FileAuditWriter;
    use crate::config::BoundarySpec;
    use std::fs;
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;

    fn agent_in(
        repo_root: &Path,
        name: &str,
        allowed: Vec<&str>,
        forbidden: Vec<&str>,
        tldr: &str,
    ) -> LoadedAgent {
        let dir = repo_root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("TLDR.md"), tldr).unwrap();
        LoadedAgent {
            handle: AgentHandle {
                name: name.into(),
                repo_path: dir,
            },
            boundary: BoundarySpec {
                allowed_roles: allowed.into_iter().map(String::from).collect(),
                cannot_share_with: forbidden.into_iter().map(String::from).collect(),
                allowed_skills: None,
            },
            persistent_session: false,
            routing: Default::default(),
            thread_id: 0,
        }
    }

    fn read_audit_lines(audit_dir: &Path) -> Vec<String> {
        let raw = audit_dir.join("raw");
        let mut out = Vec::new();
        if !raw.exists() {
            return out;
        }
        for entry in fs::read_dir(&raw).unwrap() {
            let p = entry.unwrap().path();
            if p.extension().and_then(|s| s.to_str()) == Some("jsonl") {
                out.extend(fs::read_to_string(&p).unwrap().lines().map(String::from));
            }
        }
        out
    }

    struct Fixture {
        _agents_dir: TempDir,
        _audit_dir: TempDir,
        agents: Vec<LoadedAgent>,
        audit: FileAuditWriter,
        audit_dir: PathBuf,
    }

    fn fixture() -> Fixture {
        let agents_dir = TempDir::new().unwrap();
        let audit_dir = TempDir::new().unwrap();
        let agents = vec![
            agent_in(
                agents_dir.path(),
                "finance",
                vec!["owner"],
                vec!["partner"],
                "owner-only finance brief",
            ),
            agent_in(
                agents_dir.path(),
                "baby",
                vec!["owner", "partner"],
                vec![],
                "baby brief",
            ),
        ];
        let audit_path = audit_dir.path().to_path_buf();
        let audit = FileAuditWriter::new(&audit_path).unwrap();
        Fixture {
            _agents_dir: agents_dir,
            _audit_dir: audit_dir,
            agents,
            audit,
            audit_dir: audit_path,
        }
    }

    #[test]
    fn allowed_role_gets_content() {
        let f = fixture();
        let result = request(
            &CrossDomainRequest {
                source_agent: "supervisor",
                source_role: "owner",
                target_agent: "finance",
                question: "本月投資部位餘額",
                depth: Depth::Tldr,
                unrestricted: false,
            },
            &f.agents,
            &f.audit,
        )
        .unwrap();

        match result {
            CrossDomainResult::Granted { content, .. } => {
                assert!(content.contains("owner-only finance brief"));
            }
            _ => panic!("expected Granted"),
        }

        let lines = read_audit_lines(&f.audit_dir);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("\"event_type\":\"cross_domain\""));
        assert!(lines[0].contains("\"verdict\":\"granted\""));
        // "Why was this asked" — the question is recorded verbatim.
        assert!(
            lines[0].contains("\"question\":\"本月投資部位餘額\""),
            "granted audit must record the question: {}",
            lines[0]
        );
    }

    #[test]
    fn unlisted_role_denied_writes_anomaly() {
        let f = fixture();
        let result = request(
            &CrossDomainRequest {
                source_agent: "supervisor",
                source_role: "stranger",
                target_agent: "finance",
                question: "偷看財務餘額",
                depth: Depth::Tldr,
                unrestricted: false,
            },
            &f.agents,
            &f.audit,
        )
        .unwrap();

        match result {
            CrossDomainResult::Denied { verdict, .. } => {
                assert_eq!(verdict, BoundaryVerdict::Denied);
            }
            _ => panic!("expected Denied"),
        }

        let lines = read_audit_lines(&f.audit_dir);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("\"event_type\":\"anomaly\""));
        assert!(lines[0].contains("\"verdict\":\"denied\""));
        // Denied path also records why the (rejected) request was made.
        assert!(
            lines[0].contains("\"question\":\"偷看財務餘額\""),
            "denied audit must record the question: {}",
            lines[0]
        );
    }

    #[test]
    fn forbidden_role_blocked_writes_anomaly() {
        let f = fixture();
        let result = request(
            &CrossDomainRequest {
                source_agent: "supervisor",
                source_role: "partner",
                target_agent: "finance",
                question: "配偶想看財務",
                depth: Depth::Tldr,
                unrestricted: false,
            },
            &f.agents,
            &f.audit,
        )
        .unwrap();

        match result {
            CrossDomainResult::Denied { verdict, .. } => {
                assert_eq!(verdict, BoundaryVerdict::Forbidden);
            }
            _ => panic!("expected Denied"),
        }

        let lines = read_audit_lines(&f.audit_dir);
        assert!(lines[0].contains("\"verdict\":\"forbidden\""));
    }

    #[test]
    fn unknown_target_errors() {
        let f = fixture();
        let err = request(
            &CrossDomainRequest {
                source_agent: "supervisor",
                source_role: "owner",
                target_agent: "ghost",
                question: "問一個不存在的 agent",
                depth: Depth::Tldr,
                unrestricted: false,
            },
            &f.agents,
            &f.audit,
        )
        .unwrap_err();
        assert!(matches!(err, CrossDomainError::UnknownAgent(_)));
    }

    #[test]
    fn unrestricted_supervisor_bypasses_boundary() {
        // Stranger role would normally be Denied for finance, but if the
        // call is made with unrestricted=true (supervisor with the routing
        // flag on), it should still get the content.
        let f = fixture();
        let result = request(
            &CrossDomainRequest {
                source_agent: "supervisor",
                source_role: "stranger",
                target_agent: "finance",
                question: "supervisor 特權讀取",
                depth: Depth::Tldr,
                unrestricted: true,
            },
            &f.agents,
            &f.audit,
        )
        .unwrap();

        match result {
            CrossDomainResult::Granted { content, .. } => {
                assert!(content.contains("owner-only finance brief"));
            }
            _ => panic!("expected Granted with unrestricted=true"),
        }

        let lines = read_audit_lines(&f.audit_dir);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("\"verdict\":\"granted_unrestricted\""));
        assert!(lines[0].contains("\"event_type\":\"cross_domain\""));
        // The privileged-bypass path records the question too.
        assert!(
            lines[0].contains("\"question\":\"supervisor 特權讀取\""),
            "granted_unrestricted audit must record the question: {}",
            lines[0]
        );
    }

    #[test]
    fn unrestricted_bypasses_forbidden_role_too() {
        // partner is in finance.cannot_share_with — Forbidden under normal
        // boundary. Unrestricted overrides that as well.
        let f = fixture();
        let result = request(
            &CrossDomainRequest {
                source_agent: "supervisor",
                source_role: "partner",
                target_agent: "finance",
                question: "特權讀取繞過 forbidden",
                depth: Depth::Tldr,
                unrestricted: true,
            },
            &f.agents,
            &f.audit,
        )
        .unwrap();
        assert!(matches!(result, CrossDomainResult::Granted { .. }));
    }

    #[test]
    fn missing_layer_propagates_read_error() {
        let f = fixture();
        // baby has no SUMMARY.md (we only wrote TLDR.md)
        let err = request(
            &CrossDomainRequest {
                source_agent: "supervisor",
                source_role: "owner",
                target_agent: "baby",
                question: "缺少的記憶層",
                depth: Depth::Summary,
                unrestricted: false,
            },
            &f.agents,
            &f.audit,
        )
        .unwrap_err();
        assert!(matches!(err, CrossDomainError::Read(_)));
    }
}
