"""Bounded, out-of-process maintenance for the dedicated Teapot cache.

No changes without --apply. Use a local PostgreSQL 18+ maintenance connection;
amcheck is privileged, but all changes run as the non-superuser cache owner.
Never use the account database or infer a DDL target from an error message.
"""

import argparse
import os
import re
import shutil
import sys
import time
from contextlib import closing, contextmanager
from dataclasses import dataclass
from datetime import datetime, timezone

import psycopg2
from psycopg2 import sql


DAY = 86400
SLICE = 4 * 3600
MIB = 1 << 20
GIB = 1 << 30
REPAIR_LOCK = 0x5445415052455041  # src/cache/repair/blocks.rs
MAX_PAIRS = 8
REREADS = 4
REREAD_DELAY = 2
UNREADABLE = "XX001"
COMPACTED = "teapot: compacted profile snapshots v1"
DAY_NAME = re.compile(r"(answers|first_pages)_([0-9]{8})(?:_h(00|04|08|12|16|20))?")
KEYS = {
    "user_ids": "username",
    "store_minutes": "minute, started",
    "first_pages": "user_id, fetched",
    "answers": "kind, key, fetched",
}
COLUMNS = {
    "user_ids": "username:text,id:text",
    "store_minutes": "minute:bigint,started:bigint,counts:jsonb",
    "first_pages": "user_id:bigint,fetched:bigint,pinned:bigint,posts:integer,media:integer,body:bytea",
    "answers": "kind:smallint,key:bigint,fetched:bigint,body:bytea",
}


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def relation(name):
    return sql.Identifier("public", name)


def one(cur, query, args=None):
    cur.execute(query, args)
    return cur.fetchone()[0]


def log(message):
    print(message, flush=True)


@dataclass(frozen=True)
class Target:
    name: str
    oid: int
    file: int
    index: int
    index_file: int
    partitioned: bool
    start: int = 0
    end: int = 0

    @property
    def key(self):
        return self.name + "_pkey"


def period(name):
    match = DAY_NAME.fullmatch(name)
    if not match or (match[3] and match[1] != "answers"):
        return None
    try:
        day = datetime.strptime(match[2], "%Y%m%d").replace(tzinfo=timezone.utc)
    except ValueError:
        return None
    start = int(day.timestamp()) + int(match[3] or 0) * 3600
    parent = "answers_" + match[2] if match[3] else match[1]
    return parent, start, start + (SLICE if match[3] else DAY)


# Only attached leaves of the expected hierarchy, with the original, plain
# primary key. Detached, quarantined and similarly named tables are not jobs.
CATALOG = """
SELECT t.relname, t.oid, t.relfilenode, pk.oid, pk.relfilenode, t.relkind='p',
       h.inhparent, ih.inhparent, pg_get_expr(t.relpartbound,t.oid),
       pg_get_constraintdef(k.oid), cols.shape
FROM pg_class t
JOIN pg_index i ON i.indrelid=t.oid AND i.indisprimary
JOIN pg_class pk ON pk.oid=i.indexrelid
JOIN pg_constraint k ON k.conrelid=t.oid AND k.conindid=pk.oid AND k.contype='p'
JOIN pg_am am ON am.oid=pk.relam AND am.amname='btree'
LEFT JOIN pg_inherits h ON h.inhrelid=t.oid
LEFT JOIN pg_inherits ih ON ih.inhrelid=pk.oid
CROSS JOIN LATERAL (
    SELECT string_agg(a.attname || ':' || a.atttypid::regtype::text, ',' ORDER BY a.attnum) shape,
           bool_and(a.attnotnull AND NOT a.attisdropped AND NOT a.atthasdef
                    AND a.attidentity='' AND a.attgenerated='') plain
    FROM pg_attribute a WHERE a.attrelid=t.oid AND a.attnum>0
) cols
WHERE t.relnamespace='public'::regnamespace AND t.relowner=current_user::regrole
  AND t.relpersistence='p' AND t.reltablespace=0 AND cols.plain
  AND NOT (t.relhastriggers OR t.relhasrules OR t.relrowsecurity OR t.relforcerowsecurity)
  AND ((t.relkind='r' AND NOT t.relhassubclass AND pk.relkind='i')
       OR (t.relkind='p' AND pg_get_partkeydef(t.oid)='RANGE (fetched)' AND pk.relkind='I'))
  AND t.relispartition=(h.inhparent IS NOT NULL) AND pk.relispartition=t.relispartition
  AND NOT coalesce(h.inhdetachpending,false) AND NOT coalesce(ih.inhdetachpending,false)
  AND pk.relnamespace=t.relnamespace AND pk.relowner=t.relowner AND pk.reltablespace=0
  AND pk.relname=t.relname||'_pkey' AND k.convalidated AND NOT k.condeferrable
  AND i.indisvalid AND i.indisready AND i.indislive AND i.indisunique
  AND i.indexprs IS NULL AND i.indpred IS NULL AND i.indnatts=i.indnkeyatts
ORDER BY length(t.relname),t.relname
"""


