#!/usr/bin/env python3
"""Print the X Android app's GraphQL persisted-query ids as `OperationName=queryId`.

Downloads the newest com.twitter.android XAPK from a public mirror and reads the
ids straight out of its dex files. Python standard library only: no decompiler,
no device, no Google account, no credentials.

    fetch_android_query_ids.py                          # newest build
    fetch_android_query_ids.py --newer-than 312542001   # exit 4 if nothing newer
    fetch_android_query_ids.py --apk X.xapk             # local .xapk/.apk, offline

Ids go to stdout, progress to stderr. Exit codes: 0 ok, 1 failed, 4 no newer build.

How the ids are found
    X uses Apollo Kotlin. Every operation compiles to a class with two one-line
    getters:

        String name() { return "SearchTimelineQuery"; }
        String b()    { return "XuhTl7dWex5MKl7SrEotnQ"; }   // Apollo's id()

    `b` is an R8-obfuscated name that may change in any release, so id() is
    recognised by shape: a no-argument method that only returns a constant
    looking like a query id, in a class that also has such a name(). Running
    `strings` cannot recover the pairs, because dex string tables are sorted
    alphabetically and the name and id are only linked through bytecode.

Sources, in order (checked 2026-12-24)
    1. d.apkpure.net     direct file, had the newest build.
    2. api.pureapk.com   APKPure's app API; can lag the first by a release, so
                         pass --newer-than to avoid going back to an older build.
    d.apkpure.com, APKCombo and APKMirror answered with Cloudflare challenges and
    the Aurora token dispenser refused access, so they are not used.

The mirrors are third parties and this script does NOT verify the APK signature.
The file is only parsed, never executed, but check new ids before relying on them.
"""

import argparse
import base64
import json
import re
import shutil
import struct
import sys
import tempfile
import urllib.request
import zipfile
from pathlib import Path

PACKAGE = "com.twitter.android"
APKPURE_URL = f"https://d.apkpure.net/b/XAPK/{PACKAGE}?version=latest"
PUREAPK_URL = f"https://api.pureapk.com/m/v3/cms/app_version?hl=en-US&package_name={PACKAGE}"
# Device description the PureAPK API requires: client version, Android SDK, ABIs.
PUREAPK_HEADERS = {"x-cv": "3172501", "x-sv": "29", "x-abis": "arm64-v8a,armeabi-v7a", "x-gp": "1"}
USER_AGENT = "teapot-query-id-fetcher/1.0"
TIMEOUT = 60

QUERY_ID = re.compile(r"[A-Za-z0-9_-]{15,25}\Z")
# 12.53.0 and 12.54.2 both have over 600. Far fewer means the app's layout changed.
MIN_OPERATIONS = 300

CONST_STRING, CONST_STRING_JUMBO, RETURN_OBJECT = 0x1A, 0x1B, 0x11


class NotNewer(Exception):
    """The offered build is not newer than --newer-than."""


def log(message):
    print(message, file=sys.stderr)


# --- download ---------------------------------------------------------------


def http_get(url, headers=None):
    request = urllib.request.Request(url, headers={"User-Agent": USER_AGENT, **(headers or {})})
    return urllib.request.urlopen(request, timeout=TIMEOUT)


def version_code_in_url(url):
    """APKPure file URLs hold base64("com.twitter.android_<versionCode>_<hash>")."""
    for part in re.findall(r"/X?APK/([A-Za-z0-9_-]+)", url):
        try:
            text = base64.urlsafe_b64decode(part + "=" * (-len(part) % 4)).decode()
        except ValueError:
            continue
        match = re.match(re.escape(PACKAGE) + r"_(\d+)_", text)
        if match:
            return int(match[1])
    return None


def pureapk_url():
    with http_get(PUREAPK_URL, PUREAPK_HEADERS) as response:
        body = response.read()
    # The reply is protobuf; the download links are plain strings inside it.
    links = re.findall(rb"X?APKJ..(https://[A-Za-z0-9@:%._+~#=/?&-]+)", body, re.DOTALL)
    builds = [(version_code_in_url(link), link) for link in (raw.decode() for raw in links)]
    builds = [build for build in builds if build[0]]
    if not builds:
        raise RuntimeError("no download links in the API reply")
    return max(builds)[1]


SOURCES = [("d.apkpure.net", lambda: APKPURE_URL), ("api.pureapk.com", pureapk_url)]


def require_newer(version_code, newer_than):
    if newer_than is None:
        return
    if version_code is None:
        raise RuntimeError("cannot tell which build this is, so --newer-than cannot be checked")
    if version_code <= newer_than:
        raise NotNewer(f"offers {version_code}, not newer than {newer_than}")


def download(url, target, newer_than):
    with http_get(url) as response:
        # The final URL normally names the build, so an old one costs no download.
        version_code = version_code_in_url(response.url)
        if version_code is not None:
            require_newer(version_code, newer_than)
        with open(target, "wb") as out:
            shutil.copyfileobj(response, out, 1 << 20)
        expected = response.headers.get("Content-Length")
    size = target.stat().st_size
    if expected is not None and size != int(expected):
        raise RuntimeError(f"truncated download: {size} of {expected} bytes")
    if not zipfile.is_zipfile(target):
        raise RuntimeError("got something other than an APK (a bot-check page?)")


# --- dex parsing ------------------------------------------------------------


