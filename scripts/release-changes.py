#!/usr/bin/env python3
"""Validate capability declarations and add their first release to a manifest."""

import argparse
import json
import pathlib
import re
import subprocess


REPO = pathlib.Path(__file__).resolve().parent.parent
CATALOG = "release/changes.json"
MAX_MANIFEST_BYTES = 512 * 1024
CAPABILITY_GROUPS = ("templates", "runtimes", "features")
ID = re.compile(r"[a-z0-9]+(?:-[a-z0-9]+)*")
VERSION = re.compile(r"(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)")


def version_key(value):
    if not isinstance(value, str) or not VERSION.fullmatch(value):
        raise ValueError(f"invalid stable release version {value!r}")
    numbers = tuple(map(int, value.split(".")))
    if any(number >= 2**64 for number in numbers):
        raise ValueError(f"invalid stable release version {value!r}")
    return numbers


def identifier(value):
    return isinstance(value, str) and len(value) <= 64 and ID.fullmatch(value)


def trace_root(value):
    return (
        isinstance(value, str)
        and len(value) <= 128
        and re.fullmatch(r"\.[a-zA-Z0-9_-]+(?:/[a-zA-Z0-9_-]+)+", value)
    )


def validate_catalog(entries):
    if not isinstance(entries, list) or len(entries) > 512:
        raise ValueError(f"{CATALOG} must be an array of at most 512 entries")
    identities = set()
    normalized = []
    for entry in entries:
        if not isinstance(entry, dict):
            raise ValueError("each capability declaration must be an object")
        unknown = set(entry) - {
            "capability_id", "audience", "summary", "runtime", "trace_roots", "introduced_in"
        }
        if unknown:
            raise ValueError(f"invalid declaration fields: {sorted(unknown)}")
        key = entry.get("capability_id")
        if not identifier(key) or key in identities:
            raise ValueError(f"invalid or duplicate capability_id {key!r}")
        identities.add(key)
        summary = entry.get("summary")
        if (
            not isinstance(summary, str)
            or not 0 < len(summary.strip()) <= 200
            or not summary.isprintable()
        ):
            raise ValueError(f"{key}: summary must be one printable line of at most 200 characters")
        if entry.get("audience") == "runtime":
            roots = entry.get("trace_roots", [])
            if not identifier(entry.get("runtime")):
                raise ValueError(f"{key}: a runtime notice requires a runtime ID")
            if not isinstance(roots, list) or len(roots) > 4 or not all(map(trace_root, roots)):
                raise ValueError(f"{key}: expected at most four HOME-relative trace roots")
        elif entry.get("audience") not in ("all", "on_request") or (
            "runtime" in entry or "trace_roots" in entry
        ):
            raise ValueError(f"{key}: invalid audience or unexpected Runtime fields")
        if "introduced_in" in entry:
            # v0.8.0 predated this catalog. New declarations acquire a version at release.
            if entry["introduced_in"] != "0.8.0":
                raise ValueError(f"{key}: omit introduced_in for new capabilities")
        normalized.append({**entry, "summary": summary.strip()})
    return normalized


def git(*args):
    return subprocess.run(
        ["git", *args], cwd=REPO, text=True, capture_output=True, check=False
    )


def github(*args):
    return json.loads(subprocess.check_output(["gh", *args], timeout=60))


def published_introductions(repository, version):
    pages = github("api", "--paginate", "--slurp", f"repos/{repository}/releases?per_page=100")
    until = version_key(version)
    candidates = []
    for page in pages:
        for release in page:
            tag = release["tag_name"]
            if release["draft"] or release["prerelease"] or not tag.startswith("v"):
                continue
            if not VERSION.fullmatch(tag[1:]) or version_key(tag[1:]) >= until:
                continue
            if any(asset["name"] == "manifest.json" for asset in release["assets"]):
                candidates.append(tag)
    if not candidates:
        return {}

    # Each published manifest carries forward introductions for its catalog.
    previous = max(candidates, key=lambda tag: version_key(tag[1:]))
    manifest = github(
        "release", "download", previous, "--repo", repository,
        "--pattern", "manifest.json", "--output", "-",
    )
    if manifest["version"] != previous[1:] or manifest["schema_version"] != 1:
        raise ValueError(f"invalid published manifest for {previous}")
    previous_version = version_key(previous[1:])
    first_release = {}
    published_versions = manifest.get("capability_versions", {})
    for key, first in published_versions.items():
        if not identifier(key) or version_key(first) > previous_version:
            raise ValueError(f"invalid compiled capability version for {key!r} in {previous}")
        first_release[key] = first
    declared = set()
    for entry in manifest.get("changes", []):
        key, introduced = entry["capability_id"], entry["introduced_in"]
        if not identifier(key) or key in declared or version_key(introduced) > previous_version:
            raise ValueError(f"invalid capability introduction for {key!r} in {previous}")
        declared.add(key)
        if first_release.setdefault(key, introduced) != introduced:
            raise ValueError(f"conflicting capability versions for {key!r} in {previous}")
    return first_release


