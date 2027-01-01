#!/usr/bin/env python3
"""Plan/connect/disconnect a pinned bootstrap or chat NIC on kage-family.

Uses the invoking administrator's existing libvirt permission, never sudo,
never changes the primary service or the default libvirt network. The bootstrap
and chat profiles are pinned endpoints, not general Internet access; the web
profile opens outbound HTTPS to public addresses only. None is proof of a
working chatbot.
"""
import argparse
import contextlib
import fcntl
import hashlib
import ipaddress
import json
import os
from pathlib import Path
import re
import socket
import ssl
import stat
import subprocess
import tempfile
import time
import urllib.parse
import urllib.request
import uuid
import xml.etree.ElementTree as ET

DOMAIN='kage-family'
NETWORK='kage-family-bootstrap'
FILTER='kage-family-bootstrap-v2'
BRIDGE='virbr-kagefam'
MAC='52:54:00:00:00:02'
GATEWAY='192.168.250.1'
GUEST='192.168.250.2'
DNS=('1.1.1.1','9.9.9.9')
HOSTS=('archive.ubuntu.com','security.ubuntu.com')
# Deployment endpoint policy, not model routing. Keep exact hosts: no wildcards,
# arbitrary destinations or plaintext HTTP for authentication/model traffic.
CHAT_HOSTS=('api.anthropic.com','claude.ai','platform.claude.com',
            'auth.openai.com','chatgpt.com','ws.chatgpt.com','api.telegram.org')
CHAT_FILTER='kage-family-chat-v1'
# Looking things up needs arbitrary public sites, so the web profile cannot pin
# hosts. It refuses every destination that is not globally routed instead: the
# host end of this bridge, the LAN, Tailscale, link-local metadata, multicast.
WEB_FILTER='kage-family-web-v1'
WEB_BLOCKED=('0.0.0.0/8','10.0.0.0/8','100.64.0.0/10','127.0.0.0/8','169.254.0.0/16',
             '172.16.0.0/12','192.0.0.0/24','192.0.2.0/24','192.168.0.0/16',
             '198.18.0.0/15','198.51.100.0/24','203.0.113.0/24','224.0.0.0/4','240.0.0.0/4')
ENV={'PATH':'/usr/sbin:/usr/bin:/sbin:/bin','LC_ALL':'C','HOME':str(Path.home())}


def command(args):
    r=subprocess.run(args,env=ENV,capture_output=True,text=True,timeout=90)
    if r.returncode:
        raise ValueError('Command failed: '+str(args[:3])+'; '+r.stderr.strip()[:500])
    return r.stdout


def virsh(args):
    return command(['/usr/bin/virsh','--connect','qemu:///system',*args])


def primary():
    result=dict(line.split('=',1) for line in command(['/usr/bin/systemctl','show','kage.service',
                '-p','MainPID','-p','User','-p','ActiveState']).splitlines() if '=' in line)
    if result.get('ActiveState')!='active' or result.get('MainPID') in (None,'0'):
        raise ValueError('Primary service must already be active')
    return result


def check_offline(xml):
    root=ET.fromstring(xml)
    if root.tag!='domain' or root.get('type')!='kvm' or root.findtext('name')!=DOMAIN:
        raise ValueError('Expected existing family KVM domain')
    uuid.UUID(root.findtext('uuid',''))
    if (root.findtext('resource/partition')!='/machine/family' or
        root.find("seclabel[@model='apparmor'][@type='dynamic'][@relabel='yes']") is None):
        raise ValueError('Existing family resource/AppArmor boundary required')
    try:
        uid,gid=map(int,root.findtext("seclabel[@model='dac']/label",'').split(':'))
    except ValueError:
        raise ValueError('Existing unprivileged DAC identity required') from None
    if min(uid,gid)<=0 or any('{' in e.tag for e in root.iter()):
        raise ValueError('Unexpected family identity or QEMU extensions')
    if any(root.findall('devices/'+tag) for tag in ('interface','filesystem','hostdev')):
        raise ValueError('Require offline family baseline without host shares/passthrough')
    return root


