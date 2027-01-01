"""Policy and call-site tests for the family bootstrap network."""
import hashlib
import importlib.util
import json
from pathlib import Path
from types import SimpleNamespace
import time
import xml.etree.ElementTree as ET

import pytest

PATH=Path(__file__).parents[2]/'scripts/instance/family_network.py'
spec=importlib.util.spec_from_file_location('family_network',PATH)
n=importlib.util.module_from_spec(spec)
spec.loader.exec_module(n)

OFFLINE='''<domain type="kvm"><name>kage-family</name><uuid>00000000-0000-4000-8000-000000000002</uuid>
<resource><partition>/machine/family</partition></resource><devices><emulator>/usr/bin/qemu-system-x86_64</emulator></devices>
<seclabel model="apparmor" type="dynamic" relabel="yes"/>
<seclabel model="dac" type="static" relabel="yes"><label>+995:+982</label></seclabel></domain>'''


def plan():
    return {'schema':1,'created_at':int(time.time()),'uplink':'eth0',
            'servers':{'archive.ubuntu.com':['185.125.190.81'],'security.ubuntu.com':['91.189.91.82']},
            'offline_xml':OFFLINE,'offline_sha256':hashlib.sha256(OFFLINE.encode()).hexdigest()}


def test_filter_only_allows_pinned_public_servers_and_dns():
    p=plan();root=ET.fromstring(n.filter_xml(p))
    rules=root.findall('rule')
    accepts=[r for r in rules if r.get('action')=='accept' and len(r) and r[0].tag in ('tcp','udp')]
    permitted={(r[0].tag,r[0].get('dstipaddr'),r[0].get('dstportstart')) for r in accepts}
    assert permitted=={('tcp',ip,str(port)) for ip in ('185.125.190.81','91.189.91.82') for port in (80,443)}|{(proto,ip,'53') for proto in ('tcp','udp') for ip in n.DNS}
    assert all(r.get('direction')=='out' and r.get('statematch','true')=='true' and r[0].get('srcipaddr')=='$IP' for r in accepts)
    assert any(r.get('action')=='drop' and r.get('direction')=='inout' and r.find('all') is not None for r in rules)
    assert any(r.get('action')=='drop' and r.get('direction')=='inout' and not len(r) for r in rules)
    assert not root.findall('filterref')


def test_layer_two_allows_only_gateway_arp_and_spoof_guard():
    rules=ET.fromstring(n.filter_xml(plan())).findall('rule')
    arps=[r.find('arp') for r in rules if r.get('action')=='accept' and r.find('arp') is not None]
    assert len(arps)==4
    assert all({a.get('arpsrcipaddr'),a.get('arpdstipaddr')}=={'$IP',n.GATEWAY} for a in arps)
    assert all(a.get('opcode') in ('Request','Reply') for a in arps)
    assert any(r.get('action')=='drop' and r.find("mac[@match='no'][@srcmacaddr='$MAC']") is not None for r in rules)
    assert any(r.get('action')=='drop' and r.find("ip[@match='no'][@srcipaddr='$IP']") is not None for r in rules)
    assert not any(r.get('action')=='accept' and r.find("mac[@protocolid='ipv6']") is not None for r in rules)


@pytest.mark.parametrize('ip',['127.0.0.1','192.168.77.8','100.64.0.8','169.254.169.254','224.0.0.1','::1'])
def test_non_public_pin_is_rejected(ip):
    p=plan();p['servers']['archive.ubuntu.com']=[ip]
    with pytest.raises(ValueError): n.validate_plan(p)


def test_plan_rejects_stale_unknown_or_modified_baseline():
    p=plan();p['created_at']-=3601
    with pytest.raises(ValueError): n.validate_plan(p)
    p=plan();p['servers']['evil.test']=['8.8.8.8']
    with pytest.raises(ValueError): n.validate_plan(p)
    p=plan();p['offline_xml']=p['offline_xml'].replace('kage-family','other')
    with pytest.raises(ValueError): n.validate_plan(p)


