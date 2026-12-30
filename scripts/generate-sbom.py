#!/usr/bin/env python3
"""Generate a CycloneDX 1.5 SBOM from Cargo.lock.

Used by the release workflow so every GitHub release carries a
machine-readable bill of materials next to the binaries, SDK
artifacts, and SHA256SUMS. Deliberately parses Cargo.lock directly
(no cargo, no network, no third-party packages): the lockfile is the
pinned resolution the release was built from (`cargo build --locked`).

Notes on scope, stated in the SBOM itself:
- Cargo.lock is platform-unified, so the SBOM lists every locked
  package, including ones only compiled on some targets (e.g. libc).
- License expressions are not in Cargo.lock and are therefore not
  claimed here; consumers can resolve them from the purls.

Usage:
    generate-sbom.py --version 0.5.0 --out artifacts/jx-browser-v0.5.0.cdx.json
    generate-sbom.py --lock Cargo.lock --root jx-browser --version 0.5.0
"""

import argparse
import json
import re
import sys
import uuid

# Fixed namespace so serial numbers are stable per name+version.
NAMESPACE = uuid.UUID("6f1d2c3a-0000-4000-8000-000000000000")


def parse_lock(text):
    """Parse the [[package]] blocks of a Cargo.lock file.

    Handles the subset Cargo emits: name/version/source/checksum
    string fields and a dependencies array of strings, where each
    entry is "name", "name version", or "name version (source)".
    """
    packages = []
    current = None
    in_deps = False
    for raw in text.splitlines():
        line = raw.strip()
        if line == "[[package]]":
            current = {"dependencies": []}
            packages.append(current)
            in_deps = False
            continue
        if current is None:
            continue
        if in_deps:
            if line.startswith("]"):
                in_deps = False
                continue
            m = re.match(r'"([^"]+)"', line)
            if m:
                current["dependencies"].append(m.group(1))
            continue
        m = re.match(r'(name|version|source|checksum)\s*=\s*"([^"]*)"', line)
        if m:
            current[m.group(1)] = m.group(2)
            continue
        if re.match(r"dependencies\s*=\s*\[", line):
            in_deps = True
    for pkg in packages:
        if "name" not in pkg or "version" not in pkg:
            raise ValueError(f"Cargo.lock package without name/version: {pkg!r}")
    return packages


def bom_ref(pkg):
    return f"pkg:cargo/{pkg['name']}@{pkg['version']}"


def resolve_dep(spec, by_name_version, by_name):
    """Map a lockfile dependency spec to a package dict."""
    parts = spec.split(" ")
    name = parts[0]
    if len(parts) >= 2:
        pkg = by_name_version.get((name, parts[1]))
        if pkg is not None:
            return pkg
    candidates = by_name.get(name, [])
    if len(candidates) == 1:
        return candidates[0]
    raise ValueError(f"cannot resolve dependency spec {spec!r}")


def build_sbom(packages, root_name, version):
    by_name_version = {(p["name"], p["version"]): p for p in packages}
    by_name = {}
    for p in packages:
        by_name.setdefault(p["name"], []).append(p)

    roots = by_name.get(root_name, [])
    if len(roots) != 1:
        raise ValueError(f"root package {root_name!r} not uniquely in lockfile")
    root = roots[0]

    components = []
    for pkg in sorted(packages, key=lambda p: (p["name"], p["version"])):
        if pkg is root:
            continue
        component = {
            "type": "library",
            "bom-ref": bom_ref(pkg),
            "name": pkg["name"],
            "version": pkg["version"],
            "purl": bom_ref(pkg),
        }
        if pkg.get("checksum"):
            component["hashes"] = [
                {"alg": "SHA-256", "content": pkg["checksum"]}
            ]
        if "source" not in pkg:
            component["properties"] = [
                {"name": "jx:workspace-member", "value": "true"}
            ]
        components.append(component)

    dependencies = []
    for pkg in sorted(packages, key=lambda p: (p["name"], p["version"])):
        depends_on = sorted(
            {
                bom_ref(resolve_dep(spec, by_name_version, by_name))
                for spec in pkg["dependencies"]
            }
        )
        entry = {"ref": bom_ref(pkg)}
        if depends_on:
            entry["dependsOn"] = depends_on
        dependencies.append(entry)

    return {
        "bomFormat": "CycloneDX",
        "specVersion": "1.5",
        "serialNumber": "urn:uuid:"
        + str(uuid.uuid5(NAMESPACE, f"{root_name}@{version}")),
        "version": 1,
        "metadata": {
            "component": {
                "type": "application",
                "bom-ref": bom_ref(root),
                "name": root_name,
                "version": version,
                "purl": bom_ref(root),
                "licenses": [{"license": {"id": "Apache-2.0"}}],
            },
            "properties": [
                {
                    "name": "jx:sbom-source",
                    "value": "Cargo.lock (platform-unified; includes "
                    "target-specific packages not compiled on every "
                    "platform). License expressions are not in "
                    "Cargo.lock and are not claimed; resolve via purl.",
                }
            ],
        },
        "components": components,
        "dependencies": dependencies,
    }


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--lock", default="Cargo.lock")
    parser.add_argument("--root", default="jx-browser")
    parser.add_argument("--version", required=True,
                        help="release version, without the leading v")
    parser.add_argument("--out", default="-", help="output path, - for stdout")
    args = parser.parse_args(argv)

    with open(args.lock, encoding="utf-8") as fh:
        packages = parse_lock(fh.read())
    sbom = build_sbom(packages, args.root, args.version)
    text = json.dumps(sbom, indent=2) + "\n"
    if args.out == "-":
        sys.stdout.write(text)
    else:
        with open(args.out, "w", encoding="utf-8") as fh:
            fh.write(text)
    return 0


if __name__ == "__main__":
    sys.exit(main())
