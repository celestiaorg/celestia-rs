#!/usr/bin/env python3
"""Explicit read-only oracle selection; never run by the offline CI ledger."""
import argparse
from datetime import datetime, timezone
import hashlib
import json
import sys
from pathlib import Path
from urllib.parse import urlsplit
from urllib.request import urlopen

sys.path.insert(0, str(Path(__file__).resolve().parent))
import oracle  # noqa: E402  (the suite's one target oracle)

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--endpoint", required=True, help="Public mainnet HTTPS Comet RPC base URL")
parser.add_argument("--out", required=True, type=Path)
args = parser.parse_args()
url = urlsplit(args.endpoint)
if url.scheme != "https" or not url.hostname or url.username or url.password or url.query or url.fragment:
    parser.error("use a public HTTPS base URL without credentials, query or fragment")
base = args.endpoint.rstrip("/")
responses = {}
for route in ("status", "abci_info"):
    with urlopen(base + "/" + route, timeout=20) as response:
        body = response.read(2 << 20)
        if response.read(1):
            raise ValueError("mainnet response exceeds 2 MiB")
    responses[route] = {"sha256": hashlib.sha256(body).hexdigest(), "body": body.decode("utf-8")}
status = json.loads(responses["status"]["body"])["result"]
info = json.loads(responses["abci_info"]["body"])["result"]["response"]
target = oracle.target()
if status["node_info"]["network"] != "celestia":
    raise ValueError("endpoint is not mainnet (chain ID celestia)")
if info["version"] != target["api_identity"] or str(info["app_version"]) != str(target["app_version"]):
    raise ValueError("active mainnet version differs from policy: review oracle selection before capturing")
if status["node_info"]["protocol_version"]["app"] != info["app_version"]:
    raise ValueError("status and abci_info disagree on the application protocol version")
if status["sync_info"]["latest_block_height"] != info["last_block_height"]:
    raise ValueError("status and abci_info were not observed at the same height")
result = {"endpoint": base, "observed_at": datetime.now(timezone.utc).isoformat(),
          "version": info["version"], "chain_id": "celestia", "responses": responses}
args.out.parent.mkdir(parents=True, exist_ok=True)
args.out.write_text(json.dumps(result, indent=2) + "\n")
print(f"Observed celestia-app {info['version']} on celestia; this selects an oracle, not provider parity")
