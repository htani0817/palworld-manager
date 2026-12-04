#!/usr/bin/env bash
# palworld-manager の導入・更新（RHEL 9 系: RHEL / AlmaLinux / Rocky Linux）
#
# 使い方（root で実行）:
#   sudo ./deploy/install.sh
#
# 何度実行してもよい。2 回目以降はプログラムと画面だけ入れ替え、設定とデータは残す。
# Palworld 本体は入れない。本体の導入は、管理画面の初期設定から manager が行う。
#
# 環境変数で変えられるもの:
#   PM_BIN        manager の実行ファイル（既定: 同梱の palworld-manager）
#   PM_HTTP_PORT  画面のポート（既定: 8080）
#   PM_GAME_PORT  ゲームのポート（既定: 8211、firewalld で開ける）
#   PM_NO_FIREWALL=1  firewalld を触らない
set -euo pipefail

HTTP_PORT="${PM_HTTP_PORT:-8080}"
GAME_PORT="${PM_GAME_PORT:-8211}"
API_PORT=18080
PM_USER=palworld
PM_HOME=/opt/palworld
DATA_DIR=/var/lib/palworld-manager
WWW_DIR=/usr/share/palworld-manager/www

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"

info() { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33m警告:\033[0m %s\n' "$*" >&2; }
die() { printf '\033[1;31mエラー:\033[0m %s\n' "$*" >&2; exit 1; }

# ---- 前提の確認 ----

[ "$(id -u)" -eq 0 ] || die "root で実行してください（sudo ./deploy/install.sh）"
[ "$(uname -m)" = "x86_64" ] || die "Palworld 専用サーバーは x86_64 だけに対応しています"

if [ -r /etc/os-release ]; then
    # shellcheck disable=SC1091
    . /etc/os-release
    case "${ID_LIKE:-} ${ID:-}" in
        *rhel*|*fedora*|*centos*) ;;
        *) warn "RHEL 9 系以外（${PRETTY_NAME:-不明}）です。動かない可能性があります" ;;
    esac
    case "${VERSION_ID:-}" in
        9*) ;;
        *) warn "RHEL 9 系向けです（いまは ${PRETTY_NAME:-不明}）" ;;
    esac
fi

case "$HTTP_PORT$GAME_PORT" in
    *[!0-9]*) die "PM_HTTP_PORT と PM_GAME_PORT は数字で指定してください" ;;
esac

BIN="${PM_BIN:-}"
if [ -z "$BIN" ]; then
    for c in "$ROOT/palworld-manager" "$ROOT/manager/target/x86_64-unknown-linux-musl/release/palworld-manager" "$ROOT/manager/target/release/palworld-manager"; do
        if [ -f "$c" ]; then BIN="$c"; break; fi
    done
fi
[ -n "$BIN" ] && [ -f "$BIN" ] || die "palworld-manager の実行ファイルが見つかりません（PM_BIN で指定できます）"
[ -f "$ROOT/frontend/index.html" ] || die "画面のファイル（frontend/index.html）が見つかりません"

# ---- パッケージ ----

info "必要なパッケージを入れています"
PKGS=(nginx glibc.i686 libstdc++.i686 policycoreutils-python-utils)
# RHEL 9 は curl-minimal が入っているので、curl が無いときだけ入れる
command -v curl >/dev/null 2>&1 || PKGS+=(curl)
command -v tar >/dev/null 2>&1 || PKGS+=(tar)
dnf install -y "${PKGS[@]}"

# ---- ユーザーとフォルダ ----

if ! id "$PM_USER" >/dev/null 2>&1; then
    info "ユーザー $PM_USER を作っています"
    useradd --system --home-dir "$PM_HOME" --create-home --shell /sbin/nologin "$PM_USER"
fi
install -d -o "$PM_USER" -g "$PM_USER" -m 0750 "$PM_HOME"
install -d -o "$PM_USER" -g "$PM_USER" -m 0750 "$DATA_DIR"

# ---- プログラムと画面 ----

info "manager と画面を配置しています"
install -m 0755 "$BIN" /usr/bin/palworld-manager.new
mv -f /usr/bin/palworld-manager.new /usr/bin/palworld-manager

install -d -m 0755 "$(dirname "$WWW_DIR")"
STAGE="$(mktemp -d "$(dirname "$WWW_DIR")/.www-XXXXXX")"
cp -a "$ROOT/frontend/." "$STAGE/"
rm -rf "$STAGE/tests"
# 配布物に無いマップ画像（assets/）は、前回の画面から引き継ぐ
if [ ! -d "$STAGE/assets" ] && [ -d "$WWW_DIR/assets" ]; then
    cp -a "$WWW_DIR/assets" "$STAGE/assets"
