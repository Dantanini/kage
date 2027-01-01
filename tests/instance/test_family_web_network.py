"""Public web access must keep the host/LAN boundary of the chat profile."""
import ipaddress
import json
import xml.etree.ElementTree as ET

import pytest
from test_family_network import n, plan, OFFLINE, fake
from test_family_chat_network import chat_plan

# Addresses a compromised guest must never reach, whatever else is opened.
NON_PUBLIC=('192.168.250.1',      # the host end of the family bridge
            '192.168.77.1','192.168.77.8',  # a LAN gateway and a LAN host
            '100.64.0.8',      # Tailscale
            '169.254.169.254','127.0.0.1','10.1.2.3','172.16.0.1','172.31.255.254',
            '224.0.0.1','255.255.255.255','0.0.0.0','198.18.0.1','192.0.2.1')
PUBLIC=('1.1.1.1','8.8.8.8','142.250.72.14','104.16.132.229','172.15.255.255','172.32.0.1',
        '100.63.255.255','100.128.0.1','192.167.255.255','192.169.0.1','11.0.0.1')


def web_plan():
    p=plan();p.update(schema=2,profile='web');p['servers']={}
    return p


def rules(p=None):
    return ET.fromstring(n.filter_xml(p or web_plan())).findall('rule')


def covers(element,prefix,address):
    net=ipaddress.IPv4Network(f"{element.get(prefix+'ipaddr')}/{element.get(prefix+'ipmask')}")
    return ipaddress.IPv4Address(address) in net


def test_web_opens_only_https_to_any_address_plus_pinned_dns():
    p=web_plan();n.validate_plan(p)
    root=ET.fromstring(n.filter_xml(p))
    assert root.get('name')=='kage-family-web-v1'
    dns={(proto,ip,'53') for proto in ('tcp','udp') for ip in n.DNS}
    seen=set()
    for r in root.findall('rule'):
        if r.get('action')!='accept':continue
        assert len(r)==1 and r.get('direction') in ('in','out')
        e=r[0];assert e.tag in ('arp','ip','tcp','udp'), 'unbounded Ethernet accept'
        if e.tag=='arp':
            assert {e.get('arpsrcipaddr'),e.get('arpdstipaddr')}=={'$IP',n.GATEWAY}
            continue
        outgoing=r.get('direction')=='out'
        guest,remote,port=('srcipaddr','dstipaddr','dstportstart') if outgoing else ('dstipaddr','srcipaddr','srcportstart')
        assert e.get(guest)=='$IP'
        proto=e.get('protocol') if e.tag=='ip' else e.tag
        if e.get(remote) is None:
            # The one open rule: TCP 443 only, never a port range or another protocol.
            assert (proto,e.get(port))==('tcp','443')
            assert set(e.attrib)=={guest,port}|({'protocol'} if e.tag=='ip' else set())
            seen.add((e.tag,r.get('direction')))
        else:
            assert (proto,e.get(remote),e.get(port)) in dns
    assert seen=={('ip','out'),('ip','in'),('tcp','out')}
    assert any(r.get('action')=='drop' and not len(r) and r.get('direction')=='inout' for r in root.findall('rule'))
    assert any(r.get('action')=='drop' and r.get('direction')=='inout' and r.find('all') is not None and not r.find('all').attrib
               for r in root.findall('rule'))
    assert any(r.find("mac[@match='no']") is not None for r in root.findall('rule'))
    assert any(r.find("ip[@match='no']") is not None for r in root.findall('rule'))


@pytest.mark.parametrize('address',NON_PUBLIC)
def test_non_public_addresses_are_dropped_before_the_open_accept(address):
    rs=rules()
    ethernet_open=[int(r.get('priority')) for r in rs if r.get('action')=='accept' and r.find('ip') is not None
                   and r.find('ip').get('dstipaddr') is None and r.find('ip').get('srcipaddr') in ('$IP',None)]
    ip_open=[int(r.get('priority')) for r in rs if r.get('action')=='accept' and r.find('tcp') is not None
             and r.find('tcp').get('dstipaddr') is None]
    assert ethernet_open and ip_open
    # Ethernet level, both directions: does not depend on bridge netfilter.
    out=[int(r.get('priority')) for r in rs if r.get('action')=='drop' and r.get('direction')=='out'
         and r.find('ip') is not None and r.find('ip').get('dstipaddr') and set(r.find('ip').attrib)=={'dstipaddr','dstipmask'}
         and covers(r.find('ip'),'dst',address)]
    incoming=[int(r.get('priority')) for r in rs if r.get('action')=='drop' and r.get('direction')=='in'
              and r.find('ip') is not None and r.find('ip').get('srcipaddr') not in (None,'$IP')
              and set(r.find('ip').attrib)=={'srcipaddr','srcipmask'} and covers(r.find('ip'),'src',address)]
    assert out and max(out)<min(ethernet_open), 'destination must be refused before HTTPS is admitted'
    assert incoming and max(incoming)<min(ethernet_open), 'replies may only come from public addresses'
    # IP layer as well, for hosts where bridge netfilter does apply.
    layer3=[int(r.get('priority')) for r in rs if r.get('action')=='drop' and r.get('direction')=='out'
            and r.find('all') is not None and r.find('all').get('dstipaddr') and covers(r.find('all'),'dst',address)]
    assert layer3 and max(layer3)<min(ip_open)


