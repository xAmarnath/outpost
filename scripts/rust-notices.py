"""Collect locked Rust dependency notices from Cargo's downloaded sources."""
import json
from pathlib import Path
import subprocess

root = Path(__file__).resolve().parent.parent
metadata = json.loads(subprocess.check_output(
    ['cargo', 'metadata', '--locked', '--format-version', '1'], cwd=root, text=True))
members = set(metadata['workspace_members'])
sections = ['Rust dependency notices\nGenerated from Cargo.lock by scripts/rust-notices.py.\n'
            'Includes build, test and platform-specific dependencies.\n']
missing = []
for package in sorted(metadata['packages'], key=lambda p: (p['name'], p['version'])):
    if package['id'] in members:
        continue
    folder = Path(package['manifest_path']).parent
    files = {p for p in folder.iterdir() if p.is_file() and
             p.name.upper().startswith(('LICENSE', 'LICENCE', 'COPYING', 'NOTICE', 'UNLICENSE', 'COPYRIGHT', 'AUTHORS'))}
    if package.get('license_file'):
        files.add(folder / package['license_file'])
    for subdir in ('licenses', 'LICENSES'):
        if (folder / subdir).is_dir():
            files.update(p for p in (folder / subdir).rglob('*') if p.is_file())
    heading = f"{package['name']} {package['version']}\nLicense: {package.get('license') or 'see text'}\nSource: {package.get('repository') or package.get('source') or folder.name}"
    sections.append('\n' + '=' * 72 + '\n' + heading + '\n' + '=' * 72)
    if not files:
        supplement = root / 'docs/licenses/rust' / f"{package['name']}-{package['version']}.txt"
        if supplement.is_file():
            sections.append(supplement.read_text(encoding='utf-8'))
        else:
            missing.append(package['name'])
    for path in sorted(files):
        sections.append('\n' + path.relative_to(folder).as_posix() + '\n\n' + path.read_text(encoding='utf-8', errors='replace'))
(root / 'docs/RUST-THIRD-PARTY-NOTICES.txt').write_text('\n'.join(sections), encoding='utf-8', newline='\n')
print('Generated docs/RUST-THIRD-PARTY-NOTICES.txt')
if missing:
    raise SystemExit('Review packages with no bundled license text: ' + ', '.join(missing))