def check_uplink(uplink):
    if not re.fullmatch(r'[A-Za-z0-9_.-]{1,15}',uplink) or uplink==BRIDGE:
        raise ValueError('Invalid uplink')
    # Pin to a real physical interface, not a VPN or another VM bridge.
    if not (Path('/sys/class/net')/uplink/'device').exists():
        raise ValueError('Require a physical uplink')
    routes=json.loads(command(['/usr/sbin/ip','-j','route','show','default']))
    if {r.get('dev') for r in routes}!={uplink}:
        raise ValueError('Default uplink changed or is ambiguous; make a new plan')


def profile_settings(p):
    if type(p.get('schema')) is int and p['schema']==1 and 'profile' not in p:
        return FILTER,HOSTS,(80,443)
    if type(p.get('schema')) is int and p['schema']==2 and p.get('profile')=='chat':
        return CHAT_FILTER,CHAT_HOSTS,(443,)
    if type(p.get('schema')) is int and p['schema']==2 and p.get('profile')=='web':
        return WEB_FILTER,(),(443,)
    raise ValueError('Unknown network profile/schema')


def validate_plan(p, *, fresh=True):
    _,hosts,_=profile_settings(p)
    keys={'schema','created_at','uplink','servers','offline_xml','offline_sha256'}
    if p['schema']==2: keys.add('profile')
    if set(p)!=keys: raise ValueError('Unknown plan schema')
    if type(p['created_at']) is not int or (fresh and not 0<=time.time()-p['created_at']<=3600):
        raise ValueError('Plan expired; regenerate before connecting')
    if not re.fullmatch(r'[A-Za-z0-9_.-]{1,15}',p['uplink']) or p['uplink']==BRIDGE:
        raise ValueError('Invalid uplink')
    if not isinstance(p['servers'],dict) or set(p['servers'])!=set(hosts):
        raise ValueError('Only fixed hosts of the selected network profile are allowed')
    for addresses in p['servers'].values():
        if not isinstance(addresses,list) or not 1<=len(addresses)<=32:
            raise ValueError('Expected bounded nonempty IPv4 pins')
        for value in addresses:
            ip=ipaddress.IPv4Address(value)
            if str(ip)!=value or not ip.is_global or ip.is_multicast:
                raise ValueError('Bootstrap pins must be global unicast IPv4')
    if hashlib.sha256(p['offline_xml'].encode()).hexdigest()!=p['offline_sha256']:
        raise ValueError('Baseline digest mismatch')
    check_offline(p['offline_xml'])


def filter_xml(p):
    validate_plan(p)
    filter_name,_,ports=profile_settings(p)
    root=ET.Element('filter',name=filter_name,chain='root')
    def rule(action,direction,priority,proto=None,**attrs):
        r=ET.SubElement(root,'rule',action=action,direction=direction,priority=str(priority))
        if proto: ET.SubElement(r,proto,attrs)
    rule('drop','out',-1000,'mac',match='no',srcmacaddr='$MAC')
    rule('drop','out',-990,'ip',match='no',srcipaddr='$IP')
    for opcode in ('Request','Reply'):
        rule('accept','out',-800,'arp',hwtype='1',protocoltype='0x0800',opcode=opcode,
             arpsrcmacaddr='$MAC',arpsrcipaddr='$IP',arpdstipaddr=GATEWAY)
        rule('accept','in',-800,'arp',hwtype='1',protocoltype='0x0800',opcode=opcode,
             arpsrcipaddr=GATEWAY,arpdstipaddr='$IP')
    endpoints=[('tcp',address,str(port))
               for address in sorted({ip for values in p['servers'].values() for ip in values})
               for port in ports]
    endpoints += [(proto,address,'53') for address in DNS for proto in ('tcp','udp')]
    if filter_name==WEB_FILTER:
        # Refuse non-public addresses in both directions before HTTPS is admitted,
        # at Ethernet level first so the boundary holds without bridge netfilter.
        for network in map(ipaddress.IPv4Network,WEB_BLOCKED):
            address,mask=str(network.network_address),str(network.prefixlen)
            rule('drop','out',-750,'ip',dstipaddr=address,dstipmask=mask)
            rule('drop','in',-750,'ip',srcipaddr=address,srcipmask=mask)
            rule('drop','out',50,'all',dstipaddr=address,dstipmask=mask)
        for port in map(str,ports):
            rule('accept','out',-700,'ip',protocol='tcp',srcipaddr='$IP',dstportstart=port)
            rule('accept','in',-700,'ip',protocol='tcp',dstipaddr='$IP',srcportstart=port)
            rule('accept','out',100,'tcp',srcipaddr='$IP',dstportstart=port)
    # Enforce endpoint pins in ebtables itself: never broadly admit IPv4.
    # This still isolates host/LAN when bridge-nf-call-iptables is disabled.
    for proto,address,port in endpoints:
        rule('accept','out',-700,'ip',protocol=proto,srcipaddr='$IP',dstipaddr=address,dstportstart=port)
        rule('accept','in',-700,'ip',protocol=proto,srcipaddr=address,dstipaddr='$IP',srcportstart=port)
        rule('accept','out',100,proto,srcipaddr='$IP',dstipaddr=address,dstportstart=port)
    rule('drop','inout',1000)  # all other Ethernet, including VLAN and IPv6
    # libvirt's default statematch creates only established reverse traffic.
    rule('drop','inout',999,'all')
    return ET.tostring(root,encoding='unicode')


