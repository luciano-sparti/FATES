#!/usr/bin/env bash
# FATES v0.3.0 — a quick tour of every command and core feature.
#
# Builds the binary if needed, spins up a tiny stack in a temp dir, and runs
# each subcommand (plus its conventional alias) so you can see what it does.
# Nothing is touched outside the temp dir, and everything is cleaned up on exit.
#
# Usage:
#   ./demo.sh                 # the full tour
#   ./demo.sh loom            # a single step, by command name
#   ./demo.sh 6               # ... or by number (1..20)
#
# Steps: 1 help · 2 init · 3 check · 4 spin · 5 draw · 6 loom · 7 json ·
#        8 weave · 9 omen · 10 logs · 11 follow · 12 reel · 13 watch ·
#        14 respin · 15 supervise · 16 wait · 17 cut · 18 unspin ·
#        19 completions · 20 done

set -euo pipefail
cd "$(dirname "$0")"

BIN="${FATES_BIN:-$PWD/target/debug/fates}"
if [[ ! -x "$BIN" ]]; then
  echo "Building fates first..."
  cargo build --offline --quiet 2>/dev/null || cargo build --quiet
fi

WORKDIR="$(mktemp -d -t fates-demo.XXXXXX)"
STATEDIR="$WORKDIR/state"
CONFIG="$WORKDIR/fates.yaml"
ENVFILE="$WORKDIR/stack.env"
READY_FLAG="$WORKDIR/db.ready"
RETRY_COUNTER="$WORKDIR/flaky.count"

cleanup() {
  "$BIN" --config "$CONFIG" --state-dir "$STATEDIR" cut --all --force >/dev/null 2>&1 || true
  rm -rf "$WORKDIR"
}
trap cleanup EXIT

C_SECTION=$'\033[1;36m'
C_CMD=$'\033[1;33m'
C_DIM=$'\033[2m'
C_RESET=$'\033[0m'

section() { printf '\n%s▸ %s%s\n' "$C_SECTION" "$1" "$C_RESET"; }
note()    { printf '%s# %s%s\n' "$C_DIM" "$1" "$C_RESET"; }

run() {
  printf '\n%s$ fates %s%s\n' "$C_CMD" "$*" "$C_RESET"
  "$BIN" --config "$CONFIG" --state-dir "$STATEDIR" "$@"
}

write_stack_config() {
  cat > "$ENVFILE" <<'ENV'
# Loaded automatically via env_file
STACK_ENV=demo
API_GREETING="handled request"
ENV

  cat > "$CONFIG" <<YAML
version: "2"
services:
  db:
    command: "sh -c 'sleep 0.2 && touch $READY_FLAG && sleep 600; true'"
    healthcheck:
      exec_cmd: "test -f $READY_FLAG"
      interval_ms: 100
      timeout_ms: 1000
      retries: 20
    stop_grace_period_ms: 1000
  api:
    command: "bash -c 'while true; do echo \"[api:\$STACK_ENV] \$(date +%T) \$API_GREETING\"; sleep 1; done'"
    env_file: "stack.env"
    env:
      STACK_ENV: "production-override"
    depends_on:
      - name: db
        condition: healthy
  web:
    command: "sleep 600"
    depends_on: [api]
YAML
}

STEP="${1:-all}"
names=(help init check spin draw loom json weave omen logs follow reel watch respin supervise wait cut unspin completions done)
if [[ "$STEP" =~ ^[0-9]+$ ]]; then
  STEP="${names[$((STEP-1))]}"
fi

want() { [[ "$STEP" == "all" || "$STEP" == "$1" ]]; }

case "$STEP" in
  all|help|init) ;;
  *) write_stack_config ;;
esac

# ── 1. help ─────────────────────────────────────────────────────────────────
if want help; then
  section "1/20 — fates --help (every command + conventional alias)"
  run --help
fi

# ── 2. init ─────────────────────────────────────────────────────────────────
if want init; then
  section "2/20 — fates init (write a starter config)"
  run init "$CONFIG"
fi

# ── 3. check ────────────────────────────────────────────────────────────────
if [[ "$STEP" == "all" ]]; then
  section "3/20 — fates check / validate (validate config, env_file & startup order)"
  write_stack_config
  note "wrote $CONFIG + $ENVFILE (db healthcheck -> api env_file -> web)"
  run check
elif want check; then
  section "3/20 — fates check / validate (validate config, env_file & startup order)"
  run check
fi

# ── 4. spin ─────────────────────────────────────────────────────────────────
if want spin; then
  section "4/20 — fates spin web (register a group from the config)"
  run spin web
fi

# ── 5. draw ─────────────────────────────────────────────────────────────────
if want draw; then
  section "5/20 — fates draw --all (start stack with healthcheck readiness)"
  run draw --all
