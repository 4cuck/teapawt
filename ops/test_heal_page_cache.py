"""Unit tests. No PostgreSQL, no root, and no effect on this machine's RAM."""

import os
import struct
import tempfile
import unittest
from contextlib import nullcontext
from unittest.mock import patch

import heal_page_cache as heal


RAM = 0x13BE934000
REPORT = (b'2026-12-21 21:35:01.500 UTC [4123288] teapot@teapot_cache ERROR:  '
          b'invalid page in block %d of relation "%s"\n')


def page(block, fill=7):
    """A page as PostgreSQL would have written it to this block."""
    body = bytearray([fill]) * heal.BLOCK
    struct.pack_into("<H", body, 8, heal.checksum(bytes(body), block))
    return bytes(body)


def flip(good, *bits):
    bad = bytearray(good)
    for byte, bit in bits:
        bad[byte] ^= 1 << bit
    return bytes(bad)


class Copies(heal.Files):
    """One page. Once its copy is dropped, it is read from disk again."""

    def __init__(self, disk, copy):
        self.page = disk
        self.copy = copy
        self.reads = []
        self.evictions = 0

    def disk(self, path, offset):
        self.reads.append((path, offset))
        return self.page

    def cached(self, path, offset):
        return self.copy

    def evict(self, path, offset):
        self.evictions += 1
        self.copy = self.page

    def address(self, path, offset):
        return RAM + offset % heal.BLOCK


class Found(heal.Ram):
    def __init__(self):
        self.pages = []

    def found(self, page, wrong, name):
        self.pages.append((page, wrong))
        return True


class Healing(unittest.TestCase):
    def setUp(self):
        for name in ("log", "time.sleep"):
            mock = patch("heal_page_cache." + name)
            mock.start()
            self.addCleanup(mock.stop)

    def heal(self, disk, copy, block=15573):
        files, ram = Copies(disk, copy), Found()
        healer = heal.Healer(files, ram)
        return healer.heal("/data", "base/1/2", block), files, ram, healer

    def test_checksum_is_the_one_postgresql_computes(self):
        # page_checksum() from pageinspect, PostgreSQL 18.6.
        pattern = bytes(range(256)) * 32
        for block, expected in ((0, 59142), (15573, 58331), (2894611, 52717)):
            self.assertEqual(heal.checksum(pattern, block), expected)

    def test_a_valid_page_belongs_to_its_block(self):
        self.assertTrue(heal.valid(page(3), 3))
        self.assertFalse(heal.valid(page(3), 4))
        self.assertFalse(heal.valid(page(3)[:-1], 3))
        self.assertTrue(heal.valid(bytes(heal.BLOCK), 3))

    def test_a_bad_copy_is_dropped_and_its_ram_retired(self):
        good = page(15573)
        done, files, ram, _ = self.heal(good, flip(good, (heal.PAGE + 0x95, 3)))
        self.assertTrue(done)
        self.assertEqual(files.evictions, 1)
        self.assertEqual(files.copy, good)
        # Only the half of the page that is wrong, at its physical address.
        self.assertEqual(ram.pages, [(RAM + heal.PAGE, [(0x95, 3, 1)])])

    def test_a_good_copy_is_left_alone(self):
        good = page(15573)
        done, files, ram, _ = self.heal(good, good)
        self.assertFalse(done)
        self.assertEqual((files.reads, files.evictions, ram.pages), ([], 0, []))

    def test_damage_on_disk_is_never_touched(self):
        bad = flip(page(15573), (100, 0))
        done, files, ram, healer = self.heal(bad, bad)
        self.assertFalse(done)
        self.assertEqual((files.evictions, ram.pages), (0, []))
        looks = len(files.reads)
        self.assertEqual(looks, heal.TRIES)
        healer.heal("/data", "base/1/2", 15573)
        self.assertEqual(len(files.reads), looks)

    def test_another_version_of_a_page_is_not_bad_ram(self):
        good = page(15573)
        torn = page(15573, 9)[:heal.PAGE] + good[heal.PAGE:]
        done, files, ram, _ = self.heal(good, torn)
        self.assertTrue(done)
        self.assertEqual((files.evictions, ram.pages), (1, []))

    def test_blocks_continue_in_the_next_file(self):
        block = heal.SEGMENT + 5
        good = page(block)
        done, files, _, _ = self.heal(good, flip(good, (0, 0)), block)
        self.assertTrue(done)
        self.assertEqual(files.reads, [("/data/base/1/2.1", 5 * heal.BLOCK)])


