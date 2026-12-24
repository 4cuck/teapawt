"""Drop PostgreSQL pages that went bad in memory, and nothing else.

PostgreSQL reads its files through the kernel's page cache. When that RAM
flips a bit, the page fails its checksum although the file is fine, and so
does every later read until the kernel happens to drop the copy.

Follow the server logs. For each page PostgreSQL refuses, compare the cached
copy with the disk. If only the copy is wrong, take those 4 KB of RAM out of
use until the next boot and let the page be read again. Never write to a
database file, delete a row or turn off a checksum. A page that is also wrong
on disk is reported and left alone.

Run as root: finding and retiring RAM needs CAP_SYS_ADMIN.
"""

import argparse
import ctypes
import mmap
import os
import re
import struct
import sys
import time
from contextlib import contextmanager
from datetime import datetime, timezone


BLOCK = 8192
PAGE = 4096
SEGMENT = 1 << 17  # blocks in each 1 GB file
CHUNK = 1 << 20
POLL = 0.25
TRIES = 5
QUIET = 600  # seconds before another look at a page this cannot fix
MAX_FLIPS = 8  # more is another version of the page, not bad RAM
MAX_RETIRED = 1 << 14  # pages of RAM, 64 MB
RETIRE = "/sys/devices/system/memory/soft_offline_page"
# HWPOISON, or NOPAGE where memmap= keeps the kernel away from the RAM.
OUT_OF_USE = 1 << 19 | 1 << 20  # include/uapi/linux/kernel-page-flags.h
POPULATE_READ = 22  # madvise: like a read, but reports a missing page

# Digits only: a statement quoted in the log cannot lead out of the data
# directory. Each bad page has its own line, also in a read of many blocks.
REPORT = re.compile(
    rb'invalid page in block ([0-9]{1,10}) of relation '
    rb'"((?:base/[0-9]{1,10}|global)/[0-9]{1,10}(?:_fsm|_vm|_init)?)"')

# src/include/storage/checksum_impl.h
PRIME = 16777619
BASES = (
    0x5B1F36E9, 0xB8525960, 0x02AB50AA, 0x1DE66D2A, 0x79FF467A, 0x9BB9F8A3, 0x217E7CD2, 0x83E13D2C,
    0xF8D4474F, 0xE39EB970, 0x42C6AE16, 0x993216FA, 0x7B093B5D, 0x98DAFF3C, 0xF718902A, 0x0B1C9CDB,
    0xE58F764B, 0x187636BC, 0x5D7B3BB1, 0xE73DE7DE, 0x92BEC979, 0xCCA6C0B2, 0x304A0979, 0x85AA43D4,
    0x783125BB, 0x6CA8EAA2, 0xE407EAC6, 0x4B5CFC3E, 0x9FBF8C76, 0x15CA20BE, 0xF2CA9FD3, 0x959BD756,
)

LIBC = ctypes.CDLL(None)
LIBC.mmap.restype = ctypes.c_void_p
LIBC.mmap.argtypes = (ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int, ctypes.c_int, ctypes.c_int, ctypes.c_long)
LIBC.madvise.argtypes = (ctypes.c_void_p, ctypes.c_size_t, ctypes.c_int)
LIBC.munmap.argtypes = (ctypes.c_void_p, ctypes.c_size_t)
MAP_FAILED = ctypes.c_void_p(-1).value


def log(message):
    print(message, flush=True)


def checksum(page, block):
    words = struct.unpack("<2048I", page[:8] + b"\0\0" + page[10:])
    result = block
    for lane, value in enumerate(BASES):
        for word in words[lane::32] + (0, 0):
            value ^= word
            value = (value * PRIME & 0xFFFFFFFF) ^ (value >> 17)
        result ^= value
    return result % 65535 + 1


def valid(page, block):
    """PostgreSQL accepts a page of zeros: a new one has no checksum yet."""
    if len(page) != BLOCK:
        return False
    return not any(page) or checksum(page, block) == struct.unpack_from("<H", page, 8)[0]


