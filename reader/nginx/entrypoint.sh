#!/bin/sh
# Paperflow reader entrypoint — optional HTTP basic auth for the admin surface.
#
# The reader serves the public book and gates two locations behind HTTP
# basic auth: the management page (manage.html) and the /api/ proxy it
# posts to (see reader.conf, which `include`s the snippet below in both).
#
# Auth is opt-in: when MANAGE_USER and MANAGE_PASSWORD are both non-empty,
# this script writes
#   /var/run/paperflow/htpasswd — the user file (htpasswd -m, MD5-crypt,
#                                 a format nginx auth_basic accepts), and
#   /var/run/paperflow/auth.inc — the auth_basic/auth_basic_user_file pair
#                                 included by both gated locations.
# When either variable is empty, auth.inc is written empty, which is a no-op
# include: the admin surface stays open (the default, matching the rest of
# the project's env-driven configuration). Both locations share one realm
# name, so a browser that authenticated for the manage page re-sends the
# cached credentials on the same-origin form POSTs and on the 303 redirect
# back to manage.html — no second prompt.
#
# Generated files live under /var/run/paperflow (a tmpfs mounted by
# docker-compose), so the service's read-only root filesystem is untouched.
set -eu

AUTH_DIR=/var/run/paperflow
mkdir -p "$AUTH_DIR"

user="${MANAGE_USER:-}"
password="${MANAGE_PASSWORD:-}"

if [ -n "$user" ] && [ -n "$password" ]; then
    htpasswd -nbm "$user" "$password" > "$AUTH_DIR/htpasswd"
    {
        echo 'auth_basic "Paperflow";'
        echo "auth_basic_user_file $AUTH_DIR/htpasswd;"
    } > "$AUTH_DIR/auth.inc"
    echo "reader: basic auth enabled for /manage.html and /api/ (user: $user)"
else
    : > "$AUTH_DIR/auth.inc"
    echo "reader: basic auth disabled (set MANAGE_USER and MANAGE_PASSWORD to enable)"
fi

exec nginx -g 'daemon off;'
