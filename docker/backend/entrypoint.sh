#!/usr/bin/env bash
# Backend entrypoint: seed a fresh /static directory from the in-image seed,
# then start the API. A fresh bind-mounted storage/static starts empty; the
# seed keeps the first boot from failing on a missing source tree
# (src/SUMMARY.md) and gives the reader something to serve.
set -euo pipefail

static_dir="${STATIC_DIR:-/static}"

if [ ! -f "${static_dir}/src/SUMMARY.md" ]; then
    echo "First boot: seeding ${static_dir} from /opt/static-seed"
    mkdir -p "${static_dir}"
    cp -a /opt/static-seed/. "${static_dir}/"
fi

# The theme (style.css + vendored fonts) is an immutable asset owned by the
# image, not user content: re-sync it on every boot so upgrading the image
# never leaves a stale or partial theme in an existing volume (e.g. an old
# theme/custom.css without style.css would fail every site build).
if [ -d /opt/static-seed/theme ]; then
    rm -rf -- "${static_dir}/theme"
    cp -a /opt/static-seed/theme "${static_dir}/theme"
fi

# The index page is documentation owned by the image rather than user content:
# nothing edits it through the API, so re-sync it on every boot the same way.
# Only src/index.md is re-synced; the rest of src/ holds the generated pages
# for this instance's own papers, web articles and documents.
#
# The API fingerprints the page and compares it against the digest recorded at
# the last successful build, so a re-synced page rebuilds the book. Without
# that check the book would keep serving the previously rendered page, because
# a documentation-only upgrade changes neither the binary nor the theme.
seed_index="/opt/static-seed/src/index.md"
if [ -f "${seed_index}" ]; then
    mkdir -p -- "${static_dir}/src"
    if ! cmp -s "${seed_index}" "${static_dir}/src/index.md"; then
        echo "Image ships a different index page; re-syncing ${static_dir}/src/index.md"
    fi
    cp -a "${seed_index}" "${static_dir}/src/index.md"
fi

exec paperflow-api