def flips(good, bad):
    """Each bit that differs, as (byte, bit, value read)."""
    return [(byte, bit, bad[byte] >> bit & 1)
            for byte in range(len(good)) if good[byte] != bad[byte]
            for bit in range(8) if (good[byte] ^ bad[byte]) >> bit & 1]


@contextmanager
def opened(path, flags=0):
    fd = os.open(path, os.O_RDONLY | os.O_CLOEXEC | flags)
    try:
        yield fd
    finally:
        os.close(fd)


class Files:
    """Both copies of a page, and the RAM that holds the cached one."""

    def disk(self, path, offset):
        # O_DIRECT skips the page cache. It needs an aligned buffer.
        with opened(path, os.O_DIRECT) as fd, mmap.mmap(-1, BLOCK) as buffer:
            return buffer[:os.preadv(fd, [buffer], offset)]

    def cached(self, path, offset):
        with opened(path) as fd:
            return os.pread(fd, BLOCK, offset)

    def evict(self, path, offset):
        with opened(path) as fd:
            os.posix_fadvise(fd, offset, BLOCK, os.POSIX_FADV_DONTNEED)

    def address(self, path, offset):
        """The physical address of this page of the file, or None."""
        with opened(path) as fd, opened("/proc/self/pagemap") as pagemap:
            start = LIBC.mmap(None, PAGE, mmap.PROT_READ, mmap.MAP_SHARED, fd, offset)
            if start == MAP_FAILED:
                return None
            try:
                if LIBC.madvise(start, PAGE, POPULATE_READ):
                    return None
                entry, = struct.unpack("<Q", os.pread(pagemap, 8, start // PAGE * 8))
            finally:
                LIBC.munmap(start, PAGE)
        # Bit 63: present. Low bits: the frame, or zero without the privilege.
        return (entry & (1 << 55) - 1) * PAGE or None if entry >> 63 else None


class Ram:
    """RAM that returned a wrong bit. The kernel forgets at each boot what it
    had retired, so keep a list. It is also the evidence to give the host."""

    def __init__(self, path):
        self.path = path
        self.bad = set()
        if os.path.exists(path):
            with open(path) as file:
                found = re.findall(r"^0x([0-9a-f]{1,16})\t", file.read(), re.M)
            self.bad = {int(address, 16) // PAGE * PAGE for address in found}

    def restore(self):
        if self.bad:
            retired = sum(self.retire(page) for page in sorted(self.bad))
            log(f"{retired} of {len(self.bad)} known bad pages of RAM are out of use")

    def found(self, page, wrong, name):
        """Record the bits and retire the page. True if it is out of use."""
        when = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        with open(self.path, "a") as file:
            for byte, bit, read in wrong:
                file.write(f"{page + byte:#x}\t{when}\tbit {bit} read {read}, disk has {1 - read}\t{name}\n")
        self.bad.add(page)
        return len(self.bad) <= MAX_RETIRED and self.retire(page)

    def out_of_use(self, page):
        with opened("/proc/kpageflags") as fd:
            flags = os.pread(fd, 8, page // PAGE * 8)
        return len(flags) == 8 and bool(struct.unpack("<Q", flags)[0] & OUT_OF_USE)

    def retire(self, page):
        """The kernel moves or drops what is there. It kills nothing for this,
        and refuses while it uses the page itself."""
        try:
            for _ in range(TRIES):
                if self.out_of_use(page):
                    return True
                try:
                    with open(RETIRE, "w") as file:
                        file.write(f"{page:#x}")
                except OSError:
                    time.sleep(0.05)
            return self.out_of_use(page)
        except PermissionError:
            return False


class Healer:
    def __init__(self, files, ram):
        self.files = files
        self.ram = ram
        self.quiet = {}

    def heal(self, root, relation, block):
        """True if a bad copy was dropped and the page reads correctly again."""
        path = os.path.join(root, relation) + (f".{block // SEGMENT}" if block >= SEGMENT else "")
        offset = block % SEGMENT * BLOCK
        name = f"{relation} block {block}"
        if self.quiet.get((path, offset), 0) > time.monotonic():
            return False
        dropped = False
        for _ in range(TRIES):
            copy = self.files.cached(path, offset)
            if len(copy) < BLOCK or valid(copy, block):
                return dropped
            disk = self.files.disk(path, offset)
            sound = valid(disk, block)
            if sound:
                self.drop(path, offset, disk, copy, name)
                dropped = True
            else:
                time.sleep(0.2)  # PostgreSQL may be writing this very page
        self.quiet[path, offset] = time.monotonic() + QUIET
        log(f"{name}: " + ("a bad copy keeps coming back" if sound else "also damaged on disk, left alone"))
        return False

    def drop(self, path, offset, disk, copy, name):
        for start in range(0, BLOCK, PAGE):
            wrong = flips(disk[start:start + PAGE], copy[start:start + PAGE])
            if not wrong:
                continue
            page = self.files.address(path, offset + start) if len(wrong) <= MAX_FLIPS else None
            # The kernel may have dropped the copy itself in the meantime.
            if page is None or self.files.cached(path, offset) != copy:
                log(f"{name}: dropping a bad copy, {len(wrong)} bit(s) differ")
                continue
            state = "retired" if self.ram.found(page, wrong, name) else "still in use"
            for byte, bit, read in wrong:
                log(f"{name}: dropping a bad copy, RAM {page + byte:#x} bit {bit} read {read} ({state})")
        self.files.evict(path, offset)


class Log:
    """The bad pages named in the current server log of one cluster."""

    def __init__(self, root, path=None):
        self.root = root
        self.fixed = path
        self.file = None
        self.position = 0

    def path(self):
        if self.fixed:
            return self.fixed
        # PostgreSQL's logging collector updates this at each rotation.
        with open(os.path.join(self.root, "current_logfiles")) as file:
            for line in file:
                kind, _, name = line.rstrip("\n").partition(" ")
                if kind == "stderr":
                    return os.path.join(self.root, name)
        raise FileNotFoundError("no stderr log in current_logfiles")

    def pages(self):
        """Each page reported since the last call, once."""
        found = {}
        while lines := self.read():
            for block, relation in REPORT.findall(lines):
                found[relation.decode(), int(block)] = None
        return list(found)

    def read(self):
        """The next complete lines, or nothing at the end of the log."""
        if self.file is None:
            self.file = os.open(self.path(), os.O_RDONLY | os.O_CLOEXEC)
            self.position = 0
        data = os.pread(self.file, CHUNK, self.position)
        end = data.rfind(b"\n") + 1
        if not end and len(data) == CHUNK:
            end = CHUNK  # no line of interest is this long
        if end:
            self.position += end
            return data[:end]
        opened_file = os.fstat(self.file)
        if opened_file.st_size < self.position:
            self.position = 0  # logrotate's copytruncate
        elif not os.path.samestat(opened_file, os.stat(self.path())):
            os.close(self.file)
            self.file = None
        return b""


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("clusters", nargs="+", metavar="DATA_DIR[=LOG]",
                        help="without LOG, follow the file of PostgreSQL's logging collector")
    parser.add_argument("--bad-ram", default="/var/lib/teapot-page-healer/bad-ram.tsv",
                        help="list of bad RAM; delete it once the RAM has been replaced")
    parser.add_argument("--once", action="store_true", help="check the pages in the current logs, then stop")
    args = parser.parse_args()
    logs = [Log(*cluster.split("=", 1)) for cluster in args.clusters]
    for source in logs:
        if not os.path.exists(os.path.join(source.root, "PG_VERSION")):
            sys.exit(f"{source.root}: not a readable PostgreSQL data directory")
    ram = Ram(args.bad_ram)
    ram.restore()
    healer = Healer(Files(), ram)
    while True:
        for source in logs:
            try:
                pages = source.pages()
            except FileNotFoundError:
                continue  # rotating, or PostgreSQL has not started yet
            for relation, block in pages:
                try:
                    healer.heal(source.root, relation, block)
                except FileNotFoundError:
                    pass  # an expired table
                except OSError as error:
                    log(f"{relation} block {block}: {error.strerror}")
        if args.once:
            return
        time.sleep(POLL)


if __name__ == "__main__":
    main()
