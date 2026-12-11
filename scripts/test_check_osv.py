#!/usr/bin/env python3
import datetime
import importlib.util
import pathlib
import tempfile
import unittest

spec = importlib.util.spec_from_file_location(
    "check_osv", pathlib.Path(__file__).with_name("check-osv.py")
)
check_osv = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check_osv)

TODAY = datetime.date(2026, 1, 10)


def report(score):
    group = {"ids": ["X-1"], "max_severity": score}
    package = {"package": {"name": "p", "version": "1"}, "groups": [group]}
    return {"results": [{"source": {"path": "Cargo.lock"}, "packages": [package]}]}


def exceptions(osv, deny=""):
    with tempfile.TemporaryDirectory() as tmp:
        root = pathlib.Path(tmp)
        (root / "osv-scanner.toml").write_text(osv)
        (root / "deny.toml").write_text(deny)
        return check_osv.exception_errors(root, TODAY)


class Report(unittest.TestCase):
    def test_high_and_unscored_fail(self):
        for score in ("7.0", "9.8", ""):
            self.assertEqual(len(check_osv.report_errors(report(score))), 1, score)

    def test_medium_passes(self):
        self.assertEqual(check_osv.report_errors(report("6.9")), [])


class Exceptions(unittest.TestCase):
    GOOD = '[[IgnoredVulns]]\nid="X-1"\nreason="r"\neffectiveUntil=2026-01-11\n'

    def test_complete_entry_passes(self):
        deny = '[advisories]\nignore=["X-1"]\n'
        self.assertEqual(exceptions(self.GOOD, deny), [])

    def test_expired_entry_fails(self):
        errors = exceptions(self.GOOD.replace("01-11", "01-10"))
        self.assertIn("expired", errors[0])

    def test_missing_reason_and_date_fail(self):
        self.assertEqual(len(exceptions('[[IgnoredVulns]]\nid="X-1"\n')), 2)

    def test_unlisted_ignore_fails(self):
        errors = exceptions(self.GOOD, '[advisories]\nignore=[{id="X-2"}]\n')
        self.assertIn("X-2", errors[0])


if __name__ == "__main__":
    unittest.main()