fi

# ── 6. loom ─────────────────────────────────────────────────────────────────
if want loom; then
  section "6/20 — fates loom / status (dashboard + Totals footer)"
  run loom
fi

# ── 7. loom --json ──────────────────────────────────────────────────────────
if want json; then
  section "7/20 — fates loom --json (machine-readable)"
  run loom --json
fi

# ── 8. weave ────────────────────────────────────────────────────────────────
if want weave; then
  section "8/20 — fates weave web / tree (dependency tree)"
  run weave web
fi

# ── 9. omen ─────────────────────────────────────────────────────────────────
if want omen; then
  section "9/20 — fates omen api / info (health, deps, resources, recent logs & --json)"
  sleep 1
  run omen api --tail 3
  run omen db --json
fi

# ── 10. logs ────────────────────────────────────────────────────────────────
if want logs; then
  section "10/20 — fates logs -a --tail 3 (all groups, short -a flag)"
  run logs -a --tail 3
fi

# ── 11. logs --follow ───────────────────────────────────────────────────────
if want follow; then
  section "11/20 — fates logs api --tail 2 --follow (live tail, killed after 2s)"
  printf '\n%s$ timeout 2 fates logs api --tail 2 --follow%s\n' "$C_CMD" "$C_RESET"
  timeout 2 "$BIN" --config "$CONFIG" --state-dir "$STATEDIR" logs api --tail 2 --follow || true
fi

# ── 12. reel ────────────────────────────────────────────────────────────────
if want reel; then
  section "12/20 — fates reel api / rotate (archive + truncate the log)"
  run reel api --keep 3
fi

# ── 13. loom --watch ────────────────────────────────────────────────────────
if want watch; then
  section "13/20 — fates loom --watch 1 (live refresh; interactive in a real terminal)"
  printf '\n%s$ timeout 2 fates loom --watch 1%s\n' "$C_CMD" "$C_RESET"
  timeout 2 "$BIN" --config "$CONFIG" --state-dir "$STATEDIR" loom --watch 1 || true
fi

# ── 14. respin ──────────────────────────────────────────────────────────────
if want respin; then
  section "14/20 — fates respin --all / restart (reverse-stop then forward-start)"
  run respin --all
fi

# ── 15. supervisor auto-restart ─────────────────────────────────────────────
if want supervise; then
  section "15/20 — supervisor auto-restart (restart_policy: on_failure with backoff)"
  SUP_CFG="$WORKDIR/supervisor.yaml"
  FLAKY_SCRIPT="$WORKDIR/flaky.sh"
  cat > "$FLAKY_SCRIPT" <<SH
#!/bin/sh
c=\$(cat "$RETRY_COUNTER" 2>/dev/null || echo 0)
c=\$((c + 1))
echo "\$c" > "$RETRY_COUNTER"
echo "[flaky] attempt \$c"
if [ "\$c" -lt 2 ]; then
  exit 1
fi
sleep 30
SH
  cat > "$SUP_CFG" <<YAML
groups:
  flaky:
    cmd: "sh $FLAKY_SCRIPT"
    restart_policy:
      condition: on_failure
      max_retries: 3
      backoff_ms: 100
YAML
  "$BIN" --config "$SUP_CFG" --state-dir "$STATEDIR" spin flaky
  "$BIN" --config "$SUP_CFG" --state-dir "$STATEDIR" draw flaky
  sleep 0.6
  "$BIN" --config "$SUP_CFG" --state-dir "$STATEDIR" omen flaky --tail 5
  "$BIN" --config "$SUP_CFG" --state-dir "$STATEDIR" cut flaky
fi

# ── 16. wait ────────────────────────────────────────────────────────────────
if want wait; then
  section "16/20 — fates wait (block until a process exits)"
  run spin task -- sleep 1
  run draw task
  run wait task
  run loom
fi

# ── 17. cut ─────────────────────────────────────────────────────────────────
if want cut; then
  section "17/20 — fates cut --all / stop (tear the whole stack down)"
  run cut --all
  run loom
fi

# ── 18. unspin ──────────────────────────────────────────────────────────────
if want unspin; then
  section "18/20 — fates unspin --stopped --logs / rm (clean stopped groups + logs)"
  run unspin --stopped --logs
  run loom
fi

# ── 19. completions ─────────────────────────────────────────────────────────
if want completions; then
  section "19/20 — fates completions bash (shell completions, first lines)"
  printf '\n%s$ fates completions bash | awk NR<=6%s\n' "$C_CMD" "$C_RESET"
  "$BIN" completions bash | awk 'NR<=6'
fi

if want done; then
  note "state + logs lived in $WORKDIR (now cleaned up)"
  echo
  echo "That's the whole FATES v0.3.0 tour. For details: $BIN <command> --help"
fi
