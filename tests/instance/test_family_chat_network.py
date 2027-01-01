"""Chat connectivity must retain the bootstrap's host/LAN boundary."""
import copy
import json
import xml.etree.ElementTree as ET

import pytest
from test_family_network import n, plan, OFFLINE, fake

HOSTS=('api.anthropic.com','claude.ai','platform.claude.com',
       'auth.openai.com','chatgpt.com','ws.chatgpt.com','api.telegram.org')


def chat_plan():
    p=plan();p.update(schema=2,profile='chat')
    p['servers']={h:[f'8.8.4.{i+1}'] for i,h in enumerate(HOSTS)}
    return p


def test_chat_only_https_and_dns_no_broad_ethernet_accept():
    p=chat_plan();n.validate_plan(p)
    root=ET.fromstring(n.filter_xml(p))
    assert root.get('name')=='kage-family-chat-v1'
    permitted={('tcp',ips[0],'443') for ips in p['servers'].values()}|{(proto,ip,'53') for proto in ('tcp','udp') for ip in n.DNS}
    observed=set()
    for r in root.findall('rule'):
        if r.get('action')!='accept':continue
        assert len(r)==1 and r.get('direction') in ('in','out')
        e=r[0];assert e.tag in ('arp','ip','tcp','udp')
        if e.tag=='arp':
            assert {e.get('arpsrcipaddr'),e.get('arpdstipaddr')}=={'$IP',n.GATEWAY}
            continue
        outgoing=r.get('direction')=='out'
        src,dst,port=('srcipaddr','dstipaddr','dstportstart') if outgoing else ('dstipaddr','srcipaddr','srcportstart')
        assert e.get(src)=='$IP'
        endpoint=(e.get('protocol') if e.tag=='ip' else e.tag,e.get(dst),e.get(port))
        assert endpoint in permitted
        if e.tag=='ip' and outgoing:observed.add(endpoint)
    assert observed==permitted
    assert any(r.get('action')=='drop' and not len(r) and r.get('direction')=='inout' for r in root.findall('rule'))
    assert any(r.find("mac[@match='no']") is not None for r in root.findall('rule'))
    assert any(r.find("ip[@match='no']") is not None for r in root.findall('rule'))


@pytest.mark.parametrize('change',['unknown-profile','missing-profile','unknown-host','missing-host','private-pin','ipv6-pin','bootstrap-schema'])
def test_chat_plan_rejects_policy_expansion_and_ambiguity(change):
    p=chat_plan()
    if change=='unknown-profile':p['profile']='public'
    if change=='missing-profile':p.pop('profile')
    if change=='unknown-host':p['servers']['evil.test']=['8.8.8.8']
    if change=='missing-host':p['servers'].pop('api.telegram.org')
    if change=='private-pin':p['servers']['api.telegram.org']=['192.168.77.1']
    if change=='ipv6-pin':p['servers']['api.telegram.org']=['2001:4860:4860::8888']
    if change=='bootstrap-schema':p['schema']=1
    with pytest.raises(ValueError):n.validate_plan(p)


def test_chat_nic_and_disconnect_bind_to_selected_policy():
    p=chat_plan();nic=n.interface_xml(p)
    assert ET.fromstring(nic).find('filterref').get('filter')=='kage-family-chat-v1'
    xml=OFFLINE.replace('</devices>',nic+'</devices>')
    assert n.own_interface(xml,p)
    with pytest.raises(ValueError):n.own_interface(xml,plan())
    with pytest.raises(ValueError):n.own_interface(OFFLINE.replace('</devices>',n.interface_xml()+'</devices>'),p)


def test_chat_connect_and_expired_disconnect_use_chat_filter(fake,monkeypatch):
    _,path,s=fake;p=chat_plan();path.write_text(json.dumps(p));original=n.virsh
    def call(args):
        if args[0]=='dumpxml':
            s['commands'].append(args)
            return OFFLINE.replace('</devices>',(n.interface_xml(p) if s['attached'] else '')+'</devices>')
        if args[0]=='nwfilter-list':
            s['commands'].append(args)
            return '' if s['filter'] is None else 'UUID kage-family-chat-v1\n'
        if args[0]=='nwfilter-dumpxml':assert args[1]=='kage-family-chat-v1'
        if args[0]=='attach-device':
            assert ET.fromstring(__import__('pathlib').Path(args[2]).read_text()).find('filterref').get('filter')=='kage-family-chat-v1'
        return original(args)
    monkeypatch.setattr(n,'virsh',call)
    n.connect(path)
    assert s['attached'] and ET.fromstring(s['filter']).get('name')=='kage-family-chat-v1'
    assert ['nwfilter-dumpxml','kage-family-chat-v1'] in s['commands']
    p['created_at']-=86400;path.write_text(json.dumps(p))
    n.disconnect(path);assert not s['attached']


def test_chat_plan_resolves_only_fixed_hosts_and_remains_readonly(fake,monkeypatch,tmp_path):
    _,path,s=fake;calls=[]
    monkeypatch.setattr(n,'command',lambda args:json.dumps([{'dev':'eth0'}]))
    def resolve(h):calls.append(h);return ['8.8.8.8']
    monkeypatch.setattr(n,'resolve_verified',resolve)
    out=tmp_path/'chat';n.make_plan(out,profile='chat')
    assert set(calls)==set(HOSTS)
    p=n.load_plan(out/'plan.json');assert p['profile']=='chat' and p['schema']==2
    assert ET.fromstring((out/'interface.xml').read_text()).find('filterref').get('filter')=='kage-family-chat-v1'
    assert all(a[0] in ('domstate','dumpxml') for a in s['commands'])
    assert n.normal_xml(n.network_xml(p))==n.normal_xml(n.network_xml(plan()))
