import json
import os

import pytest

from memento import processor_profile, runner


def write_private(path, value):
    path.write_text(json.dumps(value))
    os.chmod(path, 0o600)


@pytest.fixture
def host(tmp_path, monkeypatch):
    config = tmp_path / 'runner.json'
    write_private(config, dict(uid=os.getuid(), client_uid='uid-1', agent='pi', preset='pi', command=['/opt/pi-launcher'],
                               mode='server', timezone='UTC', url='http://127.0.0.1:1', deadline_seconds=600,
                               consolidation_start='01:00', consolidation_end='08:00'))
    write_private(tmp_path / 'processor-profiles.json', {
        'terra-pi': dict(preset='pi', command=['/opt/pi-launcher'], model='m-pi', effort='e-pi'),
        'sonnet': dict(preset='claude', command=['/opt/claude-launcher'], model='m-claude', effort='e-claude'),
        'terra': dict(preset='codex', command=['/opt/codex-launcher']),
    })
    checked = []

    def check_cli(command, preset):
        checked.append((command, preset))
        if preset == 'codex':
            raise runner.RunnerError('refused')
        return list(command)
    monkeypatch.setattr(runner, 'check_cli', check_cli)
    monkeypatch.setattr(processor_profile.shutil, 'which', lambda name: name)
    return config, checked


def run(config, capsys, *argv):
    code = processor_profile.main(['--config', str(config), *argv])
    out = capsys.readouterr()
    return code, json.loads(out.out) if out.out else None, out.err


def test_switch_patches_only_processor_fields_and_keeps_a_backup(host, capsys):
    config, checked = host
    before = json.loads(config.read_text())
    code, shown, _ = run(config, capsys, 'sonnet')
    assert code == 0 and checked == [(['/opt/claude-launcher'], 'claude')]
    assert shown == dict(profile='sonnet', preset='claude', command=['/opt/claude-launcher'], model='m-claude',
                         effort='e-claude', changed=True, takes_effect='next tick')
    after = json.loads(config.read_text())
    assert after == {**before, 'agent': 'claude', 'preset': 'claude', 'command': ['/opt/claude-launcher']}
    backups = list(config.parent.glob('runner.json.bak-*'))
    assert len(backups) == 1 and json.loads(backups[0].read_text()) == before
    assert config.stat().st_mode & 0o777 == 0o600 and backups[0].stat().st_mode & 0o777 == 0o600
    # Switching back restores the original processor and reports it active.
    code, shown, _ = run(config, capsys, 'terra-pi')
    assert code == 0 and shown['profile'] == 'terra-pi' and json.loads(config.read_text()) == before


def test_status_and_same_profile_do_not_write(host, capsys):
    config, _ = host
    stamp = config.stat().st_mtime_ns
    assert run(config, capsys)[1] == dict(profile='terra-pi', preset='pi', command=['/opt/pi-launcher'], model='m-pi',
                                          effort='e-pi', changed=False, takes_effect='current')
    assert run(config, capsys, 'terra-pi')[1]['changed'] is False
    assert config.stat().st_mtime_ns == stamp and not list(config.parent.glob('runner.json.bak-*'))


@pytest.mark.parametrize('profile', ['terra', 'missing'])
def test_refused_or_unknown_profile_leaves_config_untouched(host, capsys, profile):
    config, _ = host
    before = config.read_bytes()
    code, shown, err = run(config, capsys, profile)
    assert code == 1 and shown is None and err.startswith('error: ')
    assert config.read_bytes() == before and not list(config.parent.glob('runner.json.bak-*'))


def test_client_config_and_public_profiles_are_refused(host, capsys):
    config, _ = host
    profiles = config.parent / 'processor-profiles.json'
    os.chmod(profiles, 0o644)
    assert run(config, capsys, 'sonnet')[0] == 1
    os.chmod(profiles, 0o600)
    value = json.loads(config.read_text())
    write_private(config, {**value, 'mode': 'client'})
    assert run(config, capsys, 'sonnet')[0] == 1
    assert json.loads(config.read_text())['preset'] == 'pi'
