#!/usr/bin/env python3
"""Offline unit tests for the pure helpers of fetch_android_query_ids.

The dex parser and the downloads need a real 170+ MB APK and the network, so
they are exercised by running the tool against a real build, not here. These
tests cover the version arithmetic the background refresher relies on to never
propose an older build's (retired) query ids.
"""

import base64
import importlib.util
import unittest
from pathlib import Path

_spec = importlib.util.spec_from_file_location(
    "fetch_android_query_ids", Path(__file__).with_name("fetch_android_query_ids.py")
)
fetch = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(fetch)


def apkpure_path(version_code):
    """An APKPure-style file URL embedding com.twitter.android_<versionCode>_<hash>."""
    token = base64.urlsafe_b64encode(
        f"com.twitter.android_{version_code}_deadbeef".encode()
    ).decode().rstrip("=")
    return f"https://d.apkpure.net/b/XAPK/{token}?k=whatever"


class VersionCodeInUrl(unittest.TestCase):
    def test_reads_the_version_code_from_an_apkpure_url(self):
        self.assertEqual(fetch.version_code_in_url(apkpure_path(312542001)), 312542001)

    def test_returns_none_when_no_token_is_present(self):
        self.assertIsNone(fetch.version_code_in_url("https://example.com/x.apk"))


class RequireNewer(unittest.TestCase):
    def test_no_floor_accepts_anything(self):
        fetch.require_newer(312530001, None)  # must not raise

    def test_a_newer_build_is_accepted(self):
        fetch.require_newer(312542001, 312530001)  # must not raise

    def test_an_equal_or_older_build_is_refused(self):
        for offered in (312530001, 312520000):
            with self.assertRaises(fetch.NotNewer):
                fetch.require_newer(offered, 312530001)

    def test_an_unknown_build_cannot_clear_a_floor(self):
        with self.assertRaises(RuntimeError):
            fetch.require_newer(None, 312530001)


class QueryIdShape(unittest.TestCase):
    def test_matches_real_ids_and_rejects_obvious_non_ids(self):
        for good in ("XuhTl7dWex5MKl7SrEotnQ", "X-23GAtDDZKN1jIrkukjXA", "_b2N9_NJpu_rs96_R1EZKw"):
            self.assertTrue(fetch.QUERY_ID.match(good), good)
        for bad in ("short", "has space", "way-too-long-to-be-a-query-id-value", "name.with.dots"):
            self.assertIsNone(fetch.QUERY_ID.match(bad), bad)


if __name__ == "__main__":
    unittest.main()