def test_nat_has_no_dhcp_dns_ipv6_or_shared_bridge():
    root=ET.fromstring(n.network_xml(plan()))
    assert root.find('forward').attrib=={'mode':'nat','dev':'eth0'}
    assert root.find('bridge').get('name')==n.BRIDGE
    assert root.find('dns').get('enable')=='no'
    assert root.get('ipv6')=='no'
    assert not root.findall('.//dhcp')
    assert root.find('port').get('isolated')=='yes'


def test_interface_has_fixed_filter_ip_and_no_learning():
    root=ET.fromstring(n.interface_xml())
    assert root.get('type')=='network'
    assert root.find('source').get('network')==n.NETWORK
    assert root.find('filterref').get('filter')==n.FILTER
    assert root.find("filterref/parameter[@name='IP']").get('value')==n.GUEST
    assert root.find('link').get('state')=='up'


@pytest.mark.parametrize('device',['interface','filesystem','hostdev'])
def test_offline_baseline_rejects_existing_host_or_network_devices(device):
    xml=OFFLINE.replace('</devices>',f'<{device}/></devices>')
    with pytest.raises(ValueError): n.check_offline(xml)


@pytest.fixture
def fake(monkeypatch,tmp_path):
    p=plan();path=tmp_path/'plan.json';path.write_text(json.dumps(p));path.chmod(0o600)
    state={'commands':[],'filter':None,'net':None,'attached':False,'fail_filter':False,'fail_attach':False,'net_active':False}
    def call(args):
        state['commands'].append(args)
        command=args[0]
        if command=='domstate': return 'running\n'
        if command=='dumpxml':
            return OFFLINE.replace('</devices>',(n.interface_xml() if state['attached'] else '')+'</devices>')
        if command=='nwfilter-list':
            assert args==['nwfilter-list'], 'native nwfilter-list has no --name option'
            return '' if state['filter'] is None else 'UUID '+n.FILTER+'\n'
        if command=='net-list': return '' if state['net'] is None else n.NETWORK+'\n'
        if command=='nwfilter-define': state['filter']=Path(args[1]).read_text();return ''
        if command=='nwfilter-dumpxml':
            return '<filter name="bad"/>' if state['fail_filter'] else state['filter']
        if command=='net-define': state['net']=Path(args[1]).read_text();return ''
        if command=='net-dumpxml': return state['net']
        if command=='net-start': state['net_active']=True;return ''
        if command=='net-autostart': return ''
        if command=='net-info': return 'Active: '+('yes' if state['net_active'] else 'no')+'\nAutostart: no\n'
        if command=='attach-device':
            if state['fail_attach']: raise ValueError('fixture attach failed')
            state['attached']=True;return ''
        if command=='detach-interface': state['attached']=False;return ''
        raise AssertionError(args)
    monkeypatch.setattr(n,'virsh',call)
    monkeypatch.setattr(n,'primary',lambda:{'MainPID':'2330','User':'owner','ActiveState':'active'})
    monkeypatch.setattr(n,'check_uplink',lambda uplink:None)
    return p,path,state


def test_connect_attaches_only_after_filter_and_network_readback(fake):
    p,path,s=fake
    n.connect(path)
    cmds=[a[0] for a in s['commands']]
    assert cmds.index('nwfilter-dumpxml')<cmds.index('net-dumpxml')<cmds.index('net-start')<cmds.index('attach-device')
    attach=next(a for a in s['commands'] if a[0]=='attach-device')
    assert attach[1]=='kage-family' and attach[-2:]==['--live','--config']
    assert s['attached']
    assert not any(a[0] in ('start','destroy','undefine') for a in s['commands'])


def test_filter_mismatch_stops_before_any_network_or_nic(fake):
    p,path,s=fake;s['fail_filter']=True
    with pytest.raises(ValueError): n.connect(path)
    assert not s['attached'] and s['net'] is None


