#!/usr/bin/env python3
"""Open checked workspace files once, then copy or grant the signer access."""
import contextlib
import ctypes
import errno
import os
import pwd
import grp
import tempfile
from contextlib import contextmanager
import stat
import subprocess
import sys

DIRECTORY = os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
FILE = os.O_NONBLOCK | os.O_NOFOLLOW | os.O_CLOEXEC
CONFIG = frozenset(("nucleus.toml", ".env"))
LEDGER = ("tasks.db", "tasks.db-wal", "tasks.db-shm")


def checked(fd, *, uid, kind):
    info = os.fstat(fd)
    if info.st_uid not in uid or not kind(info.st_mode):
        raise ValueError("workspace path has an unexpected owner or type")
    if kind is stat.S_ISREG and info.st_nlink != 1:
        raise ValueError("workspace file has multiple links")
    return info


@contextmanager
def directories(path):
    if not path.startswith("/") or path == "/" or any(x in ("", ".", "..") for x in path[1:].split("/")):
        raise ValueError("workspace directory path must be absolute and normalized")
    with contextlib.ExitStack() as close:
        current = os.open("/", DIRECTORY)
        close.callback(os.close, current)
        opened = {}
        prefix = ""
        for part in path[1:].split("/"):
            current = os.open(part, DIRECTORY, dir_fd=current)
            close.callback(os.close, current)
            prefix += "/" + part
            opened[prefix] = current
        yield opened


def config(root, uid, name):
    if name not in CONFIG:
        raise ValueError("unexpected config file name")
    with directories(root) as dirs:
        checked(dirs[root], uid=(uid,), kind=stat.S_ISDIR)
        fd = os.open(name, FILE, dir_fd=dirs[root])
        with os.fdopen(fd, "rb") as source:
            checked(source.fileno(), uid=(uid,), kind=stat.S_ISREG)
            data = source.read(4 * 1024 * 1024 + 1)
            if len(data) > 4 * 1024 * 1024:
                raise ValueError("workspace config exceeds 4 MiB")
            return data


def install_config(root, uid, name, target_dir, group, keys):
    data = config(root, uid, name)
    if keys:
        lines = [line[7:] if line.startswith(b"export ") else line for line in data.splitlines()]
        selected = []
        for key in keys:
            matches = [line for line in lines if line.startswith(key.encode() + b"=")]
            selected.extend(matches[-1:])
        data = b"\n".join(selected) + (b"\n" if selected else b"")
    gid = grp.getgrnam(group).gr_gid
    with directories(target_dir) as dirs:
        checked(dirs[target_dir], uid=(0,), kind=stat.S_ISDIR)
        # The destination is an installer-owned directory. Write the new
        # settings before replacing its entry, even if the entry was a link.
        fd, stage = tempfile.mkstemp(dir=target_dir)
        try:
            with os.fdopen(fd, "wb") as dest:
                os.fchown(dest.fileno(), 0, gid)
                os.fchmod(dest.fileno(), 0o640)
                dest.write(data)
            os.replace(stage, target_dir + "/" + name)
        finally:
            try:
                os.unlink(stage)
            except FileNotFoundError:
                pass


