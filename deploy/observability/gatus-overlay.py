#!/usr/bin/env python3
"""Append missing operational endpoints to an existing Gatus JSON config; preserve its checks."""

import argparse
import copy
import json
from pathlib import Path

REGIONS = ("us-west", "eu", "us-east", "singapore")
ENDPOINTS = [(region, name) for region in REGIONS for name in ("database-replica", "log-exporter")]
ENDPOINTS += [("operations", name) for name in ("ingestion", "relay-lag", "revalidation", "log-ingestion",
                                                "metrics-scrape")]
# Added only on request: each needs a token and a probe destination that existing setups lack.
OPTIONAL = {"takedown-list": ("operations", "takedown-list")}


def token_name(group, name):
    return "OPS_" + f"{group}_{name}_TOKEN".upper().replace("-", "_")


def extend(config, optional=()):
    result = copy.deepcopy(config)
    endpoints = result.setdefault("external-endpoints", [])
    existing = {(entry["group"], entry["name"]) for entry in endpoints}
    for group, name in ENDPOINTS + [OPTIONAL[key] for key in optional]:
        # Rerunning after a new endpoint is added leaves the installed ones as they are.
        if (group, name) in existing:
            continue
        endpoints.append({
            "group": group, "name": name, "token": "${" + token_name(group, name) + "}",
            "heartbeat": {"interval": "4m"},
            # discord, and albedo through the custom provider gatus-config.py defines
            "alerts": [{"type": kind, "failure-threshold": 1, "success-threshold": 2, "send-on-resolved": True}
                       for kind in ("discord", "custom")],
        })
    return result


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("config", type=Path)
    parser.add_argument("--with", dest="optional", action="append", default=[], choices=OPTIONAL,
                        help="also add this opt-in endpoint")
    args = parser.parse_args()
    print(json.dumps(extend(json.loads(args.config.read_text()), args.optional), indent=2))
