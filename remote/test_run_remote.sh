#!/usr/bin/env bash
# Fake-only Linux worker tests. No cloud command or endpoint is involved.
set -eu
SOURCE=$(cd "$(dirname "$0")" && pwd)/run_remote.sh
TMP=$(mktemp -d)
export HOME="$TMP/home"
mkdir -p "$HOME"
cleanup() {
    for state in "$TMP"/state/*; do
        [ -f "$state/pid" ] || continue
        read -r pid <"$state/pid"
        [ -r "/proc/$pid/cmdline" ] || continue
        if tr '\0' '\n' <"/proc/$pid/cmdline" | grep -Fxq "$state"; then
            kill -TERM "$pid" 2>/dev/null || true
        fi
    done
    rm -rf "$TMP"
}
trap cleanup EXIT
export GPU_RUN_LIBRARY=1
GPU_RUN_SOURCE=$(<"$SOURCE")
# shellcheck source=run_remote.sh
source "$SOURCE"
passed=0
check() { if ! "$@"; then echo "FAIL: $*" >&2; exit 1; fi; }

launch() {
    local token=$1 command=$2 setup=${3:-} limit=${4:-60}
    local forwarded=${5:-'export TEST_SECRET="secret value"'} linger=${6:-0}
    local dir="$TMP/work/$token" deadline=$(( $(date +%s) + 120 ))
    mkdir -p "$dir"
    GPU_RUN_CONFIG=$(printf 'JOBDIR=%q\nOUTPUTS=outputs\nSETUP=%q\nCOMMAND=%q\nDEADLINE=%s\nJOB_DEADLINE=%s\nLINGER=%s\nFORWARDED=%q\n' "$dir" "$setup" "$command" "$deadline" "$(( $(date +%s) + limit ))" "$linger" "$forwarded")
    if [ -n "${7:-}" ]; then
        GPU_RUN_CONFIG+=$'\n'"WAIT_FOR_STARTUP=$7"
    fi
    if [ -n "${EXTRA_CONFIG:-}" ]; then
        GPU_RUN_CONFIG+=$'\n'"$EXTRA_CONFIG"
    fi
    # shellcheck disable=SC2016
    GPU_RUN_HOOK=$(printf 'printf "%%s" "$1" >%q\n' "$TMP/hook-$token")
    # Feed a separate bash, just like SSH stdin; it exits immediately after start.
    # PRELUDE is the backend's start prelude, run before the supervisor starts.
    { printf '%s' "${PRELUDE:-}"; printf 'GPU_RUN_SOURCE=%q\nGPU_RUN_CONFIG=%q\nGPU_RUN_HOOK=%q\nGPU_RUN_OUTPUTS_HOOK=%q\n' "$GPU_RUN_SOURCE" "$GPU_RUN_CONFIG" "$GPU_RUN_HOOK" "${GPU_RUN_OUTPUTS_HOOK:-}"; cat "$SOURCE"; } |
        env GPU_RUN_LIBRARY=0 bash -s -- start "$TMP/state/$token" "$token" >/dev/null
}
wait_done() {
    local token=$1 count=0 text=''
    while [ "$count" -lt 150 ]; do
        text=$(env GPU_RUN_LIBRARY=0 bash "$SOURCE" status "$TMP/state/$token" "$token")
        if [ "$(printf '%s' "$text" | cut -f2)" != - ]; then printf '%s' "$text"; return; fi
        sleep 0.1
        count=$((count+1))
    done
    echo "did not finish: $token" >&2; exit 1
}

status_of() { env GPU_RUN_LIBRARY=0 bash "$SOURCE" status "$TMP/state/$1" "$1"; }

wait_startup_log() {
    local token=$1 count=0
    while [ "$count" -lt 300 ]; do
        check test "$(status_of "$token" | cut -f2)" = -
        if grep -Fxq 'Waiting for instance startup to finish.' "$TMP/state/$token/log"; then
            check test "$(status_of "$token" | cut -f2)" = -
            return
        fi
        sleep 0.1
        count=$((count+1))
    done
    echo "startup wait was not logged within 30 seconds: $token" >&2; exit 1
}

wait_hook() {
    local token=$1 count=0
    while [ "$count" -lt 300 ]; do
        [ ! -s "$TMP/hook-$token" ] || return 0
        sleep 0.1
        count=$((count+1))
    done
    echo "expiry hook was not written within 30 seconds: $token" >&2; exit 1
}

# A backend without onstart can run setup and the job without the Vast marker.
launch nogate 'cat setup-seen; echo ran' 'echo setup >setup-seen' 60 '' 0 0
status=$(wait_done nogate)
check test ! -e "$HOME/.works"
check test "$(printf '%s' "$status" | cut -f2)" = 0
check test "$(cat "$TMP/state/nogate/log")" = $'setup\nran'
passed=$((passed+1))

# The runner records when boot setup was ready and when the command started
# and finished, in order; `times` prints them.
launch timed 'sleep 1; echo ran' '' 60 '' 0 0
status=$(wait_done timed)
check test "$(printf '%s' "$status" | cut -f2)" = 0
times=$(env GPU_RUN_LIBRARY=0 bash "$SOURCE" times "$TMP/state/timed" timed)
check test "$(printf '%s\n' "$times" | cut -d' ' -f1 | tr '\n' ' ')" = 'setup_ready command_started command_finished '
ready=$(printf '%s\n' "$times" | sed -n 's/^setup_ready //p')
started=$(printf '%s\n' "$times" | sed -n 's/^command_started //p')
finished=$(printf '%s\n' "$times" | sed -n 's/^command_finished //p')
check test "$ready" -le "$started"
check test "$started" -lt "$finished"
passed=$((passed+1))

# A setup that fails never starts the command, so it has no command marks.
launch setupfails 'echo ran' 'exit 4' 60 '' 0 0
status=$(wait_done setupfails)
check test "$(printf '%s' "$status" | cut -f2)" = 4
check test "$(env GPU_RUN_LIBRARY=0 bash "$SOURCE" times "$TMP/state/setupfails" setupfails | cut -d' ' -f1)" = setup_ready
# A job that does not exist has no times.
if env GPU_RUN_LIBRARY=0 bash "$SOURCE" times "$TMP/state/missing" missing; then
    echo 'times of a missing job succeeded' >&2; exit 1
fi
passed=$((passed+1))

# A VM job's start prelude extends PATH for setup and the job's command
# (Vast VMs install Nsight Compute outside the default PATH).
# shellcheck disable=SC2016
PRELUDE='export PATH="$PATH:/opt/vm-tools"'$'\n' launch vmpath 'printf "%s\n" "$PATH" >job-path' \
    'printf "%s\n" "$PATH" >setup-path' 60 '' 0 0
status=$(wait_done vmpath)
check test "$(printf '%s' "$status" | cut -f2)" = 0
check grep -q ':/opt/vm-tools$' "$TMP/work/vmpath/setup-path"
check grep -q ':/opt/vm-tools$' "$TMP/work/vmpath/job-path"
passed=$((passed+1))

# A failed startup ends the job before its command, with the VM startup log.
mkdir -p "$TMP/marker"
printf 'failed\n' >"$TMP/marker/setup"
printf 'gpu onstart failed at: apt-get install\n' >"$HOME/gpu-onstart.log"
EXTRA_CONFIG="GPU_SETUP_MARKER=$TMP/marker/setup" launch badstart 'echo ran'
status=$(wait_done badstart)
check test "$(printf '%s' "$status" | cut -f2)" = 1
check grep -Fxq 'Instance startup failed.' "$TMP/state/badstart/log"
check grep -Fq 'gpu onstart failed at: apt-get install' "$TMP/state/badstart/log"
check test "$(grep -c '^ran$' "$TMP/state/badstart/log")" = 0
unset EXTRA_CONFIG
rm -f "$HOME/gpu-onstart.log"
passed=$((passed+1))

# Setup waits for onstart (uv install) to finish, bounded by the job deadline.
launch notready 'echo ran'
wait_startup_log notready
# A one-second wall-clock deadline can kill the task before it even logs the
# startup wait. Freeze this run's clock until that observable handshake, then
# expire it explicitly. The clock is inherited only by this launch's processes.
mkdir -p "$TMP/clock-bin"
cat >"$TMP/clock-bin/date" <<'CLOCK'
#!/usr/bin/env bash
[ "$#" = 1 ] && [ "$1" = +%s ] || exit 1
cat "$GPU_RUN_TEST_CLOCK"
CLOCK
chmod +x "$TMP/clock-bin/date"
printf '2000000000\n' >"$TMP/clock"
PATH="$TMP/clock-bin:$PATH" GPU_RUN_TEST_CLOCK="$TMP/clock" launch neverready 'echo ran'
wait_startup_log neverready
printf '2000000061\n' >"$TMP/clock.next"
mv "$TMP/clock.next" "$TMP/clock"
status=$(wait_done neverready)
check test "$(printf '%s' "$status" | cut -f1)" = setup
check test "$(printf '%s' "$status" | cut -f2)" = 17
check test "$(printf '%s' "$status" | cut -f3)" = 1
check test "$(cat "$TMP/state/neverready/log")" = 'Waiting for instance startup to finish.'
touch "$HOME/.works"
status=$(wait_done notready)
check test "$(printf '%s' "$status" | cut -f2)" = 0
check test "$(tail -n 1 "$TMP/state/notready/log")" = ran
passed=$((passed+2))

# Status must show the currently executing stage, not initial setup until exit.
launch livephase 'touch running; while [ ! -f finish ]; do sleep 0.1; done' \
    'touch setting-up; while [ ! -f ready ]; do sleep 0.1; done'
for marker in setting-up running; do
    count=0
    while [ ! -f "$TMP/work/livephase/$marker" ] && [ "$count" -lt 100 ]; do
        sleep 0.1; count=$((count+1))
    done
    check test -f "$TMP/work/livephase/$marker"
    status=$(status_of livephase)
    check test "$(printf '%s' "$status" | cut -f2)" = -
    if [ "$marker" = setting-up ]; then
        check test "$(printf '%s' "$status" | cut -f1)" = setup
        touch "$TMP/work/livephase/ready"
    else
        check test "$(printf '%s' "$status" | cut -f1)" = job
    fi
done
touch "$TMP/work/livephase/finish"
status=$(wait_done livephase)
check test "$(printf '%s' "$status" | cut -f1)" = job
check test "$(printf '%s' "$status" | cut -f2)" = 0
passed=$((passed+1))

# shellcheck disable=SC2016
launch success 'printf "%s\n" "$TEST_SECRET"; printf result >"$GPU_RUN_OUTPUTS/result"'
status=$(wait_done success)
check test "$(printf '%s' "$status" | cut -f2)" = 0
check test "$(cat "$TMP/state/success/log")" = 'secret value'
check test "$(cat "$TMP/work/success/outputs/result")" = result
# A live attachment retains the original download ceiling. Once its heartbeat
# goes stale, default zero linger requests immediate expiry (a few seconds for
# the expiry worker's readiness handshake), not an implicit 30-minute hold.
check test ! -f "$TMP/hook-success"
printf '0\n' >"$TMP/state/success/attached"
wait_hook success
hook=$(cat "$TMP/hook-success")
check test "$hook" -le "$(( $(date +%s) + 5 ))"
passed=$((passed+1))

# Explicit retention is still available; it never extends the original ceiling.
launch retained 'echo retained' '' 60 'export TEST_SECRET="secret value"' 30
status=$(wait_done retained)
printf '0\n' >"$TMP/state/retained/attached"
wait_hook retained
hook=$(cat "$TMP/hook-retained")
check test "$hook" -gt "$(( $(date +%s) + 10 ))"
check test "$hook" -le "$(( $(date +%s) + 30 ))"
passed=$((passed+1))

launch setupfailure 'echo must-not-run' 'echo setupfailed; exit 7'
status=$(wait_done setupfailure)
check test "$(printf '%s' "$status" | cut -f1)" = setup
check test "$(printf '%s' "$status" | cut -f2)" = 7
check test "$(cat "$TMP/state/setupfailure/log")" = setupfailed
passed=$((passed+1))

# shellcheck disable=SC2016
launch jobfailure 'echo partial >"$GPU_RUN_OUTPUTS/checkpoint"; exit 9'
status=$(wait_done jobfailure)
check test "$(printf '%s' "$status" | cut -f2)" = 9
check test -f "$TMP/work/jobfailure/outputs/checkpoint"
passed=$((passed+1))

launch timeout 'echo started; sleep 120' '' 1
status=$(wait_done timeout)
check test "$(printf '%s' "$status" | cut -f2)" = 17
check test "$(printf '%s' "$status" | cut -f3)" = 1
passed=$((passed+1))

launch cancelled 'echo before; sleep 120'
env GPU_RUN_LIBRARY=0 bash "$SOURCE" stop "$TMP/state/cancelled" cancelled
status=$(wait_done cancelled)
check test "$(printf '%s' "$status" | cut -f2)" != 0
passed=$((passed+1))

# Forwarded values reach setup and the job via the environment, never argv.
# shellcheck disable=SC2016
scan='found=0; for f in /proc/[0-9]*/cmdline; do while IFS= read -r -d "" a; do case $a in *"$TEST_SECRET"*) found=1;; esac; done 2>/dev/null <"$f"; done; printf "%s:%s" "$found" "$TEST_SECRET"'
launch argv "$scan >\"\$GPU_RUN_OUTPUTS/job\"" "$scan >\"\$GPU_RUN_OUTPUTS/setup\""
status=$(wait_done argv)
check test "$(printf '%s' "$status" | cut -f2)" = 0
check test "$(cat "$TMP/work/argv/outputs/setup")" = '0:secret value'
check test "$(cat "$TMP/work/argv/outputs/job")" = '0:secret value'
passed=$((passed+1))

