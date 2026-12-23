#!/usr/bin/env bash
# End-to-end check for the Kurt Brain routes against a throwaway Postgres.
#
# Proves, with real HTTP and real SQL:
#   * migration 0006 applies cleanly
#   * a project-scoped capture is invisible to a principal without that project
#   * a private capture is invisible to another principal
#   * repeating a capture with the same idempotency key replays instead of duplicating
#   * the same key with a different payload is a 409 conflict
#   * a client cannot mint `verified`
#
# Requirements: docker, psql, curl, and a built kurt-api binary (BIN=/path/to/kurt-api).
# Everything runs on localhost with a throwaway container.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${BIN:-$HERE/target/debug/kurt-api}"
PGPORT="${PGPORT:-55432}"
PGNAME="${PGNAME:-kurt-brain-e2e-pg}"
APIPORT="${APIPORT:-33115}"
ADMIN_KEY="e2e-admin-key"
SCOPED_KEY="e2e-scoped-key"
OTHER_KEY="e2e-other-key"

cleanup() {
  [[ -n "${API_PID:-}" ]] && kill "$API_PID" 2>/dev/null || true
  docker rm -f "$PGNAME" >/dev/null 2>&1 || true
}
trap cleanup EXIT

if [[ ! -x "$BIN" ]]; then
  echo "missing binary: $BIN (cargo build)" >&2
  exit 1
fi

docker rm -f "$PGNAME" >/dev/null 2>&1 || true
docker run -d --rm --name "$PGNAME" \
  -e POSTGRES_PASSWORD=test -e POSTGRES_DB=kurt -e POSTGRES_HOST_AUTH_METHOD=md5 \
  -p "127.0.0.1:$PGPORT:5432" postgres:16-alpine >/dev/null
ready=0
for _ in $(seq 1 60); do
  if docker exec "$PGNAME" pg_isready -U postgres -d kurt >/dev/null 2>&1; then
    ready=1
    break
  fi
  sleep 1
done
if [[ "$ready" != 1 ]]; then
  echo "postgres did not become ready" >&2
  docker logs "$PGNAME" 2>&1 | tail -20 >&2
  exit 1
fi

export PGPASSWORD=test
PSQL=(psql -h 127.0.0.1 -p "$PGPORT" -U postgres -d kurt -v ON_ERROR_STOP=1 -q)

# pg_isready can answer during the initdb bootstrap, which is then shut down again.
ready=0
for _ in $(seq 1 60); do
  if "${PSQL[@]}" -c 'select 1' >/dev/null 2>&1; then
    ready=1
    break
  fi
  sleep 1
done
if [[ "$ready" != 1 ]]; then
  echo "postgres did not accept queries" >&2
  docker logs "$PGNAME" 2>&1 | tail -20 >&2
  exit 1
fi

"${PSQL[@]}" <<'SQL'
CREATE EXTENSION IF NOT EXISTS pgcrypto;
CREATE SCHEMA IF NOT EXISTS agent_knowledge;
CREATE TABLE public.agent_projects (
  id uuid DEFAULT gen_random_uuid() NOT NULL PRIMARY KEY,
  name text NOT NULL,
  description text, path text, tags text[] DEFAULT '{}'::text[], repo_url text, host text,
  created_at timestamptz DEFAULT now(), updated_at timestamptz DEFAULT now(), stack text,
  status text DEFAULT 'active', notes text, reusable_modules text[] DEFAULT '{}'::text[],
  public_urls text[] DEFAULT '{}'::text[], last_commit date, remote_url text, last_crawled_at timestamptz
);
INSERT INTO public.agent_projects (name) VALUES ('my-app'), ('other-project');
SQL
"${PSQL[@]}" -f "$HERE/migrations/0006_brain.sql"
"${PSQL[@]}" -f "$HERE/migrations/0007_brain_review_fixes.sql"

# Scoped key may only touch my-app.
SCOPED_DIGEST=$(printf %s "$SCOPED_KEY" | sha256sum | cut -d' ' -f1)

DATABASE_URL="postgres://postgres:test@127.0.0.1:$PGPORT/kurt" \
PORT="$APIPORT" \
AGENT_API_KEYS="$SCOPED_KEY,$OTHER_KEY" \
AGENT_ADMIN_API_KEYS="$ADMIN_KEY" \
AGENT_API_KEY_PROJECTS="{\"$SCOPED_DIGEST\":[\"my-app\"]}" \
KURT_AUTO_INGEST_MINS=0 \
KURT_DISABLE_SEMANTIC_RANKING=1 \
"$BIN" >/tmp/kurt-brain-e2e.log 2>&1 &
API_PID=$!

