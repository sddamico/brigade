#!/usr/bin/env sh
set -e

name=${0##*/}
log="$FAKE_LOG/$name"
mkdir -p "$log"

fixture() {
  cat "$FAKE_FIXTURES/$name/$1"
}

# A usage read isn't a run: it leaves the run's call log alone, and is logged
# on its own, one line of arguments per read.
usage=usage
case " ${FAKE_USED_UP:-} " in *" $name "*) usage=used-up-usage ;; esac
case "$name:$1:${2:-}" in
  codex:app-server:*|claude:-p:/usage|agy:--print=/usage:*|agy:usage:*)
    printf '%s\n' "$*" >> "$log/usage-reads"
    if [ "$name:$1" = agy:usage ] && [ -n "${FAKE_AGY_WITHOUT_USAGE:-}" ]; then
      # agy before 1.5.22, which has no usage subcommand.
      printf 'Error: unexpected argument "usage".\nPrompts are read only from -p/--print, -i/--prompt-interactive, or stdin, so this argument would have been ignored.\n' >&2
      exit 2
    fi
    if [ "$name" = codex ]; then head -n 3 > /dev/null; fi
    # Claude names no year, so a recorded date would be past before long. It
    # leaves the date out of a reset within the day, which is always to come.
    # This hour in the other half of the day is never less than 11 hours off,
    # so no backoff outlasts it whatever time the tests run.
    case $(date +%H) in 0*|1[01]) half=pm ;; *) half=am ;; esac
    hour=$(date +%I)
    fixture "$usage.stdout" | sed "s/resets [A-Z][a-z]* [0-9]*, [0-9]*[ap]m/resets ${hour#0}$half/"
    exit 0 ;;
esac

printf '%s\n' "$$" > "$log/pid"
printf 'call\n' >> "$log/calls"

session=
out=
previous=
: > "$log/args"
for arg in "$@"; do
  case "$previous" in
    --resume|resume|--conversation) session=$arg ;;
    -o) out=$arg ;;
  esac
  previous=$arg
  printf '%s\n--\n' "$arg" >> "$log/args"
done

if [ "${FAKE_NEW_SESSION:-}" = 1 ]; then
  session="new-$name-session"
fi

pwd > "$log/cwd"
cat > "$log/stdin"
printf 'BRIGADE_DEPTH=%s\nANTHROPIC_BASE_URL=%s\nTZ=%s\n' "${BRIGADE_DEPTH:-}" "${ANTHROPIC_BASE_URL:-}" "${TZ:-}" > "$log/env"
if [ -n "${FAKE_DETACHED_CHILD:-}" ]; then
  python3 -c '
import os, sys, time
from pathlib import Path

os.setsid()
Path(sys.argv[1]).write_text(str(os.getpid()))
time.sleep(300)
' "$log/detached-child" &
fi
# What the harness prints before it gets on with the task, such as its session.
[ -n "${FAKE_FIRST:-}" ] && fixture "$FAKE_FIRST.stdout"
if [ -n "${FAKE_SLEEP:-}" ]; then
  sleep "$FAKE_SLEEP" &
  printf '%s\n' "$!" > "$log/sleep"
  wait "$!"
fi
# Works until the test releases it, so what the test looks at meanwhile doesn't
# depend on how fast the machine is. It gives up once the sandbox is gone.
if [ -n "${FAKE_HOLD:-}" ]; then
  while [ ! -e "$log/released" ] && [ -d "$log" ]; do sleep 0.05; done
fi
[ -n "${FAKE_WRITE:-}" ] && printf 'changed\n' > "$FAKE_WRITE"
# An agent takes longer than this to make a branch, which is how brigade knows
# one from a branch that was there when the run started.
later="@$(($(date +%s) + 2)) +0000"
[ -n "${FAKE_BRANCH:-}" ] && GIT_COMMITTER_DATE=$later git checkout -qb "$FAKE_BRANCH"
[ -n "${FAKE_SWITCH:-}" ] && git checkout -q "$FAKE_SWITCH"
[ -n "${FAKE_RENAME_BRANCH:-}" ] && GIT_COMMITTER_DATE=$later git branch -m "$FAKE_RENAME_BRANCH"
[ -n "${FAKE_ESCAPE:-}" ] && git -C "$FAKE_ESCAPE" checkout -qb escaped
if [ -n "${FAKE_COMMIT:-}" ]; then
  printf 'mine\n' > "$FAKE_COMMIT"
  git add -A
  git commit -qm "agent's own commit"
fi
# An agent that goes another way after its commit: a new branch FAKE_LEAVE, or
# with FAKE_DETACH a detached HEAD, from the commit before it, with a commit of
# its own there when FAKE_OTHER_COMMIT names a file.
if [ -n "${FAKE_LEAVE:-}" ] || [ -n "${FAKE_DETACH:-}" ]; then
  if [ -n "${FAKE_LEAVE:-}" ]; then
    GIT_COMMITTER_DATE=$later git checkout -qb "$FAKE_LEAVE" HEAD~1
  else
    git checkout -q --detach HEAD~1
  fi
  if [ -n "${FAKE_OTHER_COMMIT:-}" ]; then
    printf 'other\n' > "$FAKE_OTHER_COMMIT"
    git add -A
    git commit -qm "agent's other commit"
  fi
fi
# What the agent leaves uncommitted at the end. A file the run's branch has and
# the agent's commit doesn't stops brigade checking that branch out over it.
[ -n "${FAKE_DIRTY:-}" ] && printf 'dirty\n' > "$FAKE_DIRTY"
if [ -n "${FAKE_FAIL:-}" ]; then
  printf 'fake %s: %s\n' "$name" "$FAKE_FAIL" >&2
  exit 1
fi

case_name=${FAKE_CASE:-reply}
case " ${FAKE_LIMIT:-} " in *" $name "*) case_name=limited ;; esac

if [ "$name" = codex ]; then
  case $case_name in
    reply) printf 'codex reply\n' > "$out" ;;
    no-reply)
      : > "$out"
      printf 'Warning: no last agent message; wrote empty content to %s\n' "$out" >&2 ;;
    empty-reply) : > "$out" ;;
  esac
fi

resets_at=
if [ "$name" = claude ] && [ "$case_name" = limited ]; then
  resets_at=${FAKE_RESETS_AT:-}
fi
if [ -n "$session$resets_at" ]; then
  python3 -c '
import json, sys

session, resets_at = sys.argv[1:]
for line in sys.stdin:
    event = json.loads(line)
    if session:
        for key in ("session_id", "thread_id", "conversation_id"):
            if key in event:
                event[key] = session
    if resets_at and event.get("type") == "rate_limit_event":
        event["rate_limit_info"]["resetsAt"] = int(resets_at)
    print(json.dumps(event, ensure_ascii=False))
' "$session" "$resets_at" < "$FAKE_FIXTURES/$name/$case_name.stdout"
else
  fixture "$case_name.stdout"
fi
if [ -f "$FAKE_FIXTURES/$name/$case_name.stderr" ]; then
  fixture "$case_name.stderr" >&2
fi
# The reply cases, even a missing or empty reply, come from a run that succeeded.
case $case_name in
  *reply) ;;
  *) exit 1 ;;
esac