# Forwarded names that match runner internals do not change the runner.
# shellcheck disable=SC2016
launch overlap 'printf "%s" "$COMMAND" >"$GPU_RUN_OUTPUTS/seen"' 'printf "%s" "$SETUP" >setup-seen' 60 \
    "export COMMAND=clobbered SETUP=clobbered JOBDIR=/nonexistent ROOT=/nonexistent TOKEN=bad FORWARDED=bad"
status=$(wait_done overlap)
check test "$(printf '%s' "$status" | cut -f1)" = job
check test "$(printf '%s' "$status" | cut -f2)" = 0
check test "$(cat "$TMP/work/overlap/outputs/seen")" = clobbered
check test "$(cat "$TMP/work/overlap/setup-seen")" = clobbered
passed=$((passed+1))

# Output flushes run periodically while a task is alive and once more before
# completion is published. The hook is optional: earlier tests have none.
GPU_RUN_OUTPUTS_HOOK=$(printf 'printf "commit\\n" >>%q\n' "$TMP/commits")
launch commits 'while [ ! -f finish ]; do sleep 0.1; done; echo finished'
count=0
while [ ! -s "$TMP/commits" ] && [ "$count" -lt 350 ]; do
    check test "$(status_of commits | cut -f2)" = -
    sleep 0.1
    count=$((count+1))
