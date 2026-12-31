#!/usr/bin/env python3
"""Fail unless the two Prettier installs are the same version.

Prettier runs from two places: the pre-commit hook, which installs the
version its additional_dependencies names, and `npm run format` in
frontend/, which runs the version frontend/package-lock.json locks. Two
versions would format the same file differently, so a commit that moves
one must move the other. Exit 1 naming both when they differ.

    tools/prettier-pin-check.py        (needs PyYAML; the hook supplies it)
"""
import json
import pathlib
import sys

import yaml

ROOT = pathlib.Path(__file__).resolve().parent.parent


def hook_versions():
    """Every prettier@<version> a prettier hook installs."""
    config = yaml.safe_load((ROOT / ".pre-commit-config.yaml").read_text())
    found = []
    for repo in config.get("repos") or []:
        for hook in repo.get("hooks") or []:
            if hook.get("id") != "prettier":
                continue
            for dep in hook.get("additional_dependencies") or []:
                name, _, version = str(dep).rpartition("@")
                if name == "prettier":
                    found.append(version)
    return found


def locked_version():
    """The version frontend/package-lock.json locks, or None."""
    lock = json.loads((ROOT / "frontend" / "package-lock.json").read_text())
    entry = (lock.get("packages") or {}).get("node_modules/prettier") or {}
    return entry.get("version")


def main():
    hook, locked = hook_versions(), locked_version()
    if len(hook) != 1:
        print(f"prettier pin: the prettier hook must name one prettier@<version>, found {hook}")
        return 1
    if locked is None:
        print("prettier pin: frontend/package-lock.json locks no prettier (npm run format needs it)")
        return 1
    if hook[0] != locked:
        print(
            f"prettier pin: the hook installs {hook[0]}, frontend/package-lock.json locks {locked}; "
            "set both to one version"
        )
        return 1
    print(f"prettier pin: {locked} in the hook and in frontend/package-lock.json")
    return 0


if __name__ == "__main__":
    sys.exit(main())
