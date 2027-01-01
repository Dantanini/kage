//! One lease for an agent's entire inbound turn, regardless of source topic/vendor.
use std::{collections::HashMap, path::PathBuf, sync::{Arc,Mutex,OnceLock,Weak}};
use tokio::sync::{Mutex as AsyncMutex,OwnedMutexGuard};
use crate::{agents::AgentHandle,bot::dispatcher::DispatchError};
type Key=(PathBuf,String);
fn mutex(agent:&AgentHandle)->Arc<AsyncMutex<()>> {
    static LOCKS:OnceLock<Mutex<HashMap<Key,Weak<AsyncMutex<()>>>>>=OnceLock::new();
    let mut locks=LOCKS.get_or_init(Mutex::default).lock().unwrap();
    locks.retain(|_,v|v.strong_count()>0);
    let key=(agent.repo_path.canonicalize().unwrap_or_else(|_|agent.repo_path.clone()),agent.name.clone());
    if let Some(lock)=locks.get(&key).and_then(Weak::upgrade) { return lock; }
    let lock=Arc::new(AsyncMutex::new(()));locks.insert(key,Arc::downgrade(&lock));lock
}
pub(crate) async fn acquire(agent:&AgentHandle)->Result<OwnedMutexGuard<()>,DispatchError> {
    // No clock of its own: the turn ahead has one and may be extended past it,
    // and a second clock would drop this message while that turn is still
    // working. ⏹ ends the wait.
    let stopped=async {
        match crate::bot::turn_control::current() {
            Some(control)=>control.until_cancelled().await,
            None=>std::future::pending().await,
        }
    };
    let lock=mutex(agent);
    tokio::select! {
        biased;
        _=stopped=>Err(crate::bot::turn_control::stop_error(&agent.name)),
        guard=lock.lock_owned()=>Ok(guard),
    }
}
pub(crate) async fn acquire_command(agent:&AgentHandle)->Result<OwnedMutexGuard<()>,DispatchError> {
    // Commands without an interactive control cannot leave the user waiting silently.
    if crate::bot::turn_control::current().is_none() {
        return try_acquire(agent).ok_or_else(||DispatchError::Backend {agent: agent.name.clone(), message:"正在處理另一輪；請等它完成後重新送出。".into()});
    }
    acquire(agent).await
}
pub(crate) fn try_acquire(agent:&AgentHandle)->Option<OwnedMutexGuard<()>> {
    mutex(agent).try_lock_owned().ok()
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    #[tokio::test]
    async fn whole_turn_is_exclusive_cancellable_and_maintenance_skips_busy() {
        let dir=tempfile::tempdir().unwrap();let agent=AgentHandle{name:"shared".into(),repo_path:dir.path().into()};
        let first=acquire(&agent).await.unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(30),crate::bot::turn_control::CURRENT.scope(crate::bot::turn_control::Control::new(),acquire(&agent))).await.is_err());
        assert!(try_acquire(&agent).is_none());
        let other=AgentHandle{name:"other".into(),repo_path:dir.path().into()};
        assert!(try_acquire(&other).is_some());
        let cancelled=crate::bot::turn_control::Control::new();cancelled.cancel();
        assert!(matches!(crate::bot::turn_control::CURRENT.scope(cancelled,acquire(&agent)).await,Err(DispatchError::Cancelled(_))));
        assert!(try_acquire(&agent).is_none());
        drop(first);assert!(try_acquire(&agent).is_some());
        let _next=acquire(&agent).await.unwrap();
    }
    /// The turn ahead has a limit of its own and may be extended past it. The
    /// one behind it is never dropped for waiting; only ⏹ ends the wait.
    #[tokio::test(start_paused = true)]
    async fn a_queued_turn_waits_until_the_one_ahead_is_done_or_it_is_stopped() {
        use crate::bot::turn_control::{Control,CURRENT,TURN_LIMIT};
        let dir=tempfile::tempdir().unwrap();let agent=AgentHandle{name:"queued".into(),repo_path:dir.path().into()};
        let ahead=acquire(&agent).await.unwrap();
        {
            let waiting=CURRENT.scope(Control::new(),acquire(&agent));
            tokio::pin!(waiting);
            assert!(tokio::time::timeout(TURN_LIMIT*2,&mut waiting).await.is_err(),"gave up while the turn ahead was running");
            drop(ahead);
            assert!(waiting.await.is_ok());
        }
        let _ahead=acquire(&agent).await.unwrap();
        let c=Control::new();
        let stop=async{tokio::time::sleep(TURN_LIMIT*2).await;c.cancel();};
        let (got,())=tokio::join!(CURRENT.scope(c.clone(),acquire(&agent)),stop);
        assert!(matches!(got,Err(DispatchError::Cancelled(_))));
    }
    #[tokio::test]
    async fn commands_without_a_control_card_fail_busy_instead_of_queueing_silently() {
        let dir=tempfile::tempdir().unwrap();let agent=AgentHandle{name:"direct".into(),repo_path:dir.path().into()};
        let _first=acquire(&agent).await.unwrap();
        let second=tokio::time::timeout(Duration::from_millis(30),acquire_command(&agent)).await;
        assert!(matches!(second.unwrap(),Err(DispatchError::Backend { .. })));
    }
    #[test]
    fn every_vendor_declares_and_wires_the_shared_turn_scope() {
        use crate::bot::vendor::{Vendor,ConversationScope};
        let pipeline=include_str!("pipeline.rs").split("#[cfg(test)]").next().unwrap();
        let maintenance=include_str!("../cron/maintenance.rs").split("#[cfg(test)]").next().unwrap();
        for vendor in Vendor::ALL {
            match vendor.conversation_scope() {
                ConversationScope::WholeInboundTurn { runner_entries } => {
                    assert!(pipeline.lines().filter(|s|!s.trim_start().starts_with("//")).any(|s|s.contains(&["let _agent_turn = crate::bot::agent_turn::", "acquire(&target.handle).await?"].concat())));
                    assert!(maintenance.lines().filter(|s|!s.trim_start().starts_with("//")).any(|s|s.contains(&["let Some(_agent_turn) = crate::bot::agent_turn::", "try_acquire(&agent.handle)"].concat())));
                    assert!(!maintenance.lines().filter(|s|!s.trim_start().starts_with("//")).any(|s|s.contains(&["drop(","_agent_turn)"].concat())));
                    let runner=include_str!("teloxide_runner.rs").split("#[cfg(test)]").next().unwrap();
                    for entry in runner_entries {
                        let start=runner.find(&format!("async fn {entry}(")).unwrap();
                        let end=runner[start+1..].find("\nasync fn ").map(|n|start+1+n).unwrap_or(runner.len());
                        let body=runner[start..end].lines().filter(|s|!s.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n");
                        assert!(body.contains(&["let _agent_turn = match crate::bot::agent_turn::", "acquire_command("].concat()),"{entry}");
                        assert!(!body.contains(&["drop(","_agent_turn)"].concat()),"{entry}");
                    }
                    let topic=include_str!("topic_dispatcher.rs").split("#[cfg(test)]").next().unwrap();
                    assert!(!topic.lines().filter(|s|!s.trim_start().starts_with("//")).any(|s|s.contains(&["drop(","_agent_turn)"].concat())));
                    assert!(topic.lines().filter(|s|!s.trim_start().starts_with("//")).any(|s|s.contains(&["let _agent_turn = crate::bot::agent_turn::", "acquire(&synthetic.handle)"].concat())));
                }
                ConversationScope::NotApplicable(reason) => assert!(!reason.trim().is_empty()),
            }
        }
    }
}
