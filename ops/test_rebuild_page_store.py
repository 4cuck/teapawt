"""Exercise the damage-handling path without damaging a database."""

import unittest
from types import SimpleNamespace

import psycopg2

from rebuild_page_store import copy_range


class DamagedPage(psycopg2.DatabaseError):
    pgcode = "XX001"

    def __init__(self, block):
        super().__init__()
        self.block = block

    @property
    def diag(self):
        return SimpleNamespace(
            message_primary=f'invalid page in block {self.block} of relation "base/7/99"'
        )


class Source:
    def mogrify(self, query, tids):
        return [int(tid[1:].split(",")[0]) for tid in tids]

    def execute(self, query):
        pass

    def copy_expert(self, span, batch):
        for block in range(*span):
            if block in (2, 6):
                raise DamagedPage(block)
            batch.write(bytes([block]))


class Target:
    def __init__(self):
        self.ids = []

    def copy_expert(self, query, batch):
        data = batch.read()
        self.ids.extend(data)
        self.rowcount = len(data)


class Recovery(unittest.TestCase):
    def test_strict_default_does_not_copy_partial_data(self):
        target = Target()
        with self.assertRaises(RuntimeError):
            copy_range(Source(), target, "base/7/99", 0, 9, [], 0)
        self.assertEqual(target.ids, [])

    def test_only_explicitly_allowed_blocks_are_omitted(self):
        target, missing = Target(), []
        count = copy_range(Source(), target, "base/7/99", 0, 9, missing, 2)
        self.assertEqual((count, missing), (7, [2, 6]))
        self.assertEqual(target.ids, [0, 1, 3, 4, 5, 7, 8])
        with self.assertRaises(RuntimeError):
            copy_range(Source(), Target(), "base/7/99", 0, 9, [], 1)

    def test_other_relations_are_never_skipped(self):
        with self.assertRaises(DamagedPage):
            copy_range(Source(), Target(), "base/7/100", 0, 9, [], 2)


if __name__ == "__main__":
    unittest.main()