def network_xml(p):
    validate_plan(p)
    return f'''<network ipv6="no"><name>{NETWORK}</name>
<forward mode="nat" dev="{p['uplink']}"><nat><port start="1024" end="65535"/></nat></forward>
<bridge name="{BRIDGE}" stp="on" delay="0"/>
<mac address="52:54:00:fa:10:01"/><port isolated="yes"/>
<dns enable="no"/><ip address="{GATEWAY}" prefix="24"/>
</network>'''


def interface_xml(p=None):
    filter_name=FILTER if p is None else profile_settings(p)[0]
    return f'''<interface type="network"><mac address="{MAC}"/>
<source network="{NETWORK}"/><model type="virtio"/><link state="up"/>
<filterref filter="{filter_name}"><parameter name="IP" value="{GUEST}"/></filterref>
<bandwidth><inbound average="1024" peak="2048"/><outbound average="1024" peak="2048"/></bandwidth>
</interface>'''


def normal_xml(xml):
    root=ET.fromstring(xml)
    for e in list(root):
        if e.tag=='uuid': root.remove(e)
    if root.tag=='network' and root.get('ipv6')=='no':
        root.attrib.pop('ipv6')  # omitted by libvirt: default remains disabled
    for arp in root.iter('arp'):
        if 'protocoltype' in arp.attrib:
            arp.set('protocoltype',hex(int(arp.get('protocoltype'),0)))
    # libvirt materializes the forward dev as an equivalent interface entry.
    forward=root.find('forward')
    if forward is not None:
        for e in list(forward):
            if e.tag=='interface' and e.attrib=={'dev':forward.get('dev')} and not len(e):
                forward.remove(e)
    def tree(e):
        children=tuple(tree(c) for c in e)
        if e.tag=='network': children=tuple(sorted(children))
        return (e.tag,tuple(sorted(e.attrib.items())),(e.text or '').strip(),children)
    return tree(root)


def require_equal(actual,expected):
    if normal_xml(actual)!=normal_xml(expected):
        raise ValueError('libvirt readback differs from the planned policy; no unfiltered fallback')


def own_interface(xml,p=None):
    filter_name=FILTER if p is None else profile_settings(p)[0]
    root=ET.fromstring(xml)
    interfaces=root.findall('devices/interface')
    if not interfaces: return False
    if len(interfaces)!=1:
        raise ValueError('Unexpected family interfaces; refusing to modify')
    nic=interfaces[0]
    for path,key,value in (('mac','address',MAC),('source','network',NETWORK),('filterref','filter',filter_name),
                           ("filterref/parameter[@name='IP']",'value',GUEST)):
        e=nic.find(path)
        if e is None or e.get(key)!=value:
            raise ValueError('Unexpected family interface; refusing to modify')
    if nic.get('type')!='network': raise ValueError('Unexpected interface type')
    return True