def inventory(cur):
    cur.execute(CATALOG)
    found = {}
    for name, oid, file, index, index_file, partitioned, parent, parent_pk, bounds, key, cols in cur:
        start = end = 0
        family = name
        if name in KEYS:
            if parent or partitioned != (name in ("first_pages", "answers")):
                continue
        else:
            span = period(name)
            if not span:
                continue
            expected, start, end = span
            root = found.get(expected)
            if not root or not root.partitioned or (parent, parent_pk) != (root.oid, root.index):
                continue
            if bounds != f"FOR VALUES FROM ('{start}') TO ('{end}')":
                continue
            if partitioned and expected != "answers":
                continue
            family = "answers" if name.startswith("answers_") else "first_pages"
        if key == f"PRIMARY KEY ({KEYS[family]})" and cols == COLUMNS[family]:
            found[name] = Target(name, oid, file, index, index_file, partitioned, start, end)
    require(all(name in found for name in ("first_pages", "answers")), "unexpected cache roots")
    return found


def require_coverage(cur, targets, roots):
    """Do not report a clean sweep or discard data if a live leaf was skipped."""
    expected = {t.oid for t in targets.values() if not t.partitioned}
    for root in roots:
        cur.execute("SELECT relid::oid FROM pg_partition_tree(%s::oid::regclass) WHERE isleaf",
                    (targets[root].oid,))
        require(all(oid in expected for oid, in cur), f"{root}: unrecognized partition; review layout")


def unchanged(cur, target):
    require(inventory(cur).get(target.name) == target, f"{target.name}: target changed")


@contextmanager
def transaction(cur, timeout="5s"):
    # psycopg2 2.9 starts a transaction in a connection context even when
    # autocommit is set. REINDEX CONCURRENTLY outside it must stand alone.
    with cur.connection:
        cur.execute("SET LOCAL statement_timeout=%s", (timeout,))
        yield


def prepare(cur, apply):
    cur.execute("SET search_path=pg_catalog; SET lock_timeout='200ms'; SET statement_timeout='5s'; "
                "SET idle_in_transaction_session_timeout='30s'; SET synchronous_commit=on; "
                "SET max_parallel_workers_per_gather=0; SET max_parallel_maintenance_workers=1; "
                "SET maintenance_work_mem='512MB'; SET temp_file_limit='16GB'; SET jit=off")
    cur.execute("""
        SELECT current_setting('data_directory'),current_setting('data_checksums')='on'
          AND current_setting('ignore_checksum_failure')='off' AND current_setting('zero_damaged_pages')='off'
          AND current_setting('fsync')='on' AND current_setting('full_page_writes')='on'
          AND NOT pg_is_in_recovery() AND inet_server_addr() IS NULL
          AND current_setting('server_version_num')::int>=180000 AND current_setting('temp_tablespaces')=''
          AND current_database()='teapot_cache'
          AND d.dattablespace=(SELECT oid FROM pg_tablespace WHERE spcname='pg_default')
          AND r.rolname='teapot' AND NOT (r.rolsuper OR r.rolbypassrls OR r.rolreplication)
        FROM pg_database d JOIN pg_roles r ON d.datdba=r.oid WHERE d.datname=current_database()
    """)
    directory, safe = cur.fetchone()
    require(safe, "expected a local, checksummed, dedicated teapot_cache owned by teapot")
    require(one(cur, """
        SELECT EXISTS (SELECT FROM pg_extension e JOIN pg_depend d ON d.refobjid=e.oid
          WHERE e.extname='amcheck' AND e.extnamespace='pg_catalog'::regnamespace
            AND d.refclassid='pg_extension'::regclass AND d.classid='pg_proc'::regclass
            AND d.deptype='e' AND d.objid='pg_catalog.bt_index_check(regclass,boolean,boolean)'::regprocedure)
    """), "install amcheck in pg_catalog in the cache database")
    cur.execute("SET ROLE teapot; SET row_security=off")
    if not apply:
        cur.execute("SET default_transaction_read_only=on")
    require(one(cur, "SELECT pg_try_advisory_lock(%s)", (REPAIR_LOCK,)), "cache maintenance already active")
    require(not one(cur, """
        SELECT EXISTS(SELECT FROM pg_stat_activity WHERE datname=current_database()
          AND pid<>pg_backend_pid() AND (application_name LIKE 'teapot-maintain:%'
          OR (usename=current_user AND state='active' AND backend_type='client backend'
              AND query_start<clock_timestamp()-interval '5 seconds')))
    """), "another job or a long-running cache backend needs attention")
    return directory


