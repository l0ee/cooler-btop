#!/bin/bash
set -euo pipefail

if [ "$#" -ne 1 ]; then
    printf 'usage: %s RPM_PATH\n' "$0" >&2
    exit 2
fi

rpm_path=$(realpath -- "$1")
if [ ! -f "$rpm_path" ]; then
    printf 'RPM not found: %s\n' "$rpm_path" >&2
    exit 1
fi

fail() {
    printf '%s\n' "$1" >&2
    exit 1
}

rpm -K "$rpm_path"

if ! file_list=$(rpm -qlp "$rpm_path"); then
    fail "rpm -qlp query failed"
fi
usr_bin_files=$(awk '/^\/usr\/bin\//' <<< "$file_list")
[ "$usr_bin_files" = "/usr/bin/cooler-btop" ] ||
    fail "RPM must own only /usr/bin/cooler-btop under /usr/bin and must not own /usr/bin/btop"

reject_btop_capability() {
    query=$1
    if ! query_output=$(rpm -qp "$query" "$rpm_path"); then
        fail "rpm -qp $query query failed"
    fi
    if awk '$1 == "btop" { found = 1 } END { exit !found }' <<< "$query_output"; then
        fail "RPM $query contains the btop capability"
    fi
}

reject_btop_capability --provides
reject_btop_capability --conflicts
reject_btop_capability --obsoletes

if ! scripts=$(rpm -qp --scripts "$rpm_path"); then
    fail "rpm -qp --scripts query failed"
fi
[ -z "$scripts" ] || fail "RPM contains package scripts"

if ! triggers=$(rpm -qp --triggers "$rpm_path"); then
    fail "rpm -qp --triggers query failed"
fi
[ -z "$triggers" ] || fail "RPM contains package triggers"

if ! filecaps=$(rpm -qp --qf '[%{FILENAMES}\t%{FILECAPS}\n]' "$rpm_path"); then
    fail "RPM file capability query failed"
fi
[ -n "$filecaps" ] || fail "RPM file capability query returned no entries"
while IFS=$'\t' read -r filename capabilities; do
    [ -n "$filename" ] || fail "RPM file capability query returned an empty filename"
    [ "$capabilities" = "(none)" ] || fail "unexpected file capability: $filename $capabilities"
done <<< "$filecaps"

if ! rpm_version=$(rpm -qp --qf '%{VERSION}' "$rpm_path"); then
    fail "RPM version query failed"
fi

extract_dir=$(mktemp -d)
trap 'rm -rf "$extract_dir"' EXIT HUP INT TERM
(
    cd "$extract_dir"
    rpm2cpio "$rpm_path" | cpio -idm --quiet
)

launcher="$extract_dir/usr/bin/cooler-btop"
[ -x "$launcher" ] || fail "extracted cooler-btop binary is not executable"

magic=$(od -An -tx1 -N4 "$launcher" | tr -d ' \n')
[ "$magic" = "7f454c46" ] || fail "extracted cooler-btop is not an ELF binary"

version=$("$launcher" --version)
[ "$version" = "Cooler btop v${rpm_version}" ] || fail "unexpected extracted binary version: $version"