def test_connect_failure_does_not_fallback_to_unfiltered_nic(fake):
    p,path,s=fake;s['fail_attach']=True
    with pytest.raises(ValueError): n.connect(path)
    assert len([a for a in s['commands'] if a[0]=='attach-device'])==1
    assert s['filter'] is not None and not s['attached']


def test_disconnect_detaches_only_expected_family_mac(fake):
    p,path,s=fake;s['attached']=True
    n.disconnect(path)
    detach=[a for a in s['commands'] if a[0]=='detach-interface']
    assert len(detach)==2
    assert all(a[:5]==['detach-interface','kage-family','network','--mac',n.MAC] for a in detach)
    assert not s['attached']
    assert not any(a[0] in ('nwfilter-undefine','net-undefine','destroy') for a in s['commands'])


def test_disconnect_refuses_unknown_nic(fake,monkeypatch):
    p,path,s=fake
    original=n.virsh
    monkeypatch.setattr(n,'virsh',lambda a:OFFLINE.replace('</devices>',n.interface_xml().replace(n.FILTER,'other')+'</devices>') if a[0]=='dumpxml' else original(a))
    with pytest.raises(ValueError): n.disconnect(path)
    assert not any(a[0]=='detach-interface' for a in s['commands'])


@pytest.mark.parametrize('running',[True,False])
def test_disconnect_does_not_claim_offline_until_readback_loses_nic(fake,monkeypatch,capsys,running):
    p,path,s=fake;s['attached']=True;original=n.virsh
    def call(args):
        if args[0]=='domstate': return 'running' if running else 'shut off'
        if args[0]=='detach-interface':
            s['commands'].append(args)
            return ''  # libvirt accepted unplug; guest has not completed it
        return original(args)
    monkeypatch.setattr(n,'virsh',call)
    with pytest.raises(ValueError,match='pending'): n.disconnect(path)
    assert 'DISCONNECTED' not in capsys.readouterr().out
    assert len([a for a in s['commands'] if a[0]=='detach-interface'])==(2 if running else 1)


def test_native_libvirt_equivalent_xml_normalization():
    p=plan()
    native_filter=n.filter_xml(p).replace('0x0800','0x800')
    n.require_equal(native_filter,n.filter_xml(p))
    root=ET.fromstring(n.network_xml(p));root.attrib.pop('ipv6')
    port=root.find('port');root.remove(port);root.insert(5,port)
    ET.SubElement(root.find('forward'),'interface',dev=p['uplink'])
    n.require_equal(ET.tostring(root,encoding='unicode'),n.network_xml(p))
    root.set('ipv6','yes')
    with pytest.raises(ValueError): n.require_equal(ET.tostring(root,encoding='unicode'),n.network_xml(p))


def test_disconnect_shutoff_vm_clears_persistent_nic(fake,monkeypatch):
    p,path,s=fake;s['attached']=True
    original=n.virsh
    def call(args):
        if args[0]=='domstate': return 'shut off\n'
        if args[0]=='detach-interface' and '--live' in args: raise ValueError('domain is not running')
        return original(args)
    monkeypatch.setattr(n,'virsh',call)
    n.disconnect(path)
    detach=[a for a in s['commands'] if a[0]=='detach-interface']
    assert len(detach)==1 and detach[0][-1]=='--config'
    assert not s['attached']