def space(cur, directory, estimate, max_gib):
    # The app counts the entire database, including any staging tables.
    # Do not induce profile eviction or run the volume out of WAL/sort space.
    free = shutil.disk_usage(directory).free
    size = one(cur, "SELECT pg_database_size(current_database())")
    require(free >= 2 * estimate + 16 * GIB, "insufficient disk headroom")
    require(size + estimate + 4 * GIB < max_gib * GIB, "too close to pageStore.maxGb")


def verify_index(cur, oid, deep=True):
    # The app role does not need permission to inspect arbitrary indexes.
    # This is the only privileged operation after preflight.
    cur.execute("SET LOCAL ROLE postgres")
    cur.execute("SELECT pg_catalog.bt_index_check(%s::oid::regclass,%s,true)", (oid, deep))
    cur.execute("SET LOCAL ROLE teapot")


def check_once(cur, target):
    index_path = None
    try:
        with transaction(cur, "8min"):
            cur.execute(sql.SQL("LOCK TABLE ONLY {} IN ACCESS SHARE MODE").format(relation(target.name)))
            unchanged(cur, target)
            index_path = one(cur, "SELECT pg_relation_filepath(%s::oid)", (target.index,))
            verify_index(cur, target.index)
    except psycopg2.Error as exc:
        message = exc.diag.message_primary or ""
        # Never infer index damage from timeout, contention, heap or TOAST
        # errors. XX001 must refer to this exact physical index file.
        if index_path and exc.pgcode == "XX002" and f'"{target.key}"' in message:
            return exc.pgcode, message
        if index_path and exc.pgcode == UNREADABLE:
            match = re.fullmatch(r'invalid page in block ([0-9]+) of relation "([^"]+)"', message)
            if match and match[2] == index_path:
                return exc.pgcode, message
        raise
    return None


def rereading(job, *args):
    """Run again after an unreadable page: its copy in memory may be bad while
    the file is fine, and teapot-page-healer drops such a copy within a second.
    A page that stays unreadable fails the job, as it would without this."""
    for _ in range(REREADS):
        try:
            result = job(*args)
        except psycopg2.errors.DataCorrupted:
            result = (UNREADABLE,)
        # check_once returns the fault of its own index instead of raising it.
        if not isinstance(result, tuple) or result[0] != UNREADABLE:
            return result
        time.sleep(REREAD_DELAY)
    return job(*args)


def remnants(cur, target):
    """An invalid index is not necessarily an abandoned REINDEX."""
    cur.execute("""
        SELECT c.relname, c.oid,
          c.relowner=current_user::regrole AND c.relnamespace='public'::regnamespace
          AND c.relam=pk.relam AND c.relkind='i' AND NOT c.relispartition
          AND c.relpersistence='p' AND NOT i.indisvalid AND NOT i.indisprimary
          AND NOT i.indisreplident AND NOT i.indisclustered AND i.indisunique
          AND i.indnatts=p.indnatts AND i.indnkeyatts=p.indnkeyatts AND i.indkey=p.indkey
          AND i.indclass=p.indclass AND i.indcollation=p.indcollation AND i.indoption=p.indoption
          AND i.indnullsnotdistinct=p.indnullsnotdistinct AND i.indexprs IS NULL AND i.indpred IS NULL
          AND NOT EXISTS (SELECT FROM pg_constraint WHERE conindid=c.oid)
          AND NOT EXISTS (SELECT FROM pg_inherits WHERE inhrelid=c.oid OR inhparent=c.oid)
          AND NOT EXISTS (SELECT FROM pg_depend WHERE refclassid='pg_class'::regclass AND refobjid=c.oid)
          AND NOT EXISTS (SELECT FROM pg_depend WHERE classid='pg_class'::regclass
                          AND objid=c.oid AND deptype NOT IN ('a','n'))
        FROM pg_index i JOIN pg_class c ON c.oid=i.indexrelid
        JOIN pg_index p ON p.indrelid=i.indrelid AND p.indexrelid=%s
        JOIN pg_class pk ON pk.oid=p.indexrelid
        WHERE i.indrelid=%s AND NOT (i.indisvalid AND i.indisready AND i.indislive)
        ORDER BY c.oid
    """, (target.index, target.oid))
    result = []
    for name, oid, safe in cur.fetchall():
        require(safe and re.fullmatch(re.escape(target.key) + r"_cc(?:new|old)[0-9]*", name),
                f"{target.name}: unfamiliar invalid index; manual review required")
        result.append((name, oid))
    return result


def exclude_builds(cur, target):
    # A concurrent build holds ShareUpdateExclusive, including between phases.
    require(not one(cur, "SELECT EXISTS (SELECT FROM pg_stat_progress_create_index "
                    "WHERE datname=current_database() AND relid=%s)", (target.oid,)),
            f"{target.name}: build in progress")
    cur.execute(sql.SQL("LOCK TABLE ONLY {} IN ACCESS EXCLUSIVE MODE").format(relation(target.name)))
    unchanged(cur, target)


