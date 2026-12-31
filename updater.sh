#!/bin/sh
# Апдейтер-sidecar: применяет ручные запросы обновления с веб-морды (файл
# запроса на общем томе) и, если автообновление включено в конфиге службы,
# периодически проверяет GHCR и обновляет основной контейнер (pull + recreate
# через compose), с проверкой здоровья и откатом при неудаче.
set -eu

IMAGE="${GHCR_IMAGE:-ghcr.io/OWNER/clonesvc}"
REPO="${IMAGE#ghcr.io/}"
INTERVAL="${UPDATE_INTERVAL:-3600}"
COMPOSE="/compose/docker-compose.yml"
DATA="/data"
REQ="$DATA/update_request.json"
CFG="$DATA/config.json"

latest_tag() {
    tok=$(curl -fsS "https://ghcr.io/token?scope=repository:${REPO}:pull" | jq -r .token)
    curl -fsS -H "Authorization: Bearer $tok" \
        "https://ghcr.io/v2/${REPO}/tags/list" \
        | jq -r '.tags[] | select(test("^[0-9]+\\.[0-9]+\\.[0-9]+$"))' | sort -V | tail -1
}

# running version from the service itself, not the image tag ("latest")
cur_version() {
    curl -fsS http://localhost:3000/health 2>/dev/null | jq -r .version 2>/dev/null || echo ""
}

auto_enabled() {
    [ ! -f "$CFG" ] && return 0
    grep -Eq '"auto_update"[[:space:]]*:[[:space:]]*true' "$CFG"
}

apply_update() {
    tag="$1"
    cur=$(cur_version)
    echo "update: ${cur:-none} -> $tag"
    if docker pull "${IMAGE}:${tag}"; then
        export CLONESVC_TAG="$tag"
        # -p clonesvc: same compose project as the host, so the named volume
        # (clonesvc-data) and the container name match the host deployment.
        docker compose -p clonesvc -f "$COMPOSE" up -d clonesvc || true
        sleep 15
        if curl -fsS http://localhost:3000/health >/dev/null 2>&1; then
            echo "ok: updated to $tag"
        else
            echo "health failed; rolling back to ${cur:-$tag}"
            export CLONESVC_TAG="${cur:-$tag}"
            docker compose -p clonesvc -f "$COMPOSE" up -d clonesvc || true
        fi
    else
        echo "pull failed; will retry next interval"
    fi
}

last_check=0
while true; do
    now=$(date +%s)
    if [ -f "$REQ" ]; then
        tag=$(jq -r '.tag // ""' "$REQ" 2>/dev/null || echo "")
        [ -n "$tag" ] || tag=$(latest_tag 2>/dev/null || echo "")
        if [ -n "$tag" ]; then apply_update "$tag"; fi
        rm -f "$REQ"
    fi
    if [ $((now - last_check)) -ge "$INTERVAL" ]; then
        last_check=$now
        if auto_enabled; then
            latest=$(latest_tag 2>/dev/null || echo "")
            cur=$(cur_version)
            echo "check: current=${cur:-none} latest=${latest:-none}"
            if [ -n "$latest" ] && [ "$latest" != "$cur" ]; then
                apply_update "$latest"
            fi
        fi
    fi
    sleep 10
done