@pytest.mark.parametrize('running,live,config', [(True,True,False),(True,False,True),(False,False,True)])
def test_expired_plan_disconnects_only_present_live_or_config_nic(fake,monkeypatch,running,live,config):
    p,path,s=fake
    p['created_at']-=86400
    path.write_text(json.dumps(p))
    present={'--live':live,'--config':config}
    def call(args):
        s['commands'].append(args)
        if args[0]=='domstate': return 'running' if running else 'shut off'
        if args[0]=='dumpxml':
            scope='--config' if '--inactive' in args else '--live'
            return OFFLINE.replace('</devices>',(n.interface_xml() if present[scope] else '')+'</devices>')
        if args[0]=='detach-interface':
            assert args==['detach-interface',n.DOMAIN,'network','--mac',n.MAC,args[-1]]
            assert present[args[-1]], 'must not detach an absent live/config interface'
            present[args[-1]]=False
            return ''
        raise AssertionError(args)
    monkeypatch.setattr(n,'virsh',call)
    n.disconnect(path)
    assert not any(present.values())
    scopes=[a[-1] for a in s['commands'] if a[0]=='detach-interface']
    assert scopes==(['--live'] if live else ['--config'])


def test_network_mismatch_blocks_start_and_attach(fake,monkeypatch):
    p,path,s=fake;original=n.virsh
    monkeypatch.setattr(n,'virsh',lambda a:'<network><name>wrong</name></network>' if a[0]=='net-dumpxml' else original(a))
    with pytest.raises(ValueError): n.connect(path)
    assert not any(a[0] in ('net-start','attach-device') for a in s['commands'])


def test_connect_refuses_changed_inactive_baseline(fake,monkeypatch):
    p,path,s=fake;original=n.virsh
    changed=OFFLINE.replace('<devices>','<vcpu>2</vcpu><devices>')
    monkeypatch.setattr(n,'virsh',lambda a:changed if a[0]=='dumpxml' and '--inactive' in a else original(a))
    with pytest.raises(ValueError): n.connect(path)
    assert not any(a[0]=='nwfilter-define' for a in s['commands'])


def test_connect_refuses_live_only_host_share(fake,monkeypatch):
    p,path,s=fake;original=n.virsh
    changed=OFFLINE.replace('</devices>','<filesystem/></devices>')
    monkeypatch.setattr(n,'virsh',lambda a:changed if a==['dumpxml',n.DOMAIN] else original(a))
    with pytest.raises(ValueError): n.connect(path)
    assert not any(a[0]=='nwfilter-define' for a in s['commands'])


def test_connect_checks_attach_readback_and_keeps_network_manual(fake,monkeypatch):
    p,path,s=fake;original=n.virsh
    def call(args):
        result=original(args)
        if args[0]=='attach-device': s['attached']=False
        return result
    monkeypatch.setattr(n,'virsh',call)
    with pytest.raises(ValueError): n.connect(path)
    assert ['net-autostart',n.NETWORK,'--disable'] in s['commands']


def test_ethernet_ipv4_allowlist_does_not_depend_on_bridge_netfilter():
    p=plan();rules=ET.fromstring(n.filter_xml(p)).findall('rule')
    assert not any(r.get('action')=='accept' and r.find("mac[@protocolid='ipv4']") is not None for r in rules)
    expected={('tcp',ip,str(port)) for ip in ('185.125.190.81','91.189.91.82') for port in (80,443)}|{(proto,ip,'53') for proto in ('tcp','udp') for ip in n.DNS}
    # Inspect every accept, not just the expected directions/spellings. An
    # inout IP/MAC accept would bypass pins before bridge netfilter sees it.
    for r in rules:
        if r.get('action')!='accept': continue
        assert len(r)==1 and r.get('direction') in ('in','out')
        e=r[0];direction=r.get('direction')
        assert e.tag in ('arp','ip','tcp','udp'), 'unbounded Ethernet accept'
        if e.tag=='arp':
            assert e.get('opcode') in ('Request','Reply')
            src,dst=('$IP',n.GATEWAY) if direction=='out' else (n.GATEWAY,'$IP')
            wanted={'hwtype':'1','protocoltype':'0x0800','opcode':e.get('opcode'),
                    'arpsrcipaddr':src,'arpdstipaddr':dst}
            if direction=='out': wanted['arpsrcmacaddr']='$MAC'
            assert e.attrib==wanted
        elif e.tag=='ip':
            guest,remote,port=('srcipaddr','dstipaddr','dstportstart') if direction=='out' else ('dstipaddr','srcipaddr','srcportstart')
            assert set(e.attrib)=={'protocol',guest,remote,port}
            assert e.get(guest)=='$IP'
            assert (e.get('protocol'),e.get(remote),e.get(port)) in expected
        else:
            assert direction=='out'
            assert set(e.attrib)=={'srcipaddr','dstipaddr','dstportstart'}
            assert e.get('srcipaddr')=='$IP'
            assert (e.tag,e.get('dstipaddr'),e.get('dstportstart')) in expected
    out=[r.find('ip') for r in rules if r.get('direction')=='out' and r.get('action')=='accept' and r.find('ip') is not None]
    incoming=[r.find('ip') for r in rules if r.get('direction')=='in' and r.get('action')=='accept' and r.find('ip') is not None]
    assert {(e.get('protocol'),e.get('dstipaddr'),e.get('dstportstart')) for e in out}==expected
    assert all(e.get('srcipaddr')=='$IP' for e in out)
    assert {(e.get('protocol'),e.get('srcipaddr'),e.get('srcportstart')) for e in incoming}==expected
    assert all(e.get('dstipaddr')=='$IP' for e in incoming)