def clean(cur, target, stale):
    if not stale:
        return
    with transaction(cur, "1s"):
        exclude_builds(cur, target)
        require(stale == remnants(cur, target), f"{target.name}: pending indexes changed")
        for name, _ in stale:
            cur.execute(sql.SQL("DROP INDEX {} RESTRICT").format(relation(name)))
    log(f"{target.name}: removed {len(stale)} abandoned index build(s)")


def identical_ids(cur, target):
    """Only after a confirmed bad ID key actually failed to rebuild with 23505."""
    require(target.name == "user_ids", "duplicate recovery is for the ID directory only")
    with transaction(cur, "8min"):
        unchanged(cur, target)
        cur.execute("SET LOCAL enable_indexscan=off; SET LOCAL enable_indexonlyscan=off; "
                    "SET LOCAL enable_bitmapscan=off; SET LOCAL enable_hashagg=off; "
                    "SET LOCAL work_mem='512MB'")
        # Never GROUP BY through the very index that failed. No names or IDs
        # leave PostgreSQL. An ambiguous or unusually large failure stops here.
        cur.execute("""
            CREATE TEMP TABLE duplicate_pairs ON COMMIT DROP AS
            WITH groups AS MATERIALIZED (
              SELECT username COLLATE "C" AS name, min(id COLLATE "C") AS lo,
                     max(id COLLATE "C") AS hi, min(ctid) AS a, max(ctid) AS b, count(*) AS n
              FROM ONLY public.user_ids GROUP BY username COLLATE "C"
              HAVING count(*)>1 LIMIT %s
            )
            SELECT g.*, x.xmin AS ax, y.xmin AS bx FROM groups g
              JOIN ONLY public.user_ids x ON x.ctid=g.a
              JOIN ONLY public.user_ids y ON y.ctid=g.b
        """, (MAX_PAIRS + 1,))
        cur.execute("""
            SELECT count(*), bool_and(n=2 AND a<>b AND lo=hi AND name<>'' AND
                   CASE WHEN lo ~ '^[0-9]{1,20}$' THEN lo::numeric<=18446744073709551615
                        ELSE false END) FROM pg_temp.duplicate_pairs
        """)
        pairs, valid = cur.fetchone()
        require(valid and 0 < pairs <= MAX_PAIRS, "user_ids: ambiguous duplicate mappings; no rows removed")
        cur.execute("SET LOCAL statement_timeout='1s'")
        exclude_builds(cur, target)
        # Recheck both physical versions under lock. If either changed, roll
        # back the entire set. Never choose between different IDs.
        cur.execute("""
            DO $repair$
            DECLARE pair record;
            BEGIN
              FOR pair IN SELECT * FROM pg_temp.duplicate_pairs LOOP
                IF (SELECT count(*) FROM ONLY public.user_ids
                    WHERE ((ctid=pair.a AND xmin=pair.ax) OR (ctid=pair.b AND xmin=pair.bx))
                      AND username COLLATE "C"=pair.name AND id COLLATE "C"=pair.lo) <> 2
                THEN RAISE EXCEPTION 'ID pair changed'; END IF;
                DELETE FROM ONLY public.user_ids
                  WHERE ctid=CASE WHEN age(pair.ax)>=age(pair.bx) THEN pair.a ELSE pair.b END
                    AND username COLLATE "C"=pair.name AND id COLLATE "C"=pair.lo;
                IF NOT FOUND THEN RAISE EXCEPTION 'ID pair no longer present'; END IF;
              END LOOP;
            END $repair$
        """)
    log(f"user_ids: removed {pairs} redundant copy/copies with identical names and IDs")


def rebuild(cur, target):
    unchanged(cur, target)
    cur.execute("SET statement_timeout='20min'; SET lock_timeout='30s'")
    try:
        cur.execute(sql.SQL("REINDEX INDEX CONCURRENTLY {}").format(relation(target.key)))
    finally:
        cur.execute("SET statement_timeout='5s'; SET lock_timeout='200ms'")
    new = inventory(cur).get(target.name)
    require(new and new.oid == target.oid and new.file == target.file and new.index != target.index
            and new.index_file != target.index_file, f"{target.name}: index swap not verified")
    require(check_once(cur, new) is None, f"{target.name}: replacement failed amcheck")
    clean(cur, new, remnants(cur, new))
    log(f"{target.key}: concurrent rebuild and full verification succeeded")


def diagnose(exc):
    if isinstance(exc, psycopg2.Error):
        # Do not log DETAIL, CONTEXT, connection strings, keys or bodies.
        message = exc.diag.message_primary or ""
        match = re.fullmatch(r'invalid page in block [0-9]+ of relation "base/[0-9]+/[0-9]+"', message)
        return match[0] if match else f"PostgreSQL {exc.pgcode or 'connection error'}"
    return str(exc)


