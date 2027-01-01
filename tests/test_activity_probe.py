"""Native helper selection, without reading live data or running a bot."""
import os
from pathlib import Path
import shutil
import subprocess
import pytest

ROOT = Path(__file__).resolve().parents[1]

@pytest.mark.parametrize('native_exit', [0, 1, 2, 7])
def test_native_status_and_output_are_forwarded_without_retry(tmp_path, native_exit):
    scripts = tmp_path / 'scripts'
    scripts.mkdir()
    shutil.copyfile(ROOT / 'scripts/activity_probe.sh', scripts / 'activity_probe.sh')
    helper = tmp_path / 'target/release/kage-busy'
    helper.parent.mkdir(parents=True)
    helper.write_text(f'#!/bin/sh\nprintf "%s\\n" "$*"\nexit {native_exit}\n')
    helper.chmod(0o700)
    # This would fail distinctly if the native result triggered fallback.
    (scripts / 'family_busy.py').write_text('raise SystemExit(99)\n')
    p = subprocess.run(['bash', str(scripts / 'activity_probe.sh'), '--data-dir', 'a b', '--window', '600'], capture_output=True, text=True)
    assert p.returncode == native_exit
    assert p.stdout == '--data-dir a b --window 600\n'


def test_unbuilt_helper_keeps_the_existing_python_cli(tmp_path):
    scripts = tmp_path / 'scripts'
    scripts.mkdir()
    shutil.copyfile(ROOT / 'scripts/activity_probe.sh', scripts / 'activity_probe.sh')
    (scripts / 'family_busy.py').write_text('import sys\nprint(repr(sys.argv[1:]))\nraise SystemExit(1)\n')
    p = subprocess.run(['bash', str(scripts / 'activity_probe.sh'), '--data-dir', 'a b'], capture_output=True, text=True)
    assert p.returncode == 1
    assert p.stdout == "['--data-dir', 'a b']\n"


def test_verification_calls_the_selector():
    import re
    code = (ROOT / 'scripts/verify_pr.sh').read_text()
    fn = code.split('yield_to_family() {', 1)[1].split('\n}', 1)[0]
    fn = '\n'.join(x for x in fn.splitlines() if not x.lstrip().startswith('#'))
    assert re.search(r'bash "\$SCRIPT_DIR/' + 'activity_' + r'probe.sh" --data-dir', fn)


def test_verification_yields_on_native_busy_result(tmp_path):
    scripts = tmp_path / 'scripts'
    scripts.mkdir()
    shutil.copyfile(ROOT / 'scripts/activity_probe.sh', scripts / 'activity_probe.sh')
    helper = tmp_path / 'target/release/kage-busy'
    helper.parent.mkdir(parents=True)
    helper.write_text('#!/bin/sh\necho synthetic-busy\nexit 0\n')
    helper.chmod(0o700)
    (scripts / 'family_busy.py').write_text('raise SystemExit(1)\n')
    source = (ROOT / 'scripts/verify_pr.sh').read_text()
    body = 'yield_to_family() {' + source.split('yield_to_family() {', 1)[1].split('\n}', 1)[0] + '\n}'
    p = subprocess.run(['bash', '-c', body + '\nSCRIPT_DIR=$1; mutants_yield_waited=0; mutants_yield=none; yield_to_family; echo "$mutants_yield"', 'test', str(scripts)], env={**os.environ, 'KAGE_VERIFY_YIELD_MAX':'0'}, capture_output=True, text=True)
    assert p.returncode == 0
    assert p.stdout == 'timed_out\n'