def release_changes(entries, version, first_release):
    until = version_key(version)
    changes = []
    for entry in entries:
        introduced = first_release.get(entry["capability_id"], entry.get("introduced_in", version))
        if version_key(introduced) > until:
            raise ValueError(f"{entry['capability_id']}: introduction follows release {version}")
        changes.append({**entry, "introduced_in": introduced})
    return changes


def verify_inventory(report, version):
    if report["schema_version"] != 1 or report["version"] != version:
        raise ValueError(f"capability report must match release version {version}")
    inventory = report["capabilities"]
    normalized = {}
    ids = set()
    for group in CAPABILITY_GROUPS:
        names = inventory[group]
        if not isinstance(names, list):
            raise ValueError(f"{group}: expected a list of compiled capability IDs")
        for name in names:
            if not identifier(name) or name in ids:
                raise ValueError(f"{group}: invalid or duplicate compiled capability {name!r}")
            ids.add(name)
        normalized[group] = sorted(names)
    return normalized


def verify_declarations(entries, inventory):
    support = {name for group in CAPABILITY_GROUPS for name in inventory[group]}
    for entry in entries:
        key = entry["capability_id"]
        if key not in support:
            raise ValueError(f"{key}: release declaration is missing from the compiled inventory")
        if entry["audience"] == "runtime" and entry["runtime"] not in inventory["runtimes"]:
            raise ValueError(f"{key}: {entry['runtime']} is missing from the compiled Runtime inventory")


def capability_versions(entries, inventory, version, history):
    versions = history.copy()
    for group in CAPABILITY_GROUPS:
        for name in inventory[group]:
            versions.setdefault(name, version)
    for entry in entries:
        if "introduced_in" in entry:
            key = entry["capability_id"]
            versions[key] = min(versions[key], entry["introduced_in"], key=version_key)
    return dict(sorted(versions.items()))


def assembled_inventory(manifest, directory, required):
    verified = None
    verified_target = None
    missing = []
    for artifact in manifest["artifacts"]:
        target = artifact["target"]
        sidecar = directory / f"{artifact['archive']}.capabilities.json"
        if not sidecar.exists():
            missing.append(target)
            continue
        data = json.loads(sidecar.read_bytes())["data"]
        inventory = verify_inventory(data, manifest["version"])
        if verified is not None and verified != inventory:
            raise ValueError(f"compiled inventories differ for {verified_target} and {target}")
        verified, verified_target = inventory, target
    if required and (missing or verified is None):
        raise ValueError(f"missing compiled capability reports for {', '.join(missing) or 'all targets'}")
    return None if missing else verified


def manifest_bytes(manifest):
    content = (json.dumps(manifest, indent=2, ensure_ascii=False) + "\n").encode("utf-8")
    if len(content) > MAX_MANIFEST_BYTES:
        raise ValueError(f"release manifest exceeds {MAX_MANIFEST_BYTES} bytes")
    return content


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--manifest", type=pathlib.Path, help="add changes to this assembled manifest")
    parser.add_argument("--tag", help="read declarations from this release tag")
    parser.add_argument("--published-repo", help="inherit capability versions from published releases")
    parser.add_argument("--check-binary", type=pathlib.Path, help="validate declarations against a built CLI")
    args = parser.parse_args()
    try:
        if args.tag:
            tagged = git("show", f"{args.tag}:{CATALOG}")
            tagged.check_returncode()
            declarations = tagged.stdout
        else:
            declarations = (REPO / CATALOG).read_text(encoding="utf-8")
        entries = validate_catalog(json.loads(declarations))
        if args.check_binary:
            command = [str(args.check_binary.resolve()), "schema", "capabilities"]
            report = json.loads(subprocess.check_output(command, timeout=10))["data"]
            verify_declarations(entries, verify_inventory(report, report["version"]))
        if args.manifest:
            manifest = json.loads(args.manifest.read_text(encoding="utf-8"))
            version = manifest["version"]
            if args.tag and args.tag != f"v{version}":
                raise ValueError(f"tag {args.tag!r} does not match manifest version {version}")
            inventory = assembled_inventory(
                manifest, args.manifest.parent, required=bool(args.tag or args.published_repo)
            )
            if inventory is not None:
                verify_declarations(entries, inventory)
                history = (
                    published_introductions(args.published_repo, version) if args.published_repo else {}
                )
                versions = capability_versions(entries, inventory, version, history)
                manifest["capabilities"] = inventory
                manifest["capability_versions"] = versions
                manifest["changes"] = release_changes(entries, version, versions)
            args.manifest.write_bytes(manifest_bytes(manifest))
    except (OSError, ValueError, TypeError, KeyError, subprocess.SubprocessError) as error:
        parser.exit(1, f"release-changes: {error}\n")


if __name__ == "__main__":
    main()
