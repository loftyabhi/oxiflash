# OxiFlash - Rufus-inspired bootable USB creator for Linux
# Copyright (C) 2026 OxiFlash contributors
# SPDX-License-Identifier: GPL-3.0-or-later

"""Zero-extraction virtual disk (.vhdx, .qcow2, dynamic .vhd, .vmdk, .vdi) NBD streaming."""

from contextlib import contextmanager
import os
from pathlib import Path
import shutil
import socket
import struct
import subprocess
import tempfile
from threading import Thread
import time

_NBD_MAGIC = 0x4E42444D41474943
_NBD_OPT_MAGIC = 0x49484156454F5054
_NBD_REQUEST_MAGIC = 0x25609513
_NBD_SIMPLE_REPLY_MAGIC = 0x67446698
_NBD_OPT_GO = 7
_NBD_REP_ACK = 1
_NBD_REP_INFO = 3
_NBD_CMD_READ = 0
_NBD_CMD_DISC = 2

VIRTUAL_DISK_FORMATS = {
    ".vhdx": "vhdx",
    ".qcow2": "qcow2",
    ".vmdk": "vmdk",
    ".vdi": "vdi",
}


def _recv_exact(sock, count):
    buf = bytearray()
    while len(buf) < count:
        chunk = sock.recv(count - len(buf))
        if not chunk:
            raise EOFError("Unexpected EOF from qemu-nbd socket")
        buf.extend(chunk)
    return bytes(buf)


@contextmanager
def open_nbd_export(path, fmt):
    """Serve a read-only virtual disk via qemu-nbd over a private Unix socket and yield (sock, size)."""
    if not shutil.which("qemu-nbd"):
        raise ValueError("qemu-nbd (package 'qemu-utils') is required for dynamic VHD/VHDX/QCOW2 images.")
    with tempfile.TemporaryDirectory(prefix="oxiflash-nbd-") as tmpdir:
        sock_path = Path(tmpdir) / "export.sock"
        proc = subprocess.Popen(
            ["qemu-nbd", "--read-only", f"--format={fmt}", f"--socket={sock_path}", str(path)],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
        )
        sock = None
        try:
            for _ in range(80):
                if sock_path.exists():
                    break
                if proc.poll() is not None:
                    err = proc.stderr.read().decode(errors="replace").strip() if proc.stderr else ""
                    raise ValueError(err or f"qemu-nbd failed to open {path.name}")
                time.sleep(0.05)
            if not sock_path.exists():
                raise ValueError(f"Timed out waiting for qemu-nbd socket on {path.name}")

            sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            sock.settimeout(10)
            sock.connect(str(sock_path))
            magic, opt_magic, hs_flags = struct.unpack(">QQH", _recv_exact(sock, 18))
            if magic != _NBD_MAGIC or opt_magic != _NBD_OPT_MAGIC:
                raise ValueError("Invalid NBD server handshake")
            sock.sendall(struct.pack(">I", hs_flags & 3))
            sock.sendall(struct.pack(">QII", _NBD_OPT_MAGIC, _NBD_OPT_GO, 6) + struct.pack(">IH", 0, 0))

            export_size = None
            while True:
                _rm, _ro, rtype, rlen = struct.unpack(">QIII", _recv_exact(sock, 20))
                rdata = _recv_exact(sock, rlen)
                if rtype == _NBD_REP_INFO and len(rdata) >= 12 and struct.unpack(">H", rdata[:2])[0] == 0:
                    export_size = struct.unpack(">QH", rdata[2:12])[0]
                elif rtype == _NBD_REP_ACK:
                    break
                elif rtype & 0x80000000:
                    raise ValueError(f"NBD export negotiation failed (status={rtype})")
            if export_size is None:
                raise ValueError("Missing NBD export size")
            yield sock, export_size
        finally:
            if sock is not None:
                try:
                    sock.sendall(struct.pack(">IHHQQI", _NBD_REQUEST_MAGIC, 0, _NBD_CMD_DISC, 0, 0, 0))
                except OSError:
                    pass
                sock.close()
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
            if proc.stderr is not None:
                proc.stderr.close()


def _nbd_read(sock, offset, length):
    sock.sendall(struct.pack(">IHHQQI", _NBD_REQUEST_MAGIC, 0, _NBD_CMD_READ, offset, offset, length))
    rmagic, err, _handle = struct.unpack(">IIQ", _recv_exact(sock, 16))
    if rmagic != _NBD_SIMPLE_REPLY_MAGIC or err != 0:
        raise OSError(f"NBD read error {err} at offset {offset}")
    return _recv_exact(sock, length)


def probe_virtual_disk(path, fmt):
    """Return (virtual_bytes, first_512_bytes) for any virtual disk supported by qemu-nbd."""
    with open_nbd_export(Path(path), fmt) as (sock, size):
        if size < 512:
            raise ValueError("Virtual disk image is smaller than 512 bytes.")
        head = _nbd_read(sock, 0, 512)
        return size, head


class NbdPipeStreamer:
    """Streams a virtual disk sequentially into a POSIX pipe read fd for oxiflash-core --source-fd."""

    def __init__(self, path, fmt, cancel, chunk_bytes=2 * 1024 * 1024):
        self.path = Path(path)
        self.fmt = fmt
        self.cancel = cancel
        self.chunk_bytes = chunk_bytes
        self.read_fd, self._write_fd = os.pipe()
        self.error = None
        self._thread = Thread(target=self._run, daemon=True)
        self._thread.start()

    def _run(self):
        try:
            with os.fdopen(self._write_fd, "wb", buffering=0) as out:
                self._write_fd = -1
                with open_nbd_export(self.path, self.fmt) as (sock, size):
                    offset = 0
                    while offset < size:
                        if self.cancel.is_set():
                            break
                        ln = min(self.chunk_bytes, size - offset)
                        data = _nbd_read(sock, offset, ln)
                        out.write(data)
                        offset += ln
        except BaseException as exc:  # pragma: no cover - surfaced by wait()
            if not self.cancel.is_set() and not isinstance(exc, BrokenPipeError):
                self.error = exc
        finally:
            if self._write_fd >= 0:
                try:
                    os.close(self._write_fd)
                except OSError:
                    pass

    def close_read(self):
        if self.read_fd >= 0:
            try:
                os.close(self.read_fd)
            except OSError:
                pass
            self.read_fd = -1

    def finish(self):
        self.close_read()
        self._thread.join(timeout=5)
        if self.error is not None:
            raise OSError(str(self.error))
