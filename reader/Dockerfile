# Paperflow reader — nginx serving the built site. The content is
# volume-mounted at /static/book at runtime (see docker-compose.yml), so
# only the site config is baked in; the compose service runs with a
# read-only root filesystem.
FROM nginx:alpine

# apache2-utils provides htpasswd, used by entrypoint.sh at container start.
RUN apk add --no-cache apache2-utils

# Drop the stock port-80 site so the 8080 reader is the only server block.
RUN rm /etc/nginx/conf.d/default.conf
COPY reader/nginx/reader.conf /etc/nginx/conf.d/reader.conf
COPY reader/nginx/entrypoint.sh /entrypoint.sh

# Font user-agent gate: baked in as the default, bind-mounted over by
# docker-compose (see entrypoint.sh).
COPY reader/nginx/old-user-agents.conf /etc/nginx/paperflow/old-user-agents.conf

# CMD [] clears the image's inherited nginx CMD, which would otherwise be
# appended to the entrypoint's sh invocation.
ENTRYPOINT ["sh", "/entrypoint.sh"]
CMD []

EXPOSE 8080
