#!/usr/bin/env python3
"""Gate on advisories.

check-osv.py exceptions
    Every entry in osv-scanner.toml has a reason and an unexpired date, and
    every ignore in deny.toml and .cargo/audit.toml is listed there.
check-osv.py report REPORT.json
    Fail on a high or critical finding (CVSS 7.0 or more) in an
    `osv-scanner scan --format json` report. A finding without a score fails
    too: nobody has said it is harmless. Excepted findings are not in the
    report.
"""

import datetime
import json
import pathlib
import sys
import tomllib

THRESHOLD = 7.0


def load(path):
    return tomllib.loads(pathlib.Path(path).read_text())


def exception_errors(root, today):
    errors, listed = [], set()
    for entry in load(root / "osv-scanner.toml").get("IgnoredVulns", []):
        ident = entry.get("id", "(no id)")
        listed.add(ident)
        if not str(entry.get("reason", "")).strip():
            errors.append(f"{ident}: no reason")
        until = entry.get("effectiveUntil")
        if isinstance(until, datetime.datetime):
            until = until.date()
        if not isinstance(until, datetime.date):
            errors.append(f"{ident}: no effectiveUntil date")
        elif until <= today:
            errors.append(f"{ident}: expired on {until}")
    for name in ("deny.toml", ".cargo/audit.toml", "plugins/docs/deny.toml"):
        if not (root / name).exists():
            continue
        for item in load(root / name).get("advisories", {}).get("ignore", []):
            ident = item if isinstance(item, str) else item.get("id")
            if ident not in listed:
                errors.append(f"{ident}: ignored in {name}, not in osv-scanner.toml")
    return errors


def report_errors(report):
    errors = []
    for result in report.get("results") or []:
        source = result["source"]["path"]
        for package in result.get("packages", []):
            info = package["package"]
            for group in package.get("groups", []):
                score = group.get("max_severity") or ""
                if not score or float(score) >= THRESHOLD:
                    errors.append(
                        f"{source}: {info['name']} {info['version']}: "
                        f"{', '.join(group['ids'])} (score {score or 'none'})"
                    )
    return errors


def main(argv):
    if argv == ["exceptions"]:
        errors = exception_errors(pathlib.Path("."), datetime.date.today())
    elif len(argv) == 2 and argv[0] == "report":
        report = json.loads(pathlib.Path(argv[1]).read_text())
        # A scan that read nothing must not pass as a clean one.
        if "results" not in report:
            errors = ["not an osv-scanner report: no `results`"]
        else:
            errors = report_errors(report)
    else:
        print(__doc__, file=sys.stderr)
        return 2
    for error in errors:
        print(f"error: {error}", file=sys.stderr)
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
