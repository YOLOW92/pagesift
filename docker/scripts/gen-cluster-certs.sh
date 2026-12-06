#!/usr/bin/env bash
# 生成 PageSift 跨公网集群所需的自签名 CA 与网关服务端证书（含 DNS + IP SAN），
# 并随机生成工人令牌明文（供写入 worker 环境变量与 gateway [[cluster.workers]]）。
# 用法：bash docker/scripts/gen-cluster-certs.sh <输出目录> <网关公网IP或域名> [额外SAN...]
set -euo pipefail

if [ "$#" -lt 2 ]; then
    echo "用法: $0 <out_dir> <gateway_ip_or_dns> [extra_san ...]" >&2
    exit 2
fi

OUT_DIR="$1"
PRIMARY_HOST="$2"
shift 2

mkdir -p "$OUT_DIR"
umask 077

# 1. 集群 CA
openssl genrsa -out "$OUT_DIR/ca.key" 4096 >/dev/null 2>&1
openssl req -x509 -new -nodes -key "$OUT_DIR/ca.key" -sha256 -days 3650 \
    -subj "/CN=pagesift-cluster-ca" \
    -out "$OUT_DIR/ca.pem" >/dev/null 2>&1

# 2. 网关证书（支持 IPv4 / DNS SAN，适配 edge-ipv4-node IPv4-only 与 remote GPU node / NAT-behind worker）
SAN_LIST=("DNS:gateway" "DNS:localhost" "IP:127.0.0.1")
for host in "$PRIMARY_HOST" "$@"; do
    if [[ "$host" =~ ^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$ ]] || [[ "$host" == *:* ]]; then
        SAN_LIST+=("IP:$host")
    else
        SAN_LIST+=("DNS:$host")
    fi
done
SAN_JOINED="$(IFS=,; echo "${SAN_LIST[*]}")"

cat > "$OUT_DIR/gateway-ext.cnf" <<EOF
basicConstraints=CA:FALSE
keyUsage=digitalSignature,keyEncipherment
extendedKeyUsage=serverAuth
subjectAltName=${SAN_JOINED}
EOF

openssl genrsa -out "$OUT_DIR/gateway.key" 2048 >/dev/null 2>&1
openssl req -new -key "$OUT_DIR/gateway.key" -subj "/CN=${PRIMARY_HOST}" -out "$OUT_DIR/gateway.csr" >/dev/null 2>&1
openssl x509 -req -in "$OUT_DIR/gateway.csr" -CA "$OUT_DIR/ca.pem" -CAkey "$OUT_DIR/ca.key" -CAcreateserial \
    -out "$OUT_DIR/gateway.pem" -days 825 -sha256 -extfile "$OUT_DIR/gateway-ext.cnf" >/dev/null 2>&1
rm -f "$OUT_DIR/gateway.csr" "$OUT_DIR/gateway-ext.cnf" "$OUT_DIR/ca.srl"

# 3. 工人令牌明文
if command -v openssl >/dev/null 2>&1; then
    TOKEN="$(openssl rand -hex 32)"
    printf '%s\n' "$TOKEN" > "$OUT_DIR/worker-token.txt"
fi

echo "已生成证书与令牌至: $OUT_DIR"
echo "  CA 证书:     $OUT_DIR/ca.pem"
echo "  网关证书:   $OUT_DIR/gateway.pem"
echo "  网关私钥:   $OUT_DIR/gateway.key"
echo "  工人令牌:   $OUT_DIR/worker-token.txt"
echo ""
echo "提示: 工人侧需设 PAGESIFT_LOG=info 运行 --mode server --role worker，日志中会打印 BLAKE3 token_hash，将其填入 gateway.toml 的 [[cluster.workers]]。"
