#!/bin/sh
# Paperflow reader entrypoint — generates the snippets reader.conf includes,
# then starts nginx. With MANAGE_USER and MANAGE_PASSWORD both non-empty,
# writes:
#   /var/run/paperflow/htpasswd — htpasswd -m (MD5-crypt) user file
#   /var/run/paperflow/auth.inc — the auth_basic pair gating /manage.html
#                                 and the /api/ proxy (one shared realm)
# When either variable is empty, auth.inc is written empty: a no-op include,
# the admin surface stays open. Generated files live under /var/run (a tmpfs
# mounted by docker-compose); the root filesystem is read-only.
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

# Turn the user-agent list into the font-gate snippet reader.conf includes;
# an empty list writes an empty (no-op) snippet.
UA_LIST=/etc/nginx/paperflow/old-user-agents.conf
FONT_GATE="$AUTH_DIR/font-gate.inc"
: > "$FONT_GATE"

if [ -r "$UA_LIST" ]; then
    # Patterns containing a double quote are dropped: it would close the
    # nginx string early and stop nginx from starting.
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