done
check test -s "$TMP/commits"
check test "$(status_of commits | cut -f2)" = -
touch "$TMP/work/commits/finish"
status=$(wait_done commits)
check test "$(printf '%s' "$status" | cut -f2)" = 0
check test "$(wc -l <"$TMP/commits")" -ge 2
unset GPU_RUN_OUTPUTS_HOOK
passed=$((passed+1))

# A job can hit its earlier deadline while the hard instance deadline still
# has download reserve remaining. Even without a client, flush its final
# partial checkpoint before publication and the unattended expiry hook.
GPU_RUN_OUTPUTS_HOOK=$(printf 'cp %q %q\n' "$TMP/work/deadline-checkpoint/outputs/checkpoint" "$TMP/flushed-checkpoint")
# shellcheck disable=SC2016
launch deadline-checkpoint 'i=0; while :; do i=$((i+1)); printf "%s" "$i" >"$GPU_RUN_OUTPUTS/checkpoint"; sleep 0.1; done' '' 2
printf '0\n' >"$TMP/state/deadline-checkpoint/attached"
status=$(wait_done deadline-checkpoint)
check test "$(printf '%s' "$status" | cut -f2)" = 17
check test "$(cat "$TMP/flushed-checkpoint")" = "$(cat "$TMP/work/deadline-checkpoint/outputs/checkpoint")"
wait_hook deadline-checkpoint
unset GPU_RUN_OUTPUTS_HOOK
passed=$((passed+1))

