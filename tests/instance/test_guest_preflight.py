"""Guest startup validation accepts explicit isolated topic repositories."""
import copy
import importlib.util
from pathlib import Path

import pytest

spec=importlib.util.spec_from_file_location('guest_preflight',Path(__file__).parents[2]/'scripts/instance/guest_preflight.py')
g=importlib.util.module_from_spec(spec);spec.loader.exec_module(g)


def config():
    def agent(name,path,thread):
        return {'name':name,'repo_path':path,'thread_id':thread,
                'boundary':{'allowed_roles':['owner']}}
    return {'roles':{'owner':{'chat_id':-1001234567890,'user_id':123}},
            'agents':[agent('家庭','./agents/family',4),agent('財務','./agents/finance',5)],
            'kokoro':{'path':'./agents/family'},
            'routing':{'supervisor_agent':'家庭','fallback_agent':'家庭','cross_domain_unrestricted':False},
            'dev_agent':None}


def test_two_isolated_topics_are_accepted():
    assert g.validate_config(config())==[]


def test_one_topic_remains_supported():
    c=config();c['agents'].pop();assert g.validate_config(c)==[]


@pytest.mark.parametrize('kind',['duplicate-thread','duplicate-path','duplicate-name','escape-path','absolute-path','nested-path','zero-thread','bool-thread','unknown-role','catchall-owner','dev-agent','cross-domain','wrong-kokoro','wrong-supervisor','no-agent'])
def test_invalid_or_shared_topics_are_rejected(kind):
    c=config();a=c['agents'][1]
    if kind=='duplicate-thread':a['thread_id']=4
    if kind=='duplicate-path':a['repo_path']='./agents/family'
    if kind=='duplicate-name':a['name']='家庭'
    if kind=='escape-path':a['repo_path']='./agents/../family'
    if kind=='absolute-path':a['repo_path']='/home/owner'
    if kind=='nested-path':a['repo_path']='./agents/family/nested'
    if kind=='zero-thread':a['thread_id']=0
    if kind=='bool-thread':a['thread_id']=True
    if kind=='unknown-role':a['boundary']['allowed_roles']=['guest']
    if kind=='catchall-owner':c['roles']['owner']['user_id']=None
    if kind=='dev-agent':c['dev_agent']={'dispatcher':'claude'}
    if kind=='cross-domain':
        c['routing']['cross_domain_unrestricted']=True
        c['kokoro']['path']='./agents/finance'
    if kind=='wrong-kokoro':c['kokoro']['path']='../../main'
    if kind=='wrong-supervisor':c['routing']['supervisor_agent']='unknown'
    if kind=='no-agent':c['agents']=[]
    assert g.validate_config(c)


@pytest.mark.parametrize('backend',['claude','codex','codex-app-server'])
def test_subscription_backends_share_same_environment_contract(backend):
    env={'KAGE_V3_DATA_DIR':str(g.DATA),'HOME':str(g.HOME),'KAGE_DISPATCHER':backend,
         'KAGE_CLASSIFIER':'none','KAGE_REVIEWER':'none','TELEGRAM_BOT_TOKEN':'fixture',
         'CLAUDE_BIN':str(g.BIN/'claude'),'CODEX_BIN':str(g.BIN/'codex')}
    assert g.check_environment(env)==[]
    env['CODEX_BIN']='/tmp/codex';assert g.check_environment(env)
    env['CODEX_BIN']=str(g.BIN/'codex')
    env['HOME']='/home/owner';assert g.check_environment(env)


def test_safe_file_rejects_symlinks_and_hardlinks(tmp_path):
    p=tmp_path/'config';p.write_text('fixture')
    g.safe_file(p)
    q=tmp_path/'link';q.symlink_to(p)
    with pytest.raises(ValueError):g.safe_file(q)
    q.unlink();q.hardlink_to(p)
    with pytest.raises(ValueError):g.safe_file(p)


@pytest.fixture
def entry(monkeypatch):
    from types import SimpleNamespace
    import json
    import yaml
    c=config()
    env={'KAGE_V3_DATA_DIR':str(g.DATA),'HOME':str(g.HOME),'KAGE_DISPATCHER':'claude',
         'KAGE_CLASSIFIER':'none','KAGE_REVIEWER':'none','TELEGRAM_BOT_TOKEN':'not-a-real-secret',
         'CLAUDE_BIN':str(g.BIN/'claude'),'CODEX_BIN':str(g.BIN/'codex')}
    state={'uid':999,'user':'kage-family','virt':'kvm','virt_exit':0,'format':'json',
           'marker':'family-guest-configured','executable':True}
    monkeypatch.setattr(g.os,'environ',env)
    monkeypatch.setattr(g.os,'geteuid',lambda:state['uid'])
    monkeypatch.setattr(g.pwd,'getpwuid',lambda uid:SimpleNamespace(pw_name=state['user']))
    monkeypatch.setattr(g.subprocess,'run',lambda *a,**kw:SimpleNamespace(returncode=state['virt_exit'],stdout=state['virt']))
    checked=[]
    monkeypatch.setattr(g,'safe_file',lambda path,**kwargs:checked.append((str(path),kwargs)))
    monkeypatch.setattr(g.os,'access',lambda *args:state['executable'])
    original=Path.read_text
    def read(path,*args,**kwargs):
        if str(path)=='/etc/kage-family/configured':return state['marker']
        if path==g.DATA/'config.yaml':return yaml.safe_dump(c) if state['format']=='yaml' else json.dumps(c)
        return original(path,*args,**kwargs)
    monkeypatch.setattr(Path,'read_text',read)
    return c,env,state,checked


