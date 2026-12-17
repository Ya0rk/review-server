#!/usr/bin/env bash
set -euo pipefail
umask 077

if [[ $# != 2 || ! $1 =~ ^[0-9a-fA-F:.]+$ ]]; then
    echo 'Usage: bash deploy/init.sh LISTEN_IP NEW_PRIVATE_DIR' >&2
    exit 2
fi

# Never replace an existing key, token or queue on restart.
template=$(dirname "$(realpath "$0")")/../server.example.toml
mkdir -m 700 -- "$2"
cd -- "$2"
openssl req -new -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 \
    -nodes -days 365 -subj /CN=review-server \
    -addext "subjectAltName=IP:$1" -addext 'basicConstraints=critical,CA:FALSE' \
    -addext 'extendedKeyUsage=serverAuth' -keyout server.key -out server.crt
openssl rand -hex -out bearer 32
ip=$1
if [[ $ip == *:* ]]; then ip="[$ip]"; fi
sed "s/10.0.0.12:18443/$ip:18443/" "$template" > server.toml
openssl x509 -in server.crt -noout -enddate -fingerprint -sha256
echo 'Edit model and [repositories] in server.toml.'
echo 'Transfer only server.crt and bearer to the bot host.'
