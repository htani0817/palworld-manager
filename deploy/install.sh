#!/usr/bin/env bash
# palworld-manager の導入・更新（Ubuntu Server 26.04 LTS）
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
#   PM_GAME_PORT  ゲームのポート（既定: 8211、ufw で開ける）
#   PM_NO_FIREWALL=1  ufw を触らない
set -euo pipefail

HTTP_PORT="${PM_HTTP_PORT:-8080}"
GAME_PORT="${PM_GAME_PORT:-8211}"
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
    case "${ID:-} ${ID_LIKE:-}" in
        ubuntu*|*ubuntu*) ;;
        *) warn "Ubuntu 以外（${PRETTY_NAME:-不明}）です。動かない可能性があります" ;;
    esac
    case "${VERSION_ID:-}" in
        26.04*) ;;
        *) warn "Ubuntu Server 26.04 LTS 向けです（いまは ${PRETTY_NAME:-不明}）" ;;
    esac
fi
command -v apt-get >/dev/null 2>&1 || die "apt-get が見つかりません（Ubuntu で実行してください）"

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
# lib32gcc-s1・lib32stdc++6 は steamcmd（32 ビット）用。i386 のアーキテクチャを足さなくても入る。
# polkitd は palworld ユーザーに palworld.service の操作を許すために使う（最小構成では入っていないことがある）
PKGS=(nginx lib32gcc-s1 lib32stdc++6 polkitd curl ca-certificates tar)
# 対話の確認（needrestart のサービス再起動の確認など）で止まらないようにする
export DEBIAN_FRONTEND=noninteractive NEEDRESTART_MODE=a
apt-get update
apt-get install -y --no-install-recommends "${PKGS[@]}" \
    || die "パッケージを入れられません（apt-get install ${PKGS[*]}）"

# ---- ユーザーとフォルダ ----

if ! id "$PM_USER" >/dev/null 2>&1; then
    info "ユーザー $PM_USER を作っています"
    useradd --system --user-group --home-dir "$PM_HOME" --create-home --shell /usr/sbin/nologin "$PM_USER"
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
# 配布物に無いマップ画像・構成図（assets/）は、前回の画面から引き継ぐ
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

# Ubuntu の nginx.conf は conf.d/*.conf を読む。既定のサイト（sites-enabled/default、:80）はそのまま残す
install -d -m 0755 /etc/nginx/conf.d
sed "s/listen 8080;/listen ${HTTP_PORT};/; s/listen \[::\]:8080;/listen [::]:${HTTP_PORT};/" \
    "$HERE/nginx/palworld-manager.conf" > /etc/nginx/conf.d/palworld-manager.conf
chmod 0644 /etc/nginx/conf.d/palworld-manager.conf

# ---- ufw ----

if [ "${PM_NO_FIREWALL:-0}" != "1" ] && command -v ufw >/dev/null 2>&1 \
    && ufw status 2>/dev/null | grep -q '^Status: active'; then
    info "ufw でポートを開けています（${GAME_PORT}/udp・${HTTP_PORT}/tcp）"
    ufw allow "${GAME_PORT}/udp" comment 'Palworld' >/dev/null
    ufw allow "${HTTP_PORT}/tcp" comment 'palworld-manager' >/dev/null
fi

# ---- 起動 ----

info "サービスを起動しています"
nginx -t
systemctl daemon-reload
# polkit は rules.d の変更を自動で読み直す。入れたばかりのときは動いていないことがあるので起動しておく
systemctl start polkit.service >/dev/null 2>&1 || true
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
