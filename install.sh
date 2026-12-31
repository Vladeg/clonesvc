#!/bin/sh
# Автоматическая установка clonesvc на TrueNAS.
#
#   curl -fsSL -o /tmp/install.sh https://raw.githubusercontent.com/Vladeg/clonesvc/main/install.sh
#   sudo sh /tmp/install.sh
#
# Схема:
#  - data-root Docker = /mnt/.ix-apps/docker (датасет Apps Games/ix-apps/docker);
#  - датасет монтируется, Docker использует его как data-root, данные Docker внутри датасета;
#  - данные Docker и датасеты Apps — один путь, датасет СМОНТИРОВАН, поэтому Docker
#    видит свои данные в датасете (конфликта нет, пока датасет смонтирован).
set -eu

SOURCE_ZVOL="${SOURCE_ZVOL:-Games/zvolnew}"
INTERVAL_MINUTES="${INTERVAL_MINUTES:-360}"
CLEANUP_ENABLED="${CLEANUP_ENABLED:-true}"
DIR="${CLONESVC_DIR:-/mnt/Games/clonesvc}"

# --- API-ключ: env > существующий .env > запрос ---
# Ключ НЕ нужно вводить повторно: если .env уже есть, берём оттуда.
API_KEY="${TRUENAS_API_KEY:-}"
if [ -z "$API_KEY" ] && [ -f "$DIR/.env" ]; then
    API_KEY=$(grep '^TRUENAS_API_KEY=' "$DIR/.env" | head -1 | cut -d= -f2-)
fi
if [ -z "$API_KEY" ]; then
    printf "TrueNAS API key: "
    read API_KEY < /dev/tty 2>/dev/null || read API_KEY
fi
[ -n "$API_KEY" ] || { echo "API key пустой"; exit 1; }

echo "=== clonesvc install ==="

# --- смонтировать датасеты Apps (включая docker = data-root Docker) ---
for d in Games/ix-apps Games/ix-apps/app_configs Games/ix-apps/app_mounts Games/ix-apps/docker Games/ix-apps/truenas_catalog; do
    zfs mount "$d" 2>/dev/null || true
done

# --- data-root Docker = /mnt/.ix-apps/docker ---
mkdir -p /etc/docker
cat > /etc/docker/daemon.json <<'EOF'
{
  "data-root": "/mnt/.ix-apps/docker",
  "exec-opts": ["native.cgroupdriver=cgroupfs"],
  "iptables": true,
  "ipv6": true,
  "default-network-opts": {"bridge": {"com.docker.network.enable_ipv6": "true"}},
  "storage-driver": "overlay2",
  "fixed-cidr-v6": "fdd0::/64",
  "default-address-pools": [{"base": "172.17.0.0/12", "size": 24}, {"base": "fdd0::/48", "size": 64}],
  "registry-mirrors": [],
  "insecure-registries": []
}
EOF

# --- включить и запустить Docker ---
systemctl enable --now docker docker.socket 2>/dev/null || systemctl enable --now docker
sleep 4
systemctl is-active --quiet docker || { echo "Docker не поднялся"; journalctl -xeu docker.service --no-pager | tail -20; exit 1; }

# --- развернуть clonesvc ---
mkdir -p "$DIR"
cd "$DIR"

cat > docker-compose.yml <<'YML'
services:
  clonesvc:
    image: ghcr.io/vladeg/clonesvc:${CLONESVC_TAG:-latest}
    container_name: clonesvc
    network_mode: host
    environment:
      TRUENAS_HOST: http://localhost
      TRUENAS_API_KEY: ${TRUENAS_API_KEY}
      SOURCE_ZVOL: ${SOURCE_ZVOL:-Games/zvolnew}
      INTERVAL_MINUTES: ${INTERVAL_MINUTES:-360}
      CLEANUP_ENABLED: ${CLEANUP_ENABLED:-true}
    volumes:
      - clonesvc-data:/app/data
    restart: unless-stopped
  clonesvc-updater:
    image: ghcr.io/vladeg/clonesvc-updater:latest
    container_name: clonesvc-updater
    network_mode: host
    environment:
      GHCR_IMAGE: ${GHCR_IMAGE:-ghcr.io/vladeg/clonesvc}
      UPDATE_INTERVAL: ${UPDATE_INTERVAL:-86400}
    volumes:
      - /var/run/docker.sock:/var/run/docker.sock
      - ./docker-compose.yml:/compose/docker-compose.yml:ro
      - ./.env:/compose/.env:ro
      - clonesvc-data:/data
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