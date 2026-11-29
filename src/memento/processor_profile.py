"""Owner command: switch the one server processing config between private profiles.

Usage, from the directory that holds the installed runner.py:
    python3 processor_profile.py [--config PATH] [--profiles PATH] [PROFILE]

Without PROFILE it prints the active profile. Profiles live in a private JSON file
(default: processor-profiles.json beside the runner config), for example
    {"name": {"preset": "claude", "command": ["/abs/private/launcher"],
              "model": "label", "effort": "label"}}
Model and effort are labels for this printout; the private launcher sets them.

A switch runs the runner's own native safety check on the new command first, keeps a
private timestamped backup, then atomically replaces only agent, preset and command.
A running tick keeps the config it already loaded; the next timer tick uses the new
one. Nothing here stops a tick, touches leases, or calls systemctl.
"""
import argparse
import json
import shutil
import sys
import time
from pathlib import Path

if __package__:
    from . import runner
else:  # Installed beside the standalone runner.py.
    import runner

LABELS = ('model', 'effort')


def load_profiles(path):
    try:
        info = path.stat()
        if info.st_mode & 0o077:
            raise runner.RunnerError('profiles file must be private')
        profiles = runner.decode(path.read_bytes())
        if not isinstance(profiles, dict) or not profiles:
            raise ValueError('no profiles')
        for profile in profiles.values():
            command = profile['command']
            if (profile['preset'] not in ('pi', 'omp', 'claude', 'codex', 'agy') or not isinstance(command, list)
                    or len(command) != 1 or not isinstance(command[0], str)
                    or any(not isinstance(profile.get(key, ''), str) for key in LABELS)):
                raise ValueError('invalid profile')
        return profiles
    except (OSError, ValueError, KeyError, TypeError, AttributeError) as exc:
        raise runner.RunnerError('invalid processor profiles') from exc


def resolved(command):
    found = shutil.which(command[0])
    return [str(Path(found).absolute())] if found else list(command)


def active(profiles, config):
    for name, profile in profiles.items():
        if profile['preset'] == config['preset'] and resolved(profile['command']) == config['command']:
            return name
    return None


def main(argv=None):
    parser = argparse.ArgumentParser(description='Switch the Memento processing profile for the next tick.')
    parser.add_argument('--config', type=Path, default=runner.default_config())
    parser.add_argument('--profiles', type=Path)
    parser.add_argument('profile', nargs='?')
    args = parser.parse_args(argv)
    config_path = args.config.expanduser().absolute()
    profiles_path = (args.profiles or config_path.parent / 'processor-profiles.json').expanduser().absolute()
    try:
        config = runner.load_config(config_path)
        if config['mode'] != 'server':
            raise runner.RunnerError('only the server processing config has a processing profile')
        profiles = load_profiles(profiles_path)
        changed = False
        if args.profile is not None:
            if args.profile not in profiles:
                raise runner.RunnerError('unknown processor profile')
            chosen = profiles[args.profile]
            # Codex and AGY stay refused here exactly as in a tick.
            command = runner.check_cli(chosen['command'], chosen['preset'])
            if (config['agent'], config['preset'], config['command']) != (chosen['preset'], chosen['preset'], command):
                original = config_path.read_bytes()
                backup = config_path.with_name(config_path.name + '.bak-' + time.strftime('%Y%m%dT%H%M%S'))
                runner.private_write(backup, original)
                updated = {**config, 'agent': chosen['preset'], 'preset': chosen['preset'], 'command': command}
                runner.private_write(config_path, runner.encode(updated) + b'\n')
                try:
                    config = runner.load_config(config_path)
                except runner.RunnerError:
                    runner.private_write(config_path, original)
                    raise
                changed = True
        name = active(profiles, config)
        labels = {key: profiles[name].get(key) for key in LABELS} if name else {}
        print(json.dumps(dict(profile=name, preset=config['preset'], command=config['command'], **labels,
                              changed=changed, takes_effect='next tick' if changed else 'current')))
        return 0
    except runner.RunnerError as exc:
        print('error: ' + str(exc), file=sys.stderr)
        return 1


if __name__ == '__main__':
    sys.exit(main())