def check(cur, directory, args):
    failed = 0
    repaired = False
    targets = inventory(cur)
    require_coverage(cur, targets, ("answers", "first_pages"))
    for name in ("user_ids", "store_minutes"):
        require(name in targets or one(cur, "SELECT to_regclass(%s) IS NULL", ("public." + name,)),
                f"{name}: unexpected schema or unusable primary key")
    for target in targets.values():
        if target.partitioned:
            continue
        try:
            stale = remnants(cur, target)
            if args.job == "clean" and not stale:
                continue
            damage = rereading(check_once, cur, target)
            if not damage:
                log(f"{target.key}: OK, {len(stale)} failed build(s)")
                if args.apply and args.reindex_mb > 0:
                    clean(cur, target, stale)
                continue
            log(f"{target.key}: integrity check failed ({damage[0]})")
            require(args.apply and args.job == "check" and not repaired,
                    "repair deferred: read-only run or rebuild budget spent")
            size = one(cur, "SELECT pg_relation_size(%s::oid)+pg_relation_size(%s::oid)",
                       (target.oid, target.index))
            require(0 < size <= args.reindex_mb * MIB, "outside index build budget")
            space(cur, directory, size, args.max_gib)
            require(check_once(cur, target) == damage, "fault not reproduced; refusing rebuild")
            repaired = True
            clean(cur, target, stale)
            try:
                rebuild(cur, target)
            except psycopg2.errors.UniqueViolation:
                if target.name != "user_ids":
                    raise
                unchanged(cur, target)
                clean(cur, target, remnants(cur, target))
                identical_ids(cur, target)
                rebuild(cur, target)  # one retry, never a loop
        except (psycopg2.Error, RuntimeError) as exc:
            log(f"{target.key}: {diagnose(exc)}; check PostgreSQL log")
            failed += 1
            if cur.connection.closed:
                break
    require(not failed, f"{failed} cache integrity check(s) need attention")


def plain_leaf(cur, target):
    """Never replace a custom schema, grants, extra indexes or constraints."""
    require(not target.partitioned and target.start, "not a cache leaf")
    require(one(cur, """
        SELECT c.relacl IS NULL AND c.reloptions IS NULL AND c.relam=am.oid
          AND NOT EXISTS (SELECT FROM pg_index WHERE indrelid=c.oid AND indexrelid<>%s)
          AND NOT EXISTS (SELECT FROM pg_constraint WHERE (conrelid=c.oid AND contype NOT IN ('p','n'))
                          OR confrelid=c.oid)
          AND NOT EXISTS (SELECT FROM pg_attribute WHERE attrelid=c.oid AND attacl IS NOT NULL)
          AND NOT EXISTS (SELECT FROM pg_publication_rel WHERE prrelid=c.oid)
          AND NOT EXISTS (SELECT FROM pg_depend WHERE refclassid='pg_class'::regclass
                          AND refobjid=c.oid AND deptype='n')
        FROM pg_class c JOIN pg_am am ON am.amname='heap' WHERE c.oid=%s
    """, (target.index, target.oid)), f"{target.name}: custom leaf; refusing replacement")


def answer_day(cur, start):
    """Daily routing stays compatible with Teapot, including older binaries."""
    name = datetime.fromtimestamp(start, timezone.utc).strftime("answers_%Y%m%d")
    before = inventory(cur)
    old = before.get(name)
    if old and old.partitioned:
        return
    # CREATE ... PARTITION OF the live root blocks inserts for the entire
    # build. Prepare a complete tree off to the side, then ATTACH. Normal
    # provisioning (three days ahead) needs no ACCESS EXCLUSIVE on answers.
    new = name + "_prepared" if old else name
    with transaction(cur, "1s"):
        cur.execute("SET LOCAL lock_timeout='75ms'")
        cur.execute("LOCK TABLE ONLY public.answers IN SHARE UPDATE EXCLUSIVE MODE")
        unchanged(cur, before["answers"])
        require(start > one(cur, "SELECT extract(epoch FROM clock_timestamp())::bigint"),
                "only pre-create future days")
        cur.execute(sql.SQL("""
            CREATE TABLE {} (LIKE public.answers INCLUDING STORAGE INCLUDING COMPRESSION
                INCLUDING CONSTRAINTS, PRIMARY KEY (kind,key,fetched)) PARTITION BY RANGE(fetched)
        """).format(relation(new)))
        names = []
        for offset in range(0, DAY, SLICE):
            leaf = f"{name}_h{offset // 3600:02d}"
            cur.execute(sql.SQL("CREATE TABLE {} PARTITION OF {} FOR VALUES FROM (%s) TO (%s)")
                        .format(relation(leaf), relation(new)), (start + offset, start + offset + SLICE))
            names.append(leaf)
        if old:
            # Teapot creates two days ahead. Convert only provably empty ones,
            # in the same transaction as all six new slices.
            cur.execute("LOCK TABLE ONLY public.answers IN ACCESS EXCLUSIVE MODE")
            exclude_builds(cur, old)
            plain_leaf(cur, old)
            require(one(cur, "SELECT pg_relation_size(%s::oid)=0", (old.oid,)),
                    f"{name}: future partition is not empty")
            cur.execute(sql.SQL("DROP TABLE {} RESTRICT").format(relation(name)))
            cur.execute(sql.SQL("ALTER TABLE {} RENAME CONSTRAINT {} TO {}").format(
                relation(new), sql.Identifier(new + "_pkey"), sql.Identifier(name + "_pkey")))
            cur.execute(sql.SQL("ALTER TABLE {} RENAME TO {}").format(relation(new), sql.Identifier(name)))
        cur.execute(sql.SQL("ALTER TABLE public.answers ATTACH PARTITION {} FOR VALUES FROM (%s) TO (%s)")
                    .format(relation(name)), (start, start + DAY))
        require(set(names) <= inventory(cur).keys(), "answer slice validation failed")
    log(f"{name}: created {len(names)} UTC slices")


