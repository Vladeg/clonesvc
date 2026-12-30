#!/bin/sh
# Автоматическая установка clonesvc на TrueNAS.
#
#   curl -fsSL -o /tmp/install.sh https://raw.githubusercontent.com/Vladeg/clonesvc/main/install.sh
#   sudo sh /tmp/install.sh
#
# (скачать и запустить как файл — так stdin=терминал и запрос ключа работает)
#
# Что делает:
#  - просит API-ключ TrueNAS (или берёт из TRUENAS_API_KEY);
#  - создаёт ОТДЕЛЬНЫЙ датасет Games/docker под данные Docker (data-root не
#    пересекается с датасетами Apps -> нет конфликта, как было в первый раз);
#  - прописывает data-root Docker на этот датасет;
#  - монтирует датасеты Apps (для веб-морды);
#  - включает и запускает Docker;
#  - разворачивает clonesvc (compose + .env) и поднимает контейнеры;
#  - проверяет health.
set -eu

# --- API-ключ: из env или запрос ---
if [ -z "${TRUENAS_API_KEY:-}" ]; then
    printf "TrueNAS API key: "
    read API_KEY < /dev/tty 2>/dev/null || read API_KEY
else
    API_KEY="$TRUENAS_API_KEY"
fi
[ -n "$API_KEY" ] || { echo "API key пустой"; exit 1; }

SOURCE_ZVOL="${SOURCE_ZVOL:-Games/zvolnew}"
INTERVAL_MINUTES="${INTERVAL_MINUTES:-360}"
CLEANUP_ENABLED="${CLEANUP_ENABLED:-false}"
DIR="${CLONESVC_DIR:-/mnt/Games/clonesvc}"

echo "=== clonesvc install ==="

# --- отдельный датасет под данные Docker (не пересекается с Apps) ---
if ! zfs list Games/docker >/dev/null 2>&1; then
    zfs create -p Games/docker
fi
zfs set canmount=on Games/docker 2>/dev/null || true
zfs mount Games/docker 2>/dev/null || true
mkdir -p /mnt/Games/docker

# --- data-root Docker на отдельный датасет ---
mkdir -p /etc/docker
cat > /etc/docker/daemon.json <<EOF
{
  "data-root": "/mnt/Games/docker",
  "exec-opts": ["native.cgroupdriver=cgroupfs"],
  "iptables": true,
  "ipv6": true,
  "storage-driver": "overlay2",
  "default-address-pools": [{"base": "172.17.0.0/12", "size": 24}]
}
EOF

# --- смонтировать датасеты Apps (для веб-морды, best-effort) ---
for d in Games/ix-apps Games/ix-apps/app_configs Games/ix-apps/app_mounts Games/ix-apps/truenas_catalog; do
    zfs mount "$d" 2>/dev/null || true
done

# --- включить и запустить Docker ---
systemctl enable --now docker docker.socket 2>/dev/null || systemctl enable --now docker
sleep 3
systemctl is-active --quiet docker || { echo "Docker не поднялся"; journalctl -xeu docker.service --no-pager | tail -20; exit 1; }

# --- развернуть clonesvc ---
mkdir -p "$DIR"
cd "$DIR"

cat > docker-compose.yml <<'YML'
services:
  clonesvc:
    image: ghcr.io/vladeg/clonesvc:latest
    ports:
      - "3000:3000"
    environment:
      TRUENAS_HOST: ${TRUENAS_HOST:-http://localhost}
      TRUENAS_API_KEY: ${TRUENAS_API_KEY}
      SOURCE_ZVOL: ${SOURCE_ZVOL:-Games/zvolnew}
      INTERVAL_MINUTES: ${INTERVAL_MINUTES:-360}
      CLEANUP_ENABLED: ${CLEANUP_ENABLED:-false}
    volumes:
      - clonesvc-data:/app/data
    restart: unless-stopped
  clonesvc-updater:
    image: ghcr.io/vladeg/clonesvc-updater:latest
    environment:
      GHCR_IMAGE: ${GHCR_IMAGE:-ghcr.io/vladeg/clonesvc}
      UPDATE_INTERVAL: ${UPDATE_INTERVAL:-3600}
    volumes:
      - /var/run/docker.sock:/var/run/docker.sock
      - ./docker-compose.yml:/compose/docker-compose.yml:ro
      - ./.env:/compose/.env:ro
    restart: unless-stopped
volumes:
  clonesvc-data:
YML

cat > .env <<EOF
TRUENAS_HOST=http://localhost
TRUENAS_API_KEY=$API_KEY
SOURCE_ZVOL=$SOURCE_ZVOL
INTERVAL_MINUTES=$INTERVAL_MINUTES
CLEANUP_ENABLED=$CLEANUP_ENABLED
EOF

docker compose pull
docker compose up -d
sleep 8

echo "=== health ==="
curl -s http://localhost:3000/health; echo
echo "=== docker ps ==="
docker ps --format 'table {{.Names}}\t{{.Status}}'
echo "=== done. directory: $DIR ==="