# A detached job (gpu job start) has nobody attached: the supervisor keeps its
# status, log and outputs for the later collector and never runs the expiry
# hook itself; the instance's armed expiry is the only backstop.
EXTRA_CONFIG='DETACHED=1' launch detached 'echo kept > outputs/result.txt; echo detached-done; exit 3'
status=$(wait_done detached)
check test "$(printf '%s' "$status" | cut -f2)" = 3
sleep 3
check test ! -e "$TMP/hook-detached"
check test "$(status_of detached | cut -f2)" = 3
check test "$(cat "$TMP/work/detached/outputs/result.txt")" = kept
check grep -Fxq detached-done "$TMP/state/detached/log"
read -r detached_pid <"$TMP/state/detached/pid"
count=0
while [ -d "/proc/$detached_pid" ] && [ "$count" -lt 50 ]; do sleep 0.1; count=$((count+1)); done
check test ! -d "/proc/$detached_pid"
unset EXTRA_CONFIG
passed=$((passed+1))

# A second start with the same run ID must not launch duplicate work.
if { printf 'GPU_RUN_SOURCE=%q\nGPU_RUN_CONFIG=%q\nGPU_RUN_HOOK=%q\n' "$GPU_RUN_SOURCE" "$GPU_RUN_CONFIG" "$GPU_RUN_HOOK"; cat "$SOURCE"; } |
    env GPU_RUN_LIBRARY=0 bash -s -- start "$TMP/state/success" success >/dev/null 2>&1; then
    echo 'duplicate start accepted' >&2; exit 1
