"""Do not replace a live conversation or bury an unresolved action card."""
from pathlib import Path
import re
ROOT=Path(__file__).parents[1]
def code(path):
    raw=(ROOT/path).read_text().split('#[cfg(test)]')[0]
    raw='\n'.join(line for line in raw.splitlines() if not line.lstrip().startswith('//'))
    return re.sub(r'"(?:\\.|[^"\\])*"|//[^\n]*|/\*[\s\S]*?\*/',lambda m:'' if m.group().startswith('/') else m.group(),raw)
def test_conversation_lock_covers_real_dispatch_and_completion():
    s=code('src/bot/codex_app_server.rs')
    for name in ['compact','reinject_startup_context','dispatch_streaming']:
        start=s.index('async fn '+name+'(');end=s.find('\n    async fn ',start+1)
        body=s[start:end if end!=-1 else len(s)]
        assert '.lock_conversation(' in body,name
        if '.ensure_thread_for(' in body:assert body.index('.lock_conversation(')<body.index('.ensure_thread_for('),name
    reset=s[s.index('async fn reset_session('):s.index('async fn dispatch_streaming(')]
    assert '.try_lock_owned()' in reset
    body=s[s.index('async fn dispatch_streaming('):]
    assert body.index('.lock_conversation(')<body.index('Budget::new(')
    assert body.index('let _conversation_guard = conversation_guard;')>body.index('tokio::spawn(async move {')
def test_timeout_card_retries_and_refreshes_through_actual_sender():
    s=code('src/bot/turn_control.rs')
    start=s.index('if refresh.due(');end=s.index('tokio::pin!(ui)',start)
    body=s[start:end]
    assert 'send(card.message, card.buttons, card.silent).await' in body
    assert body.index('Ok(m) =>')<body.index('refresh.sent(')
    assert 'refresh.failed(' in body
    assert 'await_card_retry(error).await' in body
    assert 'cards.send_checked(bot, chat, thread, text, markup, silent)' in s
    assert 'if let Some(error)=first_error { await_card_retry(error).await; }' in s
    assert 'cards.remove_except(bot, chat, Some(m)).await' in body
    assert 'let card = control.card_view();' in s
    assert 'if control.card_view().preserve' in s

def test_approval_refresh_reuses_id_and_keeps_one_fixed_deadline():
    s=code('src/bot/approval.rs')
    body=s[s.index('pub async fn request_and_apply('):s.index('fn build_keyboard(')]
    assert body.count('pool.register(')==1
    assert 'send_approval_message(bot, chat_id, thread_id, &req, &id, prompt_id.is_some(), &cards).await' in body
    assert 'tokio::time::timeout(approval_timeout(), rx)' in body
    assert body.index('tokio::time::timeout(approval_timeout(), rx)')>body.index('tokio::pin!(refresh_ui)')
    assert 'expire_approval_message(bot, chat_id, prompt_id, &req, why).await' in body


def test_finished_cards_and_inflight_activation_are_cleaned():
    t=code('src/bot/turn_control.rs')
    assert 'cards.remove_except(bot, chat, keep).await' in t
    assert '本輪操作按鈕已失效' in t and '.reply_markup(' in t[t.index('drop(registration)'):]
    a=code('src/bot/approval.rs')
    completed=a[a.index('let decision = match outcome'):a.index('store.apply_decision(&req, decision).await')]
    assert 'cards.remove_except(bot, chat_id, prompt_id).await' in completed
    assert '已處理：{label}' in a and 'expire_approval_message(bot, chat_id, prompt_id, &req, why).await' in a
    helper=code('src/bot/action_cards.rs')
    assert helper.index('ids.push(m.id)') < helper.index('bot.edit(')
    assert '.reply_markup(' not in helper[:helper.index('ids.push(m.id)')]


def test_whole_inbound_turn_and_maintenance_share_the_vendor_contract():
    p=code('src/bot/pipeline.rs')
    assert 'let _agent_turn = crate::bot::agent_turn::acquire(&target.handle).await?' in p
    assert p.index('agent_turn::acquire')<p.index('crate::bot::memory_diff::memory_changes')
    assert 'drop(_agent_turn)' not in p
    m=code('src/cron/maintenance.rs')
    run=m[m.index('async fn run_agent_maintenance('):]
    assert run.index('agent_turn::try_acquire')<run.index('rotate_conversation_log(')
    assert 'let Some(_agent_turn) = crate::bot::agent_turn::try_acquire(&agent.handle)' in run
    assert 'drop(_agent_turn)' not in run
    v=code('src/bot/vendor.rs')
    assert 'pub fn conversation_scope(self)' in v
    for name in ['Claude','Codex','Gemini']:
        assert 'Vendor::'+name+' => ConversationScope::WholeInboundTurn' in v


