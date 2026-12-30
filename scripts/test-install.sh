#!/bin/sh
# test-install.sh — fixture test for install.sh + generate-sbom.py.
#
# Builds a fake release tree (archive + SHA256SUMS) and serves it on
# loopback with GitHub's URL shape, including the /releases/latest
# redirect, then exercises install.sh against it via
# JX_RELEASE_BASE_URL. No public network. install.ps1 has no fixture
# coverage here (needs Windows/PowerShell); it mirrors install.sh.
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TAG="v9.9.9"

case "$(uname -s)/$(uname -m)" in
    Linux/x86_64|Linux/amd64) TARGET="x86_64-unknown-linux-musl" ;;
    Darwin/arm64|Darwin/aarch64) TARGET="aarch64-apple-darwin" ;;
    Darwin/x86_64) TARGET="x86_64-apple-darwin" ;;
    *) echo "SKIP: no release target for $(uname -s)/$(uname -m)"; exit 0 ;;
esac

WORK="$(mktemp -d)"
SERVER_PID=""
cleanup() {
    [ -n "$SERVER_PID" ] && kill "$SERVER_PID" 2>/dev/null || true
    rm -rf "$WORK"
}
trap cleanup EXIT INT TERM

# --- fixture release --------------------------------------------------------
ASSET="jx-browser-${TAG}-${TARGET}.tar.gz"
mkdir -p "$WORK/pkg/jx-browser-${TAG}-${TARGET}" \
         "$WORK/site/releases/download/$TAG"
cat > "$WORK/pkg/jx-browser-${TAG}-${TARGET}/jx-browser" <<EOF
#!/bin/sh
echo "jx-browser 9.9.9-fixture"
EOF
chmod +x "$WORK/pkg/jx-browser-${TAG}-${TARGET}/jx-browser"
tar -czf "$WORK/site/releases/download/$TAG/$ASSET" \
    -C "$WORK/pkg" "jx-browser-${TAG}-${TARGET}"
(cd "$WORK/site/releases/download/$TAG" && sha256sum "$ASSET" > SHA256SUMS) \
    || (cd "$WORK/site/releases/download/$TAG" && shasum -a 256 "$ASSET" > SHA256SUMS)
cp "$WORK/site/releases/download/$TAG/SHA256SUMS" "$WORK/SHA256SUMS.good"

# Loopback server with GitHub's redirect for /releases/latest.
python3 - "$WORK/site" "$WORK/port" <<'PYEOF' &
import http.server, os, sys
root, port_file = sys.argv[1], sys.argv[2]
class Handler(http.server.SimpleHTTPRequestHandler):
    def __init__(self, *a, **kw):
        super().__init__(*a, directory=root, **kw)
    def _latest_redirect(self):
        self.send_response(302)
        self.send_header("Location", "/releases/tag/v9.9.9")
        self.end_headers()
    def do_GET(self):
        if self.path == "/releases/latest":
            return self._latest_redirect()
        if self.path.startswith("/releases/tag/"):
            # GitHub serves the tag page; curl -L lands here.
            self.send_response(200)
            self.end_headers()
            return
        super().do_GET()
    def do_HEAD(self):
        if self.path == "/releases/latest":
            return self._latest_redirect()
        if self.path.startswith("/releases/tag/"):
            self.send_response(200)
            self.end_headers()
            return
        super().do_HEAD()
    def log_message(self, *a):
        pass
server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
with open(port_file, "w") as fh:
    fh.write(str(server.server_address[1]))
server.serve_forever()
PYEOF
SERVER_PID=$!
i=0
while [ ! -s "$WORK/port" ]; do
    i=$((i + 1)); [ "$i" -lt 50 ] || { echo "FAIL: fixture server did not start"; exit 1; }
    sleep 0.1
done
BASE="http://127.0.0.1:$(cat "$WORK/port")/releases"

PASS=0
ok() { PASS=$((PASS + 1)); echo "ok $PASS - $1"; }
fail() { echo "FAIL - $1" >&2; exit 1; }

run_install() {
    # run_install <install-dir> [args...]
    dir="$1"; shift
    JX_RELEASE_BASE_URL="$BASE" sh "$ROOT/install.sh" --install-dir "$dir" "$@"
}

