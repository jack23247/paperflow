#!/usr/bin/env bash
# Backend entrypoint: seed a fresh /static directory from the in-image seed
# (a fresh volume lacks src/SUMMARY.md), then start the API.
set -euo pipefail

static_dir="${STATIC_DIR:-/static}"

if [ ! -f "${static_dir}/src/SUMMARY.md" ]; then
    echo "First boot: seeding ${static_dir} from /opt/static-seed"
    mkdir -p "${static_dir}"
    cp -a /opt/static-seed/. "${static_dir}/"
fi

# The theme (style.css + vendored fonts) is an immutable image asset: re-sync
# it on every boot so an existing volume never keeps a stale or partial theme.
if [ -d /opt/static-seed/theme ]; then
    rm -rf -- "${static_dir}/theme"
    cp -a /opt/static-seed/theme "${static_dir}/theme"
fi

# src/index.md is image-owned documentation (nothing edits it through the
# API), so re-sync it on every boot; the rest of src/ holds this instance's
# generated pages. The API rebuilds the book when the page's digest changes.
seed_index="/opt/static-seed/src/index.md"
if [ -f "${seed_index}" ]; then
    mkdir -p -- "${static_dir}/src"
    if ! cmp -s "${seed_index}" "${static_dir}/src/index.md"; then
        echo "Image ships a different index page; re-syncing ${static_dir}/src/index.md"
    fi
    cp -a "${seed_index}" "${static_dir}/src/index.md"
fi

exec paperflow-api
