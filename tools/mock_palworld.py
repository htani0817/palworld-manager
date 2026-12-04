#!/usr/bin/env python3
"""Palworld 専用サーバーの REST API（/v1/api）を真似る、ローカル確認用のモック。

本体を入れずに manager の画面や API を試すときに使う。標準ライブラリだけで動く。

    python tools/mock_palworld.py --port 8212 --password <AdminPassword>

manager の設定で REST API のポートと AdminPassword をここに合わせる。
"""
import argparse
import base64
import json
import random
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

START = time.time()

# 接続中の扱いにするプレイヤー（userId をキーにする）
PLAYERS = {
    "steam_000000000000001": {"name": "Yuki", "accountName": "yuki", "playerId": "A1", "level": 55},
    "steam_000000000000002": {"name": "Haru", "accountName": "haru", "playerId": "B2", "level": 43},
    "steam_000000000000003": {"name": "Aoi", "accountName": "aoi", "playerId": "C3", "level": 48},
}
BANNED = set()


class Handler(BaseHTTPRequestHandler):
    server_version = "PalworldMock/1.0"
    password = ""

    def log_message(self, fmt, *args):
        print("[mock] " + fmt % args, flush=True)

    def send_json(self, data, status=200):
        body = json.dumps(data, ensure_ascii=False).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def send_text(self, text, status=200):
        body = text.encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "text/plain; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def authorized(self):
        """Basic 認証（ユーザー名 admin）を確かめる"""
        expected = "Basic " + base64.b64encode(f"admin:{self.password}".encode()).decode()
        if self.headers.get("Authorization") == expected:
            return True
        self.send_response(401)
        self.send_header("WWW-Authenticate", 'Basic realm="palworld"')
        self.send_header("Content-Length", "0")
        self.end_headers()
        return False

    def read_body(self):
        length = int(self.headers.get("Content-Length") or 0)
        if not length:
            return {}
        try:
            return json.loads(self.rfile.read(length) or b"{}")
        except json.JSONDecodeError:
            return None

    def route(self):
        path = self.path.split("?", 1)[0]
        if not path.startswith("/v1/api/"):
            return None
        return path[len("/v1/api/"):]

    def do_GET(self):
        name = self.route()
        if name is None:
            return self.send_text("Not Found", 404)
        if not self.authorized():
            return
        if name == "info":
            return self.send_json({
                "version": "v0.6.0.0",
                "servername": "Palworld Mock Server",
                "description": "ローカル確認用のモック",
                "worldguid": "00000000000000000000000000000000",
            })
        if name == "players":
            players = []
            for uid, p in PLAYERS.items():
                players.append({
                    **p,
                    "userId": uid,
                    "ip": "127.0.0.1",
                    "ping": round(random.uniform(10, 60), 1),
                    "location_x": random.uniform(-300000, 300000),
                    "location_y": random.uniform(-300000, 300000),
                    "building_count": random.randint(0, 80),
                })
            return self.send_json({"players": players})
        if name == "settings":
            return self.send_json({
                "Difficulty": "None",
                "DayTimeSpeedRate": 1.0,
                "NightTimeSpeedRate": 1.0,
                "ExpRate": 1.0,
                "ServerPlayerMaxNum": 32,
                "ServerName": "Palworld Mock Server",
                "PublicPort": 8211,
                "RESTAPIEnabled": True,
                "RESTAPIPort": self.server.server_address[1],
            })
        if name == "metrics":
            return self.send_json({
                "serverfps": random.randint(55, 60),
                "currentplayernum": len(PLAYERS),
                "serverframetime": round(random.uniform(15, 18), 2),
                "maxplayernum": 32,
                "uptime": int(time.time() - START),
                "basecampnum": 4,
                "days": 12,
            })
        return self.send_text("Not Found", 404)

    def do_POST(self):
        name = self.route()
        if name is None:
            return self.send_text("Not Found", 404)
        if not self.authorized():
            return
        if self.headers.get("Content-Length") is None:
            # 本物と同じく、Content-Length の無い POST は 411 で断る
            return self.send_text('{"errorCode": "errors.com.epicgames.httpserver.missing_content_length_header", "errorMessage": ""}', 411)
        body = self.read_body()
        if body is None:
            return self.send_text("Bad Request", 400)
        if name == "announce":
            print(f"[mock] お知らせ: {body.get('message', '')}", flush=True)
        elif name == "kick":
            PLAYERS.pop(body.get("userid", ""), None)
        elif name == "ban":
            uid = body.get("userid", "")
            PLAYERS.pop(uid, None)
            BANNED.add(uid)
        elif name == "unban":
            BANNED.discard(body.get("userid", ""))
        elif name == "save":
            print("[mock] ワールドを保存しました", flush=True)
        elif name in ("shutdown", "stop"):
            # 本物はプロセスが終わるが、モックは記録だけ残して動き続ける
            print(f"[mock] {name} を受け付けました（モックは止まりません）: {body}", flush=True)
        else:
            return self.send_text("Not Found", 404)
        return self.send_text("OK")


def main():
    ap = argparse.ArgumentParser(description="Palworld REST API のモック")
    ap.add_argument("--host", default="127.0.0.1")
    ap.add_argument("--port", type=int, default=8212)
    ap.add_argument("--password", default="mock-admin", help="AdminPassword（Basic 認証のパスワード）")
    args = ap.parse_args()
    Handler.password = args.password
    srv = ThreadingHTTPServer((args.host, args.port), Handler)
    print(f"[mock] http://{args.host}:{args.port}/v1/api で待ち受けます", flush=True)
    try:
        srv.serve_forever()
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
