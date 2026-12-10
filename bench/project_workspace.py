"""Scratch directories for benchmarks whose saved seeds embed absolute paths."""
import os
import shutil
import tempfile
from contextlib import contextmanager
from pathlib import Path


@contextmanager
def project_workspace(seed, out, work=Path('/tmp/projects-open')):
    if not seed:
        with tempfile.TemporaryDirectory(prefix=f'{work.name}-', dir='/tmp') as directory:
            yield Path(directory)
        return

    # The seed records each bot's absolute workspace and the workspace of
    # its historical turns. Recreate those folders at the original path.
    if any(Path(path).resolve().is_relative_to(work.resolve()) for path in (seed, out)):
        raise SystemExit(f'Keep seed and output paths outside the temporary workspace {work}')
    try:
        work.mkdir(mode=0o700)
    except FileExistsError:
        raise SystemExit(f'{work} is occupied. If a benchmark is running, wait for it. '
                         'Otherwise move the existing path aside before retrying.') from None
    owned, owner = work.stat(), os.getpid()
    try:
        yield work
    finally:
        try:
            current = work.lstat()
        except FileNotFoundError:
            current = None
        if os.getpid() == owner and current and os.path.samestat(owned, current):
            shutil.rmtree(work)