for _ in $(seq 1 40); do
  curl -sf "http://127.0.0.1:$APIPORT/api/agent/health" >/dev/null && break
  sleep 0.5
done

api() { curl -sS -w '\n%{http_code}' -H "x-api-key: $1" -H 'Content-Type: application/json' -d "$3" "http://127.0.0.1:$APIPORT/api/agent/brain/$2"; }

fail() { echo "FAIL: $*" >&2; exit 1; }

# 1. scoped capture in the allowed project
out=$(api "$SCOPED_KEY" capture '{"claim":"my-app runs on app-01","kind":"observed_fact","idempotency_key":"k1","scope":{"kind":"project","name":"my-app"},"evidence_ref":"cmd:hostname"}')
code=${out##*$'\n'}; body=${out%$'\n'*}
[[ "$code" == 200 ]] || fail "capture expected 200, got $code: $body"
grep -q '"status":"candidate"' <<<"$body" || fail "capture must stay candidate, got $body"
echo "ok  capture -> candidate"

# 2. replay with the same key
out=$(api "$SCOPED_KEY" capture '{"claim":"my-app runs on app-01","kind":"observed_fact","idempotency_key":"k1","scope":{"kind":"project","name":"my-app"},"evidence_ref":"cmd:hostname"}')
grep -q '"replayed":true' <<<"${out%$'\n'*}" || fail "same key+payload must replay: $out"
echo "ok  replay"

# 3. same key, different payload -> 409
out=$(api "$SCOPED_KEY" capture '{"claim":"Something else entirely","kind":"observed_fact","idempotency_key":"k1"}')
code=${out##*$'\n'}
[[ "$code" == 409 ]] || fail "conflicting payload expected 409, got $code"
echo "ok  conflict"

# 4. other principal cannot see the project capture
out=$(api "$OTHER_KEY" recall '{"query":"my-app"}')
grep -q 'my-app runs on app-01' <<<"${out%$'\n'*}" && fail "project scope leaked to an ungranted key"
echo "ok  project scope isolated"

# 5. private capture is invisible to the other key
api "$SCOPED_KEY" capture '{"claim":"private note for scoped key","kind":"proposal","idempotency_key":"k2"}' >/dev/null
out=$(api "$OTHER_KEY" recall '{"query":"private note"}')
grep -q 'private note for scoped key' <<<"${out%$'\n'*}" && fail "private scope leaked"
echo "ok  private scope isolated"

# 6. and visible to its owner
out=$(api "$SCOPED_KEY" recall '{"query":"private note"}')
grep -q 'private note for scoped key' <<<"${out%$'\n'*}" || fail "owner cannot read own private note"
echo "ok  private scope readable by owner"

# 7. admin does NOT see another principal's private row
out=$(api "$ADMIN_KEY" recall '{"query":"private note"}')
grep -q 'private note for scoped key' <<<"${out%$'\n'*}" && fail "admin recall leaked a private row"
echo "ok  admin does not read private rows"

# 8. a receipt is not readable by another principal
out=$(api "$OTHER_KEY" receipt '{"receipt_id":"k2"}')
code=${out##*$'\n'}
[[ "$code" == 404 ]] || fail "foreign receipt expected 404, got $code"
echo "ok  receipt is principal-scoped"

# 9. a client cannot set status=verified
out=$(api "$SCOPED_KEY" capture '{"claim":"trying to self-verify","kind":"observed_fact","idempotency_key":"k3","status":"verified"}')
code=${out##*$'\n'}
[[ "$code" == 400 ]] || fail "client-set status expected 400, got $code"
echo "ok  client cannot self-verify"

# 10. an unrecognised status value is refused, not silently ignored
out=$(api "$SCOPED_KEY" capture '{"claim":"bad status","kind":"proposal","idempotency_key":"k4","status":"INVALID"}')
code=${out##*$'\n'}
[[ "$code" == 400 ]] || fail "unknown status expected 400, got $code"
echo "ok  unknown status rejected"

echo "ALL E2E CHECKS PASSED"
