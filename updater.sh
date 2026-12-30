#!/bin/sh
# Апдейтер-sidecar: periodically checks GHCR for a newer clonesvc image and
# updates the main container (pull + recreate via compose), with a health gate
# and rollback on failure. Mirrors ClubFoundry's updater sidecar, but the
# update source is GHCR instead of a cloud.
set -eu

IMAGE="${GHCR_IMAGE:-ghcr.io/OWNER/clonesvc}"
REPO="${IMAGE#ghcr.io/}"
INTERVAL="${UPDATE_INTERVAL:-3600}"
COMPOSE="/compose/docker-compose.yml"

latest_tag() {
    tok=$(curl -fsS "https://ghcr.io/token?scope=repository:${REPO}:pull" | jq -r .token)
    curl -fsS -H "Authorization: Bearer $tok" \
        "https://ghcr.io/v2/${REPO}/tags/list" | jq -r '.tags[]' | sort -V | tail -1
}

while true; do
    latest=$(latest_tag 2>/dev/null || echo "")
    cur=$(docker inspect clonesvc --format '{{.Config.Image}}' 2>/dev/null | sed 's/.*://' || echo "")
    echo "check: current=${cur:-none} latest=${latest:-none}"

    if [ -n "$latest" ] && [ "$latest" != "$cur" ]; then
        echo "update available: ${cur:-none} -> $latest"
        if docker pull "${IMAGE}:${latest}"; then
            export CLONESVC_TAG="$latest"
            docker compose -f "$COMPOSE" up -d clonesvc || true
            sleep 15
            if curl -fsS http://localhost:3000/health >/dev/null 2>&1; then
                echo "ok: updated to $latest"
            else
                echo "health failed; rolling back to ${cur:-latest}"
                export CLONESVC_TAG="${cur:-latest}"
                docker compose -f "$COMPOSE" up -d clonesvc || true
            fi
        else
            echo "pull failed; will retry next interval"
        fi
    fi

    sleep "$INTERVAL"
done