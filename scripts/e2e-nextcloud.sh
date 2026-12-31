#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
# Copyright 2026 IT Beratung Hermann GmbH and contributors

# End-to-end test against a REAL Nextcloud (not the mock). Expects a Nextcloud
# reachable at $NC_URL with admin creds, and a wusel binary built with the fuse
# feature at $WUSEL. Mounts, then exercises read/hydration, write/upload, pin,
# and — the headline — the opt-in 3-way text merge on a genuine 412 conflict.
#
# Env (all have CI defaults):
#   NC_URL=http://localhost:8080  NC_USER=admin  NC_PASS=adminpass
#   WUSEL=./target/release/wusel
#   NC_CA=  (optional: PEM of the CA behind an https:// NC_URL — used by curl
#            and written to the mount's `[tls] ca_cert`)
#   NC_HTTP1=1  (optional: write `[tls] http1_only = true`)
set -euo pipefail

NC_URL="${NC_URL:-http://localhost:8080}"
NC_USER="${NC_USER:-admin}"
NC_PASS="${NC_PASS:-adminpass}"
WUSEL="${WUSEL:-./target/release/wusel}"
NC_CA="${NC_CA:-}"
# curl honours this for every call below; the mount gets it via config.toml.
[ -n "$NC_CA" ] && export CURL_CA_BUNDLE="$NC_CA"

DAV="$NC_URL/remote.php/dav/files/$NC_USER"
OCS_H=(-H "OCS-APIRequest: true")

# How long to wait for an asynchronous write-back to reach the server. wusel
# uploads on close, out of band; `sync` does NOT force that to complete, so the
# assertions below poll instead of sleeping a fixed amount — any constant short
# enough to be worth writing is one a loaded runner will outlast eventually.
UPLOAD_TIMEOUT_S=60

# One temp root for everything this run creates — mount point, XDG dirs, curl
# config files, scratch files. Everything is inside it, so the trap can remove
# all of it, and nothing lands on a predictable (symlink-attackable) /tmp path.
TMPROOT="$(mktemp -d)"
MNT="$TMPROOT/mnt"
CFG_HOME="$TMPROOT/home"
WORK="$TMPROOT/work"
mkdir -p "$MNT" "$WORK"
export XDG_CONFIG_HOME="$CFG_HOME/config"
export XDG_STATE_HOME="$CFG_HOME/state"
export XDG_CACHE_HOME="$CFG_HOME/cache"

WUSEL_PID=""
fail() { echo "!! E2E FAIL: $*" >&2; exit 1; }
ok()   { echo ">> ok: $*"; }

# 3G link emulation for the responsiveness checks (steps 9 and 10). We shape
# BOTH directions: downloads (a read stalls on these — step 9) and uploads (a
# write/flush stalls on these — step 10). Egress is the root qdisc; ingress
# cannot be rate-limited directly, so it is redirected to an intermediate `ifb`
# device and shaped there. Profile: a few Mbit/s at mobile latency, so one large
# transfer takes many seconds — long enough that an operation stuck on it visibly
# freezes an unrelated `stat`. Needs NET_ADMIN and iproute2.
#
# `tc` and `ip` need NET_ADMIN. In the dev container the script is root and has
# it; on a CI runner it is an ordinary user with passwordless sudo. Resolving it
# once here keeps the shaping helpers identical in both places.
if [ "$(id -u)" -eq 0 ]; then
    PRIV=""
elif command -v sudo >/dev/null 2>&1; then
    PRIV="sudo"
else
    fail "link shaping needs NET_ADMIN: run as root or provide sudo"
fi

# The interface carrying the traffic to Nextcloud. `eth0` in the dev container,
# but a CI runner may name it anything, so ask the routing table and keep the
# old default only as a fallback.
NET_IF="${NET_IF:-$(ip route show default 2>/dev/null | awk '{print $5; exit}')}"
NET_IF="${NET_IF:-eth0}"

# Whether this machine will let us shape the link at all. The throttled steps
# were written for the dev container, which is privileged and has a plain
# interface; a CI runner is neither, and its default qdisc refuses to be
# displaced ("Exclusivity flag on, cannot modify"). Rather than guess at another
# machine's kernel, probe once: add a qdisc and take it away again.
SHAPING=1
probe_shaping() {
    # Both halves, because they fail for different reasons and only one of them
    # is obvious. The root qdisc usually goes on fine; the *ingress* one is the
    # one that collides — a machine already running containers tends to carry a
    # `clsact` qdisc there, and ingress and clsact are mutually exclusive, which
    # the kernel reports as "Exclusivity flag on, cannot modify". Probing only
    # the root qdisc says yes and then the run dies at the second step.
    if ! $PRIV tc qdisc add dev "$NET_IF" root netem delay 1ms >/dev/null 2>&1; then
        SHAPING=0
        return
    fi
    if ! $PRIV tc qdisc add dev "$NET_IF" handle ffff: ingress >/dev/null 2>&1; then
        SHAPING=0
    fi
    $PRIV tc qdisc del dev "$NET_IF" ingress >/dev/null 2>&1 || true
    $PRIV tc qdisc del dev "$NET_IF" root >/dev/null 2>&1 || true
}

# Announce a skipped step as loudly as a passing one. A test that quietly does
# not run is worse than one that fails: this suite already spent a month looking
# green while the gate skipped it entirely.
skip() { echo "!! SKIPPED: $*  (no link shaping on this host)"; SKIPPED=$((SKIPPED + 1)); }
SKIPPED=0
NET_3G_RATE="${NET_3G_RATE:-3mbit}"
NET_3G_DELAY="${NET_3G_DELAY:-150ms}"
net_3g_on() {
    # Egress (upload) shaping: the interface's root qdisc.
    $PRIV tc qdisc add dev "$NET_IF" root netem delay "$NET_3G_DELAY" rate "$NET_3G_RATE"
    # Ingress (download) shaping: redirect to an ifb device and shape that.
    # The module is built in the dev container's kernel but not loaded on a bare
    # runner, where `ip link add ... type ifb` would fail without it.
    $PRIV modprobe ifb 2>/dev/null || true
    $PRIV ip link add ifb0 type ifb 2>/dev/null || true
    $PRIV ip link set ifb0 up
    $PRIV tc qdisc add dev "$NET_IF" handle ffff: ingress
    $PRIV tc filter add dev "$NET_IF" parent ffff: protocol ip u32 match u32 0 0 \
        action mirred egress redirect dev ifb0
    $PRIV tc qdisc add dev ifb0 root netem delay "$NET_3G_DELAY" rate "$NET_3G_RATE"
}
net_3g_off() {
    $PRIV tc qdisc del dev "$NET_IF" root 2>/dev/null || true
    $PRIV tc qdisc del dev "$NET_IF" ingress 2>/dev/null || true
    $PRIV tc qdisc del dev ifb0 root 2>/dev/null || true
    $PRIV ip link del ifb0 2>/dev/null || true
}