fi
passed=$((passed+1))
# The boot path: the CLI's `boot` check sends the start payload and reads
# `waiting`, `started` or `failed`. A boot-script failure before the command
# (its reason in ROOT.failed) becomes a failed setup in the usual layout, so
# status, logs and outputs read as on the SSH path.
boot_check() {
    local token=$1 dir="$TMP/work/$1"
    GPU_RUN_CONFIG=$(printf 'JOBDIR=%q\nOUTPUTS=outputs\nSETUP=\nCOMMAND=true\nDEADLINE=%s\nJOB_DEADLINE=%s\nLINGER=0\nFORWARDED=\nDETACHED=1\n' "$dir" "$(( $(date +%s) + 120 ))" "$(( $(date +%s) + 60 ))")
    # shellcheck disable=SC2016
    GPU_RUN_HOOK=$(printf 'printf "%%s" "$1" >%q\n' "$TMP/hook-$token")
    { printf 'GPU_RUN_SOURCE=%q\nGPU_RUN_CONFIG=%q\nGPU_RUN_HOOK=%q\nGPU_RUN_OUTPUTS_HOOK=\n' "$GPU_RUN_SOURCE" "$GPU_RUN_CONFIG" "$GPU_RUN_HOOK"; cat "$SOURCE"; } |
        env GPU_RUN_LIBRARY=0 bash -s -- boot "$TMP/state/$token" "$token"
}
check test "$(boot_check boot-waiting)" = waiting
check test ! -e "$TMP/state/boot-waiting"
mkdir -p "$TMP/state"
printf 'the job kit download failed\n' >"$TMP/state/boot-failed.failed"
check test "$(boot_check boot-failed)" = failed
check test "$(status_of boot-failed)" = "$(printf 'setup\t1\t0\t%s' "$(wc -c <"$TMP/state/boot-failed/log")")"
check grep -Fxq 'gpu: the job did not start: the job kit download failed' "$TMP/state/boot-failed/log"
# No process ran, so the pid file holds one empty line that every reader can read.
check read -r _ <"$TMP/state/boot-failed/pid"
check test -d "$TMP/work/boot-failed/outputs"
check test "$(env GPU_RUN_LIBRARY=0 bash "$TMP/state/boot-failed/runner.sh" stop "$TMP/state/boot-failed" boot-failed; echo $?)" = 0
# Asked again, it reports the same failure once.
check test "$(boot_check boot-failed)" = failed
check test "$(grep -c 'did not start' "$TMP/state/boot-failed/log")" = 1
# A job the boot script started: the check installs this instance's expiry hook.
EXTRA_CONFIG='DETACHED=1' launch boot-started 'echo boot-done'
printf '' >"$TMP/state/boot-started/expiry-hook.sh"
check test "$(boot_check boot-started)" = started
check grep -Fq "$TMP/hook-boot-started" "$TMP/state/boot-started/expiry-hook.sh"
status=$(wait_done boot-started)
check test "$(printf '%s' "$status" | cut -f2)" = 0
unset EXTRA_CONFIG
passed=$((passed+1))

printf '%s passed, 0 failed\n' "$passed"