fi
find "$STAGE" -type d -exec chmod 0755 {} +
find "$STAGE" -type f -exec chmod 0644 {} +
rm -rf "$WWW_DIR.old"
[ -d "$WWW_DIR" ] && mv "$WWW_DIR" "$WWW_DIR.old"
mv "$STAGE" "$WWW_DIR"
rm -rf "$WWW_DIR.old"

# ---- systemd・polkit・nginx ----

info "サービスを登録しています"
install -m 0644 "$HERE/systemd/palworld-manager.service" /etc/systemd/system/palworld-manager.service
install -m 0644 "$HERE/systemd/palworld.service" /etc/systemd/system/palworld.service
install -d -m 0755 /etc/polkit-1/rules.d
install -m 0644 "$HERE/polkit/50-palworld-manager.rules" /etc/polkit-1/rules.d/50-palworld-manager.rules

sed "s/listen 8080;/listen ${HTTP_PORT};/; s/listen \[::\]:8080;/listen [::]:${HTTP_PORT};/" \
    "$HERE/nginx/palworld-manager.conf" > /etc/nginx/conf.d/palworld-manager.conf
chmod 0644 /etc/nginx/conf.d/palworld-manager.conf

# ---- SELinux ----

if command -v selinuxenabled >/dev/null 2>&1 && selinuxenabled; then
    info "SELinux の許可を設定しています"
    for p in "$HTTP_PORT" "$API_PORT"; do
        semanage port -a -t http_port_t -p tcp "$p" 2>/dev/null \
            || semanage port -m -t http_port_t -p tcp "$p"
    done
    # nginx から manager への中継を許す（ポートのラベルだけでは 502 になる）
    semodule -i "$HERE/selinux/palworld_manager.cil" \
        || die "SELinux のポリシーを入れられません（semodule -i deploy/selinux/palworld_manager.cil）"
    semanage fcontext -a -t httpd_sys_content_t "${WWW_DIR}(/.*)?" 2>/dev/null \
        || semanage fcontext -m -t httpd_sys_content_t "${WWW_DIR}(/.*)?"
    restorecon -R "$WWW_DIR"
    restorecon /usr/bin/palworld-manager /etc/nginx/conf.d/palworld-manager.conf \
        /etc/systemd/system/palworld-manager.service /etc/systemd/system/palworld.service \
        /etc/polkit-1/rules.d/50-palworld-manager.rules
fi

# ---- firewalld ----

if [ "${PM_NO_FIREWALL:-0}" != "1" ] && systemctl is-active --quiet firewalld; then
    info "firewalld でポートを開けています（${GAME_PORT}/udp・${HTTP_PORT}/tcp）"
    firewall-cmd --permanent --add-port="${GAME_PORT}/udp" >/dev/null
    firewall-cmd --permanent --add-port="${HTTP_PORT}/tcp" >/dev/null
    firewall-cmd --reload >/dev/null
fi

# ---- 起動 ----

info "サービスを起動しています"
nginx -t
systemctl daemon-reload
# polkit は rules.d の変更を自動で読み直す
systemctl enable palworld.service >/dev/null 2>&1 || true
systemctl enable nginx.service >/dev/null
systemctl restart nginx.service
systemctl enable palworld-manager.service >/dev/null
systemctl restart palworld-manager.service

for _ in $(seq 1 20); do
    systemctl is-active --quiet palworld-manager.service && break
    sleep 0.5
done
systemctl is-active --quiet palworld-manager.service \
    || die "palworld-manager が起動しません。journalctl -u palworld-manager で確かめてください"

HOST_IP="$(hostname -I 2>/dev/null | awk '{print $1}')"
echo
info "導入が終わりました"
echo "  画面: http://${HOST_IP:-<このサーバーのIP>}:${HTTP_PORT}/"
if [ -f "$DATA_DIR/setup-token" ] || ! grep -q '"password_hash": *"[^"]' "$DATA_DIR/config.json" 2>/dev/null; then
    echo "  初期設定トークン: 次のコマンドで表示できます"
    echo "    sudo cat $DATA_DIR/setup-token"
fi
echo
echo "  画面は暗号化されない HTTP です。インターネットに直接公開せず、"
echo "  VPN（Tailscale など）や社内ネットワークから使ってください。"
