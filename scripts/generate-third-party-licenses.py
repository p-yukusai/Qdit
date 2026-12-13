#!/usr/bin/env python3
"""Generate THIRD-PARTY-LICENSES.txt from the Cargo dependency graph."""
from __future__ import annotations

import json
import subprocess
import sys
from collections import Counter
from pathlib import Path


def main() -> int:
    root = Path(__file__).resolve().parent.parent
    output = Path(sys.argv[1]) if len(sys.argv) > 1 else root / "THIRD-PARTY-LICENSES.txt"
    metadata = json.loads(
        subprocess.check_output(
            ["cargo", "metadata", "--format-version", "1"],
            cwd=root,
            text=True,
        )
    )
    project = next(p for p in metadata["packages"] if p["name"] == "qdit")
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
    reachable: set[str] = set()
    stack = [project["id"]]
    while stack:
        package_id = stack.pop()
        if package_id in reachable:
            continue
        reachable.add(package_id)
        stack.extend(nodes.get(package_id, {}).get("dependencies", []))

    packages = {p["id"]: p for p in metadata["packages"]}
    rows = []
    for package_id in reachable:
        package = packages.get(package_id)
        if not package or package["name"] == "qdit":
            continue
        license_text = package.get("license") or ""
        if not license_text and package.get("license_file"):
            license_text = f"see {package['license_file']}"
        source = package.get("repository") or package.get("source") or ""
        rows.append(
            (
                package["name"],
                package["version"],
                license_text or "UNKNOWN",
                source,
            )
        )
    rows.sort(key=lambda row: (row[0].lower(), row[1]))

    counts = Counter(row[2] for row in rows)
    lines = [
        "Qdit — Third-Party Licenses",
        "===========================",
        "",
        f"Qdit version: {project['version']}",
        "Generated from Cargo.lock / cargo metadata.",
        f"Direct and transitive dependency packages: {len(rows)}",
        "",
        "PROJECT LICENSE PROPOSAL",
        "------------------------",
        "Qdit is proposed to be licensed under the GNU General Public License,",
        "version 3 or (at your option) any later version (GPL-3.0-or-later).",
        "This matches the license already declared in Cargo.toml and the GPLv3",
        "license shipped with the embedded FFmpeg tools. A copy of the GPLv3 text",
        "is provided in the LICENSE file.",
        "",
        "GPL-3.0-or-later is recommended because Qdit embeds GPLv3 FFmpeg/ffprobe/",
        "ffplay binaries. Distributing Qdit with those binaries under a more",
        "permissive or proprietary license would not be compatible with that",
        "distribution. If a permissive Qdit build is required, ship an LGPL/",
        "permissive FFmpeg build instead and review the resulting obligations.",
        "",
        "BUNDLED COMPONENTS AND ASSETS",
        "-----------------------------",
        "FFmpeg, ffprobe and ffplay",
        "  License: GNU GPL version 3 (see assets/ffmpeg/LICENSE.txt).",
        "  The release executable embeds these tools and unpacks them at runtime.",
        "",
        "Tabler Icons (assets/icons)",
        "  License: MIT (see assets/icons/LICENSE).",
        "",
        "GPUI / Zed crates",
        "  License: Apache-2.0 (also listed in the dependency table below).",
        "",
        "DEPENDENCY LICENSE SUMMARY",
        "--------------------------",
    ]
    for expression, count in sorted(counts.items(), key=lambda item: (-item[1], item[0])):
        lines.append(f"{count:4d}  {expression}")
    lines += [
        "",
        "DEPENDENCY DETAILS",
        "------------------",
        "Name | Version | Declared license | Source",
    ]
    for name, version, license_text, source in rows:
        lines.append(f"{name} | {version} | {license_text} | {source}")

    lines += [
        "",
        "COMPLIANCE NOTES",
        "----------------",
        "License expressions above are the declarations published by each package.",
        "They are not a substitute for the actual license texts and copyright",
        "notices. When redistributing binaries, include the applicable upstream",
        "license texts and notices. Cargo packages retain their license files in",
        "the Cargo registry source or in the upstream repository listed above.",
        "",
        "This file covers Rust/build dependencies and the components bundled in the",
        "Qdit distribution. Media files supplied by users are not covered.",
        "",
    ]
    output.write_text("\n".join(lines), encoding="utf-8")
    print(f"wrote {output} ({len(rows)} dependency packages)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
