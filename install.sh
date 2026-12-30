#!/bin/sh
# Автоматическая установка clonesvc на TrueNAS одной командой.
#
#   curl -fsSL https://raw.githubusercontent.com/Vladeg/clonesvc/main/install.sh | sudo sh
#
# Спросит API-ключ TrueNAS, создаст папку, compose и .env, поднимет контейнеры.
set -e

echo "=== clonesvc install ==="
printf "TrueNAS API key: "
read API_KEY < /dev/tty

DIR="${CLONESVC_DIR:-/mnt/Games/clonesvc}"
mkdir -p "$DIR"
cd "$DIR"

# деплой-compose без build: (образа тянутся из GHCR)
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
SOURCE_ZVOL=${SOURCE_ZVOL:-Games/zvolnew}
INTERVAL_MINUTES=${INTERVAL_MINUTES:-360}
CLEANUP_ENABLED=${CLEANUP_ENABLED:-false}
EOF

docker compose up -d
sleep 3
echo "=== health ==="
curl -s http://localhost:3000/health; echo
echo "=== done. directory: $DIR ==="