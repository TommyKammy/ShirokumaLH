"""Require a private, standalone source clone for each operating-system principal."""
import os
from pathlib import Path
import stat


def private_clone(root):
    uid = os.geteuid()
    root = Path(root).resolve()
    if any(name in os.environ for name in ("GIT_DIR", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY",
                                            "GIT_ALTERNATE_OBJECT_DIRECTORIES", "GIT_WORK_TREE")):
        raise ValueError("external Git directory")
    if (root.stat().st_mode & 0o077) or root.stat().st_uid != uid:
        raise ValueError("private clone required")
    for parent in root.parents:
        metadata = parent.stat()
        if metadata.st_uid not in (0, uid) or (metadata.st_mode & 0o022 and
                                               not metadata.st_mode & stat.S_ISVTX):
            raise ValueError("untrusted parent of private clone")
    for folder in (root / ".git", root / "scripts", root / "docs"):
        if not folder.is_dir() or folder.is_symlink():
            raise ValueError("standalone source required")
        for path in (folder, *folder.rglob("*")):
            info = path.lstat()
            if info.st_uid != uid or info.st_mode & 0o022 or not (
                    stat.S_ISDIR(info.st_mode) or stat.S_ISREG(info.st_mode)):
                raise ValueError("unprotected source: " + str(path.relative_to(root)))
    if (root / ".git/objects/info/alternates").exists() or (root / ".git/commondir").exists():
        raise ValueError("shared Git storage")
    for name in ("scripts/stage3f_00a", "docs/measurements/stage-3f-00a/profile.json"):
        if not (root / name).exists():
            raise ValueError("incomplete source")
