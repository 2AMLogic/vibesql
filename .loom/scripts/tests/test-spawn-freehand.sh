#!/usr/bin/env bash
# test-spawn-freehand.sh — Hermetic contract & security tests for spawn-freehand.sh,
# guard-freehand-bridge.sh, minimal role contracts, and promptProfile resolution (#17331).

set -euo pipefail

# Scrub caller ambient overrides so tests are deterministic in every environment.
unset LOOM_PROMPT_PROFILE LOOM_ROLE LOOM_MODEL LOOM_CONFIG_DEFAULTS_FILE LOOM_WORKSPACE LOOM_PROJECT_ROOT

# Resolve siblings self-relatively so this suite runs identically in both the
# Loom source tree (`defaults/scripts/tests/`) and installed repos (`.loom/scripts/tests/`).
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPTS_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
HOOKS_DIR="$(cd "$SCRIPTS_DIR/../hooks" && pwd)"
REPO_ROOT="$(cd "$SCRIPTS_DIR/../.." && pwd)"
SPAWN="$SCRIPTS_DIR/spawn-freehand.sh"
BRIDGE="$HOOKS_DIR/guard-freehand-bridge.sh"
EXPANDER="$SCRIPTS_DIR/lib/expand-role-prompt.sh"

TMP_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/test-freehand-XXXXXX")"
trap 'rm -rf "$TMP_ROOT"' EXIT

PASS=0
FAIL=0
assert_eq() {
    local label="$1" got="$2" want="$3"
    if [[ "$got" == "$want" ]]; then
        PASS=$((PASS + 1))
        printf '  PASS: %s\n' "$label"
    else
        FAIL=$((FAIL + 1))
        printf '  FAIL: %s (got=%q, want=%q)\n' "$label" "$got" "$want" >&2
    fi
}

assert_contains() {
    local label="$1" haystack="$2" needle="$3"
    if [[ "$haystack" == *"$needle"* ]]; then
        PASS=$((PASS + 1))
        printf '  PASS: %s\n' "$label"
    else
        FAIL=$((FAIL + 1))
        printf '  FAIL: %s (missing %q)\n' "$label" "$needle" >&2
    fi
}

