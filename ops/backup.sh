#!/bin/bash
# Save what Teapot cannot fetch again, as one file a day: accounts, passes,
# orders and settings from PostgreSQL, with the local files they need. Usage
# statistics and the username directory are left out. They are large, and the
# site runs without them.
#
# The file holds cookies, keys and password hashes. Keep every copy private.
set -euo pipefail
umask 077

app=/root/teapot
store=/var/backups/teapot
days=60
files=(
   config/teapot.toml ecosystem.config.cjs web-bot-auth.pkcs8 donations.json
   sessions.jsonl session-cookies.json session-proxies.json
   proxies.txt disabled-proxies.txt search-denylist.json
)

export PGHOST=/var/run/postgresql PGPORT=5432 PGUSER=teapot PGDATABASE=teapot
postgres=$(printf '%s\n' /usr/lib/postgresql/*/bin | sort -V | tail -n 1)

mkdir -p "$store"
work=$(mktemp -d "$store/.new.XXXXXX")
trap 'rm -rf "$work"' EXIT

"$postgres/pg_dump" --format=custom --compress=zstd:9 --file="$work/teapot.dump" \
   --exclude-table-data='public.stats_*' --exclude-table-data=public.user_ids

cd "$app"
present=()
for file in "${files[@]}"; do
   [[ ! -e $file ]] || present+=("$file")
done
tar -czf "$work/new" -C "$work" teapot.dump -C "$app" "${present[@]}"
sync "$work/new"

# Decode all of it, as it is on the disk and not as it still is in memory.
dd if="$work/new" iflag=direct bs=1M status=none |
   tar -xzO teapot.dump | "$postgres/pg_restore" --file=/dev/null

saved=$store/teapot-$(date -u +%F).tar.gz
mv -f "$work/new" "$saved"
sync "$store"
# Only a good backup gets this far, so a failing job never deletes an old one.
find "$store" -maxdepth 1 -name 'teapot-*.tar.gz' -mtime "+$days" -delete
echo "$saved: $(stat -c %s "$saved" | numfmt --to=iec), $(find "$store" -name 'teapot-*.tar.gz' | wc -l) kept"
