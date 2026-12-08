#!/usr/bin/env bash
# Smoke-test extracted release binaries (used by .github/workflows/release-binaries.yml).
#
# Usage: scripts/release-binaries-smoke.sh <dir-with-binaries> <expected-version>
#
# <dir-with-binaries> must contain the `vibesql` CLI and the `vibesql-server`
# executables, e.g. the top-level directory of an extracted release archive.
#
# Everything runs in a throwaway directory with HOME / XDG_CONFIG_HOME pointed
# into it, so no ~/.vibesqlrc or ~/.config/vibesql/vibesql-server.toml on the
# host is read, and the server binds only to 127.0.0.1 on non-default ports
# (override with SMOKE_PG_PORT / SMOKE_HTTP_PORT).
#
# Checks:
#   1. `vibesql --version` reports <expected-version>.
#   2. The CLI runs a query against an in-memory database.
#   3. The CLI writes a file-backed database and reads it back in a second
#      process (exercises the WAL / checkpoint path).
#   4. `vibesql-server` starts from an isolated config file, answers
#      GET /health and POST /api/query over HTTP, accepts a TCP connection on
#      its PostgreSQL wire-protocol port, and exits within a bounded time after
#      SIGTERM.
set -euo pipefail

bin_dir=${1:?usage: $0 <dir-with-binaries> <expected-version>}
expected_version=${2:?usage: $0 <dir-with-binaries> <expected-version>}
bin_dir=$(cd "$bin_dir" && pwd)
cli="$bin_dir/vibesql"
server="$bin_dir/vibesql-server"
pg_port=${SMOKE_PG_PORT:-15432}
http_port=${SMOKE_HTTP_PORT:-18080}

for exe in "$cli" "$server"; do
  [ -x "$exe" ] || { echo "::error::missing executable: $exe"; exit 1; }
done

work=$(mktemp -d)
server_pid=""
cleanup() {
  if [ -n "$server_pid" ] && kill -0 "$server_pid" 2>/dev/null; then
    kill -KILL "$server_pid" 2>/dev/null || true
  fi
  rm -rf "$work"
}
trap cleanup EXIT

export HOME="$work/home" XDG_CONFIG_HOME="$work/home/.config"
mkdir -p "$XDG_CONFIG_HOME"
# Never let a host-level config or log filter leak into the run.
unset RUST_LOG
for var in $(env | sed -n 's/^\(VIBESQL_[A-Z0-9_]*\)=.*/\1/p'); do unset "$var"; done

fail() { echo "::error::$*"; exit 1; }

echo "--- 1. CLI version"
version_out=$("$cli" --version)
echo "$version_out"
case "$version_out" in
  *"$expected_version"*) ;;
  *) fail "vibesql --version printed '$version_out', expected version $expected_version" ;;
esac

echo "--- 2. CLI in-memory query"
query_out=$("$cli" -c "SELECT 40 + 2 AS answer" --format csv)
echo "$query_out"
grep -qx '42' <<<"$query_out" || fail "in-memory query did not return 42"

echo "--- 3. CLI file-backed round trip"
db="$work/smoke.vbsql"
"$cli" "$db" -c "CREATE TABLE smoke (id INTEGER, name VARCHAR(20)); INSERT INTO smoke VALUES (1, 'release');"
roundtrip_out=$("$cli" "$db" -c "SELECT name FROM smoke WHERE id = 1" --format csv)
echo "$roundtrip_out"
grep -qx 'release' <<<"$roundtrip_out" || fail "file-backed round trip did not return the inserted row"

echo "--- 4. Server start / query / shutdown"
server_dir="$work/server"
mkdir -p "$server_dir"
# Config is read from the working directory (first entry in the search path).
cat >"$server_dir/vibesql-server.toml" <<EOF
[server]
host = "127.0.0.1"
port = $pg_port
max_connections = 10
ssl_enabled = false

[auth]
method = "trust"

[logging]
level = "info"

[http]
enabled = true
host = "127.0.0.1"
port = $http_port

[http.auth]
enabled = false
methods = []
EOF

(cd "$server_dir" && exec "$server") >"$work/server.log" 2>&1 &
server_pid=$!

ready=""
for _ in $(seq 1 60); do
  if ! kill -0 "$server_pid" 2>/dev/null; then
    cat "$work/server.log"
    fail "vibesql-server exited during startup"
  fi
  if curl -fsS "http://127.0.0.1:$http_port/health" >/dev/null 2>&1; then
    ready=1
    break
  fi
  sleep 0.5
done
if [ -z "$ready" ]; then
  cat "$work/server.log"
  fail "vibesql-server did not answer /health within 30s"
fi
curl -fsS "http://127.0.0.1:$http_port/health"
echo

http_out=$(curl -fsS -X POST "http://127.0.0.1:$http_port/api/query" \
  -H 'content-type: application/json' \
  -d '{"sql": "SELECT 40 + 2 AS answer"}')
echo "$http_out"
grep -q '42' <<<"$http_out" || fail "POST /api/query did not return 42"

# PostgreSQL wire-protocol listener: a plain TCP connect must succeed.
if ! (exec 3<>"/dev/tcp/127.0.0.1/$pg_port") 2>/dev/null; then
  cat "$work/server.log"
  fail "nothing is listening on the PostgreSQL port $pg_port"
fi
echo "PostgreSQL wire-protocol port $pg_port accepts connections"

kill -TERM "$server_pid"
stopped=""
for _ in $(seq 1 20); do
  if ! kill -0 "$server_pid" 2>/dev/null; then
    stopped=1
    break
  fi
  sleep 0.5
done
[ -n "$stopped" ] || { cat "$work/server.log"; fail "vibesql-server did not exit within 10s of SIGTERM"; }
status=0
wait "$server_pid" || status=$?
server_pid=""
# The server installs no signal handler, so SIGTERM terminates it (128+15).
case "$status" in
  0 | 143) echo "vibesql-server stopped (exit status $status)" ;;
  *) cat "$work/server.log"; fail "vibesql-server exited with unexpected status $status" ;;
esac

grep -q "Starting VibeSQL Server v$expected_version" "$work/server.log" \
  || { cat "$work/server.log"; fail "server log does not report version $expected_version"; }

echo "All smoke tests passed for version $expected_version"
