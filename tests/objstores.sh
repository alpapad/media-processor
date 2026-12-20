#!/bin/sh
# Test object stores for tests/media_run.py: MinIO (S3, checks signatures) and fake-gcs-server (GCS, does not check
# signatures), both with TLS from a throwaway CA, on the docker network mmp-objtest.
#
#   tests/objstores.sh up <folder>     # makes <folder>/ca.crt and the server certificates, starts both, makes the buckets
#   tests/objstores.sh down            # stops both and removes the network
#
# Ports on the host: MinIO 127.0.0.1:19000, GCS 127.0.0.1:19443. Inside the network: https://minio:9000 and
# https://storage.googleapis.com (an alias of the GCS container, so signed URLs have the real host name).
set -eu
NET=mmp-objtest

case "${1:-}" in
down)
  docker stop mmp-minio mmp-gcs >/dev/null 2>&1 || true
  docker network rm "$NET" >/dev/null 2>&1 || true
  echo "stopped"
  exit 0 ;;
up) ;;
*) echo "usage: $0 up <folder> | down" >&2; exit 2 ;;
esac

D=$(realpath "${2:?folder for the certificates}")
mkdir -p "$D/minio" "$D/gcs-data/mmp-test"
cd "$D"
if [ ! -f ca.crt ]; then
  openssl req -x509 -newkey rsa:2048 -nodes -days 30 -subj "/CN=mmp test CA" -keyout ca.key -out ca.crt 2>/dev/null
  cat > san.cnf <<'EOF'
[req]
distinguished_name=dn
[dn]
[ext]
subjectAltName=DNS:minio,DNS:gcs,DNS:storage.googleapis.com,DNS:localhost,IP:127.0.0.1
basicConstraints=CA:FALSE
keyUsage=digitalSignature,keyEncipherment
extendedKeyUsage=serverAuth
EOF
  openssl req -newkey rsa:2048 -nodes -subj "/CN=mmp test stores" -keyout server.key -out server.csr -config san.cnf 2>/dev/null
  openssl x509 -req -in server.csr -CA ca.crt -CAkey ca.key -CAcreateserial -days 30 -extfile san.cnf -extensions ext \
    -out server.crt 2>/dev/null
  cp server.crt minio/public.crt
  cp server.key minio/private.key
  chmod 644 server.key minio/private.key   # read by the containers' own users; a throwaway key
fi

docker network inspect "$NET" >/dev/null 2>&1 || docker network create "$NET" >/dev/null
docker run -d --rm --name mmp-minio --network "$NET" --network-alias minio -p 127.0.0.1:19000:9000 \
  --security-opt label=disable -v "$D/minio:/certs:ro" \
  -e MINIO_ROOT_USER=mmptest -e MINIO_ROOT_PASSWORD=mmptest-secret-123 -e MINIO_SITE_REGION=ed-1 \
  cgr.dev/chainguard/minio:latest server /data --address :9000 --certs-dir /certs >/dev/null
# The folder mmp-test in -data makes the bucket.
docker run -d --rm --name mmp-gcs --network "$NET" --network-alias gcs --network-alias storage.googleapis.com \
  -p 127.0.0.1:19443:443 --security-opt label=disable -v "$D:/certs:ro" -v "$D/gcs-data:/data:ro" \
  fsouza/fake-gcs-server:1.56.1 -scheme https -port 443 -cert-location /certs/server.crt \
  -private-key-location /certs/server.key -external-url https://storage.googleapis.com \
  -public-host storage.googleapis.com -backend memory -data /data >/dev/null

for _ in $(seq 50); do
  curl -sf --cacert ca.crt https://127.0.0.1:19000/minio/health/live >/dev/null && break
  sleep 0.2
done
python3 -I - "$D/ca.crt" <<'EOF'
import sys, boto3
from botocore.config import Config
c = boto3.client("s3", endpoint_url="https://localhost:19000", aws_access_key_id="mmptest",
                 aws_secret_access_key="mmptest-secret-123", region_name="ed-1", verify=sys.argv[1],
                 config=Config(signature_version="s3v4", s3={"addressing_style": "path"}))
if "mmp-test" not in [b["Name"] for b in c.list_buckets()["Buckets"]]:
    c.create_bucket(Bucket="mmp-test")
EOF
for _ in $(seq 50); do
  curl -sf --cacert ca.crt --resolve storage.googleapis.com:19443:127.0.0.1 \
    https://storage.googleapis.com:19443/storage/v1/b/mmp-test >/dev/null && break
  sleep 0.2
done
echo "MinIO on 127.0.0.1:19000 and fake GCS on 127.0.0.1:19443 (network $NET); CA: $D/ca.crt"
