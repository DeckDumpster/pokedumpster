#!/usr/bin/env bash
# tests/ci/spill_input_test.sh — ci.yml's provision `spill:` is `ec2-only`
# unconditionally: no allow_proxmox input, no Proxmox fallback. Hermetic.
# Also: the commit-status step retries a transient GitHub 5xx and fails fast
# on anything else (sp-pxf5r7), run from ci.yml's own text against a local stub.
set -euo pipefail
cd "$(dirname "$0")/../.."
wf=.github/workflows/ci.yml
fail=0
check() { if ! "$@"; then echo "FAIL: $*" >&2; fail=1; fi; }

check test "$(grep -rc allow_proxmox .github | awk -F: '{s+=$2} END{print s+0}')" = 0
spill="$(grep -E '^ +spill: ' "$wf")"
check test "$(grep -c . <<<"$spill")" = 1
check test "$(sed -E 's/^ +spill: +//' <<<"$spill")" = "ec2-only"
[ "$fail" = 0 ] && echo "ok: spill is ec2-only"

# --- the commit-status step, run as written, against a stub GitHub -----------
tmp="$(mktemp -d)"; trap 'kill "${stub:-}" 2>/dev/null || true; rm -rf "$tmp"' EXIT
step="$tmp/step.sh"
# the `run: |` body of the named step, dedented, with the two ${{ }} expressions
# the workflow engine would have filled in
awk '/- name: Report result as commit statuses/{f=1} f&&/^        run: \|/{r=1;next}
     r&&/^  [a-z]/{exit} r&&/^      - name:/{exit} r{sub(/^          /,"");print}' "$wf" \
  | sed -e 's/\${{ github.repository }}/o\/r/' -e 's/\${{ github.event_name }}/pull_request/' >"$step"
check test -s "$step"
check test "$(grep -c '{{' "$step")" = 0

cat >"$tmp/stub.py" <<'PY'
import sys, http.server
codes = [int(c) for c in sys.argv[2].split(",")]; log = sys.argv[1]; n = 0
class H(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        global n
        body = self.rfile.read(int(self.headers["Content-Length"])).decode()
        code = codes[min(n, len(codes) - 1)]; n += 1
        open(log, "a").write("%d %s\n" % (code, body))
        out = b'{"message":"stub says no"}'
        self.send_response(code); self.send_header("Content-Length", str(len(out))); self.end_headers(); self.wfile.write(out)
    def log_message(self, *a): pass
s = http.server.HTTPServer(("127.0.0.1", 0), H)
open(sys.argv[3], "w").write(str(s.server_port)); s.serve_forever()
PY

run_step() { # <codes> -> sets rc, $tmp/log, $tmp/err
  rm -f "$tmp/log" "$tmp/port"; : >"$tmp/log"
  python3 -I "$tmp/stub.py" "$tmp/log" "$1" "$tmp/port" & stub=$!
  until [ -s "$tmp/port" ]; do kill -0 "$stub"; done
  rc=0
  env GITHUB_API_URL="http://127.0.0.1:$(cat "$tmp/port")" GH_TOKEN=t SHA=abc STATE=success \
      RUN_URL=http://x STATUS_RETRY_SLEEP=0 bash "$step" >"$tmp/out" 2>"$tmp/err" || rc=$?
  kill "$stub"; wait "$stub" 2>/dev/null || true
}

run_step 502,201
check test "$rc" = 0
check test "$(grep -c '^201 .*"context":"gate"' "$tmp/log")" = 1
check test "$(grep -c '^201 .*"context":"test"' "$tmp/log")" = 1

run_step 403
check test "$rc" != 0
check test "$(grep -c . "$tmp/log")" = 1
check grep -q 'stub says no' "$tmp/err"

run_step 502
check test "$rc" != 0
check test "$(grep -c . "$tmp/log")" = 4
check grep -q 'commit status gate failed: HTTP 502 after 4 attempt' "$tmp/err"
check test "$(grep -c '"context":"test"' "$tmp/log")" = 0

# a connection that cannot be made is the timeout branch: retried, then named
run_step 201
rm -f "$tmp/log"
rc=0; env GITHUB_API_URL="http://127.0.0.1:1" GH_TOKEN=t SHA=abc STATE=success RUN_URL=http://x \
  STATUS_RETRY_SLEEP=0 bash "$step" >"$tmp/out" 2>"$tmp/err" || rc=$?
check test "$rc" != 0
check grep -q 'HTTP 000, attempt 3/4; retrying' "$tmp/err"

[ "$fail" = 0 ] && echo "ok: commit statuses retry a transient 5xx, not a 403"
exit "$fail"
