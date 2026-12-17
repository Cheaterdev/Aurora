#!/bin/sh
# Runs the Linux test bundle made by scripts/build-linux-tests.ps1.
#
#   sh run-tests.sh                 run every test program, write the report
#   sh run-tests.sh --list          print the tests of every program, run nothing
#   sh run-tests.sh NAME...         run only these test programs (see tests.txt)
#   sh run-tests.sh --report FILE   write the report to FILE
#
# Exit code: 0 when every program passed, 1 when one failed, 2 on a setup error.

set -u

here=$(cd "$(dirname "$0")" && pwd)

# The test programs were built on Windows; the paths they were compiled with
# were rewritten to point below this folder, which links to the bundle.
link=/tmp/aurora-tests

list=0
report=""
only=""
while [ $# -gt 0 ]; do
    case "$1" in
        --list) list=1 ;;
        --report)
            shift
            [ $# -gt 0 ] || { echo "run-tests: --report needs a file name" >&2; exit 2; }
            report=$1 ;;
        -h|--help)
            sed -n '2,9p' "$0" | sed 's/^# \{0,1\}//'
            exit 0 ;;
        -*) echo "run-tests: unknown option $1 (try --help)" >&2; exit 2 ;;
        *) only="$only $1" ;;
    esac
    shift
done

[ -f "$here/tests.txt" ] || { echo "run-tests: $here/tests.txt is missing; is this the bundle folder?" >&2; exit 2; }

# Copies made from Windows lose the executable bit.
chmod +x "$here"/tests/* "$here"/tree/target/*/release/* "$here"/tree/target/*/release/examples/* 2>/dev/null

if [ -L "$link" ]; then
    rm -f "$link" || { echo "run-tests: cannot replace the link $link" >&2; exit 2; }
elif [ -e "$link" ]; then
    echo "run-tests: $link exists and is not a link; move it away first." >&2
    exit 2
fi
ln -s "$here/tree" "$link" || { echo "run-tests: cannot create the link $link" >&2; exit 2; }

selected() {
    [ -z "$only" ] && return 0
    for o in $only; do
        [ "$o" = "$1" ] && return 0
    done
    return 1
}

if [ -n "$only" ]; then
    for o in $only; do
        grep -qx "$o" "$here/tests.txt" || { echo "run-tests: no test program named $o (see tests.txt)" >&2; exit 2; }
    done
fi

if [ "$list" -eq 1 ]; then
    status=0
    while read -r name; do
        [ -n "$name" ] || continue
        selected "$name" || continue
        echo "== $name"
        if ! "$here/tests/$name" --list < /dev/null; then
            echo "run-tests: $name did not start" >&2
            status=1
        fi
    done < "$here/tests.txt"
    exit $status
fi

stamp=$(date -u +%Y%m%dT%H%M%SZ)
[ -n "$report" ] || report="$here/report-$stamp.txt"
: > "$report" || { echo "run-tests: cannot write $report" >&2; exit 2; }

# Every file the tests write goes under this folder, on the same disk as the
# bundle, and not into the server's data folder.
work="$here/work"
rm -rf "$work"
mkdir -p "$work/tmp" || { echo "run-tests: cannot create $work" >&2; exit 2; }
TMPDIR="$work/tmp"
export TMPDIR
export RUST_BACKTRACE=1

if command -v git >/dev/null 2>&1; then
    have_git=1
    git_version=$(git --version)
else
    have_git=0
    git_version="not installed: the tests listed in needs-git.txt are skipped"
fi

timeout_cmd=""
if command -v timeout >/dev/null 2>&1; then
    timeout_cmd="timeout 1800"
fi

{
    echo "Aurora Linux test report"
    echo "bundle:  $(cat "$here/commit.txt" 2>/dev/null)"
    echo "date:    $stamp"
    echo "host:    $(uname -a)"
    echo "user:    $(id)"
    echo "folder:  $here ($(df -hT "$here" 2>/dev/null | awk 'NR==2 {print $2}'))"
    echo "git:     $git_version"
    echo
} >> "$report"

passed=0
failed=0
failed_names=""
skipped_lines=""

while read -r name; do
    [ -n "$name" ] || continue
    selected "$name" || continue

    skips=""
    if [ "$have_git" -eq 0 ]; then
        # needs-git.txt: "<program> <test name>" or "<program> *" for all of it.
        whole=0
        while read -r prog test; do
            [ "$prog" = "$name" ] || continue
            if [ "$test" = "*" ]; then
                whole=1
            else
                skips="$skips --skip $test"
                skipped_lines="$skipped_lines
  $name $test"
            fi
        done < "$here/needs-git.txt"
        if [ "$whole" -eq 1 ]; then
            echo "SKIP $name (needs git)" | tee -a "$report"
            skipped_lines="$skipped_lines
  $name (all)"
            continue
        fi
    fi

    printf 'RUN  %s ... ' "$name"
    start=$(date +%s)
    {
        echo "================================================================"
        echo "== $name"
        echo "================================================================"
    } >> "$report"
    # The loop reads tests.txt on stdin; a test must not swallow it.
    # shellcheck disable=SC2086
    (cd "$work" && $timeout_cmd "$here/tests/$name" $skips) < /dev/null >> "$report" 2>&1
    code=$?
    took=$(( $(date +%s) - start ))
    if [ "$code" -eq 0 ]; then
        passed=$((passed + 1))
        echo "ok (${took}s)"
        echo "== $name: ok (${took}s)" >> "$report"
    else
        failed=$((failed + 1))
        failed_names="$failed_names $name"
        if [ "$code" -eq 124 ]; then
            echo "FAILED: timed out after 30 minutes (${took}s)"
            echo "== $name: FAILED, timed out after 30 minutes" >> "$report"
        else
            echo "FAILED (exit $code, ${took}s)"
            echo "== $name: FAILED (exit $code, ${took}s)" >> "$report"
        fi
    fi
    echo >> "$report"
done < "$here/tests.txt"

{
    echo "================================================================"
    echo "Summary: $passed passed, $failed failed"
    [ -z "$failed_names" ] || echo "Failed:$failed_names"
    [ -z "$skipped_lines" ] || echo "Skipped, git is not installed:$skipped_lines"
} | tee -a "$report"

echo "Report: $report"

if [ "$failed" -eq 0 ]; then
    rm -rf "$work"
    exit 0
fi
echo "The files of the failed tests were kept in $work"
exit 1
