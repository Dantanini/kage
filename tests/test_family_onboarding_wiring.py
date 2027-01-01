"""Production call sites must retain identity, authorization and catalog checks."""
from pathlib import Path
import re
ROOT=Path(__file__).parents[1]

def production(path):
    code=(ROOT/path).read_text().split('#[cfg(test)]')[0]
    # Retain quoted strings (e.g. paths/URLs) while dropping Rust comments.
    return re.sub(r'"(?:\\.|[^"\\])*"|//[^\n]*|/\*[\s\S]*?\*/',
                  lambda m: '' if m.group().startswith(('/',)) else m.group(), code)

def test_owner_allow_handler_is_before_mention_router_and_requires_owner():
    s=production('src/bot/teloxide_runner.rs')
    start=s.index('crate::bot::member_admin::'+'parse(&text)')
    end=s.index('if parse_restart_command(&text)',start)
    block=s[start:end]
    assert start < s.index('match route_mentions(&services')
    assert 'if !is_owner(' in block and 'return Ok(())' in block
    assert 'reply_to_message()' in block and '!u.is_bot' in block
    assert '.filter(|_| trace_reply_target(&msg).is_some())' in block
    assert 'sender_chat().is_none()' in block
    assert 'member_admin::'+'register(' in block
    assert 'user.id.0 as i64' in block
    # A registered member must be recognisable when someone @-mentions them.
    assert 'i64::from(thread), user.username.as_deref())' in block
    assert '/restart' in block

def test_factory_and_main_follow_vendor_contract():
    main=production('src/main.rs');factory=production('src/router/factory.rs')
    # Boot goes through the saved /model pick, which falls back to the
    # environment; both ends still build through the vendor contract.
    assert 'router::selection::ClassifierSlot::'+'boot(&data_dir)' in main
    selection=production('src/router/selection.rs')
    assert 'env_choice: super::factory::'+'env_choice,' in selection
    assert 'build: super::factory::'+'build,' in selection
    assert 'vendor.'+'classifier_backend()' in factory
    assert 'ClassifierBackend::ClaudeCli =>' in factory
    assert 'Ok(classifier)' in factory
    for key, statement in (('CLAUDE_BIN', 'c.binary = v.into();'),
                           ('CLAUDE_CLASSIFIER_MODEL', 'c.model = v;'),
                           ('CODEX_BIN', 'c = c.with_binary(v);'),
                           ('CODEX_CLASSIFIER_MODEL', 'c = c.with_model(v);'),
                           ('GEMINI_NODE_BIN', 'c = c.with_node_bin(v);'),
                           ('GEMINI_SCRIPT', 'c = c.with_script(v);'),
                           ('GEMINI_CLASSIFIER_MODEL', 'c = c.with_model(v);')):
        assert re.search(r'if let Some\(v\) = env\("'+key+r'"\)\s*\{\s*'+re.escape(statement)+r'\s*\}', factory), key
    vendor=production('src/bot/vendor.rs')
    assert 'pub fn '+'classifier_backend(self)' in vendor
    for name in ('Claude','Codex','Gemini'):
        assert 'Self::'+name+' => ClassifierBackend::'+name+'Cli' in vendor

def test_live_and_recovered_routing_check_catalog_before_classification():
    runner=production('src/bot/teloxide_runner.rs')
    assert runner.count('with_catalog_path(services.data_dir.join("config.yaml"))')==2
    router=production('src/router/mod.rs')
    assert 'self.classifier.is_some() && !self.'+'catalog_is_current()' in router
    assert 'self.classifier_text(text, source_role)' in router
    assert router.count('classifier.'+'classify(&classifier_text, &candidates).await')==2
    assert router.count('check_role(a, source_role) == BoundaryVerdict::Allowed')==2
