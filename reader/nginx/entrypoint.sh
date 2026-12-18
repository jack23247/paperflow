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
    # Loud on purpose: an open management surface is the right default only
    # on a trusted, isolated network, and that is exactly the assumption an
    # operator exposing the reader is most likely to get wrong.
    {
        echo "reader: ================================================================"
        echo "reader: WARNING: management is UNAUTHENTICATED."
        echo "reader: /manage.html and the /api/ proxy accept anyone who can reach"
        echo "reader: this port. Set MANAGE_USER and MANAGE_PASSWORD in .env to"
        echo "reader: require HTTP basic auth; expose the reader only on a trusted"
        echo "reader: network or behind HTTPS otherwise."
        echo "reader: =============================================================="
    } >&2
fi

# The user-agent gate for the vendored fonts. The list itself is a plain
# bind-mounted file (reader/nginx/old-user-agents.conf), so an operator can
# retune which agents are denied Courier Prime without touching code or
# rebuilding the image; this turns it into the snippet reader.conf includes.
# An empty list writes an empty snippet, which is a no-op include: everyone is
# served the fonts.
UA_LIST=/etc/nginx/paperflow/old-user-agents.conf
FONT_GATE="$AUTH_DIR/font-gate.inc"
: > "$FONT_GATE"

if [ -r "$UA_LIST" ]; then
    # Strip comments and surrounding whitespace, then drop blank lines. A
    # pattern holding a double quote would close the nginx string early and
    # stop nginx from starting, so those lines are reported and dropped rather
    # than allowed to take the reader down.
    patterns=$(sed -e 's/#.*$//' "$UA_LIST" \
        | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//' \
        | grep -v '^$' || true)
    quoted=$(printf '%s\n' "$patterns" | grep -c '"' || true)
    if [ "$quoted" -gt 0 ]; then
        echo "reader: ignoring $quoted user-agent line(s) containing a double quote" >&2
        patterns=$(printf '%s\n' "$patterns" | grep -v '"' || true)
    fi
    if [ -n "$patterns" ]; then
        count=$(printf '%s\n' "$patterns" | wc -l | tr -d '[:space:]')
        regex=$(printf '%s\n' "$patterns" | paste -sd'|' -)
        {
            echo 'if ($http_user_agent ~* "'"$regex"'") {'
            echo '    return 404;'
            echo '}'
        } > "$FONT_GATE"
        echo "reader: withholding the vendored fonts from $count user-agent pattern(s)"
    else
        echo "reader: no user-agent patterns configured; serving the vendored fonts to everyone"
    fi
else
    echo "reader: $UA_LIST is not readable; serving the vendored fonts to everyone"
fi

exec nginx -g 'daemon off;'
