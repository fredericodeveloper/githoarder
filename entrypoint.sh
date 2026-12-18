#!/bin/sh
# Bind mounts created by docker compose are root-owned; fix ownership once,
# then drop to the unprivileged githoarder user before serving.
set -e

if [ "$(id -u)" -eq 0 ]; then
    chown -R githoarder:githoarder /data /backups
    exec setpriv \
        --reuid "$(id -u githoarder)" \
        --regid "$(id -g githoarder)" \
        --clear-groups \
        -- githoarder "$@"
fi

exec githoarder "$@"