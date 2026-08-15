#!/usr/bin/env bash
# diff-test.sh - differential test: the Rust supervisor against the C
# original (the oracle). Both get the same child script, the same flags,
# the same logdir layout; exit codes, normalised stdout, and the produced
# file tree must match.
#
# usage: diff-test.sh <path-to-rust-supervisor> <path-to-c-supervisor>
set -uo pipefail

RUST_SUP=$(realpath "${1:?usage: diff-test.sh <rust-supervisor> <c-supervisor>}")
C_SUP=$(realpath "${2:?}")

DIR=$(mktemp -d /tmp/sup-diff-XXXXXX)
trap 'rm -rf "$DIR"' EXIT
cd "$DIR"

fail() { echo "DIFF-FAIL: $*"; exit 1; }

# A child that emits console-like output (CRLF, a tab mid-line, markers).
make_child() { # $1 = child file
	cat > "$1" <<'EOF'
#!/usr/bin/env bash
emit() { printf '%s\r\n' "$1"; }
emit "boot noise"
# The C oracle's fdopen(childf, "r") is fully buffered (4K): keep the
# stream flowing past the buffer size so the C reads the markers before
# the child exits, like a real console does.
for i in $(seq 1 60); do emit "noise line number $i padding padding padding"; done
emit "========= TEST   foo/bar"
emit "a tab	inside"
emit "WATCHDOG 60"
emit "body line"
emit "========= PASSED foo"
emit "more noise"
emit "TEST SUCCESS"
sleep 1
EOF
	chmod +x "$1"
}

# Run one scenario through both supervisors and compare.
# $1 = name, $2 = flags (may be empty), rest = extra checks skipped
run_case() {
	local name=$1 flags=$2
	shift 2

	mkdir -p "c-$name/logs" "r-$name/logs"
	# The CI pre-creates the per-subtest dirs; the supervisor (C and Rust
	# alike) never mkdirs.
	mkdir -p "c-$name/logs/base.foo.bar" "r-$name/logs/base.foo.bar"
	make_child "child-$name"

	# shellcheck disable=SC2086
	"$C_SUP" $flags -T 30 -b base -o "c-$name/logs" -f full.log -- "./child-$name" \
		> "c-$name/out" 2> "c-$name/err"
	local crc=$?
	"$RUST_SUP" $flags -T 30 -b base -o "r-$name/logs" -f full.log -- "./child-$name" \
		> "r-$name/out" 2> "r-$name/err"
	local rrc=$?

	# Normalise the elapsed-time prefix (wall clock differs between runs).
	sed -E 's/^[0-9]{5} /TIME /' -i "c-$name/out" "r-$name/out"

	# The C exits at once on SIGCHLD and can drop the tail of the child's
	# stream; the Rust version drains to EOF. Compare up to the last
	# verdict marker, where the two always agree.
	trunc_at_last_marker() { # $1 = file
		awk '
			/^TIME (=|TEST )/ { last = NR }
			{ lines[NR] = $0 }
			END { for (i = 1; i <= (last ? last : NR); i++) print lines[i] }
		' "$1" > "$1.tmp" && mv "$1.tmp" "$1"
	}
	trunc_at_last_marker "c-$name/out"
	trunc_at_last_marker "r-$name/out"
	trunc_at_last_marker "c-$name/logs/full.log"
	trunc_at_last_marker "r-$name/logs/full.log"

	[ "$crc" = "$rrc" ] || fail "$name: exit codes differ (C $crc, Rust $rrc)"
	diff -u "c-$name/out" "r-$name/out" > /dev/null || fail "$name: stdout differs"
	diff -u "c-$name/err" "r-$name/err" > /dev/null || fail "$name: stderr differs"
	diff -r "c-$name/logs" "r-$name/logs" > /dev/null || fail "$name: logdir tree differs"

	echo "ok: $name (rc $rrc)"
}

run_case success-and-subtests "-S"
run_case failure "-F"
run_case no-flags ""
run_case watchdog ""

# Timeout: a silent child, -F -T 2 - the stage-0 marker injection lands in
# the supervisor's own stream, "FAILED TIMEOUT" triggers the -F exit.
cat > child-timeout <<'EOF'
#!/usr/bin/env bash
sleep 10
EOF
chmod +x child-timeout
mkdir -p c-timeout/logs r-timeout/logs
"$C_SUP" -F -T 2 -b base -o c-timeout/logs -f full.log -- ./child-timeout \
	> c-timeout/out 2> c-timeout/err
local crc=$? 2>/dev/null || crc=$?
"$RUST_SUP" -F -T 2 -b base -o r-timeout/logs -f full.log -- ./child-timeout \
	> r-timeout/out 2> r-timeout/err
rrc=$?
[ "$crc" = "$rrc" ] || fail "timeout: exit codes differ (C $crc, Rust $rrc)"
grep -q "FAILED TIMEOUT" r-timeout/out || fail "timeout: marker missing from Rust output"
grep -q "FAILED TIMEOUT" c-timeout/out || fail "timeout: marker missing from C output"
echo "ok: timeout (rc $rrc)"

# Missing per-test dir: both must die with the identical message. One
# shared logdir is fine - neither run ever creates it.
mkdir -p missingdir/logs
make_child child-missingdir
"$C_SUP" -S -T 30 -b base -o missingdir/logs -f full.log -- ./child-missingdir \
	> c-missingdir-err 2>&1
crc=$?
"$RUST_SUP" -S -T 30 -b base -o missingdir/logs -f full.log -- ./child-missingdir \
	> r-missingdir-err 2>&1
rrc=$?
[ "$crc" = "$rrc" ] || fail "missingdir: exit codes differ (C $crc, Rust $rrc)"
diff -u c-missingdir-err r-missingdir-err > /dev/null || fail "missingdir: stderr differs"
echo "ok: missingdir (rc $rrc)"

echo "ALL DIFF CASES PASS"