def expire(cur, now, apply):
    today = now // DAY * DAY
    if apply:
        for ahead in (1, 2, 3):
            answer_day(cur, today + ahead * DAY)
    # The app retains the rolling read limit, and drops the daily parents.
    # Leave five minutes for clock skew; no DELETE churn or VACUUM FULL.
    for target in inventory(cur).values():
        if target.end - target.start != SLICE or target.end > now - DAY - 300:
            continue
        if not apply:
            log(f"{target.name}: expired")
            continue
        with transaction(cur, "1s"):
            parent = period(target.name)[0]
            cur.execute(sql.SQL("LOCK TABLE ONLY {} IN ACCESS EXCLUSIVE MODE").format(relation(parent)))
            exclude_builds(cur, target)
            plain_leaf(cur, target)
            cur.execute(sql.SQL("DROP TABLE {} RESTRICT").format(relation(target.name)))
        log(f"{target.name}: expired slice removed")


def stage_profiles(cur, target, now, apply):
    """Commit the expensive copy and fsync before acquiring any exclusive locks."""
    require(target.name.startswith("first_pages_") and target.end <= now - 2 * DAY,
            "not a closed profile day")
    old = relation(target.name)
    stage = relation(target.name + "_compact")
    with transaction(cur, "20min"):
        cur.execute(sql.SQL("LOCK TABLE ONLY {} IN ACCESS SHARE MODE").format(old))
        unchanged(cur, target)
        require_coverage(cur, inventory(cur), ("first_pages",))
        plain_leaf(cur, target)
        cur.execute("SET LOCAL work_mem='512MB'; SET LOCAL enable_indexscan=off; "
                    "SET LOCAL enable_indexonlyscan=off; SET LOCAL enable_bitmapscan=off")
        # Do not use an index as evidence that a profile is superseded.
        # Aggregate only keys, never decompressed page bodies.
        cur.execute(sql.SQL("SELECT count(*), pg_current_snapshot()::text FROM ONLY {}").format(old))
        original, snapshot = cur.fetchone()
        # xmin is xid32, pg_visible_in_snapshot takes xid8. Fail closed at
        # epoch rollover rather than misclassifying a late write as old.
        require(int(snapshot.split(":")[1]) < 1 << 32, "xid epoch rollover; review compaction")
        newest = """
            SELECT user_id,max(fetched) AS fetched FROM public.first_pages
            WHERE fetched BETWEEN %s AND %s GROUP BY user_id HAVING max(fetched)<%s
        """
        period_args = (target.start, now, target.end)
        if not apply:
            kept = one(cur, f"SELECT count(*) FROM ({newest}) keep", period_args)
            log(f"{target.name}: would keep {kept}/{original} profiles")
            return
        cur.execute("CREATE TEMP TABLE keep_keys AS " + newest, period_args)
        kept = cur.rowcount
        require(0 < kept <= original, f"{target.name}: unexpected keeper count")
        if kept * 10 > original * 9:
            log(f"{target.name}: less than 10% superseded, skipping")
            cur.execute("DROP TABLE pg_temp.keep_keys")
            return
        cur.execute("ANALYZE pg_temp.keep_keys")
        cur.execute(sql.SQL("""
            CREATE TABLE {} (LIKE {} INCLUDING STORAGE INCLUDING COMPRESSION INCLUDING CONSTRAINTS,
              CONSTRAINT compact_bounds CHECK(fetched >= %s::bigint AND fetched < %s::bigint))
        """).format(stage, old), (target.start, target.end))
        cur.execute(sql.SQL("""
            INSERT INTO {} SELECT s.* FROM ONLY {} s JOIN pg_temp.keep_keys USING(user_id,fetched)
            WHERE pg_visible_in_snapshot(s.xmin::text::xid8,%s::pg_snapshot)
        """).format(stage, old), (snapshot,))
        require(cur.rowcount == kept, f"{target.name}: keeper set changed")
        cur.execute(sql.SQL("ALTER TABLE {} ADD PRIMARY KEY(user_id,fetched)").format(stage))
        cur.execute(sql.SQL("ANALYZE {}").format(stage))
        stage_oid = one(cur, "SELECT %s::regclass::oid", ("public." + target.name + "_compact",))
        stage_key = one(cur, "SELECT indexrelid FROM pg_index WHERE indrelid=%s AND indisprimary",
                        (stage_oid,))
    return original, snapshot, kept, stage_oid, stage_key


