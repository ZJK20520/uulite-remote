#!/usr/bin/env bash
# UU Lite v3 纯 Rust 服务端一键部署脚本（Linux VPS：uu-relay-server + EasyTier 中继节点）
# 用法（在 Linux 服务器以 root 运行）：
#   bash deploy_server.sh <room> <room_secret> <public_ip>
#
# 可选环境变量：
#   UU_RELEASE_REPO="owner/repo"   # 若未手动放置二进制，自动从 GitHub Releases 下载预编译包
#   CENTER_PORT=8090               # 信令服端口（默认 8090）
#   ET_PORT=11010                  # EasyTier 打洞/中继端口（默认 11010）
#   UU_VPN_PREFIX=10.144.30        # EasyTier 虚拟网段前缀
#   UU_ALLOW_RELAY=true            # true=P2P优先+中继兜底；false=纯P2P禁止服务器中继流量
set -euo pipefail

ROOM="${1:?用法: bash deploy_server.sh <room> <room_secret> <public_ip>}"
SECRET="${2:?用法: bash deploy_server.sh <room> <room_secret> <public_ip>}"
PUBIP="${3:?用法: bash deploy_server.sh <room> <room_secret> <public_ip>}"

ET_VER="v2.6.4"
ET_DIR="/opt/uulite/easytier"
APP_DIR="/opt/uulite"
ENV_FILE="/etc/uulite/server.env"
SVC_USER="uulite"
CENTER_PORT="${CENTER_PORT:-8090}"
ET_PORT="${ET_PORT:-11010}"
VPN_PREFIX="${UU_VPN_PREFIX:-10.144.30}"
ALLOW_RELAY="${UU_ALLOW_RELAY:-true}"
RELEASE_REPO="${UU_RELEASE_REPO:-ZJK20520/uulite-remote}"

ARCH_RAW="$(uname -m)"
case "$ARCH_RAW" in
  x86_64|amd64)  ARCH="x86_64" ;;
  aarch64|arm64) ARCH="aarch64" ;;
  *) echo "!! 不支持的 CPU 架构: $ARCH_RAW" >&2; exit 1 ;;
esac

echo "==> UU Lite v3 服务端部署: room=$ROOM public=$PUBIP arch=$ARCH"

# 1. 创建系统用户与目录
id -u "$SVC_USER" >/dev/null 2>&1 || useradd -r -s /usr/sbin/nologin "$SVC_USER"
mkdir -p "$ET_DIR" "$APP_DIR/bin" /etc/uulite

# 2. 写入独立密钥环境文件（chmod 600，避免 ps aux 暴露命令行明文密钥）
cat >"$ENV_FILE" <<EOF
UU_ADDR=0.0.0.0:${CENTER_PORT}
UU_ROOM=${ROOM}
UU_SECRET=${SECRET}
UU_ET_PEER=tcp://${PUBIP}:${ET_PORT}
UU_VPN_PREFIX=${VPN_PREFIX}
UU_ALLOW_RELAY=${ALLOW_RELAY}
EOF
chown root:"$SVC_USER" "$ENV_FILE"
chmod 640 "$ENV_FILE"

# 3. 安装 EasyTier 中继节点二进制
if [ ! -x "$ET_DIR/easytier-core" ]; then
  echo "==> 下载 EasyTier ${ET_VER} (${ARCH})..."
  tmp=$(mktemp -d)
  for url in \
    "https://github.com/EasyTier/EasyTier/releases/download/${ET_VER}/easytier-linux-${ARCH}-${ET_VER}.zip" \
    "https://ghproxy.net/https://github.com/EasyTier/EasyTier/releases/download/${ET_VER}/easytier-linux-${ARCH}-${ET_VER}.zip"; do
    if curl -fsSL --connect-timeout 10 --max-time 300 -o "$tmp/et.zip" "$url"; then break; fi
  done
  (command -v unzip >/dev/null || (apt-get update -y >/dev/null && apt-get install -y unzip >/dev/null))
  unzip -oq "$tmp/et.zip" -d "$tmp/x"
  find "$tmp/x" -name easytier-core -type f -exec install -m0755 {} "$ET_DIR/easytier-core" \;
  find "$tmp/x" -name easytier-cli  -type f -exec install -m0755 {} "$ET_DIR/easytier-cli"  \;
  rm -rf "$tmp"
fi
"$ET_DIR/easytier-core" --version | head -1