def test_every_runner_dispatch_entry_has_a_shared_lease():
    s=code('src/bot/teloxide_runner.rs')
    entries=re.split(r'\nasync fn ',s)
    checked=set()
    for body in entries[1:]:
        name=body.split('(',1)[0]
        if name=='run_job_turn':
            # Shared by /job and the job-proposal button: both callers take the
            # lease before calling it, and it cannot be called without one.
            assert '.dispatch_with_effort(' in body
            assert '_lease: &tokio::sync::OwnedMutexGuard<()>' in body[:600]
            for caller in ['handle_job_command','handle_job_proposal_click']:
                cb=s.split('async fn '+caller+'(',1)[1].split('\nasync fn ',1)[0]
                assert 'let _agent_turn = match crate::bot::agent_turn::acquire_command(' in cb,caller
                assert cb.index('agent_turn::acquire_command(')<cb.index('run_job_turn('),caller
                assert 'drop(_agent_turn)' not in cb,caller
            checked.add(name)
        elif '.dispatch_with_effort(' in body:
            assert 'let _agent_turn = match crate::bot::agent_turn::acquire_command(' in body,name
            assert 'drop(_agent_turn)' not in body,name
            assert body.index('agent_turn::acquire_command(')<body.index('.dispatch_with_effort('),name
            checked.add(name)
    assert checked=={'run_job_turn','handle_dev_command','handle_menu_click','handle_xfer_click'}
    # /broadcast dispatches nothing itself: every turn it starts goes through
    # the ordinary message entry, where the pipeline takes the lease.
    fanout=s.split('async fn handle_broadcast_command(',1)[1].split('\nasync fn ',1)[0]
    assert '.dispatch_with_effort(' not in fanout
    assert fanout.count('dispatch_inbound_unit(')==1
    topic=code('src/bot/topic_dispatcher.rs')
    assert topic.index('agent_turn::acquire(')<topic.index('topics::append_note(')
    assert 'let _agent_turn = crate::bot::agent_turn::acquire(' in topic
    assert 'drop(_agent_turn)' not in topic

def test_busy_command_errors_stay_in_the_origin_topic():
    s=code('src/bot/teloxide_runner.rs')
    expected={
        'handle_job_command':'send_turn_queue_error(bot, msg.chat.id, msg.thread_id, &e).await',
        'handle_dev_command':'send_turn_queue_error(bot, msg.chat.id, msg.thread_id, &e).await',
        'handle_menu_click':'send_turn_queue_error(&bot, chat_id, thread_id, &e).await',
        'handle_xfer_click':'send_turn_queue_error(&bot, chat_id, orig_msg.thread_id, &e).await',
    }
    for name,call in expected.items():
        body=s.split('async fn '+name+'(',1)[1].split('\nasync fn ',1)[0]
        assert call in body,name
    helper=s.split('async fn send_turn_queue_error(',1)[1].split('\nasync fn ',1)[0]
    assert 'notice=notice.message_thread_id(tid)' in helper

def test_transfer_only_consumes_and_posts_after_acquiring_target():
    s=code('src/bot/teloxide_runner.rs')
    body=s.split('async fn handle_xfer_click(',1)[1].split('\nasync fn ',1)[0]
    assert 'xfer_pool.peek(&xfer.id)' in body
    assert body.index('xfer_pool.peek(')<body.index('agent_turn::acquire_command(')
    assert body.index('agent_turn::acquire_command(')<body.index('xfer_pool.take(')<body.index('let forwarded =')

def test_prompt_menu_is_retained_until_the_agent_accepts_it():
    s=code('src/bot/teloxide_runner.rs')
    body=s.split('async fn handle_menu_click(',1)[1].split('\nasync fn ',1)[0]
    start=body.rindex('let _ = bot.answer_callback_query(q.id.clone()).await;')
    match_at=body.index('match item.action',start)
    assert 'bot.delete(' not in body[start:match_at]
    prompt=body.split('MenuAction::Prompt(p) => {',1)[1]
    assert prompt.index('agent_turn::acquire_command(')<prompt.index('bot.delete(')<prompt.index('let head = format!')


def test_timeout_and_transport_failures_share_the_duplicate_card_budget():
    body=code('src/bot/action_cards.rs').split('pub(crate) async fn send_checked(',1)[1].split('pub(crate) async fn remove_except(',1)[0]
    assert 'Err(_) => return Err(self.uncertain_send())' in body
    assert 'RequestError::Network(_)' in body and 'RequestError::InvalidJson' in body
    assert body.count('self.uncertain_send()')==2