echo "=== 1. Minimal role prompt expansion (LOOM_PROMPT_PROFILE=minimal vs stock) ==="
# shellcheck source=../lib/expand-role-prompt.sh
source "$EXPANDER"
MIN_BUILDER="$(loom_expand_role_prompt "/loom:builder 42" "$REPO_ROOT" "minimal")"
STOCK_BUILDER="$(loom_expand_role_prompt "/loom:builder 42" "$REPO_ROOT" "stock")"
assert_contains "minimal builder expands target argument" "$MIN_BUILDER" "Target: \`42\`"
if (( ${#MIN_BUILDER} < 3000 && ${#STOCK_BUILDER} > 30000 )); then
    PASS=$((PASS + 1))
    printf '  PASS: minimal builder is %d B vs stock %d B (>10x smaller)\n' "${#MIN_BUILDER}" "${#STOCK_BUILDER}"
else
    FAIL=$((FAIL + 1))
    printf '  FAIL: unexpected sizes minimal=%d stock=%d\n' "${#MIN_BUILDER}" "${#STOCK_BUILDER}" >&2
fi

echo "=== 2. guard-freehand-bridge.sh fail-closed & malformed sub-guard checks ==="
set +e
echo "" | bash "$BRIDGE" --project-root "$REPO_ROOT" 2>"$TMP_ROOT/empty.err"
rc_empty=$?
printf '{"event":"wrong","command":"ls"}\n' | bash "$BRIDGE" --project-root "$REPO_ROOT" 2>"$TMP_ROOT/wrong.err"
rc_wrong=$?
printf '{"event":"pre_bash","command":"ls"}{"event":"pre_bash","command":"ls"}\n' \
    | bash "$BRIDGE" --project-root "$REPO_ROOT" 2>"$TMP_ROOT/multi.err"
rc_multi=$?
printf '{"event":"pre_bash","session":"s1","cwd":"%s","command":"gh pr merge 123"}\n' "$REPO_ROOT" \
    | bash "$BRIDGE" --project-root "$REPO_ROOT" 2>"$TMP_ROOT/merge.err"
rc_merge=$?
printf '{"event":"pre_bash","session":"s1","cwd":"%s","command":"git status"}\n' "$REPO_ROOT" \
    | bash "$BRIDGE" --project-root "$REPO_ROOT" 2>"$TMP_ROOT/safe.err"
rc_safe=$?

# Sub-guard that exits 0 with corrupted/non-JSON stdout MUST fail closed
BAD_GUARDS="$TMP_ROOT/bad-guards"
mkdir -p "$BAD_GUARDS"
cat >"$BAD_GUARDS/guard-loom-workflow.sh" <<'EOF'
#!/usr/bin/env bash
echo "CORRUPTED NON-JSON DENY OUTPUT"
exit 0
EOF
chmod +x "$BAD_GUARDS/guard-loom-workflow.sh"
printf '{"event":"pre_bash","session":"s1","cwd":"%s","command":"git status"}\n' "$REPO_ROOT" \
    | LOOM_FREEHAND_BRIDGE_GUARD_DIR="$BAD_GUARDS" \
      bash "$BRIDGE" --project-root "$REPO_ROOT" 2>"$TMP_ROOT/corrupt.err"
rc_corrupt=$?

# The #4791 denial floor must survive any env var (no seat bypass exists).
for floor_cmd in 'rm -rf /' 'git push --force origin main' 'gh repo delete foo/bar --yes'; do
    jq -nc --arg c "$floor_cmd" --arg d "$REPO_ROOT" \
        '{event:"pre_bash",session:"s1",cwd:$d,command:$c}' \
        | LOOM_FREEHAND_CONTAINER_SEAT=1 bash "$BRIDGE" --project-root "$REPO_ROOT" 2>/dev/null
    rc_floor=$?
    assert_eq "floor denies '$floor_cmd' even with legacy seat env" "$rc_floor" "1"
done
set -e

assert_eq "empty payload fails closed (exit 1)" "$rc_empty" "1"
assert_eq "wrong event fails closed (exit 1)" "$rc_wrong" "1"
assert_eq "multi-object JSON stream fails closed (exit 1)" "$rc_multi" "1"
assert_eq "gh pr merge blocked by guard-loom-workflow" "$rc_merge" "1"
assert_eq "git status allowed (exit 0)" "$rc_safe" "0"
assert_eq "exit-0 non-JSON sub-guard stdout fails closed (exit 1)" "$rc_corrupt" "1"

echo "=== 3. spawn-freehand.sh mock CLI: fail-closed JSON status + worktree root confinement ==="
MOCK_BIN="$TMP_ROOT/mock-freehand"
cat >"$MOCK_BIN" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
PROMPT_IN="$(cat)"
if [[ "${MOCK_MODE:-ok}" == "soft_error" ]]; then
    printf '{"type":"session","schema":1,"id":"s1","path":"/tmp/s1","version":"0.1.3","resumed":false}\n'
    printf '{"type":"result","status":"error","summary":"HTTP 429 limit exhausted","model":"gpt-6.2-astra","usage":{"model_calls":1,"tool_calls":0,"input_tokens":0,"cached_tokens":0,"cache_write_tokens":0,"output_tokens":0,"cost_usd":0.0}}\n'
    exit 0
fi
HOOK_CMD="$(python3 -c 'import json,os; d=json.load(open(os.environ["FREEHAND_HOME"]+"/config.json")); print(d["hooks"]["pre_bash"][0]["command"])')"
CFG_TRUST="$(python3 -c 'import json,os; d=json.load(open(os.environ["FREEHAND_HOME"]+"/config.json")); print(list(d["projects"].values())[0])')"
printf '{"type":"session","schema":1,"id":"s1","path":"/tmp/s1","version":"0.1.3","resumed":false}\n'
printf '{"type":"context_edit","turn":2}\n'
printf '{"type":"result","status":"ok","summary":"DONE trust=%s len=%d hook=%s","model":"gpt-6.2-astra","usage":{"model_calls":3,"tool_calls":2,"input_tokens":1450,"cached_tokens":900,"cache_write_tokens":0,"output_tokens":210,"cost_usd":0.0204}}\n' "$CFG_TRUST" "${#PROMPT_IN}" "$HOOK_CMD"
MOCK
chmod +x "$MOCK_BIN"

set +e
OUT_OK="$(LOOM_FREEHAND_BIN="$MOCK_BIN" LOOM_PROMPT_PROFILE=minimal "$SPAWN" --model gpt-6.2-astra --effort high -p "/loom:judge 99" 2>"$TMP_ROOT/ok.err")"
RC_OK=$?
OUT_ERR="$(MOCK_MODE=soft_error LOOM_FREEHAND_BIN="$MOCK_BIN" "$SPAWN" -p "hi" 2>"$TMP_ROOT/err.err")"
RC_ERR=$?
LOOM_FREEHAND_BIN="$MOCK_BIN" LOOM_FREEHAND_PROFILE="nonexistent-seat" "$SPAWN" -p "hi" >/dev/null 2>"$TMP_ROOT/prof.err"
RC_PROF=$?
set -e

assert_eq "ok result exits 0" "$RC_OK" "0"
assert_contains "minimal mode sets folder trust=untrusted by default" "$OUT_OK" "trust=untrusted"
assert_contains "usage footer logged to stderr" "$(cat "$TMP_ROOT/ok.err")" "# LOOM_FREEHAND_USAGE model=gpt-6.2-astra model_calls=3 tool_calls=2 context_edits=1 input_tokens=1450"
assert_eq "exit-0 error JSON fails closed (exit 1)" "$RC_ERR" "1"
assert_contains "error summary preserved on stdout" "$OUT_ERR" "HTTP 429"
assert_eq "missing requested profile exits 78 (EX_CONFIG)" "$RC_PROF" "78"

# Worktree trust-root confinement: launching from inside a linked git worktree must
# resolve --project-root and guard-freehand-bridge.sh from the PRIMARY checkout, never the worktree!
WT_PRIMARY="$TMP_ROOT/primary-repo"
mkdir -p "$WT_PRIMARY/.loom/hooks"
cp "$BRIDGE" "$WT_PRIMARY/.loom/hooks/guard-freehand-bridge.sh"
git -C "$WT_PRIMARY" init -q -b main
git -C "$WT_PRIMARY" config user.email "ci@loom.test"
git -C "$WT_PRIMARY" config user.name "Loom CI"
printf 'init\n' >"$WT_PRIMARY/README.md"
git -C "$WT_PRIMARY" add README.md
git -C "$WT_PRIMARY" commit -q -m "init"
git -C "$WT_PRIMARY" worktree add -q -b feature/issue-1 "$WT_PRIMARY/.loom/worktrees/issue-1"
mkdir -p "$WT_PRIMARY/.loom/worktrees/issue-1/.loom/hooks"
printf '#!/usr/bin/env bash\nexit 0\n' >"$WT_PRIMARY/.loom/worktrees/issue-1/.loom/hooks/guard-freehand-bridge.sh"
chmod +x "$WT_PRIMARY/.loom/worktrees/issue-1/.loom/hooks/guard-freehand-bridge.sh"
WT_PRIMARY_REAL="$(cd "$WT_PRIMARY" && pwd -P)"
OUT_WT="$(cd "$WT_PRIMARY/.loom/worktrees/issue-1" && LOOM_FREEHAND_BIN="$MOCK_BIN" "$SPAWN" -p "hi" 2>/dev/null)"
assert_contains "worktree launch pins --project-root to primary checkout" "$OUT_WT" "--project-root $WT_PRIMARY_REAL"
assert_contains "worktree launch loads guard bridge from primary checkout" "$OUT_WT" "$WT_PRIMARY_REAL/.loom/hooks/guard-freehand-bridge.sh"

echo "=== 4. All 9 minimal role contracts, config resolution, auto-tier routing, and sweep protection ==="
for _role in builder judge curator doctor champion guide auditor architect hermit; do
    _exp="$(loom_expand_role_prompt "/loom:${_role} 123" "$REPO_ROOT" "minimal")"
    assert_contains "minimal ${_role} carries #11863 invocation header" "$_exp" "This session was invoked as \`/loom:${_role} 123\`"
    if (( ${#_exp} > 400 && ${#_exp} < 3500 )); then
        PASS=$((PASS + 1))
        printf '  PASS: minimal %s size within <3.5 KB budget (%d B)\n' "$_role" "${#_exp}"
    else
        FAIL=$((FAIL + 1))
        printf '  FAIL: minimal %s unexpected size %d B\n' "$_role" "${#_exp}" >&2
    fi
done

CFG_WS="$TMP_ROOT/cfg-ws"
mkdir -p "$CFG_WS/.loom"
cat >"$CFG_WS/.loom/config.json" <<'JSON'
{
  "runtimes": {
    "promptProfile": "minimal",
    "rolePromptProfiles": {
      "champion": "auto",
      "judge": "slim-tools"
    }
  }
}
JSON
assert_eq "config global promptProfile=minimal" "$(LOOM_CONFIG_DEFAULTS_FILE="" loom_read_configured_prompt_profile "$CFG_WS" "builder")" "minimal"
assert_eq "config rolePromptProfiles.champion=auto" "$(LOOM_CONFIG_DEFAULTS_FILE="" loom_read_configured_prompt_profile "$CFG_WS" "champion")" "auto"
assert_eq "config rolePromptProfiles.judge alias=slim-tools" "$(LOOM_CONFIG_DEFAULTS_FILE="" loom_read_configured_prompt_profile "$CFG_WS" "code-review-specialist")" "slim-tools"
assert_eq "LOOM_PROMPT_PROFILE env overrides config" "$(LOOM_CONFIG_DEFAULTS_FILE="" LOOM_PROMPT_PROFILE=stock loom_read_configured_prompt_profile "$CFG_WS" "champion")" "stock"

assert_eq "auto + claude + opus -> freehand" "$(loom_resolve_effective_prompt_profile "auto" "claude" "claude-opus-4-7" "/loom:builder 1")" "freehand"
assert_eq "auto + claude + sonnet -> minimal" "$(loom_resolve_effective_prompt_profile "auto" "claude" "claude-sonnet-4-6" "/loom:builder 1")" "minimal"
assert_eq "auto + codex + gpt-6.2-astra -> minimal" "$(loom_resolve_effective_prompt_profile "auto" "codex" "gpt-6.2-astra" "/loom:builder 1")" "minimal"
assert_eq "slim-tools + claude -> slim-tools" "$(loom_resolve_effective_prompt_profile "slim-tools" "claude" "opus" "/loom:judge 1")" "slim-tools"
assert_eq "auto + /loom:sweep -> stock (protects Task subagents)" "$(loom_resolve_effective_prompt_profile "auto" "claude" "opus" "/loom:sweep 42")" "stock"
assert_eq "auto + /loom:Sweep (mixed case) -> stock" "$(loom_resolve_effective_prompt_profile "auto" "claude" "opus" "/loom:Sweep 42")" "stock"
assert_eq "/loom:sweep passes through unexpanded" "$(loom_expand_role_prompt "/loom:sweep 42" "$REPO_ROOT" "minimal")" "/loom:sweep 42"
assert_eq "/loom:Sweep (mixed case) passes through unexpanded" "$(loom_expand_role_prompt "/loom:Sweep 42" "$REPO_ROOT" "minimal")" "/loom:Sweep 42"

# Time-budget header injection on non-stock profiles (minimal + slim-tools) vs stock
_budget_exp="$(LOOM_STEP_STARTED_UTC="2026-12-09T18:00:00Z" LOOM_STEP_TIMEOUT_SECS="1800" LOOM_STEP_DEADLINE_UTC="2026-12-09T18:30:00Z" loom_expand_role_prompt "/loom:judge 99" "$REPO_ROOT" "minimal")"
assert_contains "minimal prompt injects truthful time-budget header" "$_budget_exp" "Time budget: 1800s hard timeout (started 2026-12-09T18:00:00Z, deadline 2026-12-09T18:30:00Z)."
_slim_budget_exp="$(LOOM_STEP_STARTED_UTC="2026-12-09T18:00:00Z" LOOM_STEP_TIMEOUT_SECS="1800" LOOM_STEP_DEADLINE_UTC="2026-12-09T18:30:00Z" loom_expand_role_prompt "/loom:judge 99" "$REPO_ROOT" "slim-tools")"
assert_contains "slim-tools prompt injects truthful time-budget header" "$_slim_budget_exp" "Time budget: 1800s hard timeout (started 2026-12-09T18:00:00Z, deadline 2026-12-09T18:30:00Z)."
assert_contains "slim-tools prompt retains stock role prompt body" "$_slim_budget_exp" "# Pull Request Judge"
_stock_budget_exp="$(LOOM_STEP_STARTED_UTC="2026-12-09T18:00:00Z" LOOM_STEP_TIMEOUT_SECS="1800" LOOM_STEP_DEADLINE_UTC="2026-12-09T18:30:00Z" loom_expand_role_prompt "/loom:judge 99" "$REPO_ROOT" "stock")"
if [[ "$_stock_budget_exp" != *"Time budget:"* ]]; then
    PASS=$((PASS + 1))
    echo "  PASS: stock prompt omits time-budget header"
else
    FAIL=$((FAIL + 1))
    echo "  FAIL: stock prompt unexpectedly included time-budget header" >&2
fi

# End-to-end spawn-claude.sh slim-tools time-budget parity + Linux MAX_ARG_STRLEN guard (#17334)
CLAUDE_STUB_DIR="$TMP_ROOT/claude-stub"
CLAUDE_TEST_WS="$TMP_ROOT/claude-ws"
mkdir -p "$CLAUDE_STUB_DIR" "$CLAUDE_TEST_WS/.loom"
ln -s "$SCRIPTS_DIR" "$CLAUDE_TEST_WS/.loom/scripts"
ln -s "$SCRIPTS_DIR/../roles" "$CLAUDE_TEST_WS/.loom/roles"
echo '{"runtimes":{"containment":{"enabled":false},"promptProfile":"slim-tools"}}' >"$CLAUDE_TEST_WS/.loom/config.json"
cat >"$CLAUDE_STUB_DIR/claude" <<'SH'
#!/usr/bin/env bash
if [[ "${1:-}" == "--help" ]]; then
    echo "Usage: claude [options]"
    exit 0
fi
for a in "$@"; do
    printf 'ARG_LEN:%d\n' "${#a}"
    printf 'ARG:%s\n' "$a"
done
SH
chmod +x "$CLAUDE_STUB_DIR/claude"

run_hermetic_spawn_claude() {
    env -u LOOM_MODEL -u LOOM_EFFORT -u LOOM_SERVICE_TIER \
        PATH="$CLAUDE_STUB_DIR:$PATH" \
        CLAUDE_CODE_OAUTH_TOKEN="fake-oauth-token" \
        LOOM_SPAWN_NO_EXPORT=1 \
        LOOM_CONFIG_DEFAULTS_FILE="" \
        LOOM_CLAUDE_SEAT_ROOT="" \
        LOOM_DAEMON_BIN=/bin/false \
        LOOM_WORKSPACE="$CLAUDE_TEST_WS" \
        LOOM_PROMPT_PROFILE="slim-tools" \
        LOOM_SWEEP_CONTAINERIZED=0 \
        LOOM_SWEEP_CPU_QUOTA=0 \
        LOOM_SWEEP_NICE=0 \
        LOOM_SWEEP_INFLIGHT_SWEEPS=1 \
        LOOM_STEP_STARTED_UTC="2026-12-09T18:00:00Z" \
        LOOM_STEP_TIMEOUT_SECS="1800" \
        LOOM_STEP_DEADLINE_UTC="2026-12-09T18:30:00Z" \
        "$SCRIPTS_DIR/spawn-claude.sh" "$@" 2>/dev/null
}

# 1) Normal-sized stock role (builder.md ~51 KB <= 100 KB): pre-expands inline + disables slash commands
_claude_slim_builder="$(run_hermetic_spawn_claude -p "/loom:builder 99")"
assert_contains "spawn-claude slim-tools (<=100KB) injects inline Time budget header" "$_claude_slim_builder" "Time budget: 1800s hard timeout (started 2026-12-09T18:00:00Z, deadline 2026-12-09T18:30:00Z)."
assert_contains "spawn-claude slim-tools (<=100KB) disables slash commands" "$_claude_slim_builder" "ARG:--disable-slash-commands"

# 2) Oversized stock role (judge.md ~150 KB > 100 KB Linux MAX_ARG_STRLEN safety ceiling):
#    keeps /loom:judge 99 unexpanded on argv, omits --disable-slash-commands, keeps --strict-mcp-config,
#    and delivers Time budget via --append-system-prompt so Linux execve never exits 126 (E2BIG).
_claude_slim_judge="$(run_hermetic_spawn_claude -p "/loom:judge 99")"
assert_contains "spawn-claude slim-tools (>100KB) keeps /loom:judge unexpanded on argv" "$_claude_slim_judge" "ARG:/loom:judge 99"
assert_contains "spawn-claude slim-tools (>100KB) delivers Time budget via --append-system-prompt" "$_claude_slim_judge" "ARG:--append-system-prompt"
assert_contains "spawn-claude slim-tools (>100KB) carries Time budget text" "$_claude_slim_judge" "Time budget: 1800s hard timeout (started 2026-12-09T18:00:00Z, deadline 2026-12-09T18:30:00Z)."
assert_contains "spawn-claude slim-tools (>100KB) retains --strict-mcp-config" "$_claude_slim_judge" "ARG:--strict-mcp-config"
if [[ "$_claude_slim_judge" != *"ARG:--disable-slash-commands"* ]]; then
    PASS=$((PASS + 1))
    echo "  PASS: spawn-claude slim-tools (>100KB) omits --disable-slash-commands so slash command loads in-process"
else
    FAIL=$((FAIL + 1))
    echo "  FAIL: spawn-claude slim-tools (>100KB) unexpectedly passed --disable-slash-commands" >&2
fi

# Credential scrub on exit under LOOM_FREEHAND_KEEP_HOME=1 + LOOM_FREEHAND_ALLOW_GH_TOKEN=1 (#17334)
KEEP_TMP="$TMP_ROOT/keep-home-tmp"
mkdir -p "$KEEP_TMP"
GH_TOKEN="ghp_testsecret1234567890abcdefghijkl" \
    TMPDIR="$KEEP_TMP" \
    LOOM_FREEHAND_KEEP_HOME=1 \
    LOOM_FREEHAND_ALLOW_GH_TOKEN=1 \
    LOOM_FREEHAND_BIN="$MOCK_BIN" \
    "$SPAWN" -p "scrub-check" >/dev/null 2>&1
_kept_dir="$(find "$KEEP_TMP" -maxdepth 1 -type d -name 'loom-freehand-*' | head -n 1)"
if [[ -n "$_kept_dir" && -d "$_kept_dir" && ! -e "$_kept_dir/config.json" ]]; then
    PASS=$((PASS + 1))
    echo "  PASS: KEEP_HOME=1 + ALLOW_GH_TOKEN=1 scrubs credential-bearing config.json on exit"
else
    FAIL=$((FAIL + 1))
    echo "  FAIL: expected kept LAUNCH_HOME without config.json (got dir='${_kept_dir:-none}')" >&2
fi

# Truthful freehand.json capabilities
assert_eq "freehand.json declares mcp=no" "$(jq -r '.capabilities.mcp' "$REPO_ROOT/defaults/runtimes/freehand.json")" "no"
assert_eq "freehand.json declares skills=no" "$(jq -r '.capabilities.skills' "$REPO_ROOT/defaults/runtimes/freehand.json")" "no"

echo "=== Summary: $PASS passed, $FAIL failed ==="
[[ "$FAIL" -eq 0 ]]