def test_connect_calls_uplink_validation_before_changes(fake,monkeypatch):
    p,path,s=fake
    def deny(_): raise ValueError('uplink changed')
    monkeypatch.setattr(n,'check_uplink',deny)
    with pytest.raises(ValueError): n.connect(path)
    assert not s['commands']


def test_connect_refuses_stopped_vm_before_changes(fake,monkeypatch):
    p,path,s=fake;original=n.virsh
    monkeypatch.setattr(n,'virsh',lambda a:'shut off\n' if a[0]=='domstate' else original(a))
    with pytest.raises(ValueError): n.connect(path)
    assert not any(a[0] in ('nwfilter-define','net-define','attach-device') for a in s['commands'])


def test_spoof_drops_run_outbound_before_ethernet_accepts_and_default_drops_last():
    rules=ET.fromstring(n.filter_xml(plan())).findall('rule')
    ethernet_accepts=[r for r in rules if r.get('action')=='accept' and len(r) and r[0].tag in ('mac','ip','arp')]
    ip_accepts=[r for r in rules if r.get('action')=='accept' and len(r) and r[0].tag in ('tcp','udp')]
    assert ethernet_accepts and ip_accepts
    for proto,attribute in (('mac','srcmacaddr'),('ip','srcipaddr')):
        expected='$MAC' if proto=='mac' else '$IP'
        guards=[r for r in rules if r.get('action')=='drop' and r.find(proto) is not None and r.find(proto).get('match')=='no' and r.find(proto).get(attribute)==expected]
        assert len(guards)==1
        guard=guards[0]
        assert guard.get('direction')=='out', 'spoof guard must apply to guest-originated frames'
        assert int(guard.get('priority'))<min(int(r.get('priority')) for r in ethernet_accepts), 'spoof drops must run before any Ethernet accept'
    for defaults,accepts in (([r for r in rules if r.get('action')=='drop' and not len(r)],ethernet_accepts),([r for r in rules if r.get('action')=='drop' and r.find('all') is not None],ip_accepts)):
        assert len(defaults)==1 and defaults[0].get('direction')=='inout'
        assert int(defaults[0].get('priority'))>max(int(r.get('priority')) for r in accepts), 'default drop must not shadow permitted traffic'


def test_valid_but_changed_uuid_requires_matching_plan_digest():
    p=plan();p['offline_xml']=p['offline_xml'].replace('00000000-0000-4000-8000-000000000002','11111111-1111-4111-8111-111111111111')
    n.check_offline(p['offline_xml'])  # still a valid domain; only the digest can reject it
    with pytest.raises(ValueError,match='digest'): n.validate_plan(p)