# Latency-only shaping for the concurrency check (step 12). Deliberately NOT
# bandwidth-limited: two downloads sharing one throttled pipe finish in the same
# wall time whether or not they overlap, which would hide parallelism. High
# latency with ample bandwidth instead lets concurrent transfers overlap their
# round-trips, so parallel is measurably faster than sequential — but only if the
# engine really runs them at once (multi-threaded runtime + dispatch threads).
NET_LATENCY="${NET_LATENCY:-300ms}"
net_latency_on() {
    $PRIV tc qdisc add dev "$NET_IF" root netem delay "$NET_LATENCY"
}
net_latency_off() {
    $PRIV tc qdisc del dev "$NET_IF" root 2>/dev/null || true
}

cleanup() {
    net_3g_off  # never leave the link shaped, even if step 9 aborts mid-way
    fusermount3 -u "$MNT" 2>/dev/null || true
    if [ -n "$WUSEL_PID" ]; then
        kill "$WUSEL_PID" 2>/dev/null || true
        # SIGTERM does not reach a process blocked in a FUSE request — exactly
        # the state a FAILING test leaves wusel in — so a bare `wait` here would
        # block forever and the job would burn until the runner timeout. Give it
        # a bounded grace period, then SIGKILL, and only then reap.
        for _ in $(seq 1 50); do
            kill -0 "$WUSEL_PID" 2>/dev/null || break
            sleep 0.1
        done
        kill -9 "$WUSEL_PID" 2>/dev/null || true
        wait "$WUSEL_PID" 2>/dev/null || true
    fi
    rm -rf "$TMPROOT"
}
# Installed BEFORE anything is created or backgrounded: a Ctrl-C in the window
# between launching the daemon and arming the trap would otherwise orphan both
# the daemon and its mount. A signal with no handler skips the EXIT trap, hence
# the explicit INT/TERM handlers that turn the signal into an ordinary exit.
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# Escape backslash and double quote — the two characters that are special both
# inside a JSON string and inside a quoted value of a curl config file. Order
# matters (backslash first), and because every backslash ends up doubled, no
# unintended escape sequence (\t, \r, …) can form out of the input.
# Without this a password containing " or \ writes a syntactically broken
# credentials.json, and the parse error points nowhere near the actual cause.
esc() {
    local s=$1
    s=${s//\\/\\\\}
    s=${s//\"/\\\"}
    printf '%s' "$s"
}

# Credentials go into curl config files rather than `-u user:pass`, because argv
# is world-readable through /proc/<pid>/cmdline for as long as curl runs. The
# value has to be *quoted*: in an unquoted value curl strips a trailing
# " #comment", so a password containing a space followed by # would be silently
# truncated and authentication would fail for no visible reason. The files live
# in the 0700 temp root and die with it.
write_curl_rc() { # $1=file  $2=user  $3=password
    printf 'user = "%s:%s"\n' "$(esc "$2")" "$(esc "$3")" > "$1"
    chmod 600 "$1"
}

ADMIN_RC="$TMPROOT/curl-admin.rc"
APP_RC="$TMPROOT/curl-app.rc"
write_curl_rc "$ADMIN_RC" "$NC_USER" "$NC_PASS"
ADMIN=(--config "$ADMIN_RC")

# --- 0. Can this host shape the link? --------------------------------------
probe_shaping
if [ "$SHAPING" = 1 ]; then
    echo ">> link shaping available on $NET_IF — the throttled steps will run"
else
    echo ">> link shaping NOT available on $NET_IF — the throttled steps will be skipped"
fi

# --- 1. Wait for Nextcloud to finish installing ----------------------------
echo ">> waiting for Nextcloud at $NC_URL ..."
for i in $(seq 1 60); do
  if curl -fsS "$NC_URL/status.php" 2>/dev/null | grep -q '"installed":true'; then break; fi
  sleep 5
  [ "$i" = 60 ] && fail "Nextcloud did not become ready"
done
ok "Nextcloud is up"

# --- 2. App password + credentials (no browser Login Flow in CI) -----------
APP_PASS="$(curl -fsS "${ADMIN[@]}" "${OCS_H[@]}" \
  "$NC_URL/ocs/v2.php/core/getapppassword?format=json" \
  | sed -n 's/.*"apppassword":"\([^"]*\)".*/\1/p')"
[ -n "$APP_PASS" ] || fail "could not obtain an app password"
write_curl_rc "$APP_RC" "$NC_USER" "$APP_PASS"
AUTH=(--config "$APP_RC")

# A quota on the account, so `statfs` has real numbers to report (step 5b).
# Nextcloud accounts are unlimited by default, and for an unlimited account it
# answers `quota-available-bytes` with a negative sentinel — which is not a
# number a filesystem can advertise, so the mount keeps its placeholder. That
# is correct behaviour, and it is also why this must be set explicitly here:
# without it the gate below would be testing the fallback, not the feature.
curl -fsS "${ADMIN[@]}" "${OCS_H[@]}" -X PUT \
  -d 'key=quota' -d 'value=10 GB' \
  "$NC_URL/ocs/v2.php/cloud/users/$NC_USER" >/dev/null \
  || fail "could not set a storage quota on $NC_USER"
ok "storage quota set to 10 GB on $NC_USER"

mkdir -p "$XDG_CONFIG_HOME/wusel"
printf '{"server":"%s","loginName":"%s","appPassword":"%s","in_keyring":false}\n' \
  "$(esc "$NC_URL")" "$(esc "$NC_USER")" "$(esc "$APP_PASS")" \
  > "$XDG_CONFIG_HOME/wusel/credentials.json"
chmod 600 "$XDG_CONFIG_HOME/wusel/credentials.json"
# Enable the 3-way merge; keep the TTL high so wusel keeps its cached ETag and a
# stale-If-Match upload genuinely conflicts (that is what we want to test).
cat > "$XDG_CONFIG_HOME/wusel/config.toml" <<EOF
[sync]
text_merge = true
revalidate_secs = 3600
# Low on purpose, for step 13: the quota is changed on the server mid-run and
# the mount has to notice within the test's patience, not the 60s default.
quota_revalidate_secs = 2
[mount]
dispatch_threads = 4
EOF
if [ -n "$NC_CA" ] || [ "${NC_HTTP1:-0}" = 1 ]; then
  echo '[tls]' >> "$XDG_CONFIG_HOME/wusel/config.toml"
  [ -z "$NC_CA" ] || printf 'ca_cert = "%s"\n' "$(esc "$NC_CA")" >> "$XDG_CONFIG_HOME/wusel/config.toml"
  [ "${NC_HTTP1:-0}" != 1 ] || echo 'http1_only = true' >> "$XDG_CONFIG_HOME/wusel/config.toml"
fi
ok "credentials + config written"

# --- 3. Seed files on the server (BEFORE mounting) -------------------------
printf 'line1: base\nline2: base\nline3: base\n' > "$WORK/base.txt"
curl -fsS "${AUTH[@]}" -T "$WORK/base.txt" "$DAV/merge.txt" >/dev/null
ok "seeded merge.txt on the server"

# The responsiveness check (step 9) needs a large online-only file and a small
# cached one. They MUST be seeded before the mount: this image has no notify_push
# ("relying on TTL revalidation" in the log) and the config pins the directory
# TTL at 3600s for the merge test, so a file uploaded out of band AFTER the mount
# never enters the cached listing and stays invisible. Seeded here, both are in
# the mount's initial PROPFIND. big.bin is never read before step 9, so it stays
# online-only (uncached) — exactly the transfer the check puts under load.
echo ">> seeding big.bin (256 MiB) + small.txt for the responsiveness check ..."
dd if=/dev/urandom of="$WORK/big.bin" bs=1M count=256 status=none
curl -fsS "${AUTH[@]}" -T "$WORK/big.bin" "$DAV/big.bin" >/dev/null
printf 'small\n' > "$WORK/small.txt"
curl -fsS "${AUTH[@]}" -T "$WORK/small.txt" "$DAV/small.txt" >/dev/null
ok "seeded big.bin + small.txt on the server"

# hydra.bin: a large file used only to measure hydration cost (step 12). It is
# pinned — which forces a whole-file download — and never range-read, so the
# GET count against it (checked on the host in podman-e2e.sh) is exactly the
# hydration's: one streamed GET now, versus one per 8 MiB chunk before Etappe 5.
# 64 MiB = 8 chunk-GETs the old way. Seeded before the mount, like the others.
echo ">> seeding hydra.bin (64 MiB) for the hydration-cost measurement ..."
dd if=/dev/urandom of="$WORK/hydra.bin" bs=1M count=64 status=none
curl -fsS "${AUTH[@]}" -T "$WORK/hydra.bin" "$DAV/hydra.bin" >/dev/null
ok "seeded hydra.bin on the server"

# Four equal, online-only files for the concurrency check (step 12): par1/par2
# are read in parallel, seq1/seq2 back to back. Each is read exactly once (never
# before step 12), so no cache-clear is needed. Seeded before the mount so they
# are in the initial listing.
echo ">> seeding par1/par2/seq1/seq2 (32 MiB each) for the concurrency check ..."
for f in par1 par2 seq1 seq2; do
    dd if=/dev/urandom of="$WORK/$f.bin" bs=1M count=32 status=none
    curl -fsS "${AUTH[@]}" -T "$WORK/$f.bin" "$DAV/$f.bin" >/dev/null
done
ok "seeded the concurrency-check files on the server"

# Folders for the folder_state check (step 13a), seeded before the mount like the
# rest. `over` holds more entries than the folder walk reads (1024); one curl
# process uploads them all, reusing its connection.
echo ">> seeding the folder_state fixtures (1040 small files among them) ..."
for d in fs fs/never fs/read fs/read/sub fs/pinsub fs/pinsub/child fs/pinnever \
         fs/pinnever/deep fs/over; do
    curl -fsS "${AUTH[@]}" -X MKCOL "$DAV/$d" >/dev/null
done
for f in never/w read/a read/b read/sub/z pinsub/child/c pinsub/other \
         pinnever/y pinnever/deep/x; do
    curl -fsS "${AUTH[@]}" -T "$WORK/small.txt" "$DAV/fs/$f" >/dev/null
done
curl -fsS "${AUTH[@]}" --retry 3 -T "$WORK/small.txt" "$DAV/fs/over/f[0001-1040]" >/dev/null
ok "seeded the folder_state fixtures"

# --- 4. Mount ---------------------------------------------------------------
echo ">> mounting at $MNT ..."
RUST_LOG="${RUST_LOG:-wusel=info,wusel_core=info,wusel_fuse=info}" \
  "$WUSEL" mount "$MNT" &
WUSEL_PID=$!
for i in $(seq 1 30); do
  [ -e "$MNT/merge.txt" ] && break
  sleep 1
  [ "$i" = 30 ] && fail "mount never showed merge.txt"
done
ok "mounted; merge.txt visible"

# --- 4b. A Team/Group folder is marked — and only its root -----------------
# Nextcloud sets `nc:mount-type` on everything inside the mount, so the
# assertion that matters is the negative one: the folder carries the marking,
# what is in it does not. Only a real server settles that; the mock answers a
# fixture of our own devising.
if [ -n "${GROUPFOLDER:-}" ]; then
    echo ">> checking the Team folder is marked, and only at its root ..."
    gf_root="$MNT/$GROUPFOLDER"
    for _ in $(seq 1 30); do
        [ -d "$gf_root" ] && break
        sleep 1
    done
    [ -d "$gf_root" ] || fail "the Team folder never appeared in the mount"
    # Asked over the status socket the mount serves — the one channel a file
    # manager has. `wusel ipc` derives the same default path the mount binds.
    kind="$("$WUSEL" ipc stat "/$GROUPFOLDER" 2>/dev/null || true)"
    echo "$kind" | grep -q '"folder_kind":"group_folder"' \
        || fail "the Team folder's root is not marked: $kind"

    mkdir -p "$gf_root/inside"
    inside="$("$WUSEL" ipc stat "/$GROUPFOLDER/inside" 2>/dev/null || true)"
    echo "$inside" | grep -q '"folder_kind":"plain"' \
        || fail "a folder inside the Team folder is marked too — the whole subtree would be: $inside"

    mkdir -p "$MNT/plain-folder"
    plain="$("$WUSEL" ipc stat /plain-folder 2>/dev/null || true)"
    echo "$plain" | grep -q '"folder_kind":"plain"' \
        || fail "an ordinary folder is marked as a group folder: $plain"
    # An unpinned folder carries no `state`, but a folded `folder_state`.
    echo "$plain" | grep -q '"folder_state":' \
        || fail "an unpinned folder reports no folder_state: $plain"
    ok "Team folder marked at its root only"
else
    echo "!! SKIPPED: step 4b - Team folder marking (the groupfolders app was not available)"
    SKIPPED=$((SKIPPED + 1))
fi

# --- 5b. statfs reports the server's real quota, not the placeholder --------
# `df` on the mount must show the account's Nextcloud quota. There is a
# mock-backed test for this too, but only a real server proves that the
# PROPFIND we send is one Nextcloud answers with numbers we can actually use:
# the mock returns a fixture by construction, while a real instance decides for
# itself (and answers "unlimited"/"not computed" as a negative sentinel, which
# leaves the mount on its placeholder). A mount stuck on the placeholder looks
# exactly like a working one until somebody runs `df` — so assert it here.
echo ">> checking statfs reports the server's real quota ..."
q_xml="$(curl -fsS "${AUTH[@]}" -X PROPFIND -H 'Depth: 0' -H 'Content-Type: application/xml' \
  --data '<?xml version="1.0"?><d:propfind xmlns:d="DAV:"><d:prop><d:quota-used-bytes/><d:quota-available-bytes/></d:prop></d:propfind>' \
  "$DAV/")"
# Namespace-prefix-agnostic (`d:`, `D:`, none — the server picks): grab the
# element with its opening tag, then strip everything up to that tag's `>`.
q_used="$(printf '%s' "$q_xml" | grep -o '<[^>]*quota-used-bytes>[^<]*' | head -1 | sed 's#.*>##')"
q_avail="$(printf '%s' "$q_xml" | grep -o '<[^>]*quota-available-bytes>[^<]*' | head -1 | sed 's#.*>##')"
[ -n "$q_avail" ] && [ -n "$q_used" ] || fail "the server did not answer the quota PROPFIND: $q_xml"
case "$q_avail" in
  -*) fail "the server reports no usable free space ($q_avail) — the quota set above did not take" ;;
esac
want_total=$(( q_used + q_avail ))
# The mount answers `statfs` from cache and refreshes in the background, so the
# first reading can still be the placeholder — poll rather than assert once.
got_total=0
for _ in $(seq 1 30); do
    fs_blocks="$(stat -f -c '%b' "$MNT")"
    fs_bsize="$(stat -f -c '%s' "$MNT")"
    got_total=$(( fs_blocks * fs_bsize ))
    # Whole blocks, rounded up — so allow one block of slack either way.
    if [ "$got_total" -ge $(( want_total - fs_bsize )) ] \
       && [ "$got_total" -le $(( want_total + fs_bsize )) ]; then
        break
    fi
    sleep 1
done
[ "$got_total" -ge $(( want_total - fs_bsize )) ] && [ "$got_total" -le $(( want_total + fs_bsize )) ] \
  || fail "statfs never reported the server's quota: want ~$want_total bytes, got $got_total"
ok "statfs reports the server's real quota ($got_total bytes total)"

# --- 5. Read / hydration (also caches the base + its ETag) ------------------
got="$(cat "$MNT/merge.txt")"
[ "$got" = "$(printf 'line1: base\nline2: base\nline3: base')" ] || fail "read mismatch:
$got"
ok "read/hydration returns the server content"

# --- 6. Write / upload a new file ------------------------------------------
printf 'hello from the mount\n' > "$MNT/created.txt"
sync
srv=""
for _ in $(seq 1 "$UPLOAD_TIMEOUT_S"); do
    srv="$(curl -fsS "${AUTH[@]}" "$DAV/created.txt" 2>/dev/null || true)"
    if [ "$srv" = "hello from the mount" ]; then break; fi
    sleep 1
done
[ "$srv" = "hello from the mount" ] || fail "new file did not upload: '$srv'"
ok "write-back upload works"

# --- 6b. Large file through the mount (chunked upload NG) -------------------
# A file larger than one 4 MiB chunk, copied INTO the mount, must chunk-upload
# (MKCOL + PUT parts + MOVE assemble) and reassemble byte-for-byte on a *real*
# Nextcloud. This is the path a real "cp big file" takes, and the one the mock
# cannot vouch for: the mock concatenates the parts, whereas Nextcloud assembles
# them and enforces OC-Total-Length. Not covered before, and exactly what a
# tester reported failing.
echo ">> copying a 12 MiB file through the mount (chunked upload NG) ..."
dd if=/dev/urandom of="$WORK/big-up.bin" bs=1M count=12 status=none
want="$(sha256sum "$WORK/big-up.bin" | cut -d' ' -f1)"
cp "$WORK/big-up.bin" "$MNT/big-up.bin"
sync
got=""
for _ in $(seq 1 "$UPLOAD_TIMEOUT_S"); do
    if curl -fsS "${AUTH[@]}" "$DAV/big-up.bin" -o "$WORK/big-up.down" 2>/dev/null; then
        got="$(sha256sum "$WORK/big-up.down" | cut -d' ' -f1)"
        [ "$got" = "$want" ] && break
    fi
    sleep 1
done
[ "$got" = "$want" ] || fail "large file did not chunk-upload intact: want $want got ${got:-<none>}"
ok "chunked upload through the mount works"

# --- 6c. Overwrite a large file in place (the "compress to ZIP" pattern) ----
# A file manager building a ZIP creates the target and then rewrites it; each
# rewrite of a >4 MiB file is a chunked upload with `If-Match: <etag>`. If that
# conditional MOVE misbehaves the engine reads it as a conflict and parks a
# "conflicted copy" — which is exactly the flood of `(conflicted copy …).zip`
# files a tester saw. Overwrite big-up.bin in place, and assert both that the
# new content lands AND that no conflicted copy was created.
echo ">> overwriting the 12 MiB file in place (no conflict copies expected) ..."
dd if=/dev/urandom of="$WORK/big-up2.bin" bs=1M count=12 status=none
want2="$(sha256sum "$WORK/big-up2.bin" | cut -d' ' -f1)"
cp "$WORK/big-up2.bin" "$MNT/big-up.bin"
sync
got2=""
for _ in $(seq 1 "$UPLOAD_TIMEOUT_S"); do
    if curl -fsS "${AUTH[@]}" "$DAV/big-up.bin" -o "$WORK/big-up2.down" 2>/dev/null; then
        got2="$(sha256sum "$WORK/big-up2.down" | cut -d' ' -f1)"
        [ "$got2" = "$want2" ] && break
    fi
    sleep 1
done
[ "$got2" = "$want2" ] || fail "overwrite of a large file did not land: want $want2 got ${got2:-<none>}"
# No conflicted copy may have appeared in the directory listing.
copies="$(curl -fsS "${AUTH[@]}" -X PROPFIND -H 'Depth: 1' "$DAV/" 2>/dev/null \
    | grep -c 'conflicted copy' || true)"
[ "$copies" = 0 ] || fail "overwriting a large file spawned $copies conflicted copies"
ok "in-place overwrite of a large file works (no conflict copies)"

# --- 6d. Rename or delete a file whose first upload is still running --------
# `cp new; mv new other` and `sed -i` both close a fresh file — which starts its
# upload — and rename it straight away; `cp new; rm new` deletes it. Both used
# to overtake that upload: after a rename the bytes landed under the old name,
# so the server kept a stray file (the pre-rename name, or sed's temporary); after
# a delete the upload landed anyway and the file came back. 16 MiB keeps the
# upload running long enough for the rename or delete to land inside it, even
# against a local container.
server_sha() { # the SHA-256 of $1 on the server, or nothing
    curl -fsS "${AUTH[@]}" "$DAV/$1" -o "$WORK/sha.down" 2>/dev/null \
        && sha256sum "$WORK/sha.down" | cut -d' ' -f1
}
wait_server_sha() { # wait until $1 on the server hashes to $2
    for _ in $(seq 1 "$UPLOAD_TIMEOUT_S"); do
        [ "$(server_sha "$1")" = "$2" ] && return 0
        sleep 1
    done
    return 1
}

echo ">> renaming a new file while its upload runs (no stray file expected) ..."
dd if=/dev/urandom of="$WORK/race.bin" bs=1M count=16 status=none
want_race="$(sha256sum "$WORK/race.bin" | cut -d' ' -f1)"
cp "$WORK/race.bin" "$MNT/race-new.bin"
mv "$MNT/race-new.bin" "$MNT/race-moved.bin"
wait_server_sha race-moved.bin "$want_race" \
    || fail "a file renamed mid-upload did not land under its new name"

echo ">> sed -i on a file already on the server (no temporary left behind) ..."
# ~17 MiB of "alpha" lines. Not `yes | head`: under pipefail, `yes` dying of
# SIGPIPE when `head` has had enough would fail the run.
seq 1 3000000 | sed 's/.*/alpha/' > "$WORK/sed.txt"
cp "$WORK/sed.txt" "$MNT/sed-target.txt"
wait_server_sha sed-target.txt "$(sha256sum "$WORK/sed.txt" | cut -d' ' -f1)" \
    || fail "the sed target did not upload"
sed -i 's/alpha/beta/' "$MNT/sed-target.txt"
sed 's/alpha/beta/' "$WORK/sed.txt" > "$WORK/sed-want.txt"
wait_server_sha sed-target.txt "$(sha256sum "$WORK/sed-want.txt" | cut -d' ' -f1)" \
    || fail "sed -i through the mount did not land its new content"

echo ">> deleting a new file while its upload runs (it must stay deleted) ..."
cp "$WORK/race.bin" "$MNT/rm-new.bin"
rm "$MNT/rm-new.bin"
# A negative check: give an upload that wrongly survived the delete ample time
# to land (16 MiB against a local container takes a second or two).
sleep 10
[ ! -e "$MNT/rm-new.bin" ] || fail "a file deleted mid-upload came back in the mount"

listing="$(curl -fsS "${AUTH[@]}" -X PROPFIND -H 'Depth: 1' "$DAV/" 2>/dev/null)"
if printf '%s' "$listing" | grep -q 'rm-new\.bin'; then
    fail "a file deleted mid-upload came back on the server"
fi
if printf '%s' "$listing" | grep -q 'race-new\.bin'; then
    fail "the pre-rename name was left on the server"
fi
if printf '%s' "$listing" | grep -qE '/sed[[:alnum:]]{6}<'; then
    fail "sed's temporary was left on the server"
fi
copies="$(printf '%s' "$listing" | grep -c 'conflicted copy' || true)"
[ "$copies" = 0 ] || fail "renaming mid-upload spawned $copies conflicted copies"
ok "rename and delete wait for the upload they would otherwise overtake (mv, sed -i, rm)"

# --- 7. Pin keeps a file offline -------------------------------------------
"$WUSEL" pin merge.txt
"$WUSEL" pins | grep -q 'merge.txt' || fail "pin not listed"
ok "pin/pins works"

# --- 8. THE 3-way merge on a real 412 conflict -----------------------------
# base (cached by wusel from step 5) = line1/2/3 base.
# remote edit: change line1 on the server, out of band (a "second client").
printf 'line1: REMOTE\nline2: base\nline3: base\n' > "$WORK/remote.txt"
curl -fsS "${AUTH[@]}" -T "$WORK/remote.txt" "$DAV/merge.txt" >/dev/null
# local edit: change line3 in the mount. Write IN PLACE (dd conv=notrunc, no
# O_TRUNC) to model an editor's read-modify-write: a plain `> file` truncates to
# zero first, which wusel treats — by design — as a wholesale overwrite with no
# merge base (and flushes the empty state, spuriously conflicting). In-place, the
# base cached by the read above survives. On close, wusel uploads with its stale
# If-Match -> 412 -> 3-way text merge (base vs local vs remote), non-overlapping.
# (dd conv=notrunc never shrinks the file; the edited line is longer, so fine.)
printf 'line1: base\nline2: base\nline3: LOCAL\n' \
  | dd of="$MNT/merge.txt" conv=notrunc status=none
sync
# Poll for the merged result rather than sleeping: the upload, the 412 and the
# merge round trip all happen after close(), on wusel's own schedule.
merged=""
for _ in $(seq 1 "$UPLOAD_TIMEOUT_S"); do
    merged="$(curl -fsS "${AUTH[@]}" "$DAV/merge.txt" 2>/dev/null || true)"
    if printf '%s' "$merged" | grep -q 'line1: REMOTE' \
       && printf '%s' "$merged" | grep -q 'line3: LOCAL'; then
        break
    fi
    sleep 1
done
echo "--- merged server content ---"; printf '%s\n' "$merged"; echo "-----------------------------"
echo "$merged" | grep -q 'line1: REMOTE' || fail "merge lost the remote edit"
echo "$merged" | grep -q 'line3: LOCAL'  || fail "merge lost the local edit"
# A clean 3-way merge must NOT fall back to a conflicted copy.
if curl -fsS "${AUTH[@]}" -X PROPFIND -H 'Depth: 1' "$DAV/" \
     | grep -qi 'conflicted copy'; then
  fail "expected a clean merge but a conflicted copy was created"
fi
ok "3-way text merge combined both non-overlapping edits, no conflict copy"

# --- 8b. The server already holding our bytes is no conflict ---------------
# A save refused (412) because the server already holds exactly the bytes being
# saved — our own earlier attempt whose answer was lost, or the same content
# written elsewhere — must not park a "conflicted copy" of identical bytes.
# Binary on purpose, so the text merge of step 8 cannot paper over it. Staged
# like step 8: the server moves on to B behind the mount's back, and the mount
# then saves B in place on the version A it still knows.
echo ">> saving bytes the server already holds (no conflicted copy expected) ..."
dd if=/dev/urandom of="$WORK/same-a.bin" bs=64k count=1 status=none
dd if=/dev/urandom of="$WORK/same-b.bin" bs=64k count=1 status=none
want_a="$(sha256sum "$WORK/same-a.bin" | cut -d' ' -f1)"
want_b="$(sha256sum "$WORK/same-b.bin" | cut -d' ' -f1)"
cp "$WORK/same-a.bin" "$MNT/same.bin"
got=""
for _ in $(seq 1 "$UPLOAD_TIMEOUT_S"); do
    if curl -fsS "${AUTH[@]}" "$DAV/same.bin" -o "$WORK/same.down" 2>/dev/null; then
        got="$(sha256sum "$WORK/same.down" | cut -d' ' -f1)"
        [ "$got" = "$want_a" ] && break
    fi
    sleep 1
done
[ "$got" = "$want_a" ] || fail "same.bin did not upload"
curl -fsS "${AUTH[@]}" -T "$WORK/same-b.bin" "$DAV/same.bin" >/dev/null
dd if="$WORK/same-b.bin" of="$MNT/same.bin" conv=notrunc status=none
sync
# A negative check: give the mount's save — and a copy it must not make — time
# to happen (the refusal, the look at the server and the settling are quick).
sleep 10
curl -fsS "${AUTH[@]}" "$DAV/same.bin" -o "$WORK/same.down"
[ "$(sha256sum "$WORK/same.down" | cut -d' ' -f1)" = "$want_b" ] \
    || fail "same.bin does not hold the saved bytes"
if curl -fsS "${AUTH[@]}" -X PROPFIND -H 'Depth: 1' "$DAV/" | grep -q 'same (conflicted copy'; then
    fail "saving bytes the server already held spawned a conflicted copy"
fi
ok "a refused save of bytes the server already holds makes no conflicted copy"

# --- 9. Responsiveness under a running transfer (throttled 3G link) --------
# The property under test: an unrelated, purely local operation must be served
# while a large read is in flight. With a single dispatch thread it is not —
# `stat` queues behind the transfer, which is what makes a file manager freeze.
# On a fast localhost link each 8 MiB range GET returns in ~50 ms, so the freeze
# is invisible; we throttle the download to a 3G link so one range GET blocks the
# dispatch thread for several seconds and the freeze becomes measurable. big.bin
# and small.txt were seeded before the mount (step 3), so both are already in the
# cached listing here — no out-of-band upload to wait on.
ls "$MNT" >/dev/null                       # both nodes are known from the listing
cat "$MNT/small.txt" >/dev/null            # cache the small one (local content)
if [ "$SHAPING" = 1 ]; then
net_3g_on
cat "$MNT/big.bin" > /dev/null &           # the (now slow) transfer under test
READER_PID=$!
sleep 2                                     # let it enter a chunked range GET
# Probe every 1.1 s — longer than the 1 s attribute TTL — so each stat forces a
# fresh getattr onto the dispatch thread rather than being served from the
# kernel's attribute cache. The reader stays blocked on the throttled link for
# the whole window (256 MiB at 3 Mbit/s far outlasts the probes), so on a single
# dispatch thread every probe queues behind it and times out.
STALLS=0
for _ in $(seq 1 8); do
    kill -0 "$READER_PID" 2>/dev/null || break   # transfer finished; stop probing
    timeout 2 stat "$MNT/small.txt" >/dev/null 2>&1 || STALLS=$((STALLS + 1))
    sleep 1.1
done
kill "$READER_PID" 2>/dev/null || true     # we bounded the read; no need to finish
wait "$READER_PID" 2>/dev/null || true
net_3g_off
[ "$STALLS" -eq 0 ] || fail "$STALLS of the probes stalled >2s while a read was in flight"
ok "the mount stays responsive during a large transfer (3G link)"
else
    skip "step 9 - responsiveness during a throttled download"
fi

# --- 10. Ordering and responsiveness under a running upload ----------------
# Two writes to the same file in quick succession must reach the server in
# order: an event-driven write path must queue per inode, not race. On the
# sequential write path this holds trivially; it is the guard that keeps the
# event-driven rewrite (Etappe 4) honest.
printf 'first\n' > "$MNT/order.txt"
printf 'second\n' > "$MNT/order.txt"
sync
final=""
for _ in $(seq 1 "$UPLOAD_TIMEOUT_S"); do
    final="$(curl -fsS "${AUTH[@]}" "$DAV/order.txt" 2>/dev/null || true)"
    [ "$final" = "second" ] && break
    sleep 1
done
[ "$final" = "second" ] || fail "write ordering violated, server has '$final'"
ok "writes to one file keep their order"

# A large upload must not stall unrelated operations either. Throttled to 3G so
# the upload's flush holds the write path for many seconds; a stat on an
# unrelated, already-cached file (small.txt, cached in step 9) must still return
# promptly. Probe every 1.1 s (> the 1 s attribute TTL) so each stat forces a
# fresh, dispatch-bound getattr.
if [ "$SHAPING" = 1 ]; then
dd if=/dev/urandom of="$WORK/up.bin" bs=1M count=64 status=none
net_3g_on
cp "$WORK/up.bin" "$MNT/up.bin" &          # blocks in close() on the throttled flush
UPLOADER_PID=$!
sleep 3                                     # let the writes finish and the flush begin
STALLS=0
for _ in $(seq 1 8); do
    kill -0 "$UPLOADER_PID" 2>/dev/null || break   # upload finished; stop probing
    timeout 2 stat "$MNT/small.txt" >/dev/null 2>&1 || STALLS=$((STALLS + 1))
    sleep 1.1
done
net_3g_off                                  # unthrottle so the upload can finish
wait "$UPLOADER_PID" 2>/dev/null || true
[ "$STALLS" -eq 0 ] || fail "$STALLS probes stalled >2s while an upload was in flight"
ok "the mount stays responsive during a large upload (3G link)"
else
    skip "step 10b - responsiveness during a throttled upload"
fi

# --- 11. Hydration cost: pinning a whole file is ONE GET -------------------
# Pin hydra.bin (never range-read), which forces a whole-file download. Since
# Etappe 5 that is a single streamed GET instead of one per 8 MiB chunk. The GET
# count against hydra.bin is asserted on the host (podman-e2e.sh reads the
# Nextcloud access log); here we just trigger the hydration and confirm the file
# is now served locally.
"$WUSEL" pin hydra.bin
"$WUSEL" pins | grep -q 'hydra.bin' || fail "hydra.bin not listed as pinned"
[ "$(stat -c %s "$MNT/hydra.bin")" = "$((64 * 1024 * 1024))" ] || fail "pinned hydra.bin has the wrong size"
ok "pinned hydra.bin (hydration cost checked on the host)"

# --- 12. Two transfers actually overlap (informational) --------------------
# The hard, deterministic proof that reads run concurrently lives in the mock
# test `two_reads_run_in_parallel` (fixed per-GET delay, no throughput effects).
# This real-server timing is kept for visibility but is NOT a pass/fail gate: a
# `netem delay` link throttles per-connection throughput (delayed ACKs shrink the
# window), so two parallel transfers largely *share* the pipe and the wall-clock
# speedup is small and noisy — and a from-0 sequential `cat` also kicks off a
# background whole-file hydration that competes. We log the numbers (ms) and warn
# if parallel was not faster, without failing the run.
ls "$MNT" >/dev/null
if [ "$SHAPING" = 1 ]; then
net_latency_on
t0=$(date +%s%3N)
cat "$MNT/par1.bin" >/dev/null &
P1=$!
cat "$MNT/par2.bin" >/dev/null &
P2=$!
wait "$P1" "$P2"
t_par=$(($(date +%s%3N) - t0))
t0=$(date +%s%3N)
cat "$MNT/seq1.bin" >/dev/null
cat "$MNT/seq2.bin" >/dev/null
t_seq=$(($(date +%s%3N) - t0))
net_latency_off
echo ">> parallel ${t_par}ms vs sequential ${t_seq}ms (informational; see the mock test for the gate)"
if [ "$t_par" -lt "$t_seq" ]; then
    ok "concurrent transfers overlapped (${t_par}ms < ${t_seq}ms)"
else
    echo ">> note: parallel was not faster this run (${t_par}ms vs ${t_seq}ms) — expected on a throughput-throttled link; the deterministic proof is the mock test"
fi
else
    skip "step 12 - overlap of concurrent transfers under added latency"
fi

# --- 13. An account with NO quota must fall back safely --------------------
# The common case in the field: no quota configured, so Nextcloud answers
# `quota-available-bytes` with a negative sentinel — no free-space figure a
# filesystem can advertise. Runs after every gate that wants a real quota; only
# the socket lifecycle below follows, and that one neither mounts nor measures
# free space, so the changed account cannot affect it.
# What matters is not the exact number but that the mount stays *usable*:
# free space must never come out as 0, or applications that check before
# saving refuse to write at all. Runs after every other gate so the quota is
# real for those.
echo ">> removing the account's quota and checking the fallback ..."
# Retried: this server runs on SQLite and this call lands right after the
# parallel-transfer steps, where a busy database has answered 500 — a flaky
# fixture, not a finding about wusel. The gate below is what we are testing.
quota_cleared=0
for _ in 1 2 3 4 5; do
    if curl -fsS "${ADMIN[@]}" "${OCS_H[@]}" -X PUT \
        -d 'key=quota' -d 'value=none' \
        "$NC_URL/ocs/v2.php/cloud/users/$NC_USER" >/dev/null 2>&1; then
        quota_cleared=1
        break
    fi
    sleep 3
done
[ "$quota_cleared" = 1 ] || fail "could not clear the storage quota on $NC_USER (5 attempts)"
q_xml="$(curl -fsS "${AUTH[@]}" -X PROPFIND -H 'Depth: 0' -H 'Content-Type: application/xml' \
  --data '<?xml version="1.0"?><d:propfind xmlns:d="DAV:"><d:prop><d:quota-available-bytes/></d:prop></d:propfind>' \
  "$DAV/")"
q_avail="$(printf '%s' "$q_xml" | grep -o '<[^>]*quota-available-bytes>[^<]*' | head -1 | sed 's#.*>##')"
echo ">> the server now reports quota-available-bytes=${q_avail:-<absent>}"
# The mount re-reads on its TTL (config.toml pins it low for this run).
fb_free=0
fb_total=0
for _ in $(seq 1 30); do
    fs_blocks="$(stat -f -c '%b' "$MNT")"
    fs_avail="$(stat -f -c '%a' "$MNT")"
    fs_bsize="$(stat -f -c '%s' "$MNT")"
    fb_total=$(( fs_blocks * fs_bsize ))
    fb_free=$(( fs_avail * fs_bsize ))
    # Left the real 10 GB figure behind → the fallback is in effect.
    [ "$fb_total" -gt 10737418240 ] && break
    sleep 1
done
[ "$fb_free" -gt 0 ] || fail "an account without a quota left the mount reporting 0 bytes free — applications will refuse to save"
[ "$fb_total" -gt 10737418240 ] \
  || fail "the mount never fell back after the quota was removed (total still $fb_total bytes)"
# `quota-used-bytes` stays a real number even with no quota set, so the used
# figure must survive the fallback — reporting 0 used would throw it away.
fb_used=$(( fb_total - fb_free ))
[ "$fb_used" -gt 0 ] \
  || fail "the fallback reported 0 bytes used, though the server still knows the real figure"
ok "no quota on the account → usable fallback ($fb_used bytes used, $fb_free free)"

# --- 13a. An unpinned folder reports what is here below it -----------------
# `folder_state` is folded from the daemon's database and cache. Asked over the
# status socket, as a file manager does. The pins come from `wusel pin`, a
# separate process, which is what the real setup looks like and the mock tests
# cannot show.
echo ">> checking folder_state, with pins and the scan budget ..."
# $1=path $2=expected "state/folder_state", either side empty when absent. Polls,
# because hydration finishes in the background.
want_status() {
    local reply got=""
    for _ in $(seq 1 30); do
        reply="$("$WUSEL" ipc stat "/$1" 2>/dev/null || true)"
        if printf '%s' "$reply" | grep -q '"kind":"node"'; then
            got="$(printf '%s' "$reply" | sed -n 's/.*"state":"\([^"]*\)".*/\1/p')/"
            got+="$(printf '%s' "$reply" | sed -n 's/.*"folder_state":"\([^"]*\)".*/\1/p')"
            [ "$got" = "$2" ] && return 0
        fi
        sleep 1
    done
    fail "folder_state of $1: want '$2', got '$got' ($reply)"
}
ls "$MNT/fs" >/dev/null

want_status fs/never /online-only          # never listed
ls "$MNT/fs/read" >/dev/null
want_status fs/read /online-only           # listed, nothing read
cat "$MNT/fs/read/a" >/dev/null
want_status fs/read /partial
cat "$MNT/fs/read/b" >/dev/null
want_status fs/read /partial               # `sub` is still unlisted
ls "$MNT/fs/read/sub" >/dev/null
cat "$MNT/fs/read/sub/z" >/dev/null
want_status fs/read /cached

ls "$MNT/fs/pinsub" "$MNT/fs/pinsub/child" >/dev/null
"$WUSEL" pin fs/pinsub/child
want_status fs/pinsub/child pinned/        # the pin, and no folded state
want_status fs/pinsub /partial
cat "$MNT/fs/pinsub/other" >/dev/null
want_status fs/pinsub /cached
"$WUSEL" unpin fs/pinsub/child
want_status fs/pinsub/child /cached        # unpinning keeps the bytes

# Pinning a tree the mount never listed: the other process lists and fetches it.
want_status fs/pinnever /online-only
"$WUSEL" pin fs/pinnever
want_status fs/pinnever pinned/
"$WUSEL" unpin fs/pinnever
want_status fs/pinnever /cached

# Larger than the budget and all of one kind: no answer rather than a guess.
ls "$MNT/fs/over" >/dev/null
want_status fs/over /

mkdir "$MNT/fs/new"
want_status fs/new /cached                 # empty by construction
ok "folder_state follows reads and pins, and stays silent beyond the budget"

# --- 13b. The sync walk finds server changes, also inside a Team folder -----
# The walk first asks the root's ETag (Depth 0) and stops when it is unchanged.
# That is only sound if a change anywhere — including inside a mount such as a
# Team folder — changes the root's ETag. Only a real server settles that.
# With `revalidate_secs = 3600` nothing but the walk re-lists a directory, so a
# file uploaded behind the mount's back can only appear through the walk. The
# walk runs on its poll timer here (this image has no notify_push), so the
# mount is restarted with a short `poll_secs`.
echo ">> checking the sync walk finds server-side changes ..."
fusermount3 -u "$MNT" 2>/dev/null || true
kill "$WUSEL_PID" 2>/dev/null || true
wait "$WUSEL_PID" 2>/dev/null || true
sed -i 's/^\[sync\]$/[sync]\npoll_secs = 2/' "$XDG_CONFIG_HOME/wusel/config.toml"

curl -fsS "${AUTH[@]}" -X MKCOL "$DAV/walk-plain" >/dev/null \
  || fail "could not create walk-plain on the server"
walk_dirs=()
[ -z "${GROUPFOLDER:-}" ] || walk_dirs+=("$GROUPFOLDER")
walk_dirs+=("walk-plain")

RUST_LOG="${RUST_LOG:-wusel=info,wusel_core=info,wusel_fuse=info}" \
  "$WUSEL" mount "$MNT" &
WUSEL_PID=$!
for _ in $(seq 1 30); do
  [ -d "$MNT/walk-plain" ] && break
  sleep 1
done
[ -d "$MNT/walk-plain" ] || fail "the remount never showed walk-plain"
# The walk descends only into directories already listed.
for d in "${walk_dirs[@]}"; do ls "$MNT/$d" >/dev/null; done
# Let a few walks pass, so the next one compares against a recorded root ETag
# — the skip is exactly what is under test.
sleep 6

# One folder at a time, each change found before the next is made: otherwise a
# change in the plain folder alone would move the root's ETag and carry the
# walk into the Team folder, and the Team folder case would not be tested.
for d in "${walk_dirs[@]}"; do
    curl -fsS "${AUTH[@]}" -T "$WORK/small.txt" "$DAV/${d// /%20}/walk-probe.txt" >/dev/null \
      || fail "could not upload walk-probe.txt into $d"
    found=0
    for _ in $(seq 1 30); do
        if [ -e "$MNT/$d/walk-probe.txt" ]; then found=1; break; fi
        sleep 1
    done
    [ "$found" = 1 ] || fail "the sync walk never found a file added on the server in $d"
done
ok "the sync walk found server-side changes in: ${walk_dirs[*]}"

# --- 14. The IPC socket: full read+write lifecycle over `wusel serve` -------
# The macOS File Provider frontend will speak this socket, not FUSE. Prove both
# paths against the *real* Nextcloud in one self-contained lifecycle: create a
# file over the socket, publish it (verified on the server over plain WebDAV),
# read it back over the socket, then rename and delete it. Seeding through the
# write path — rather than a curl PUT behind the engine's back — is what makes
# the read assertions deterministic without notify_push (which this image does
# not ship; live change signalling is covered by the mock test `serve_watch.rs`).
#
# Last, and it has to be: the socket needs the engine slot to itself, so this
# unmounts before it starts. Every step that reads through $MNT must precede it.
echo ">> testing the IPC socket (wusel serve + wusel ipc) ..."

# One engine at a time: stop the mount, then run serve in its slot so the EXIT
# trap still cleans it up.
fusermount3 -u "$MNT" 2>/dev/null || true
kill "$WUSEL_PID" 2>/dev/null || true
wait "$WUSEL_PID" 2>/dev/null || true

SOCK="$WORK/ipc.sock"
"$WUSEL" serve --socket "$SOCK" > "$WORK/serve.log" 2>&1 &
WUSEL_PID=$!
for _ in $(seq 1 30); do [ -S "$SOCK" ] && break; sleep 1; done
[ -S "$SOCK" ] || fail "wusel serve never bound the socket; log: $(cat "$WORK/serve.log" 2>/dev/null)"

# --- write path: create + write + publish, verified on the server over WebDAV.
# The driver publishes synchronously, so a `done` answer means the upload landed.
printf 'over the socket, onto the server\n' > "$WORK/wsock.txt"
WSOCK_SIZE=$(wc -c < "$WORK/wsock.txt" | tr -d ' ')

out=$("$WUSEL" ipc create /wsock.txt --socket "$SOCK")
echo "$out" | grep -q '"kind":"node"' || fail "ipc create did not return a node: $out"
out=$("$WUSEL" ipc write /wsock.txt --socket "$SOCK" < "$WORK/wsock.txt")
echo "$out" | grep -q "\"len\":$WSOCK_SIZE" || fail "ipc write did not accept every byte: $out"
out=$("$WUSEL" ipc publish /wsock.txt --socket "$SOCK")
echo "$out" | grep -q '"kind":"done"' || fail "ipc publish did not report done: $out"

curl -fsS "${AUTH[@]}" "$DAV/wsock.txt" > "$WORK/wsock.server" \
  || fail "the published file is not on the server"
cmp -s "$WORK/wsock.txt" "$WORK/wsock.server" \
  || fail "the server's copy differs from what was written over the socket"
ok "ipc create+write+publish uploads to the real server"

# --- read path: the same object comes back over the socket, deterministically,
# because create put it in the engine's state (no out-of-band change to observe).
enum=$("$WUSEL" ipc enumerate / --socket "$SOCK")
echo "$enum" | grep -q '"name":"wsock.txt"' || fail "ipc enumerate did not list wsock.txt: $enum"
ok "ipc enumerate lists the file over the socket"

node=$("$WUSEL" ipc stat /wsock.txt --socket "$SOCK")
echo "$node" | grep -q "\"size\":$WSOCK_SIZE" || fail "ipc stat reported the wrong size: $node"
echo "$node" | grep -q '"is_dir":false' || fail "ipc stat: wsock.txt should be a file: $node"
ok "ipc stat reports the file's attributes"

"$WUSEL" ipc fetch /wsock.txt --socket "$SOCK" 2>/dev/null > "$WORK/wsock.got"
cmp -s "$WORK/wsock.txt" "$WORK/wsock.got" || fail "ipc fetch returned different content"
ok "ipc fetch reads the file content over the socket"

# --- move: the rename must take on the server — new path present, old one gone.
out=$("$WUSEL" ipc move /wsock.txt --to /wsock-renamed.txt --socket "$SOCK")
echo "$out" | grep -q '"kind":"done"' || fail "ipc move did not report done: $out"
curl -fsS "${AUTH[@]}" "$DAV/wsock-renamed.txt" >/dev/null \
  || fail "the renamed file is not on the server"
code=$(curl -o /dev/null -sS -w '%{http_code}' "${AUTH[@]}" "$DAV/wsock.txt")
[ "$code" = "404" ] || fail "the old path still exists on the server (HTTP $code)"
ok "ipc move renames on the real server"

# --- remove: it must be gone from the server.
out=$("$WUSEL" ipc remove /wsock-renamed.txt --socket "$SOCK")
echo "$out" | grep -q '"kind":"done"' || fail "ipc remove did not report done: $out"
code=$(curl -o /dev/null -sS -w '%{http_code}' "${AUTH[@]}" "$DAV/wsock-renamed.txt")
[ "$code" = "404" ] || fail "the removed file still exists on the server (HTTP $code)"
ok "ipc remove deletes on the real server"

if [ "$SKIPPED" -gt 0 ]; then
    echo ">> E2E PASSED — but $SKIPPED step(s) were SKIPPED for want of link shaping."
    echo ">> Those checks only run where NET_ADMIN and a shapeable interface exist:"
    echo ">>   mise run e2e-local   (podman, privileged)"
else
    echo ">> E2E PASSED"
fi