def discard_stage(cur, target):
    """Drop the unattached copy of a failed compaction, if there is one.

    Nothing else uses it, so wait for autovacuum to let go of it. Keep it if
    the day it was made from is not attached: it could be the only copy."""
    name = target.name + "_compact"
    with transaction(cur, "30s"):
        cur.execute("SET LOCAL lock_timeout='10s'")
        if one(cur, "SELECT to_regclass(%s) IS NULL", ("public." + name,)):
            return
        cur.execute(sql.SQL("LOCK TABLE ONLY {} IN ACCESS EXCLUSIVE MODE").format(relation(name)))
        unchanged(cur, target)
        require(one(cur, """
            SELECT EXISTS(SELECT FROM pg_class c JOIN pg_constraint k ON k.conrelid=c.oid
              WHERE c.oid=%s::regclass AND c.relkind='r' AND c.relowner=current_user::regrole
                AND NOT (c.relispartition OR c.relhassubclass) AND k.conname='compact_bounds')
        """, ("public." + name,)), f"{name}: not a staging copy; manual review required")
        cur.execute(sql.SQL("DROP TABLE {} RESTRICT").format(relation(name)))
    log(f"{target.name}: removed the copy of an unfinished compaction")


def compact_day(cur, target, now, apply):
    """Keep the newest profile for each user, including long-idle fallbacks."""
    if apply:
        discard_stage(cur, target)
    result = stage_profiles(cur, target, now, apply)
    if result is None:
        return False
    original, snapshot, kept, stage_oid, stage_key = result
    old = relation(target.name)
    stage = relation(target.name + "_compact")
    try:
        with transaction(cur, "20min"):
            cur.execute(sql.SQL("LOCK TABLE ONLY {} IN ACCESS EXCLUSIVE MODE NOWAIT").format(stage))
            require(one(cur, """
                SELECT EXISTS(SELECT FROM pg_class c JOIN pg_index i ON i.indrelid=c.oid
                  WHERE c.oid=%s AND c.oid=%s::regclass AND c.relowner=current_user::regrole
                    AND c.relkind='r' AND NOT (c.relispartition OR c.relhastriggers OR c.relhasrules
                                               OR c.relrowsecurity OR c.relhassubclass)
                    AND i.indexrelid=%s AND i.indisvalid AND i.indisprimary AND i.indisready AND i.indislive)
            """, (stage_oid, "public." + target.name + "_compact", stage_key)), "staging identity changed")
            verify_index(cur, stage_key)
            # Compare with the source heap, not the suspect historical index.
            cur.execute("SET LOCAL enable_indexscan=off; SET LOCAL enable_indexonlyscan=off; "
                        "SET LOCAL enable_bitmapscan=off; SET LOCAL work_mem='512MB'")
            unchanged(cur, target)
            require(one(cur, sql.SQL("SELECT count(*) FROM ONLY {}").format(stage)) == kept,
                    "staged count mismatch")
            require(one(cur, sql.SQL("""
                SELECT count(*) FROM pg_temp.keep_keys k JOIN ONLY {} s USING(user_id,fetched)
                JOIN ONLY {} copy USING(user_id,fetched)
                WHERE (s.pinned,s.posts,s.media,s.body)=(copy.pinned,copy.posts,copy.media,copy.body)
            """).format(old, stage)) == kept, "staged profile mismatch")
            late = swap_profiles(cur, target, original, snapshot, stage_oid, stage_key)
    except Exception:
        # A timed-out swap rolls back and leaves the copy. If this cannot drop
        # it either, the next run does.
        if not cur.connection.closed:
            discard_stage(cur, target)
        raise
    finally:
        if not cur.connection.closed:
            cur.execute("DROP TABLE pg_temp.keep_keys")
    log(f"{target.name}: kept {kept}+{late} late rows, retired {original - kept} superseded profiles")
    return True