@pytest.mark.parametrize('physical,routes,allowed',[(True,['eth0'],True),(False,['eth0'],False),(True,['tailscale0'],False),(True,['eth0','wlan0'],False)])
def test_uplink_requires_device_and_unique_current_default(monkeypatch,physical,routes,allowed):
    original=Path.exists
    monkeypatch.setattr(Path,'exists',lambda p:physical if str(p)=='/sys/class/net/eth0/device' else original(p))
    def command(args):
        assert args==['/usr/sbin/ip','-j','route','show','default']
        return json.dumps([{'dev':dev} for dev in routes])
    monkeypatch.setattr(n,'command',command)
    if allowed: n.check_uplink('eth0')
    else:
        with pytest.raises(ValueError): n.check_uplink('eth0')


def test_disconnect_refuses_recreated_same_name_domain(fake,monkeypatch):
    p,path,s=fake;s['attached']=True;original=n.virsh
    def call(args):
        result=original(args)
        if args[0]=='dumpxml': return result.replace('00000000-0000-4000-8000-000000000002','11111111-1111-4111-8111-111111111111')
        return result
    monkeypatch.setattr(n,'virsh',call)
    with pytest.raises(ValueError): n.disconnect(path)
    assert not any(a[0]=='detach-interface' for a in s['commands'])


@pytest.mark.parametrize('address,tls_valid', [('185.125.190.81',True),('185.125.190.81',False),('192.168.1.1',True)])
def test_resolution_requires_public_address_and_hostname_tls(monkeypatch,address,tls_valid):
    import contextlib
    calls=[]
    class Response:
        def read(self,size): return json.dumps({'Status':0,'Answer':[{'type':1,'data':address}]}).encode()
    def urlopen(req,timeout):
        assert req.full_url.startswith('https://cloudflare-dns.com/dns-query?')
        assert 'archive.ubuntu.com' in req.full_url
        return contextlib.nullcontext(Response())
    monkeypatch.setattr(n.urllib.request,'urlopen',urlopen)
    def connect(endpoint,timeout):
        calls.append(('socket',endpoint));return contextlib.nullcontext(object())
    class Context:
        def wrap_socket(self,sock,server_hostname):
            calls.append(('tls',server_hostname))
            if not tls_valid: raise n.ssl.SSLCertVerificationError('bad certificate')
            return contextlib.nullcontext(object())
    def default_context(): calls.append(('default-trust',));return Context()
    monkeypatch.setattr(n.socket,'create_connection',connect)
    monkeypatch.setattr(n.ssl,'create_default_context',default_context)
    if address.startswith('192.'):
        with pytest.raises(ValueError): n.resolve_verified('archive.ubuntu.com')
        assert not any(c[0]=='socket' for c in calls)
    elif not tls_valid:
        with pytest.raises(n.ssl.SSLCertVerificationError): n.resolve_verified('archive.ubuntu.com')
    else:
        assert n.resolve_verified('archive.ubuntu.com')==[address]
        assert calls==[('default-trust',),('socket',(address,443)),('tls','archive.ubuntu.com')]


def test_make_plan_resolves_both_hosts_privately_without_libvirt_mutations(fake,monkeypatch,tmp_path):
    p,path,s=fake;calls=[]
    monkeypatch.setattr(n,'command',lambda args:json.dumps([{'dev':'eth0'}]))
    def resolve(host): calls.append(host);return p['servers'][host]
    monkeypatch.setattr(n,'resolve_verified',resolve)
    output=tmp_path/'generated';n.make_plan(output)
    assert calls==list(n.HOSTS)
    assert output.stat().st_mode&0o777==0o700
    assert all(f.stat().st_mode&0o777==0o600 for f in output.iterdir())
    assert n.load_plan(output/'plan.json')['servers']==p['servers']
    assert all(a[0] in ('domstate','dumpxml') for a in s['commands'])
