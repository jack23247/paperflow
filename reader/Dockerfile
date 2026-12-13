# Paperflow — e-ink reader (zero-JS static site, read-only)
#
# Serves the built site (static/book) with nginx. The compose service runs
# with a read-only root filesystem, so the entrypoint writes its generated
# auth files to /var/run (a tmpfs) — nothing here needs runtime writes
# outside of that. The content is volume-mounted at /static/book at
# runtime (see docker-compose.yml), so only the site config is baked in.
FROM nginx:alpine

# htpasswd (from apache2-utils) generates the optional basic-auth user file
# at container start (see entrypoint.sh); MD5-crypt output is a format
# nginx's auth_basic accepts.
RUN apk add --no-cache apache2-utils

# Drop the stock port-80 site so the reader site (port 8080) is the only
# server block.
RUN rm /etc/nginx/conf.d/default.conf
COPY reader/nginx/reader.conf /etc/nginx/conf.d/reader.conf
COPY reader/nginx/entrypoint.sh /entrypoint.sh

# The user-agent list that withholds the vendored fonts from old browsers.
# Baked in as the default and bind-mounted over by docker-compose, so an
# operator can retune it without a rebuild (see entrypoint.sh).
COPY reader/nginx/old-user-agents.conf /etc/nginx/paperflow/old-user-agents.conf

# The entrypoint materializes the optional basic-auth snippet
# (MANAGE_USER/MANAGE_PASSWORD) under /var/run/paperflow and starts nginx
# in the foreground. CMD [] clears the image's inherited CMD (nginx's own
# start command), which would otherwise be appended to the sh invocation.
ENTRYPOINT ["sh", "/entrypoint.sh"]
CMD []

EXPOSE 8080
