"""Stage the public ID directory in an EMPTY replacement cache database.

Run with Python 3 and psycopg2. The source is always read-only. Never copies
cached content, changes the active database, or switches the running service.
On first connection Teapot creates fresh page/answer partitions on the target.
Use a verified backup as the source whenever possible. See README.md.
"""

import argparse
import io
import os
import re
import sys
from contextlib import closing

import psycopg2


BLOCKS_PER_BATCH = 1024
BAD_PAGE = re.compile(r'invalid page in block (\d+) of relation "([^"]+)"')


def copy_range(source, target, path, start, stop, missing, allowance):
    """Retry only the readable ranges around a specific corrupt heap block."""
    query = source.mogrify(
        "COPY (SELECT username, id FROM public.user_ids "
        "WHERE ctid >= %s::tid AND ctid < %s::tid) TO STDOUT (FORMAT binary)",
        (f"({start},0)", f"({stop},0)"),
    )
    source.execute("SAVEPOINT read_batch")
    with io.BytesIO() as batch:
        try:
            source.copy_expert(query, batch)
        except psycopg2.Error as exc:
            match = BAD_PAGE.fullmatch(exc.diag.message_primary or "")
            if exc.pgcode != "XX001" or not match or match[2] != path:
                raise
            block = int(match[1])
            if not start <= block < stop or len(missing) >= allowance:
                raise RuntimeError(f"Unreadable source block {block}; stopping, target rolled back") from None
            source.execute("ROLLBACK TO SAVEPOINT read_batch")
            source.execute("RELEASE SAVEPOINT read_batch")
            missing.append(block)
            print(f"WARNING: omitting unreadable ID block {block}", file=sys.stderr, flush=True)
            # Discard the partial COPY, even if the error came on its last row.
            batch.close()
            total = 0
            for lo, hi in ((start, block), (block + 1, stop)):
                if lo < hi:
                    total += copy_range(source, target, path, lo, hi, missing, allowance)
            return total
        source.execute("RELEASE SAVEPOINT read_batch")
        batch.seek(0)
        target.copy_expert(
            "COPY public.user_ids (username, id) FROM STDIN (FORMAT binary)", batch
        )
        return target.rowcount


def stage(source, target, allowance):
    if source.connection.server_version < 140000:
        raise RuntimeError("Source needs PostgreSQL 14+ for bounded TID range scans")
    source.execute("SET LOCAL lock_timeout = '2s'")
    source.execute("SET LOCAL statement_timeout = '30s'")
    source.execute("SET LOCAL enable_seqscan = off")
    source.execute("SET LOCAL max_parallel_workers_per_gather = 0")
    source.execute("LOCK TABLE public.user_ids IN ACCESS SHARE MODE")
    source.execute(
        "SELECT current_database(), pg_relation_filepath('public.user_ids'), "
        "pg_relation_size('public.user_ids') / current_setting('block_size')::int, "
        "current_setting('ignore_checksum_failure'), current_setting('zero_damaged_pages')"
    )
    name, path, blocks, ignore, zero = source.fetchone()
    if ignore != "off" or zero != "off" or not path or not blocks:
        raise RuntimeError("Source missing, empty, or configured to ignore corruption")

    target.execute("SET LOCAL lock_timeout = '2s'")
    target.execute("SET LOCAL synchronous_commit = on")
    target.execute(
        "SELECT current_database(), current_setting('data_checksums'), "
        "EXISTS (SELECT FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace "
        "WHERE n.nspname NOT IN ('pg_catalog','information_schema') "
        "AND n.nspname !~ '^pg_' AND c.relkind IN ('r','p','v','m','f','S'))"
    )
    destination, checksums, occupied = target.fetchone()
    if (
        name == destination
        or not re.fullmatch(r"teapot_cache_rebuild_[a-z0-9_]+", destination)
        or occupied
        or checksums != "on"
    ):
        raise RuntimeError("Require a separate empty checksummed teapot_cache_rebuild_* database")

    target.execute(
        "CREATE TABLE public.user_ids (username text NOT NULL, id text NOT NULL)"
    )
    count = 0
    missing = []
    for start in range(0, blocks, BLOCKS_PER_BATCH):
        stop = min(start + BLOCKS_PER_BATCH, blocks)
        count += copy_range(source, target, path, start, stop, missing, allowance)
        if stop == blocks or stop % (64 * BLOCKS_PER_BATCH) == 0:
            print(f"Scanned {stop}/{blocks} blocks, copied {count} IDs", flush=True)
    if count <= 0:
        raise RuntimeError("No IDs copied")
    # Release the source snapshot before sorting the replacement index.
    source.connection.commit()
    target.execute("ALTER TABLE public.user_ids ADD PRIMARY KEY (username)")
    target.execute(
        "SELECT count(*), count(*) FILTER (WHERE username='' OR "
        "CASE WHEN id ~ '^[0-9]{1,20}$' THEN id::numeric > 18446744073709551615 "
        "ELSE true END) FROM public.user_ids"
    )
    verified, invalid = target.fetchone()
    if verified != count or invalid:
        raise RuntimeError(f"ID verification failed: expected {count}, found {verified}, invalid {invalid}")
    target.execute("ANALYZE public.user_ids")
    return count, missing


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--stage", action="store_true", required=True,
                        help="Create only public.user_ids in an empty replacement DB")
    parser.add_argument("--allow-missing-blocks", type=int, default=0,
                        help="Explicitly allow losing IDs on at most this many damaged blocks (0–64)")
    args = parser.parse_args()
    if not 0 <= args.allow_missing_blocks <= 64:
        parser.error("--allow-missing-blocks must be between 0 and 64")
    src = os.environ.get("TEAPOT_RECOVERY_SOURCE")
    dst = os.environ.get("TEAPOT_RECOVERY_TARGET")
    if not src or not dst:
        parser.error("Set TEAPOT_RECOVERY_SOURCE and TEAPOT_RECOVERY_TARGET explicitly")
    with closing(psycopg2.connect(src, connect_timeout=5)) as source, \
            closing(psycopg2.connect(dst, connect_timeout=5)) as target:
        source.set_session(readonly=True, isolation_level="REPEATABLE READ")
        with target, source, source.cursor() as reader, target.cursor() as writer:
            count, missing = stage(reader, writer, args.allow_missing_blocks)
    print(f"Staged {count} verified mappings; omitted blocks: {missing}. No cutover performed.")


if __name__ == "__main__":
    try:
        main()
    except psycopg2.Error as exc:
        # Do not print COPY context, which may include the row itself.
        sys.exit(f"Database error {exc.pgcode or 'connecting'}; staging failed, check server logs")
    except RuntimeError as exc:
        sys.exit(str(exc))