@pytest.mark.parametrize('fmt',['json','yaml'])
def test_entrypoint_blocks_bad_topic_config_and_missing_credential(entry,capsys,fmt):
    c,env,state,checked=entry;state['format']=fmt
    assert g.main()==0
    for program in ('kage','claude','codex'):
        assert (str(g.BIN/program),{'root_owned':True}) in checked
    c['agents'][1]['thread_id']=4
    assert g.main()==1
    c['agents'][1]['thread_id']=5
    env['TELEGRAM_BOT_TOKEN']=''
    assert g.main()==1
    assert any(path=='/etc/kage-family/configured' and flags=={'root_owned':True} for path,flags in checked)
    assert 'not-a-real-secret' not in str(capsys.readouterr())


@pytest.mark.parametrize('key,value',[('uid',0),('user','root'),('virt','none'),('virt_exit',1),('marker','unfinished'),('executable',False)])
def test_entrypoint_rejects_host_and_admin(entry,key,value):
    entry[2][key]=value
    assert g.main()==1


@pytest.mark.parametrize('backend',['claude','codex','codex-app-server','gemini'])
def test_per_agent_dispatcher_is_limited_to_installed_subscription_clis(backend):
    c=config();c['agents'][1]['dispatcher']=backend
    assert bool(g.validate_config(c))==(backend=='gemini')


def test_watchdog_clean_restart_is_owned_by_systemd():
    import configparser
    p=configparser.ConfigParser(strict=False,interpolation=None)
    p.read(Path(__file__).parents[2]/'scripts/instance/kage-family.service')
    assert p['Service']['Restart']=='always'
    window=int(p['Unit']['StartLimitIntervalSec']);burst=int(p['Unit']['StartLimitBurst'])
    delay=int(p['Service']['RestartSec'])
    assert delay>0 and window//delay+1<=burst


def test_discovered_unicode_topics_and_more_than_sixteen_topics_survive_restart(entry):
    c,env,state,_=entry;state['format']='yaml'
    for i in range(20):
        c['agents'].append({'name':f'旅遊_{i}','repo_path':f'./agents/旅遊_{i}',
                            'thread_id':i+20,'boundary':{'allowed_roles':['owner']}})
    assert g.main()==0


@pytest.mark.parametrize('uid,mode',[(999,0o644),(0,0o664),(0,0o646)])
def test_root_owned_file_rejects_wrong_owner_or_writable_program(tmp_path,monkeypatch,uid,mode):
    from types import SimpleNamespace
    import stat
    p=tmp_path/'program';p.write_text('fixture')
    original=Path.stat
    state={'uid':0,'mode':0o644}
    def fake_stat(path,*args,**kw):
        if path==p:return SimpleNamespace(st_mode=stat.S_IFREG|state['mode'],st_uid=state['uid'],st_nlink=1)
        return original(path,*args,**kw)
    monkeypatch.setattr(Path,'stat',fake_stat)
    g.safe_file(p,root_owned=True)
    state.update(uid=uid,mode=mode)
    with pytest.raises(ValueError):g.safe_file(p,root_owned=True)


def test_explicit_family_member_and_codex_router_are_supported(entry):
    c,env,_,_=entry
    c['roles']['father']={'chat_id':c['roles']['owner']['chat_id'],'user_id':456,'full_access':False}
    c['agents'][0]['boundary']['allowed_roles'].append('father')
    env['KAGE_CLASSIFIER']='codex'
    assert g.main()==0


@pytest.mark.parametrize('change',['catchall','other-chat','duplicate-id','admin','bool-id'])
def test_member_registration_never_broadens_to_group_or_admin(change):
    c=config();m={'chat_id':c['roles']['owner']['chat_id'],'user_id':456,'full_access':False}
    c['roles']['father']=m
    if change=='catchall':m['user_id']=None
    if change=='other-chat':m['chat_id']=-999
    if change=='duplicate-id':m['user_id']=123
    if change=='admin':m['full_access']=True
    if change=='bool-id':m['user_id']=True
    assert g.validate_config(c)


@pytest.mark.parametrize('backend',['codex','claude'])
def test_router_can_use_installed_cli_only(entry,backend):
    entry[1]['KAGE_CLASSIFIER']=backend
    assert g.main()==0
    entry[1]['KAGE_CLASSIFIER']='gemini'
    assert g.main()==1


def test_explicit_supervisor_can_read_its_family_instance(entry):
    c,_,_,_=entry
    c['routing']['cross_domain_unrestricted']=True
    assert g.main()==0
    c['routing']['supervisor_agent']='財務'
    assert g.main()==1


def test_supervisor_tool_privilege_never_coexists_with_non_owner_members(entry):
    # The flag also auto-approves every supervisor tool call by agent name,
    # whoever asked, so a registered member could reach past topic boundaries.
    c,_,_,_=entry
    c['routing']['cross_domain_unrestricted']=True
    assert g.main()==0
    c['roles']['father']={'chat_id':c['roles']['owner']['chat_id'],'user_id':456,'full_access':False}
    assert g.validate_config(c)==['Cross-domain tool privilege requires an owner-only instance']
    assert g.main()==1
    c['routing']['cross_domain_unrestricted']=False
    assert g.main()==0