def swap_profiles(cur, target, original, snapshot, stage_oid, stage_key):
    old = relation(target.name)
    stage = relation(target.name + "_compact")
    # Keep the broad parent lock to the final transactional DDL only.
    if cur.connection.status != psycopg2.extensions.STATUS_IN_TRANSACTION:
        raise RuntimeError("profile swap requires a transaction")
    if target.partitioned:
        raise RuntimeError("cannot replace a partitioned parent")
    # A rail can be added under yesterday's timestamp. Preserve every new
    # row, even if another snapshot superseded it meanwhile.
    cur.execute("SET LOCAL statement_timeout='12s'")
    cur.execute(sql.SQL("LOCK TABLE ONLY {} IN SHARE ROW EXCLUSIVE MODE NOWAIT").format(old))
    unchanged(cur, target)
    plain_leaf(cur, target)
    cur.execute(sql.SQL("""
        INSERT INTO {} SELECT * FROM ONLY {}
          WHERE NOT pg_visible_in_snapshot(xmin::text::xid8,%s::pg_snapshot)
    """).format(stage, old), (snapshot,))
    late = cur.rowcount
    require(one(cur, sql.SQL("SELECT count(*) FROM ONLY {}").format(old)) == original + late,
            "concurrent eviction or update; rolling back")
    # The rows are compared. From here on readers wait, and the last catalog
    # check takes three times this limit if it cannot use an index.
    cur.execute("SET LOCAL statement_timeout='250ms'; SET LOCAL lock_timeout='100ms'; "
                "SET LOCAL enable_indexscan=on; SET LOCAL enable_indexonlyscan=on; "
                "SET LOCAL enable_bitmapscan=on")
    cur.execute(sql.SQL("ALTER TABLE public.first_pages DETACH PARTITION {}").format(old))
    cur.execute(sql.SQL("DROP TABLE {} RESTRICT").format(old))
    cur.execute(sql.SQL("ALTER TABLE {} RENAME CONSTRAINT {} TO {}").format(
        stage, sql.Identifier(target.name + "_compact_pkey"), sql.Identifier(target.key)))
    cur.execute(sql.SQL("ALTER TABLE {} RENAME TO {}").format(stage, sql.Identifier(target.name)))
    cur.execute(sql.SQL("ALTER TABLE public.first_pages ATTACH PARTITION {} FOR VALUES FROM (%s) TO (%s)")
                .format(old), (target.start, target.end))
    cur.execute(sql.SQL("ALTER TABLE {} DROP CONSTRAINT compact_bounds").format(old))
    cur.execute(sql.SQL("COMMENT ON TABLE {} IS %s").format(old), (COMPACTED,))
    replacement = inventory(cur).get(target.name)
    require(replacement and replacement.oid == stage_oid and replacement.index == stage_key,
            "replacement not attached correctly")
    return late


def compact(cur, directory, args, now):
    # One bounded rewrite per invocation. Never rewrite the same day daily.
    for target in sorted(inventory(cur).values(), key=lambda t: t.start):
        if not target.name.startswith("first_pages_") or target.end > now - 2 * DAY:
            continue
        cur.execute("SELECT pg_total_relation_size(%s::oid),obj_description(%s,'pg_class')",
                    (target.oid, target.oid))
        size, comment = cur.fetchone()
        if comment is not None or not (0 < size <= args.compact_mb * MIB):
            continue
        if args.apply:
            space(cur, directory, size, args.max_gib)
            require(not rereading(check_once, cur, target), f"{target.name}: repair key before compaction")
        rereading(compact_day, cur, target, now, args.apply)
        return
    log("No eligible closed profile day")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("job", choices=["check", "clean", "compact", "expire"])
    parser.add_argument("--apply", action="store_true", help="allow verified maintenance changes")
    parser.add_argument("--socket", default="/var/run/postgresql")
    parser.add_argument("--port", default=5433, type=int)
    parser.add_argument("--max-gib", type=int, default=100, help="match pageStore.maxGb")
    parser.add_argument("--compact-mb", type=int, default=96 * 1024, help="maximum profile leaf size")
    parser.add_argument("--reindex-mb", type=int, default=os.getenv("TEAPOT_CACHE_REINDEX_MAX_MB", "65536"))
    args = parser.parse_args()
    if not os.path.isabs(args.socket) or not 1 <= args.port <= 65535:
        parser.error("a local Unix socket directory and port are required")
    if args.apply and (int(os.getenv("TEAPOT_CACHE_REPAIR_MAX_MB", "512")) <= 0 or
                       (args.job in ("check", "clean") and args.reindex_mb <= 0)):
        parser.error("maintenance writes disabled by cache repair limits")
    with closing(psycopg2.connect(host=args.socket, port=args.port, dbname="teapot_cache",
                                  user="postgres", connect_timeout=5,
                                  application_name=f"teapot-maintain:{args.job}")) as conn:
        conn.autocommit = True
        with conn.cursor() as cur:
            directory = prepare(cur, args.apply)
            now = one(cur, "SELECT floor(extract(epoch FROM clock_timestamp()))::bigint")
            if args.job == "expire":
                expire(cur, now, args.apply)
            elif args.job == "compact":
                compact(cur, directory, args, now)
            else:
                check(cur, directory, args)


if __name__ == "__main__":
    try:
        main()
    except (psycopg2.Error, RuntimeError, OSError, ValueError) as error:
        sys.exit(diagnose(error))
