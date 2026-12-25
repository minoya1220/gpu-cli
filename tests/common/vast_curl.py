#!/usr/bin/env python3
"""curl stand-in. A Vast API request, read from curl's config on stdin, is
logged as `vast METHOD PATH BODY` and answered by the `vast-api` stub beside this
one: it gets METHOD and the path (without its query) as arguments and the
request body on stdin, prints the reply body, and exits 0 for HTTP 200 or
with the status minus 300 (exit 110 is HTTP 410). A list it prints for the
instance list or an offer search is wrapped as Vast wraps it. Any other
request goes to a `curl-google` stub, if the test has one; nothing reaches
the network."""
import json
import os
import subprocess
import sys
import time
from pathlib import Path

here = Path(sys.argv[0]).parent
config = sys.stdin.read()
fields = {}
for line in config.splitlines():
    name, _, value = line.partition(" = ")
    if value.startswith('"') and value.endswith('"'):
        value = value[1:-1].replace('\\"', '"').replace("\\\\", "\\")
    fields.setdefault(name, value)
url = fields.get("url", "")
base = "https://console.vast.ai"
if not url.startswith(base + "/"):
    google = here / "curl-google"
    if not google.exists():
        with open(os.environ["FAKE_CLI_LOG"], "a") as log:
            log.write("curl\t" + "\t".join(sys.argv[1:]) + "\n")
        sys.exit(97)
    sys.exit(subprocess.run([str(google), *sys.argv[1:]], input=config, text=True).returncode)

method = fields.get("request", "GET")
path = url[len(base):].split("?")[0]
with open(os.environ["FAKE_CLI_LOG"], "a") as log:
    log.write(f"vast\t{method}\t{path}\t{fields.get('data-binary', '')}\n")
time.sleep(float(os.environ.get("FAKE_CLI_DELAY", "0.3")))
handler = here / "vast-api"
if not handler.exists():
    print(f"unexpected Vast call: {method} {path}", file=sys.stderr)
    sys.exit(97)
answer = subprocess.run(
    [str(handler), method, path],
    input=fields.get("data-binary", ""),
    capture_output=True,
    text=True,
)
sys.stderr.write(answer.stderr)
if answer.returncode == 97:
    sys.exit(97)
status = 200 if answer.returncode == 0 else answer.returncode + 300
body = answer.stdout.strip()
wrap = {"/api/v1/instances/": "instances", "/api/v0/bundles/": "offers"}.get(path)
if status == 200 and wrap and body.startswith("["):
    body = json.dumps({wrap: json.loads(body), "next_token": None})
sys.stdout.write(f"{body}\n{status}")