class Following(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = directory.name

    def write(self, name, data, mode="ab"):
        with open(os.path.join(self.root, name), mode) as file:
            file.write(data)

    def follow(self, *path):
        source = heal.Log(self.root, *path)
        self.addCleanup(lambda: source.file is None or os.close(source.file))
        return source

    def test_only_a_file_of_the_database_can_be_named(self):
        self.write("log", REPORT % (1, b"base/16385/16445") + REPORT % (2, b"global/1262")
                   + REPORT % (3, b"base/16385/16445_vm") + REPORT % (4, b"base/../../etc/shadow")
                   + REPORT % (5, b"/etc/shadow") + REPORT % (-6, b"base/1/2"))
        self.assertEqual(self.follow(os.path.join(self.root, "log")).pages(),
                         [("base/16385/16445", 1), ("global/1262", 2), ("base/16385/16445_vm", 3)])

    def test_each_complete_line_is_read_once(self):
        source = self.follow(os.path.join(self.root, "log"))
        line = REPORT % (7, b"base/1/2")
        self.write("log", line + line + line[:90])
        self.assertEqual(source.pages(), [("base/1/2", 7)])
        self.assertEqual(source.pages(), [])
        self.write("log", line[90:])
        self.assertEqual(source.pages(), [("base/1/2", 7)])

    def test_a_truncated_log_starts_again(self):
        source = self.follow(os.path.join(self.root, "log"))
        self.write("log", REPORT % (1, b"base/1/2") * 3)
        source.pages()
        self.write("log", REPORT % (2, b"base/1/2"), "wb")
        self.assertEqual(source.pages() + source.pages(), [("base/1/2", 2)])

    def test_the_logging_collector_switches_files(self):
        self.write("monday", REPORT % (1, b"base/1/2"))
        self.write("current_logfiles", b"csvlog other\nstderr monday\n")
        source = self.follow()
        self.assertEqual(source.pages(), [("base/1/2", 1)])
        self.write("monday", REPORT % (2, b"base/1/2"))
        self.write("tuesday", REPORT % (3, b"base/1/2"))
        self.write("current_logfiles", b"stderr tuesday\n", "wb")
        self.assertEqual(source.pages() + source.pages(), [("base/1/2", 2), ("base/1/2", 3)])

    def test_ram_the_kernel_does_not_have_is_out_of_use(self):
        ram = heal.Ram(os.path.join(self.root, "bad-ram.tsv"))
        for flag, expected in ((19, True), (20, True), (10, False)):  # poisoned, no page, free
            with patch.object(heal, "opened", lambda path: nullcontext(0)), \
                    patch.object(heal.os, "pread", return_value=struct.pack("<Q", 1 << flag)):
                self.assertEqual(ram.out_of_use(RAM), expected)

    def test_bad_ram_is_remembered_for_the_next_boot(self):
        path = os.path.join(self.root, "bad-ram.tsv")
        with patch.object(heal.Ram, "retire", return_value=True) as retire, patch.object(heal, "log"):
            self.assertTrue(heal.Ram(path).found(RAM, [(0xA01, 0, 1), (0xA05, 2, 0)], "base/1/2 block 3"))
            with open(path, "a") as file:
                file.write("0x13d2f7\nnot an address\t\n")
            again = heal.Ram(path)
            again.restore()
        self.assertEqual(again.bad, {RAM})
        self.assertEqual([call.args for call in retire.call_args_list], [(RAM,), (RAM,)])


if __name__ == "__main__":
    unittest.main()
