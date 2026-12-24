"""Unit tests plus opt-in integration tests in a private pg_virtualenv."""

import os
import pwd
import subprocess
import sys
import tempfile
import threading
import unittest
from contextlib import closing
from types import SimpleNamespace
from unittest.mock import patch

import psycopg2
from psycopg2 import sql

import maintain_page_store as care


class Names(unittest.TestCase):
    def test_exact_utc_ranges(self):
        self.assertEqual(care.period("first_pages_20261219"), ("first_pages", 1797638400, 1797724800))
        self.assertEqual(care.period("answers_20261220_h04"), ("answers_20261220", 1797739200, 1797753600))
        for name in ("first_pages_quarantine_20261219", "answers_20260230", "answers_20261220_h05",
                     "first_pages_20261219_h00", "answers_20261220_h24", "answers_20261220;"):
            self.assertIsNone(care.period(name))

    def test_budgets(self):
        with patch.object(care, "one", return_value=90 * care.GIB), \
                patch.object(care.shutil, "disk_usage", return_value=SimpleNamespace(free=100 * care.GIB)):
            care.space(None, "/tmp", care.GIB, 100)
            with self.assertRaises(RuntimeError):
                care.space(None, "/tmp", 7 * care.GIB, 100)
            with self.assertRaises(RuntimeError):
                care.space(None, "/tmp", 50 * care.GIB, 1000)


def isolated():
    # Never pass a deployment DSN or test against a machine's normal sockets.
    with tempfile.TemporaryDirectory(prefix="teapot-maintenance-test-") as sock:
        if os.getuid() == 0:
            pg = pwd.getpwnam("postgres")
            os.chown(sock, pg.pw_uid, pg.pw_gid)
        env = dict(os.environ, PGPORT="58438", TEST_CACHE_SOCKET=sock)
        return subprocess.call([
            "pg_virtualenv", "-t", "-v", "18", "-o", "fsync=on",
            "-o", "unix_socket_directories=" + sock,
            "-i", "--auth-local=trust --auth-host=scram-sha-256 --data-checksums",
            sys.executable, "-B", __file__, "Database",
        ], env=env)


def connect(database="teapot_cache"):
    sock = os.environ["TEST_CACHE_SOCKET"]
    if not sock.startswith("/tmp/teapot-maintenance-test-") or os.environ.get("PGPORT") != "58438":
        raise RuntimeError("refusing non-isolated PostgreSQL")
    db = psycopg2.connect(host=sock, port=58438, user="postgres", dbname=database)
    db.autocommit = True
    with db.cursor() as cur:
        cur.execute("SELECT current_setting('data_directory'),current_setting('unix_socket_directories')")
        directory, socket = cur.fetchone()
        if not directory.startswith("/tmp/pg_virtualenv.") or sock != socket:
            db.close()
            raise RuntimeError("refusing non-temporary database")
    return db


