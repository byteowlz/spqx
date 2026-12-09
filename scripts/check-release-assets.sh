#!/usr/bin/env bash
# Validate the complete portable release before any asset is published.
set -euo pipefail
cd "${1:?usage: check-release-assets.sh DIST_DIRECTORY}"
export LC_ALL=C
shopt -s nullglob
expected=(
    spqx-aarch64-apple-darwin-mlx.tar.gz
    spqx-x86_64-pc-windows-msvc-cpu.zip
    spqx-x86_64-unknown-linux-gnu-cpu.tar.gz
    spqx-x86_64-unknown-linux-gnu-cuda.tar.gz
)
actual=(*.tar.gz *.zip)
if [[ $(printf '%s\n' "${actual[@]}" | sort) != $(printf '%s\n' "${expected[@]}") ]]; then
    printf '%s\n' 'Release archives do not match the expected build matrix.' >&2
    exit 1
fi
for archive in "${expected[@]}"; do
    if [[ ! -s "$archive" || ! -f "$archive.sha256" ]] ||
        ! sha256sum -- "$archive" | cmp -s - <(awk '{ sub(/\r$/, ""); print }' "$archive.sha256"); then
        printf 'Missing archive or checksum mismatch: %s\n' "$archive" >&2
        exit 1
    fi
done
sha256sum -- "${expected[@]}" > checksums.txt