def load_plan(path, *, fresh=True):
    st=path.lstat()
    if not stat.S_ISREG(st.st_mode) or st.st_uid!=os.geteuid() or st.st_mode&0o077 or st.st_size>65536:
        raise ValueError('Plan must be a private regular file owned by the invoking administrator')
    p=json.loads(path.read_text());validate_plan(p,fresh=fresh)
    return p


@contextlib.contextmanager
def plan_lock(path):
    fd=os.open(str(path)+'.lock',os.O_CREAT|os.O_NOFOLLOW|os.O_WRONLY,0o600)
    try:
        fcntl.flock(fd,fcntl.LOCK_EX|fcntl.LOCK_NB)
        yield
    finally:
        os.close(fd)


def connect(path):
    p=load_plan(path)
    filter_name=profile_settings(p)[0]
    with plan_lock(path):
        before=primary();check_uplink(p['uplink'])
        if virsh(['domstate',DOMAIN]).strip()!='running':
            raise ValueError('Family VM must already be running; this tool does not boot it')
        inactive=virsh(['dumpxml',DOMAIN,'--inactive'])
        check_offline(inactive)
        if hashlib.sha256(inactive.encode()).hexdigest()!=p['offline_sha256']:
            raise ValueError('Family baseline changed; make a new plan')
        check_offline(virsh(['dumpxml',DOMAIN]))
        with tempfile.TemporaryDirectory(prefix='kage-family-net-') as temp:
            out=Path(temp)
            for name,xml in (('filter.xml',filter_xml(p)),('network.xml',network_xml(p)),('interface.xml',interface_xml(p))):
                (out/name).write_text(xml)
            if filter_name not in {line.split()[-1] for line in virsh(['nwfilter-list']).splitlines() if line.strip()}:
                virsh(['nwfilter-define',str(out/'filter.xml')])
            require_equal(virsh(['nwfilter-dumpxml',filter_name]),filter_xml(p))
            if NETWORK not in virsh(['net-list','--all','--name']).splitlines():
                virsh(['net-define',str(out/'network.xml')])
            require_equal(virsh(['net-dumpxml',NETWORK]),network_xml(p))
            # Explicitly keep bootstrap network manual, no host reboot autostart.
            virsh(['net-autostart',NETWORK,'--disable'])
            info=virsh(['net-info',NETWORK])
            if not re.search(r'^Active:\s+yes\s*$',info,re.M):
                virsh(['net-start',NETWORK])
            else:
                # Start is idempotent only when inactive; active is already ready.
                pass
            virsh(['attach-device',DOMAIN,str(out/'interface.xml'),'--live','--config'])
        if not own_interface(virsh(['dumpxml',DOMAIN]),p) or not own_interface(virsh(['dumpxml',DOMAIN,'--inactive']),p):
            raise ValueError('Family NIC was not present in both live/persistent definitions; disconnect before retry')
        if primary()!=before:
            raise ValueError('Primary service changed concurrently; inspect before continuing')
        print('CONNECTED: profile-filtered NIC attached; configure the guest static address next. No chatbot is online.')


def disconnect(path):
    p=load_plan(path,fresh=False)
    with plan_lock(path):
        expected_uuid=ET.fromstring(p['offline_xml']).findtext('uuid')
        state=virsh(['domstate',DOMAIN]).strip()
        if state not in ('running','shut off'):
            raise ValueError('Family VM must be running or shut off for disconnect')
        scopes=['--live','--config'] if state=='running' else ['--config']
        queries=[['dumpxml',DOMAIN] if scope=='--live' else ['dumpxml',DOMAIN,'--inactive'] for scope in scopes]
        xmls=[virsh(query) for query in queries]
        if any(ET.fromstring(xml).findtext('uuid')!=expected_uuid for xml in xmls):
            raise ValueError('Family domain identity changed')
        present=[own_interface(xml,p) for xml in xmls]
        for exists,scope in zip(present,scopes):
            if exists: virsh(['detach-interface',DOMAIN,'network','--mac',MAC,scope])
        if any(own_interface(virsh(query),p) for query in queries):
            raise ValueError('NIC detach still pending; inspect family VM')
        print('DISCONNECTED: family VM is offline; disk, filter, and network definitions retained.')


