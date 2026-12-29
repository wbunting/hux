"""Run on each native release runner, before publishing any artifacts."""
import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import zipfile


target = sys.argv[1]
windows = 'windows' in target
exe = Path('target', target, 'release', 'hux.exe' if windows else 'hux')
version = subprocess.check_output([exe, '--version'], text=True).strip()
if not version.startswith('hux ') or (
    os.getenv('GITHUB_REF_TYPE') == 'tag' and version != 'hux ' + os.environ['GITHUB_REF_NAME'][1:]
):
    sys.exit(f'Unexpected binary version: {version}')
print(version, target)
config = subprocess.check_output([exe, 'init', '--toml', '--stdout'], text=True)
if '\napproval = "ask"\n' not in config:
    sys.exit('Unexpected default approval mode')
files = [exe, Path('LICENSE'), Path('README.md'), Path('config.example.toml')]
Path('dist').mkdir(exist_ok=True)
out = Path('dist', 'hux-' + target + ('.zip' if windows else '.tar.gz'))
if windows:
    with zipfile.ZipFile(out, 'w', compression=zipfile.ZIP_DEFLATED) as archive:
        for path in files:
            archive.write(path, path.name)
else:
    with tarfile.open(out, 'w:gz') as archive:
        for path in files:
            archive.add(path, path.name)
digest = hashlib.sha256(out.read_bytes()).hexdigest()
Path(str(out) + '.sha256').write_bytes(f'{digest}  {out.name}\n'.encode('ascii'))
