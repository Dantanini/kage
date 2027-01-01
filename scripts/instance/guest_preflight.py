#!/usr/bin/env python3
"""Guest start guard. It is NOT evidence that host isolation has been accepted."""
import os
from pathlib import Path
import pwd
import stat
import subprocess
import sys
import yaml

DATA = Path('/var/lib/kage-family/data')
HOME = Path('/var/lib/kage-family/home')
BIN = Path('/opt/kage-family/bin')


def validate_config(cfg):
    """Explicit family identities; no group catch-all or member admin grants."""
    errors = []
    if not isinstance(cfg, dict):
        return ['Require an object configuration']
    roles = cfg.get('roles', {})
    if not isinstance(roles, dict) or 'owner' not in roles:
        return ['Guest must have an explicit owner role']
    owner = roles['owner']
    if not isinstance(owner, dict):
        return ['Require an explicit owner']
    chat, user = owner.get('chat_id'), owner.get('user_id')
    if type(chat) is not int or not -(2**63) < chat < 0 or type(user) is not int or not 0 < user < 2**63:
        errors.append('Require a family group plus an exact owner user ID')
    seen_users = set()
    for name, member in roles.items():
        if not isinstance(name, str) or not name.strip() or not isinstance(member, dict):
            errors.append('Require named explicit member objects')
            continue
        uid = member.get('user_id')
        if (type(uid) is not int or not 0 < uid < 2**63 or uid in seen_users
                or member.get('chat_id') != chat):
            errors.append('Members require unique exact user IDs in the owner group')
        else:
            seen_users.add(uid)
        if name != 'owner' and member.get('full_access', False) is not False:
            errors.append('Only the owner may have administrative full access')
    agents = cfg.get('agents', [])
    if not isinstance(agents, list) or not agents:
        return errors + ['Require explicit guest agents']
    names, paths, threads = set(), set(), set()
    for agent in agents:
        if not isinstance(agent, dict):
            return errors + ['Require object agent entries']
        name, path, thread = agent.get('name'), agent.get('repo_path'), agent.get('thread_id')
        if not isinstance(name, str) or not name.strip() or name in names:
            errors.append('Require unique nonempty agent names')
        elif name:
            names.add(name)
        # Match discovery's direct-child layout, including Chinese topic names.
        leaf = path.removeprefix('./agents/') if isinstance(path, str) else ''
        valid_path = (isinstance(path, str) and path.startswith('./agents/') and leaf
                      and leaf != '.' and '..' not in leaf
                      and not any(c in leaf for c in ('/', '\\', '\0')))
        if not valid_path or path in paths:
            errors.append('Require a distinct direct child of ./agents for each topic')
        else:
            paths.add(path)
        if type(thread) is not int or not 0 < thread < 2**31 or thread in threads:
            errors.append('Require unique positive topic IDs')
        else:
            threads.add(thread)
        boundary = agent.get('boundary', {})
        allowed = boundary.get('allowed_roles') if isinstance(boundary, dict) else None
        if (not isinstance(allowed, list) or not allowed or 'owner' not in allowed
                or any(not isinstance(r, str) or r not in roles for r in allowed)):
            errors.append('Guest boundaries must explicitly name registered roles and owner')
        if agent.get('dispatcher') not in (None, 'claude', 'codex', 'codex-app-server'):
            errors.append('Guest topic backend must use an installed subscription CLI')
    kokoro, routing = cfg.get('kokoro', {}), cfg.get('routing', {})
    if not isinstance(kokoro, dict) or kokoro.get('path') not in paths:
        errors.append('Memory root must be one of the registered guest repositories')
    if not isinstance(routing, dict):
        return errors + ['Require object routing configuration']
    if any(routing.get(k) not in names for k in ('supervisor_agent', 'fallback_agent')):
        errors.append('Supervisor and fallback must be registered guest agents')
    if cfg.get('dev_agent') is not None:
        errors.append('Guest dev agent must remain disabled')
    privileged = routing.get('cross_domain_unrestricted', False)
    if type(privileged) is not bool:
        errors.append('Supervisor cross-domain access must be an explicit boolean')
    elif privileged:
        # The same flag auto-approves every supervisor tool call by agent name,
        # whoever asked: with members it would let them past topic boundaries.
        if set(roles) != {'owner'}:
            errors.append('Cross-domain tool privilege requires an owner-only instance')
        supervisor = next((a for a in agents if a.get('name') == routing.get('supervisor_agent')), None)
        if (supervisor is None or supervisor.get('repo_path') != kokoro.get('path')
                or routing.get('supervisor_agent') != routing.get('fallback_agent')):
            errors.append('Cross-domain access requires the memory-root supervisor and fallback to agree')
    return errors