class Dex:
    """Just enough of the dex format to find getters that return a constant string."""

    def __init__(self, data):
        # v041 packs several dex files into one container, which this can't read.
        if data[:4] != b"dex\n" or not b"035" <= data[4:7] <= b"040":
            raise RuntimeError(f"unsupported dex header {data[:8]!r}")
        self.data = data
        header = struct.unpack_from("<12I", data, 56)
        self.strings, self.protos, self.methods = header[1], header[5], header[9]
        self.class_count, self.classes = header[10], header[11]

    def uleb128(self, pos):
        result = shift = 0
        while True:
            byte = self.data[pos]
            pos += 1
            result |= (byte & 0x7F) << shift
            if byte < 0x80:
                return result, pos
            shift += 7

    def string(self, index):
        (pos,) = struct.unpack_from("<I", self.data, self.strings + 4 * index)
        _, pos = self.uleb128(pos)
        return self.data[pos : self.data.index(0, pos)].decode("utf-8", "replace")

    def constant_returned(self, code):
        """The string a method returns, if returning a constant is all it does."""
        (size,) = struct.unpack_from("<I", self.data, code + 12)
        if size not in (3, 4):
            return None
        units = struct.unpack_from(f"<{size}H", self.data, code + 16)
        if size == 3 and units[0] & 0xFF == CONST_STRING:
            index = units[1]
        elif size == 4 and units[0] & 0xFF == CONST_STRING_JUMBO:
            index = units[1] | units[2] << 16
        else:
            return None
        # The register that was loaded has to be the one returned.
        if units[-1] != (units[0] & 0xFF00) | RETURN_OBJECT:
            return None
        return self.string(index)

    def constant_getters(self):
        """Yield [(method name, returned string), ...] for each class that has any."""
        for i in range(self.class_count):
            (pos,) = struct.unpack_from("<I", self.data, self.classes + 32 * i + 24)
            if not pos:
                continue
            counts = []
            for _ in range(4):  # static fields, instance fields, direct, virtual methods
                count, pos = self.uleb128(pos)
                counts.append(count)
            for _ in range(2 * (counts[0] + counts[1])):
                _, pos = self.uleb128(pos)
            getters = []
            for count in counts[2:]:
                method = 0
                for _ in range(count):
                    delta, pos = self.uleb128(pos)
                    _, pos = self.uleb128(pos)  # access flags
                    code, pos = self.uleb128(pos)
                    method += delta
                    value = self.constant_returned(code) if code else None
                    if value is None:
                        continue
                    _, proto, name = struct.unpack_from("<HHI", self.data, self.methods + 8 * method)
                    (parameters,) = struct.unpack_from("<I", self.data, self.protos + 12 * proto + 8)
                    if not parameters:
                        getters.append((self.string(name), value))
            if getters:
                yield getters


def operations_in_dex(data, operations):
    for getters in Dex(data).constant_getters():
        names = [value for method, value in getters if method == "name"]
        ids = [value for method, value in getters if method != "name" and QUERY_ID.match(value)]
        if len(names) != 1 or not ids:
            continue
        name = names[0]
        if len(ids) > 1:
            raise RuntimeError(f"{name}: several possible ids {ids}")
        if operations.setdefault(name, ids[0]) != ids[0]:
            raise RuntimeError(f"{name}: conflicting ids {operations[name]} and {ids[0]}")


def extract(path, newer_than=None):
    """Return {operation: query id} for an .xapk (a zip of APKs) or a plain .apk."""
    operations = {}

    def read_apk(apk):
        for entry in apk.namelist():
            if re.fullmatch(r"classes\d*\.dex", entry):
                operations_in_dex(apk.read(entry), operations)

    with zipfile.ZipFile(path) as archive:
        entries = archive.namelist()
        manifest = json.loads(archive.read("manifest.json")) if "manifest.json" in entries else {}
        if manifest.get("package_name", PACKAGE) != PACKAGE:
            raise RuntimeError(f"wrong package: {manifest['package_name']}")
        version_code = int(manifest["version_code"]) if "version_code" in manifest else None
        require_newer(version_code, newer_than)

        read_apk(archive)
        for entry in entries:
            if entry.endswith(".apk"):
                with tempfile.TemporaryFile() as inner:
                    with archive.open(entry) as packed:
                        shutil.copyfileobj(packed, inner, 1 << 20)
                    with zipfile.ZipFile(inner) as apk:
                        read_apk(apk)

    if len(operations) < MIN_OPERATIONS:
        raise RuntimeError(f"only {len(operations)} operations found; the app's layout has changed")
    build = f"{manifest.get('version_name', 'unknown version')} (versionCode {version_code or 'unknown'})"
    log(f"{build}: {len(operations)} operations")
    return operations


# --- command line -----------------------------------------------------------


def fetch(newer_than):
    """Try each source in turn. Returns None if they work but have nothing newer."""
    not_newer = False
    with tempfile.TemporaryDirectory(prefix="x-apk-") as folder:
        target = Path(folder) / "app.xapk"
        for name, resolve in SOURCES:
            try:
                log(f"{name}: downloading")
                download(resolve(), target, newer_than)
                return extract(target, newer_than)
            except NotNewer as reason:
                log(f"{name}: {reason}")
                not_newer = True
            except Exception as error:  # any failure means: try the next source
                log(f"{name}: failed: {error}")
    if not_newer:
        return None
    raise RuntimeError("every source failed")


def main():
    parser = argparse.ArgumentParser(description="Print X Android GraphQL ids as OperationName=queryId.")
    parser.add_argument("--apk", type=Path, help="read this .xapk/.apk instead of downloading")
    parser.add_argument("--newer-than", type=int, metavar="VERSION_CODE",
                        help="only accept a build newer than this; exit 4 if there is none")
    args = parser.parse_args()
    try:
        operations = extract(args.apk, args.newer_than) if args.apk else fetch(args.newer_than)
    except NotNewer as reason:
        log(str(reason))
        operations = None
    except Exception as error:
        log(f"error: {error}")
        return 1
    if operations is None:
        return 4
    for name, query_id in sorted(operations.items()):
        print(f"{name}={query_id}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