def mac_acl(fd, uid, perm):
    lib = ctypes.CDLL(None, use_errno=True)
    ptr = ctypes.c_void_p
    pointer = ctypes.POINTER(ptr)

    def function(name, args, returns=ctypes.c_int):
        fn = getattr(lib, name)
        fn.argtypes = args
        fn.restype = returns
        return fn

    def check(result):
        if result == -1:
            error = ctypes.get_errno()
            raise OSError(error, os.strerror(error))

    tag = ctypes.c_int()
    signature = (ctypes.c_ubyte * 16)()
    member = function("mbr_uid_to_uuid", [ctypes.c_uint, ptr])
    if member(uid, signature) != 0:
        raise ValueError("cannot resolve the signer's ACL identity")
    acl_type = 0x100  # ACL_TYPE_EXTENDED
    release = function("acl_free", [ptr])
    get_acl = function("acl_get_fd_np", [ctypes.c_int, ctypes.c_int], ptr)
    raw = get_acl(fd, acl_type)
    if not raw:
        if ctypes.get_errno() not in (errno.ENOENT, getattr(errno, "ENOATTR", -1)):
            check(-1)
        raw = function("acl_init", [ctypes.c_int], ptr)(1)
    if not raw:
        check(-1)
    acl = ptr(raw)
    try:
        entry = ptr()
        permissions = ptr()
        get_entry = function("acl_get_entry", [ptr, ctypes.c_int, pointer])
        get_tag = function("acl_get_tag_type", [ptr, ctypes.POINTER(ctypes.c_int)])
        get_qualifier = function("acl_get_qualifier", [ptr], ptr)
        get_perms = function("acl_get_permset", [ptr, pointer])
        has_perm = function("acl_get_perm_np", [ptr, ctypes.c_int])
        index = 0  # ACL_FIRST_ENTRY
        while get_entry(acl, index, ctypes.byref(entry)) == 0:
            index = -1  # ACL_NEXT_ENTRY
            check(get_tag(entry, ctypes.byref(tag)))
            if tag.value != 1:  # ACL_EXTENDED_ALLOW
                continue
            qualifier = get_qualifier(entry)
            if not qualifier:
                check(-1)
            try:
                if ctypes.string_at(qualifier, 16) == bytes(signature):
                    check(get_perms(entry, ctypes.byref(permissions)))
                    if has_perm(permissions, perm) == 1:
                        return
            finally:
                release(qualifier)
        check(function("acl_create_entry", [pointer, pointer])(ctypes.byref(acl), ctypes.byref(entry)))
        check(function("acl_set_tag_type", [ptr, ctypes.c_int])(entry, 1))
        check(function("acl_set_qualifier", [ptr, ptr])(entry, signature))
        check(get_perms(entry, ctypes.byref(permissions)))
        check(function("acl_add_perm", [ptr, ctypes.c_int])(permissions, perm))
        check(function("acl_set_permset", [ptr, ptr])(entry, permissions))
        check(function("acl_set_fd_np", [ctypes.c_int, ptr, ctypes.c_int])(fd, acl, acl_type))
    finally:
        release(acl)


def access(root, uid, home, user):
    signer = pwd.getpwnam(user)
    memory = root + "/memory"
    with directories(memory) as dirs, contextlib.ExitStack() as close:
        for path in (root, memory):
            checked(dirs[path], uid=(uid,), kind=stat.S_ISDIR)
        parents = []
        for path, fd in reversed(dirs.items()):
            checked(fd, uid=(uid, 0), kind=stat.S_ISDIR)
            parents.append(fd)
            if path == home:
                break
        ledger = {}
        for name in LEDGER:
            try:
                fd = os.open(name, FILE, dir_fd=dirs[memory])
            except FileNotFoundError:
                continue
            close.callback(os.close, fd)
            ledger[name] = (fd, checked(fd, uid=(uid,), kind=stat.S_ISREG))

        def acl(fd, search):
            if sys.platform == "darwin":
                mac_acl(fd, signer.pw_uid, 1 << (3 if search else 1))
            else:
                # Only the child's inherited, checked descriptor is resolved.
                subprocess.run(
                    ["/usr/bin/setfacl", "-m", f"u:{signer.pw_uid}:{'x' if search else 'r'}", "/proc/self/fd/0"],
                    stdin=fd, check=True,
                )

        for fd in parents:
            acl(fd, search=True)
        for fd, _ in ledger.values():
            acl(fd, search=False)
            os.fchown(fd, -1, signer.pw_gid)
        os.fchown(dirs[memory], -1, signer.pw_gid)
        if sys.platform != "darwin":
            mode = stat.S_IMODE(os.fstat(dirs[memory]).st_mode)
            os.fchmod(dirs[memory], mode | stat.S_ISGID)
        if "tasks.db" in ledger:
            fd, _ = ledger["tasks.db"]
            os.fchmod(fd, stat.S_IMODE(os.fstat(fd).st_mode) | stat.S_IRGRP)


def main(args):
    command, root, uid_text, *rest = args
    uid = int(uid_text)
    if command == "read" and len(rest) == 1:
        sys.stdout.buffer.write(config(root, uid, rest[0]))
    elif command == "install" and len(rest) >= 3:
        install_config(root, uid, rest[0], rest[1], rest[2], rest[3:])
    elif command == "access" and len(rest) == 2:
        access(root, uid, *rest)
    else:
        raise ValueError("unknown signer workspace file operation")


if __name__ == "__main__":
    try:
        main(sys.argv[1:])
    except (ValueError, OSError, KeyError, subprocess.SubprocessError) as error:
        sys.exit(f"refused signer workspace file access: {error}")