# 1. latest resolution + verified install
run_install "$WORK/bin1" >"$WORK/out1" 2>&1 || { cat "$WORK/out1"; fail "latest install"; }
[ "$("$WORK/bin1/jx-browser" --version)" = "jx-browser 9.9.9-fixture" ] \
    || fail "installed binary does not run"
grep -q "Checksum verified" "$WORK/out1" || fail "no checksum verification reported"
ok "latest install downloads, verifies, installs"

# 2. pinned version without the v prefix
run_install "$WORK/bin2" --version 9.9.9 >"$WORK/out2" 2>&1 \
    || { cat "$WORK/out2"; fail "pinned install"; }
[ -x "$WORK/bin2/jx-browser" ] || fail "pinned install missing binary"
ok "--version 9.9.9 (no v) installs"

# 3. checksum mismatch fails closed, installs nothing
printf 'tampered' >> "$WORK/site/releases/download/$TAG/$ASSET"
if run_install "$WORK/bin3" >"$WORK/out3" 2>&1; then
    fail "tampered archive was installed"
fi
[ ! -e "$WORK/bin3/jx-browser" ] || fail "tampered install left a binary behind"
grep -q "checksum mismatch" "$WORK/out3" || fail "mismatch not reported"
# restore the good archive
tar -czf "$WORK/site/releases/download/$TAG/$ASSET" \
    -C "$WORK/pkg" "jx-browser-${TAG}-${TARGET}"
(cd "$WORK/site/releases/download/$TAG" && sha256sum "$ASSET" > SHA256SUMS) \
    || (cd "$WORK/site/releases/download/$TAG" && shasum -a 256 "$ASSET" > SHA256SUMS)
ok "checksum mismatch aborts, nothing installed"

# 4. SHA256SUMS without an entry for the asset fails closed
printf '%s  %s\n' "0000000000000000000000000000000000000000000000000000000000000000" \
    "some-other-asset.tar.gz" > "$WORK/site/releases/download/$TAG/SHA256SUMS"
if run_install "$WORK/bin4" >"$WORK/out4" 2>&1; then
    fail "install succeeded without a SHA256SUMS entry"
fi
[ ! -e "$WORK/bin4/jx-browser" ] || fail "unverified install left a binary behind"
ok "missing SHA256SUMS entry aborts"

# 5. missing SHA256SUMS file fails closed
rm "$WORK/site/releases/download/$TAG/SHA256SUMS"
if run_install "$WORK/bin5" >"$WORK/out5" 2>&1; then
    fail "install succeeded without SHA256SUMS"
fi
[ ! -e "$WORK/bin5/jx-browser" ] || fail "unverified install left a binary behind"
ok "missing SHA256SUMS aborts"

# 6. CLI surface
sh "$ROOT/install.sh" --help >/dev/null || fail "--help"
if sh "$ROOT/install.sh" --bogus >/dev/null 2>&1; then fail "unknown arg accepted"; fi
ok "--help works, unknown args rejected"

# 7. SBOM generator against the real lockfile
python3 "$ROOT/scripts/generate-sbom.py" --lock "$ROOT/Cargo.lock" \
    --version 9.9.9 --out "$WORK/sbom.json" || fail "sbom generation"
python3 - "$WORK/sbom.json" "$ROOT/Cargo.lock" <<'PYEOF' || fail "sbom validation"
import json, sys
sbom = json.load(open(sys.argv[1]))
lock_packages = open(sys.argv[2]).read().count("[[package]]")
assert sbom["bomFormat"] == "CycloneDX" and sbom["specVersion"] == "1.5"
root = sbom["metadata"]["component"]
assert root["name"] == "jx-browser" and root["version"] == "9.9.9", root
assert len(sbom["components"]) == lock_packages - 1, (
    len(sbom["components"]), lock_packages)
refs = {c["bom-ref"] for c in sbom["components"]} | {root["bom-ref"]}
for dep in sbom["dependencies"]:
    assert dep["ref"] in refs, dep
    for target in dep.get("dependsOn", []):
        assert target in refs, target
hashed = [c for c in sbom["components"] if c.get("hashes")]
assert hashed, "no component hashes from lockfile checksums"
print(f"sbom: {len(sbom['components'])} components, "
      f"{len(sbom['dependencies'])} dependency entries")
PYEOF
ok "SBOM generates and validates against Cargo.lock"

echo "PASS: $PASS checks"