def resolve_verified(host):
    query=urllib.parse.urlencode({'name':host,'type':'A'})
    req=urllib.request.Request('https://cloudflare-dns.com/dns-query?'+query,headers={'Accept':'application/dns-json'})
    with urllib.request.urlopen(req,timeout=20) as response:
        answer=json.loads(response.read(65537))
    if answer.get('Status')!=0: raise ValueError('Bootstrap DNS resolution failed')
    addresses=sorted({r['data'] for r in answer.get('Answer',[]) if r.get('type')==1})
    if not 1<=len(addresses)<=32: raise ValueError('No bounded IPv4 answer')
    context=ssl.create_default_context()
    for value in addresses:
        ip=ipaddress.IPv4Address(value)
        if not ip.is_global or ip.is_multicast: raise ValueError('DNS returned non-public address')
        # Pin only endpoints that also prove the expected TLS hostname.
        with socket.create_connection((value,443),timeout=10) as sock:
            with context.wrap_socket(sock,server_hostname=host): pass
    return addresses


def make_plan(output,profile='bootstrap'):
    if profile not in ('bootstrap','chat','web'): raise ValueError('Unknown network profile')
    hosts={'bootstrap':HOSTS,'chat':CHAT_HOSTS,'web':()}[profile]
    primary()
    if virsh(['domstate',DOMAIN]).strip()!='running': raise ValueError('Start the offline guest first')
    xml=virsh(['dumpxml',DOMAIN,'--inactive']);check_offline(xml)
    routes=json.loads(command(['/usr/sbin/ip','-j','route','show','default']))
    devices={r.get('dev') for r in routes}
    if len(devices)!=1: raise ValueError('Ambiguous uplink')
    uplink=devices.pop();check_uplink(uplink)
    p={'schema':1,'created_at':int(time.time()),'uplink':uplink,
       'servers':{host:resolve_verified(host) for host in hosts},'offline_xml':xml,
       'offline_sha256':hashlib.sha256(xml.encode()).hexdigest()}
    if profile!='bootstrap': p.update(schema=2,profile=profile)
    validate_plan(p)
    output.mkdir(mode=0o700,parents=False,exist_ok=False)
    files={'plan.json':json.dumps(p,indent=2)+'\n','filter.xml':filter_xml(p),
           'network.xml':network_xml(p),'interface.xml':interface_xml(p),
           'guest-netplan.yaml':json.dumps({'network':{'version':2,'ethernets':{'family':{
               'match':{'macaddress':MAC},'set-name':'family0','dhcp4':False,'dhcp6':False,
               'accept-ra':False,'link-local':[],'addresses':[GUEST+'/24'],
               'routes':[{'to':'default','via':GATEWAY}],'nameservers':{'addresses':list(DNS)}}}}},indent=2)+'\n'}
    for name,text in files.items():
        fd=os.open(output/name,os.O_CREAT|os.O_EXCL|os.O_NOFOLLOW|os.O_WRONLY,0o600)
        with os.fdopen(fd,'w') as f: f.write(text)
    print('PLANNED: no libvirt or host network changes. Plan expires after one hour.')
    print(str(output/'plan.json'))


def main():
    parser=argparse.ArgumentParser(description=__doc__)
    sub=parser.add_subparsers(dest='action',required=True)
    planner=sub.add_parser('plan')
    planner.add_argument('--output',type=Path,required=True)
    planner.add_argument('--profile',choices=('bootstrap','chat','web'),default='bootstrap')
    for action in ('connect','disconnect'): sub.add_parser(action).add_argument('--plan',type=Path,required=True)
    args=parser.parse_args()
    try:
        if args.action=='plan': make_plan(args.output,profile=args.profile)
        elif args.action=='connect': connect(args.plan)
        else: disconnect(args.plan)
    except (OSError,ValueError,KeyError,TypeError,ET.ParseError,subprocess.SubprocessError) as e:
        parser.exit(1,'STOPPED: '+str(e)+'\n')


if __name__=='__main__': main()