# 4. 准备纯 Rust uu-relay-server 二进制（优先本地已有，其次从 GitHub Releases 自动下载）
if [ ! -x "$APP_DIR/bin/uu-relay-server" ]; then
  if [ -x "./uu-relay-server" ]; then
    install -m0755 ./uu-relay-server "$APP_DIR/bin/uu-relay-server"
  elif [ -n "$RELEASE_REPO" ]; then
    echo "==> 从 GitHub Releases (${RELEASE_REPO}) 下载 uu-relay-server-linux-${ARCH}.tar.gz..."
    tmp=$(mktemp -d)
    curl -fsSL "https://github.com/${RELEASE_REPO}/releases/latest/download/uu-relay-server-linux-${ARCH}.tar.gz" -o "$tmp/srv.tar.gz"
    tar -xzf "$tmp/srv.tar.gz" -C "$tmp"
    install -m0755 "$tmp/uu-relay-server" "$APP_DIR/bin/uu-relay-server"
    rm -rf "$tmp"
  else
    echo "!! 未找到 $APP_DIR/bin/uu-relay-server。" >&2
    echo "   方式 1：从 GitHub Releases 下载 uu-relay-server-linux-${ARCH}.tar.gz 解压放到 $APP_DIR/bin/uu-relay-server" >&2
    echo "   方式 2：指定 UU_RELEASE_REPO=你的用户名/仓库名 重跑本脚本自动下载" >&2
    echo "   方式 3：推荐使用 deploy/docker-compose.yml（docker compose up -d 一键构建并启动）" >&2
    exit 1
  fi
fi

# 5. systemd: EasyTier 节点（UU_ALLOW_RELAY=false 时仅转发打洞控制信令，零视频流量中继）
if [ "${ALLOW_RELAY}" = "false" ] || [ "${ALLOW_RELAY}" = "0" ]; then
  ET_EXEC_ARGS="--network-name uulite-coord --network-secret \${UU_SECRET} --hostname uulite-coord --no-tun true -l ${ET_PORT} --relay-network-whitelist none --relay-all-peer-rpc true --multi-thread true --console-log-level warn"
else
  ET_EXEC_ARGS="--network-name \${UU_ROOM} --network-secret \${UU_SECRET} --hostname uulite-relay --ipv4 ${VPN_PREFIX}.254 --no-tun true -l ${ET_PORT} --relay-network-whitelist \${UU_ROOM} --multi-thread true --console-log-level warn"
fi
cat >/etc/systemd/system/uulite-et.service <<EOF
[Unit]
Description=UU Lite EasyTier P2P/Relay Node
After=network-online.target
Wants=network-online.target

[Service]
User=${SVC_USER}
EnvironmentFile=${ENV_FILE}
ExecStart=${ET_DIR}/easytier-core ${ET_EXEC_ARGS}
Restart=always
RestartSec=3
LimitNOFILE=1048576

[Install]
WantedBy=multi-user.target
EOF

# 6. systemd: 纯 Rust 中心信令服
cat >/etc/systemd/system/uulite-relay.service <<EOF
[Unit]
Description=UU Lite v3 Signaling & Coordination Server
After=network-online.target
Wants=network-online.target

[Service]
User=${SVC_USER}
EnvironmentFile=${ENV_FILE}
ExecStart=${APP_DIR}/bin/uu-relay-server
Restart=always
RestartSec=3

[Install]
WantedBy=multi-user.target
EOF

systemctl daemon-reload
systemctl enable --now uulite-et uulite-relay

# 7. 放行本机防火墙（ufw / firewalld）
if command -v ufw >/dev/null && ufw status | grep -q "Status: active"; then
  ufw allow "${ET_PORT}/tcp" || true
  ufw allow "${ET_PORT}/udp" || true
  ufw allow "${CENTER_PORT}/tcp" || true
fi
if command -v firewall-cmd >/dev/null && firewall-cmd --state 2>/dev/null | grep -q running; then
  firewall-cmd --permanent --add-port="${ET_PORT}/tcp" || true
  firewall-cmd --permanent --add-port="${ET_PORT}/udp" || true
  firewall-cmd --permanent --add-port="${CENTER_PORT}/tcp" || true
  firewall-cmd --reload || true
fi

# 8. 生成客户端一键导入配置文件与 uulite:// 分享码（可直接粘贴进客户端 设置 -> 一键导入配置）
CLIENT_JSON="{\"server\":\"http://${PUBIP}:${CENTER_PORT}\",\"room\":\"${ROOM}\",\"secret\":\"${SECRET}\"}"
printf '%s\n' "$CLIENT_JSON" > /etc/uulite/client-config.json
chmod 600 /etc/uulite/client-config.json
SHARE_B64="$(printf '%s' "$CLIENT_JSON" | base64 -w0 2>/dev/null || printf '%s' "$CLIENT_JSON" | base64 | tr -d '\r\n')"
SHARE_B64="$(printf '%s' "$SHARE_B64" | tr '+/' '-_' | tr -d '=')"

echo
echo "==> 部署完成！"
echo "  中心服地址：http://${PUBIP}:${CENTER_PORT}"
echo "  房间号：${ROOM}"
echo "  EasyTier 节点：${PUBIP}:${ET_PORT} (TCP+UDP)"
echo "  客户端一键导入配置码（复制到客户端 设置 -> 网络与本机 -> 一键导入配置）："
echo "    uulite://${SHARE_B64}"
echo "  客户端 JSON 配置文件已保存：/etc/uulite/client-config.json"
echo "  请确认云厂商安全组已放行 ${CENTER_PORT}/tcp 与 ${ET_PORT}/tcp+udp。"
curl -fsS "http://127.0.0.1:${CENTER_PORT}/health" && echo || true