def test_blocked_ranges_cover_every_non_global_address_and_no_common_public_one():
    blocked=[ipaddress.IPv4Network(x) for x in n.WEB_BLOCKED]
    inside=lambda a: any(ipaddress.IPv4Address(a) in net for net in blocked)
    tails=('0.0.1','64.0.1','168.1.1','254.169.254','18.0.1','51.100.1','0.113.1','88.99.1','0.2.1','16.0.1','31.255.254','255.255.255')
    for first in range(256):
        for tail in tails:
            address=f'{first}.{tail}'
            ip=ipaddress.IPv4Address(address)
            # Same definition of "not public" that pinned profiles use for their endpoints.
            if not ip.is_global or ip.is_multicast:
                assert inside(address), address
    for address in PUBLIC:
        assert ipaddress.IPv4Address(address).is_global and not inside(address), address
    for net in blocked:
        for ip in (net[0],net[-1]):
            assert not ip.is_global or ip.is_multicast, net


@pytest.mark.parametrize('change',['pinned-host','servers-list','unknown-profile','bootstrap-schema','missing-profile'])
def test_web_plan_rejects_pins_and_ambiguity(change):
    p=web_plan()
    if change=='pinned-host':p['servers']['evil.test']=['8.8.8.8']
    if change=='servers-list':p['servers']=[]
    if change=='unknown-profile':p['profile']='everything'
    if change=='bootstrap-schema':p['schema']=1
    if change=='missing-profile':p.pop('profile')
    with pytest.raises(ValueError):n.validate_plan(p)


def test_other_profiles_gain_no_open_rule():
    for p in (plan(),chat_plan()):
        for r in rules(p):
            if r.get('action')!='accept' or r[0].tag=='arp':continue
            remote='dstipaddr' if r.get('direction')=='out' else 'srcipaddr'
            assert r[0].get(remote) not in (None,'$IP')
        assert not any(r.get('action')=='drop' and len(r) and r[0].get('dstipmask') for r in rules(p))


def test_web_nic_and_disconnect_bind_to_the_web_filter():
    p=web_plan();nic=n.interface_xml(p)
    assert ET.fromstring(nic).find('filterref').get('filter')=='kage-family-web-v1'
    xml=OFFLINE.replace('</devices>',nic+'</devices>')
    assert n.own_interface(xml,p)
    with pytest.raises(ValueError):n.own_interface(xml,chat_plan())
    with pytest.raises(ValueError):n.own_interface(OFFLINE.replace('</devices>',n.interface_xml(chat_plan())+'</devices>'),p)


def test_web_connect_and_expired_disconnect_use_the_web_filter(fake,monkeypatch):
    _,path,s=fake;p=web_plan();path.write_text(json.dumps(p));original=n.virsh
    def call(args):
        if args[0]=='dumpxml':
            s['commands'].append(args)
            return OFFLINE.replace('</devices>',(n.interface_xml(p) if s['attached'] else '')+'</devices>')
        if args[0]=='nwfilter-list':
            s['commands'].append(args)
            return '' if s['filter'] is None else 'UUID kage-family-web-v1\n'
        if args[0]=='nwfilter-dumpxml':assert args[1]=='kage-family-web-v1'
        if args[0]=='attach-device':
            assert ET.fromstring(__import__('pathlib').Path(args[2]).read_text()).find('filterref').get('filter')=='kage-family-web-v1'
        return original(args)
    monkeypatch.setattr(n,'virsh',call)
    n.connect(path)
    assert s['attached'] and ET.fromstring(s['filter']).get('name')=='kage-family-web-v1'
    assert ['nwfilter-dumpxml','kage-family-web-v1'] in s['commands']
    p['created_at']-=86400;path.write_text(json.dumps(p))
    n.disconnect(path);assert not s['attached']


def test_web_plan_resolves_nothing_and_remains_readonly(fake,monkeypatch,tmp_path):
    _,path,s=fake
    monkeypatch.setattr(n,'command',lambda args:json.dumps([{'dev':'eth0'}]))
    def resolve(h):raise AssertionError('the web profile pins no host: '+h)
    monkeypatch.setattr(n,'resolve_verified',resolve)
    out=tmp_path/'web';n.make_plan(out,profile='web')
    p=n.load_plan(out/'plan.json');assert p['profile']=='web' and p['schema']==2 and p['servers']=={}
    assert ET.fromstring((out/'interface.xml').read_text()).find('filterref').get('filter')=='kage-family-web-v1'
    assert ET.fromstring((out/'filter.xml').read_text()).get('name')=='kage-family-web-v1'
    assert all(a[0] in ('domstate','dumpxml') for a in s['commands'])
    assert n.normal_xml(n.network_xml(p))==n.normal_xml(n.network_xml(plan()))


def test_command_line_offers_the_web_profile(monkeypatch):
    seen={}
    monkeypatch.setattr(n,'make_plan',lambda output,profile='bootstrap':seen.update(profile=profile))
    monkeypatch.setattr(n.sys if hasattr(n,'sys') else __import__('sys'),'argv',['family_network.py','plan','--output','/tmp/x','--profile','web'])
    n.main()
    assert seen=={'profile':'web'}