def check_environment(env):
    errors = []
    if env.get('KAGE_V3_DATA_DIR') != str(DATA) or env.get('HOME') != str(HOME):
        errors.append('Guest data and model HOME must use the new private guest paths')
    backend = env.get('KAGE_DISPATCHER')
    if backend not in ('claude', 'codex', 'codex-app-server'):
        errors.append('Select an independent subscription CLI backend explicitly')
    if env.get('KAGE_CLASSIFIER') not in ('none', 'codex', 'claude'):
        errors.append('Guest classifier must use an installed subscription CLI or none')
    if env.get('KAGE_REVIEWER') != 'none':
        errors.append('Guest auxiliary reviewer remains disabled')
    if not env.get('TELEGRAM_BOT_TOKEN', '').strip():
        errors.append('A separate family bot token has not been configured')
    for key, name in (('CLAUDE_BIN', 'claude'), ('CODEX_BIN', 'codex')):
        if env.get(key) != str(BIN / name):
            errors.append('Model executable overrides must name the installed guest programs')
    return errors


def safe_file(path, *, root_owned=False):
    for p in (*reversed(path.parents), path):
        if p.is_symlink():
            raise ValueError('Symlink is not accepted in guest configuration/program paths')
    st = path.stat()
    if not stat.S_ISREG(st.st_mode) or st.st_nlink != 1:
        raise ValueError('Require an ordinary unlinked guest file')
    if root_owned and (st.st_uid != 0 or st.st_mode & 0o022):
        raise ValueError('Guest launcher/config receipt must be root-owned and not writable by the service')


def main():
    try:
        virt = subprocess.run(['/usr/bin/systemd-detect-virt', '--vm'], capture_output=True, text=True)
        if virt.returncode != 0 or virt.stdout.strip() != 'kvm':
            raise ValueError('Guest guard refuses to run outside a KVM guest')
        if os.geteuid() == 0 or pwd.getpwuid(os.geteuid()).pw_name != 'kage-family':
            raise ValueError('Guest service must run as kage-family, not an administrator')
        marker = Path('/etc/kage-family/configured')
        safe_file(marker, root_owned=True)
        if marker.read_text().strip() != 'family-guest-configured':
            raise ValueError('Guest administrator has not completed configuration')
        errors = check_environment(os.environ)
        safe_file(DATA / 'config.yaml')
        errors.extend(validate_config(yaml.safe_load((DATA / 'config.yaml').read_text())))
        # Per-topic overrides and runtime backend switching can select either CLI.
        for name in ('kage', 'claude', 'codex'):
            program = BIN / name
            safe_file(program, root_owned=True)
            if not os.access(program, os.X_OK):
                errors.append('Guest programs have not been installed executable')
        if errors:
            raise ValueError('; '.join(errors))
    except yaml.YAMLError:
        print('BLOCKED: Invalid guest YAML configuration', file=sys.stderr)
        return 1
    except (OSError, ValueError, KeyError, TypeError) as e:
        # Never print a token, environment dump, config contents or auth data.
        print('BLOCKED: ' + str(e), file=sys.stderr)
        return 1
    print('Guest startup configuration checks passed; host isolation still requires its own acceptance.')
    return 0


if __name__ == '__main__':
    sys.exit(main())