@unittest.skipUnless(os.getenv("TEST_CACHE_SOCKET"), "use --isolated for a disposable cluster")
class Database(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        with closing(connect("postgres")) as db, db.cursor() as cur:
            cur.execute("CREATE ROLE teapot")
            cur.execute("CREATE DATABASE teapot_cache OWNER teapot")
        with closing(connect()) as db, db.cursor() as cur:
            cur.execute("CREATE EXTENSION amcheck WITH SCHEMA pg_catalog")

    def setUp(self):
        self.db = connect()
        self.addCleanup(self.db.close)
        cur = self.cur = self.db.cursor()
        cur.execute("""
            SET ROLE teapot;
            DROP TABLE IF EXISTS public.first_pages,public.answers,public.user_ids,public.store_minutes;
            CREATE TABLE public.first_pages(user_id bigint, fetched bigint, pinned bigint NOT NULL,
                posts integer NOT NULL, media integer NOT NULL, body bytea NOT NULL,
                PRIMARY KEY(user_id,fetched)) PARTITION BY RANGE(fetched);
            ALTER TABLE public.first_pages ALTER COLUMN body SET STORAGE EXTERNAL;
            CREATE TABLE public.answers(kind smallint,key bigint,fetched bigint,body bytea NOT NULL,
                PRIMARY KEY(kind,key,fetched)) PARTITION BY RANGE(fetched);
            ALTER TABLE public.answers ALTER COLUMN body SET STORAGE EXTERNAL;
            CREATE TABLE public.user_ids(username text PRIMARY KEY,id text NOT NULL);
            CREATE TABLE public.store_minutes(minute bigint,started bigint,counts jsonb NOT NULL,
                PRIMARY KEY(minute,started));
            INSERT INTO public.user_ids VALUES ('one','1'),('two','1');
            RESET ROLE
        """)
        self.directory = care.prepare(cur, True)
        self.args = SimpleNamespace(apply=True, job="check", reindex_mb=64, max_gib=1000, compact_mb=100)

    def test_preflight_and_lock(self):
        with closing(connect("postgres")) as other, other.cursor() as cur:
            with self.assertRaisesRegex(RuntimeError, "dedicated"):
                care.prepare(cur, True)
        with closing(connect()) as other, other.cursor() as cur:
            with self.assertRaisesRegex(RuntimeError, "already active"):
                care.prepare(cur, True)
        self.assertEqual(care.one(self.cur, "SELECT current_user"), "teapot")

    def test_audit_mode_no_changes(self):
        self.db.close()
        with closing(connect()) as other, other.cursor() as cur:
            directory = care.prepare(cur, False)
            self.args.apply = False
            care.check(cur, directory, self.args)
            self.assertEqual(care.one(cur, "SHOW transaction_read_only"), "on")
            self.assertEqual(care.one(cur, "SELECT count(*) FROM public.user_ids"), 2)

    def test_abandoned_reindex_only(self):
        cur = self.cur
        original = care.inventory(cur)["user_ids"]
        with closing(connect()) as other, other.cursor() as reader:
            reader.execute("BEGIN ISOLATION LEVEL REPEATABLE READ")
            reader.execute("SELECT count(*) FROM public.user_ids")
            cur.execute("SET lock_timeout='100ms'")
            with self.assertRaises(psycopg2.errors.LockNotAvailable):
                cur.execute("REINDEX INDEX CONCURRENTLY public.user_ids_pkey")
            reader.execute("ROLLBACK")
        stale = care.remnants(cur, original)
        self.assertEqual(len(stale), 1)
        self.args.job = "clean"
        care.check(cur, self.directory, self.args)
        self.assertEqual(care.inventory(cur)["user_ids"], original)
        self.assertEqual(care.remnants(cur, original), [])
        # An invalid secondary index with a plausible name but the wrong
        # column must not be mistaken for REINDEX debris.
        with self.assertRaises(psycopg2.errors.UniqueViolation):
            cur.execute("CREATE UNIQUE INDEX CONCURRENTLY user_ids_pkey_ccnew ON public.user_ids(id)")
        with self.assertRaisesRegex(RuntimeError, "unfamiliar"):
            care.remnants(cur, original)
        self.assertTrue(care.one(cur, "SELECT to_regclass('public.user_ids_pkey_ccnew') IS NOT NULL"))

    def test_only_confirmed_index_damage_repairs(self):
        cur = self.cur
        old = care.inventory(cur)["user_ids"]
        verify = care.verify_index

        def check_index(cursor, oid):
            if oid == old.index:
                cursor.execute("""DO $$ BEGIN RAISE EXCEPTION USING ERRCODE='XX002',
                                 MESSAGE='high key invariant violated for index "user_ids_pkey"'; END $$""")
            else:
                verify(cursor, oid)

        with patch.object(care, "verify_index", side_effect=check_index):
            self.args.reindex_mb = 0
            with self.assertRaises(RuntimeError):
                care.check(cur, self.directory, self.args)
            self.assertEqual(care.inventory(cur)["user_ids"], old)
            self.args.reindex_mb = 64
            care.check(cur, self.directory, self.args)
        new = care.inventory(cur)["user_ids"]
        self.assertNotEqual(new.index, old.index)
        self.assertEqual(new.oid, old.oid)
        self.assertIsNone(care.check_once(cur, new))

    def test_transient_failure_never_reindexes(self):
        cur = self.cur
        old = care.inventory(cur)["user_ids"]
        with patch.object(care, "check_once", side_effect=[("XX002", "failure"), None, None]):
            with self.assertRaises(RuntimeError):
                care.check(cur, self.directory, self.args)
        self.assertEqual(care.inventory(cur)["user_ids"], old)

    def test_bad_heap_is_not_an_index_fault(self):
        cur = self.cur
        target = care.inventory(cur)["user_ids"]
        heap = care.one(cur, "SELECT pg_relation_filepath('public.user_ids'::regclass)")

        def error(cursor, oid):
            cursor.execute("""DO $$ BEGIN RAISE EXCEPTION USING ERRCODE='XX001',
                              MESSAGE=%s; END $$""", (f'invalid page in block 0 of relation "{heap}"',))

        with patch.object(care, "verify_index", side_effect=error):
            with self.assertRaises(psycopg2.errors.DataCorrupted):
                care.check_once(cur, target)
        self.assertEqual(care.inventory(cur)["user_ids"], target)

    def test_a_page_bad_only_in_memory_is_read_again(self):
        cur = self.cur
        old = care.inventory(cur)
        target = old["user_ids"]
        files = [care.one(cur, "SELECT pg_relation_filepath(%s::oid)", (oid,)) for oid in (target.oid, target.index)]
        verify = care.verify_index

        def check_index(faults):
            def check(cursor, oid):
                if oid == target.index and faults:
                    cursor.execute("""DO $$ BEGIN RAISE EXCEPTION USING ERRCODE='XX001',
                                      MESSAGE=%s; END $$""", (f'invalid page in block 0 of relation "{faults.pop()}"',))
                verify(cursor, oid)
            return patch.object(care, "verify_index", side_effect=check)

        with patch.object(care.time, "sleep") as sleep:
            with check_index(list(files)):
                care.check(cur, self.directory, self.args)
            self.assertEqual(sleep.call_count, 2)
            # A page that stays unreadable is still reported, never rebuilt.
            with check_index([files[0]] * 100):
                with self.assertRaisesRegex(RuntimeError, "need attention"):
                    care.check(cur, self.directory, self.args)
        self.assertEqual(care.inventory(cur), old)

    def test_duplicate_recovery_never_chooses_between_ids(self):
        cur = self.cur
        target = care.inventory(cur)["user_ids"]
        # Exercise the physical pair checks without manufacturing a broken
        # B-tree. Only the index identity check is mocked in this fixture.
        cur.execute("ALTER TABLE public.user_ids DROP CONSTRAINT user_ids_pkey")
        cur.execute("INSERT INTO public.user_ids VALUES ('one','1'),('two','2')")
        with patch.object(care, "unchanged"):
            with self.assertRaisesRegex(RuntimeError, "ambiguous"):
                care.identical_ids(cur, target)
            self.assertEqual(care.one(cur, "SELECT count(*) FROM public.user_ids"), 4)
            cur.execute("UPDATE public.user_ids SET id='1' WHERE username='two'")
            care.identical_ids(cur, target)
        cur.execute("SELECT * FROM public.user_ids ORDER BY username")
        self.assertEqual(cur.fetchall(), [("one", "1"), ("two", "1")])

    def test_only_same_file_classifies_as_physical_index_corruption(self):
        cur = self.cur
        target = care.inventory(cur)["user_ids"]
        path = care.one(cur, "SELECT pg_relation_filepath(%s::oid)", (target.index,))

        def error(cursor, oid):
            cursor.execute("""DO $$ BEGIN RAISE EXCEPTION USING ERRCODE='XX001',
                              MESSAGE=%s; END $$""", (f'invalid page in block 0 of relation "{path}"',))

        with patch.object(care, "verify_index", side_effect=error):
            self.assertEqual(care.check_once(cur, target)[0], "XX001")

    def test_slices_route_and_expire_without_changing_daily_lookup(self):
        cur = self.cur
        today = care.one(cur, "SELECT extract(epoch FROM now())::bigint") // care.DAY * care.DAY
        start = today + care.DAY
        name = care.datetime.fromtimestamp(start, care.timezone.utc).strftime("answers_%Y%m%d")
        cur.execute(sql.SQL("CREATE TABLE {} PARTITION OF public.answers FOR VALUES FROM (%s) TO (%s)")
                    .format(care.relation(name)), (start, start + care.DAY))
        care.expire(cur, today, True)
        care.expire(cur, today, True)
        self.assertTrue(care.inventory(cur)[name].partitioned)
        # Simulate startup on an older version.
        cur.execute(sql.SQL("CREATE TABLE IF NOT EXISTS {} PARTITION OF public.answers "
                            "FOR VALUES FROM (%s) TO (%s)").format(care.relation(name)), (start, start + care.DAY))
        cur.execute("INSERT INTO public.answers VALUES (1,3,%s,'a'),(1,3,%s,'b')",
                    (start, start + care.SLICE))
        self.assertEqual(care.one(cur, "SELECT count(*) FROM public.answers"), 2)
        deadline = start + care.DAY + care.SLICE + 300
        care.expire(cur, deadline - 1, True)
        self.assertEqual(care.one(cur, "SELECT count(*) FROM public.answers"), 2)
        care.expire(cur, deadline, True)
        self.assertNotIn(name + "_h00", care.inventory(cur))
        self.assertEqual(care.one(cur, "SELECT fetched FROM public.answers"), start + care.SLICE)
        care.check(cur, self.directory, self.args)

    def test_normal_provisioning_coexists_with_live_parent_writes(self):
        cur = self.cur
        with closing(connect()) as db, db.cursor() as writer:
            writer.execute("BEGIN; LOCK TABLE ONLY public.answers IN ROW EXCLUSIVE MODE")
            care.answer_day(cur, 4102358400)
            writer.execute("ROLLBACK")
        self.assertTrue(care.inventory(cur)["answers_20991231"].partitioned)

    def test_conflicting_future_child_rolls_back_the_entire_tree(self):
        cur = self.cur
        cur.execute("CREATE TABLE public.answers_20991231_h12 (do_not_drop int)")
        try:
            with self.assertRaises(psycopg2.errors.DuplicateTable):
                care.answer_day(cur, 4102358400)
            self.assertIsNone(care.one(cur, "SELECT to_regclass('public.answers_20991231_h00')"))
            self.assertIsNone(care.one(cur, "SELECT to_regclass('public.answers_20991231')"))
        finally:
            cur.execute("DROP TABLE public.answers_20991231_h12")

    def test_nonempty_future_day_and_misnamed_bound_are_safe(self):
        cur = self.cur
        cur.execute("""
          CREATE TABLE public.answers_20991231 PARTITION OF public.answers
            FOR VALUES FROM (4102358400) TO (4102444800);
          INSERT INTO public.answers VALUES (1,1,4102358400,'a');
          CREATE TABLE public.answers_20260101 PARTITION OF public.answers FOR VALUES FROM (0) TO (10);
          CREATE TABLE public.first_pages_quarantine_20240101 (LIKE public.first_pages INCLUDING ALL);
        """)
        tables = care.inventory(cur)
        self.assertNotIn("answers_20260101", tables)
        self.assertNotIn("first_pages_quarantine_20240101", tables)
        with self.assertRaisesRegex(RuntimeError, "not empty"):
            care.answer_day(cur, 4102358400)
        self.assertEqual(care.one(cur, "SELECT count(*) FROM public.answers"), 1)
        cur.execute("DROP TABLE public.first_pages_quarantine_20240101")

    def profiles(self):
        self.cur.execute("""
          CREATE TABLE public.first_pages_20000101 PARTITION OF public.first_pages
            FOR VALUES FROM (946684800) TO (946771200);
          CREATE TABLE public.first_pages_20000102 PARTITION OF public.first_pages
            FOR VALUES FROM (946771200) TO (946857600);
          INSERT INTO public.first_pages VALUES (1,946684810,0,0,0,'a'),(1,946684811,0,0,0,'b'),
            (2,946684811,0,0,0,'c'),(2,946771201,0,0,0,'d'),(3,946684812,0,0,0,repeat('x',8192)::bytea);
        """)
        return care.inventory(self.cur)["first_pages_20000101"]

    def test_compact_keeps_newest_across_days_and_late_inserts(self):
        old = self.profiles()
        verify = care.verify_index

        def late_insert(cur, index):
            verify(cur, index)
            with closing(connect()) as db, db.cursor() as writer:
                writer.execute("INSERT INTO public.first_pages VALUES (4,946684816,0,0,0,'late')")

        with patch.object(care, "verify_index", side_effect=late_insert):
            care.compact_day(self.cur, old, 950000000, True)
        new = care.inventory(self.cur)[old.name]
        self.assertNotEqual(new.oid, old.oid)
        self.assertIsNone(care.check_once(self.cur, new))
        self.cur.execute("SELECT user_id,fetched,octet_length(body) FROM public.first_pages ORDER BY user_id")
        self.assertEqual(self.cur.fetchall(), [(1,946684811,1),(2,946771201,1),(3,946684812,8192),(4,946684816,4)])
        self.assertEqual(care.one(self.cur, "SELECT obj_description(%s,'pg_class')", (new.oid,)), care.COMPACTED)

    def test_compaction_rolls_back_on_eviction(self):
        old = self.profiles()

        def evict(cur, index):
            with closing(connect()) as db, db.cursor() as writer:
                writer.execute("DELETE FROM public.first_pages WHERE user_id=3")

        with patch.object(care, "verify_index", side_effect=evict):
            with self.assertRaisesRegex(RuntimeError, "staged profile mismatch"):
                care.compact_day(self.cur, old, 950000000, True)
        self.assertEqual(care.inventory(self.cur)[old.name], old)
        self.assertIsNone(care.one(self.cur, "SELECT to_regclass('public.first_pages_20000101_compact')"))
        self.assertEqual(care.one(self.cur, "SELECT count(*) FROM public.first_pages WHERE user_id=3"), 0)

    def test_final_reconciliation_rolls_back_if_an_old_version_disappears(self):
        old = self.profiles()
        swap = care.swap_profiles

        def evict(*args):
            with closing(connect()) as db, db.cursor() as writer:
                writer.execute("DELETE FROM public.first_pages WHERE fetched=946684810")
            return swap(*args)

        with patch.object(care, "swap_profiles", side_effect=evict):
            with self.assertRaisesRegex(RuntimeError, "concurrent eviction"):
                care.compact_day(self.cur, old, 950000000, True)
        self.assertEqual(care.inventory(self.cur)[old.name], old)
        self.assertIsNone(care.one(self.cur, "SELECT to_regclass('public.first_pages_20000101_compact')"))

    def test_the_last_check_of_a_swap_can_use_indexes(self):
        old = self.profiles()
        inventory, settings = care.inventory, []

        def spy(cur):
            settings.append((care.one(cur, "SHOW statement_timeout"), care.one(cur, "SHOW enable_indexscan")))
            return inventory(cur)

        with patch.object(care, "inventory", side_effect=spy):
            care.compact_day(self.cur, old, 950000000, True)
        self.assertEqual(settings[-1], ("250ms", "on"))

    def leftover(self):
        return care.one(self.cur, "SELECT to_regclass('public.first_pages_20000101_compact')::text")

    def test_an_unfinished_compaction_does_not_block_the_next(self):
        old = self.profiles()
        care.stage_profiles(self.cur, old, 950000000, True)
        self.cur.execute("DROP TABLE pg_temp.keep_keys")
        self.assertIsNotNone(self.leftover())
        care.compact_day(self.cur, old, 950000000, True)
        self.assertNotEqual(care.inventory(self.cur)[old.name].oid, old.oid)
        self.assertIsNone(self.leftover())

    def test_a_copy_that_autovacuum_holds_is_waited_for(self):
        old = self.profiles()
        care.stage_profiles(self.cur, old, 950000000, True)
        with closing(connect()) as db, db.cursor() as vacuum:
            vacuum.execute("BEGIN; LOCK TABLE ONLY public.first_pages_20000101_compact "
                           "IN SHARE UPDATE EXCLUSIVE MODE")
            release = threading.Timer(0.6, vacuum.execute, ("ROLLBACK",))
            release.start()
            care.discard_stage(self.cur, old)
            release.join()
        self.assertIsNone(self.leftover())
        self.assertEqual(care.inventory(self.cur)[old.name], old)

    def test_only_a_staging_copy_is_discarded(self):
        old = self.profiles()
        self.cur.execute("CREATE TABLE public.first_pages_20000101_compact (do_not_drop int)")
        try:
            with self.assertRaisesRegex(RuntimeError, "manual review"):
                care.compact_day(self.cur, old, 950000000, True)
            self.assertIsNotNone(self.leftover())
            self.assertEqual(care.inventory(self.cur)[old.name], old)
        finally:
            self.cur.execute("DROP TABLE public.first_pages_20000101_compact")


if __name__ == "__main__":
    if sys.argv[1:] == ["--isolated"]:
        sys.exit(isolated())
    unittest.main()
