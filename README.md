# Palworld Server Manager

Palworld 専用サーバーをブラウザから管理するツールです。RHEL 9 系（RHEL / AlmaLinux / Rocky Linux）の x86_64 サーバーに入れて、ブラウザで初期設定をすれば、Palworld 本体の導入から起動、監視、更新、バックアップまでこの画面だけで済みます。サーバー側にスクリプトを置いたり、sudo の設定を書いたりする必要はありません。

manager 本体は Rust の 1 ファイル（musl の静的バイナリ）で、画面のファイルは nginx が配ります。manager がするのは API と定期処理だけなので、メモリと CPU の大半はゲームサーバーに回せます。

![ダッシュボード。稼働状況、プレイヤー数、CPU・メモリ・ディスク使用率、回線の受信・送信量と、CPU・メモリ・回線の推移グラフ](docs/images/dashboard.png)

> [!note] 画像の値について
> 画像は開発用の環境で撮ったものです。Palworld 本体の代わりに REST API のモック（`tools/mock_palworld.py`）を使い、CPU・メモリ・回線などの数値と実行ログはデモ用に用意した値です。

## 機能

画像はどれも開発用の環境とモックで撮ったものです。座標マップのマップ画像はリポジトリに含めていないので（[座標マップのマップ画像](#座標マップのマップ画像)）、マップの背景は写っていません。

### 初期設定

導入直後にブラウザで開くと初期設定の画面が出る。管理画面のパスワード、AdminPassword、ポートなどを決めると、steamcmd と Palworld 本体を入れ、設定を書いて起動し、REST API が応答するまで確かめる。

### ダッシュボード

稼働状況・プレイヤー数・CPU / メモリ / ディスク使用率・回線の受信 / 送信量（Mbps）、CPU・メモリ・回線・プレイヤー数の推移グラフ、サーバー情報、イベントログ、クイックアクション（起動・再起動・停止・保存・アナウンス）を 1 画面にまとめる（冒頭の画像）。画面上部の「起動・再起動・停止」ボタンはどの画面からでも使える（再起動はワールドを保存してから行い、接続中のプレイヤーがいるときは実行しない）。

### プレイヤー一覧

接続中プレイヤーの Lv / Ping / 位置 / 建築物数。キックとバン。

![プレイヤー一覧。接続中の 3 人の Lv、Ping、位置、建築物数と、キック・バンのボタン](docs/images/players.png)

### ランキング

累計プレイ時間・最高レベル・ログイン日数。CSV で書き出せる。プレイ時間は 10 秒おきのサンプリングによる近似値。

![ランキング。プレイヤーごとの累計プレイ時間、最高レベル、ログイン日数](docs/images/ranking.png)

### ワールド状況

REST API の `/game-data` からプレイヤー・パル・NPC・PalBox・ギルドを集計し、座標マップに表示する。使うには、設定画面の「起動オプション」に `-enable-gamedata-api` を足して Palworld を再起動する（既定では付けていない。`/game-data` はワールド全体を返すので重い）。付けていないときや、サーバーが `/game-data` に対応していないときは「利用できません」と出る。

![ワールド状況。プレイヤー・パル・NPC・PalBox・ギルドの集計と座標マップ](docs/images/world.png)

### 稼働履歴

FPS、フレーム時間、接続人数、CPU、メモリ、回線の受信・送信量を 30 秒おきに記録してグラフにする。回線の量は `/proc/net/dev` の差分から求め、物理 NIC の合計を出す（物理 NIC が無い環境では lo 以外のすべて。Linux 以外では表示しない）。参加・退出のセッション履歴もある。30 日で消える。

![稼働履歴。FPS・フレーム時間・接続人数・CPU・メモリ・回線のグラフとセッション履歴](docs/images/history.png)

### 構成図

サーバーの構成図（ネットワークや機器のつながりを描いた画像）を、サイドバーの「管理」の一番上に出す。画像は自分で描いて、あとからサーバーに置く。置き方は「[構成図の画像](#構成図の画像)」を参照。

### コマンドパネル

`/Info`、`/ShowPlayers`、`/Broadcast`、`/KickPlayer`、`/BanPlayer`、`/UnBanPlayer`、`/Save`、`/Shutdown`、`/DoExit`。

![コマンドパネル。/Info から /DoExit までのコマンドと、それぞれの入力欄・実行ボタン](docs/images/commands.png)

### 設定ファイル

`PalWorldSettings.ini` を専用画面で編集する（保存前に退避を作る）。

![PalWorldSettings.ini の編集画面。項目ごとの入力欄](docs/images/ini.png)

「比較」を押すと、保存済みの値と稼働中の値を比べ、再起動待ちの変更を一覧にする。

![保存済みの値と稼働中の値の比較。再起動待ちの変更の一覧](docs/images/ini-diff.png)

`Engine.ini`、`Game.ini`、`GameUserSettings.ini` はエクスプローラーで開いてテキスト編集できる。

![エクスプローラー。サイドバーのツリーでセーブデータのフォルダを開いたところ](docs/images/files.png)

### バックアップ

設定とセーブデータを選んで作る。cron 式で定期実行でき、停止中なら復元もできる。復元前の退避とチェックサムの確認つき。一覧の「複数選択」から、まとめて削除もできる。削除したバックアップはサーバーから完全に消え、元に戻せない。

![バックアップ。一覧、選んだバックアップの説明と含まれるファイル、定期バックアップの設定](docs/images/backups.png)

### 安全なメンテナンス・サーバー終了日時・ワールドリセット・収集データのリセット

4 つとも「サーバー操作」の画面にある。

- **安全なメンテナンス** — 再起動や Palworld の更新の前に接続人数を確かめ、予告アナウンスと最大 300 秒の待機（残り時間もゲーム内へ予告）、保存直前の「まもなく再起動」の予告、保存を挟んでから始める。更新は manager が steamcmd を直接動かす（停止 → 更新 → 起動 → 応答確認）
- **サーバー終了日時** — 指定した日時にサーバーを止める（再起動はしない）。3 日前からダッシュボードにカウントダウンを出す
- **ワールドリセット** — 今のワールドを削除し、次の起動で新しいワールドを作らせる。削除の前にワールドを丸ごとバックアップに退避するので、あとから復元できる。稼働中なら停止してからリセットし、終わったら起動し直す。サーバー設定は変えない
- **収集データのリセット** — manager が集めた記録を空にして数え直す。ランキング（`ranking.json`）、稼働履歴（`history/` のメトリクスとプレイヤーセッション）、再起動スケジュールの実行ログ（`schedule_log.json`）から選べる。消す前のファイルはデータフォルダ（既定 `/var/lib/palworld-manager`）の `reset-archive/<日時>/` へ移し、新しい方から 3 回分を残す。ワールド、サーバー設定、バックアップ、登録済みのスケジュールには触らない。API は `POST /api/data/reset`（`{"confirm":"RESET","targets":["ranking","history","schedule_log"]}`）

![サーバー操作。安全なメンテナンス、サーバー終了日時、ワールドリセット、アナウンスなどのカード](docs/images/operations.png)

### 再起動スケジュール

毎日の時刻、カレンダーからの単発予約、cron 式。5 分前・1 分前・30 秒前に予告して保存してから再起動する。実行するたびに結果（成功・失敗・スキップ・時刻超過）と予定・終了時刻を実行ログに残し、スケジューラ画面の下に新しい順で出す（最大 200 件）。実行中は予告・保存・再起動のどの段階にいるかも出る。

![スケジューラ。毎日の時刻・単発予約・cron 式の登録、登録済みのスケジュール、再起動 1 回ごとの結果と終了時刻が残る実行ログ](docs/images/schedule.png)

### Discord 通知

Palworld の起動・停止と、メモリ・CPU・ディスクの使用率（80% で警告、90% で危険、回復時も通知。CPU は 2 分続いたときだけ）。Webhook は設定画面で登録する。設定画面では、Palworld 本体の導入・更新、環境とタイムゾーン、起動オプション、ポートと AdminPassword、管理画面のパスワードも変えられる。

![設定画面。Palworld 本体、基本設定、Discord 通知、ポートと AdminPassword、管理画面のパスワード](docs/images/settings.png)

### リアルタイムログ

journalctl のログを WebSocket で流す。

![リアルタイムログ。サーバーの起動、プレイヤーの参加、ワールド保存などのログが流れている](docs/images/logs.png)

### 環境の表示

検証環境（オレンジ）と本番環境（赤）を色で見分ける。どの画像も検証環境なので、画面上端がオレンジになっている。

### スマホ表示

幅 700px 以下ではメニューがドロワーになる。

![スマホ幅で開いたダッシュボード。上部に起動・再起動・停止のボタン、その下に稼働状況・プレイヤー数・CPU・メモリ・ディスク・回線](docs/images/mobile.png)

> [!note] 対象外
> 複数サーバーの一括管理、Mod の導入、プレイヤーの参加・退出の Discord 通知はありません。INI の変更はサーバーの再起動で反映します。

## しくみ

```
ブラウザ ──HTTP :8080──> nginx ─┬─ 画面（/usr/share/palworld-manager/www）
                                └─ /api/・/ws/ ──> palworld-manager（127.0.0.1:18080）
                                                     │
                                                     ├─ Palworld REST API（127.0.0.1:8212）
                                                     ├─ systemctl start/stop/restart palworld.service（polkit で許可）
                                                     └─ steamcmd（本体の導入・更新）
```

| もの | 場所 |
| --- | --- |
| manager の実行ファイル | `/usr/bin/palworld-manager` |
| 画面のファイル | `/usr/share/palworld-manager/www/` |
| 設定とデータ | `/var/lib/palworld-manager/`（`config.json` は 0600） |
| Palworld 本体 | `/opt/palworld/server/` |
| steamcmd | `/opt/palworld/steamcmd/` |
| サービス | `palworld-manager.service`、`palworld.service`、`nginx.service` |
| 権限の許可 | `/etc/polkit-1/rules.d/50-palworld-manager.rules` |
| nginx の設定 | `/etc/nginx/conf.d/palworld-manager.conf` |

manager もゲームサーバーも、専用のユーザー `palworld` で動きます。root では動かしません。`palworld.service` の起動・停止・再起動だけは polkit のルールで `palworld` ユーザーに許しています。ほかのサービスや enable / disable は許していません。

## 導入

前提は RHEL 9 系の x86_64 と、`dnf` でパッケージを入れられることです。メモリは Palworld 本体のために 16GB 以上をおすすめします。

### 1. 配布物を用意する

[Releases](../../releases) から `palworld-manager-<版>-x86_64-linux.tar.gz` を取ってきて展開します。

```bash
tar -xzf palworld-manager-v3.1.6-rhel9-x86_64-linux.tar.gz
```

```bash
cd palworld-manager-v3.1.6-rhel9-x86_64-linux
```

自分でビルドするときは、このリポジトリで `cd manager && cargo build --release` してから同じ手順を進めます。`install.sh` は `manager/target/` の下の実行ファイルも探します。

### 2. 導入スクリプトを実行する

```bash
sudo ./deploy/install.sh
```

このスクリプトがすること:

- `nginx`、`glibc.i686`、`libstdc++.i686`（steamcmd 用）、`policycoreutils-python-utils` を入れる
- ユーザー `palworld` と、`/opt/palworld`・`/var/lib/palworld-manager` を作る
- manager と画面を配置し、systemd のユニット、polkit のルール、nginx の設定を入れる
- SELinux が有効なら、ポートとファイルのラベルを付け、nginx から manager へ中継するためのポリシー（`deploy/selinux/palworld_manager.cil`）を入れる（SELinux は enforcing のまま使える）
- firewalld が動いていれば、ゲームのポート（`8211/udp`）と画面のポート（`8080/tcp`）を開ける
- nginx と manager を起動する

Palworld 本体はまだ入れません。本体はこのあと画面から入れます。

環境変数で次のものを変えられます。

| 変数 | 意味 | 既定 |
| --- | --- | --- |
| `PM_HTTP_PORT` | 画面のポート | `8080` |
| `PM_GAME_PORT` | firewalld で開けるゲームのポート | `8211` |
| `PM_NO_FIREWALL` | `1` にすると firewalld を触らない | なし |
| `PM_BIN` | manager の実行ファイルの場所 | 同梱のもの |

```bash
sudo PM_HTTP_PORT=9080 ./deploy/install.sh
```

### 3. ブラウザで初期設定をする

スクリプトの最後に画面の URL が出ます。開くと初期設定の画面になるので、サーバーで表示した初期設定トークンを入れます。

```bash
sudo cat /var/lib/palworld-manager/setup-token
```

管理画面のパスワード、AdminPassword、サーバー名、ポートなどを決めて進めると、steamcmd と Palworld 本体のダウンロードが始まります。数分から十数分かかります。終わると Palworld が起動し、ダッシュボードに移れます。

トークンは初期設定が終わると消えます。トークンを知らない人は初期設定を進められないので、導入してから設定するまでの間に他人に乗っ取られることはありません。

> [!warning] インターネットにそのまま公開しない
> 画面は暗号化されない HTTP です。ログインはありますが、パスワードは平文で流れます。`8080/tcp` はインターネットに開けず、社内ネットワークや VPN（Tailscale など）から使ってください。外から使うなら、HTTPS と、この画面とは別の認証（Cloudflare Access など）を付けた入口の内側に置いてください。

## 使い方

### 設定画面

左のメニューの「設定」から開くと、次のものを変えられます。

- Palworld 本体の再導入（steamcmd でファイルを確かめ直す）
- 環境の表示（検証 / 本番）、タイムゾーン、起動オプション
- Discord 通知の Webhook URL（使用率の監視用と、起動・停止用）
- ゲームのポート、REST API のポート、AdminPassword
- 管理画面のパスワード

ポートと AdminPassword は、Palworld を止めてから変えます（動いている間は変更を受け付けません）。参加用のパスワード（`ServerPassword`）や最大人数などのゲームの設定は、左のメニューの「設定ファイル」で変えます。ゲームのポートを変えたときは、firewalld も合わせて開けてください。

```bash
sudo firewall-cmd --permanent --add-port=<新しいポート>/udp
```

```bash
sudo firewall-cmd --reload
```

### パスワードを忘れたとき

manager を止めてから新しいパスワードを入れ、もう一度起動します。動いたまま変えると、manager が覚えている古い設定で上書きされることがあります。

```bash
sudo systemctl stop palworld-manager
```

```bash
sudo palworld-manager reset-password --data-dir /var/lib/palworld-manager
```

```bash
sudo systemctl start palworld-manager
```

### Palworld 本体の更新

左のメニューの「サーバー操作」で「安全にアップデート」を選び、「メンテナンス開始」を押します。接続者がいれば止まり、予告と保存を挟んでから、停止 → steamcmd で更新 → 起動 → 応答確認の順に進みます。sudo のパスワードは要りません。

### manager の更新

新しい配布物を展開して、同じスクリプトをもう一度実行します。プログラムと画面だけが入れ替わり、`/var/lib/palworld-manager/` の設定とデータ、`/opt/palworld/` のゲームはそのまま残ります。

```bash
sudo ./deploy/install.sh
```

### ログを見る

```bash
sudo journalctl -u palworld-manager -f
```

```bash
sudo journalctl -u palworld -f
```

## 座標マップのマップ画像

ワールド状況タブの座標マップは、画面のフォルダに `assets/worldmap.png` か `assets/worldmap.webp` があれば、地形の画像の上に点を描きます（`.png` が優先）。画像が無くても、座標の分布を相対表示で描きます。

置き場所はサーバーの `/usr/share/palworld-manager/www/assets/` です。`install.sh` で manager を更新しても、この画像は引き継がれます。

```bash
sudo install -D -m 0644 worldmap.png /usr/share/palworld-manager/www/assets/worldmap.png
```

```bash
sudo restorecon -R /usr/share/palworld-manager/www/assets
```

- **画像の条件** — Palworld 1.0 の全域のワールドマップ（正方形）で、四辺がゲーム内のマップ座標 ±1000 に一致するもの。ゲーム内マップのテクスチャ（T_WorldMap）から取った画像はこの条件を満たします
- **入手方法** — ゲームデータから取り出した画像（例: [PalworldSaveTools](https://github.com/deafdudecomputers/PalworldSaveTools) の `resources/assets/maps/T_WorldMap.webp`）か、ゲーム内マップの全体を UI を消して正方形で撮った画像
- **著作権** — マップ画像はポケットペア社の著作物です。個人のサーバー管理の範囲で使ってください。`frontend/assets/` は `.gitignore` に入れてあり、配布物にも含めていません
- **範囲外の点** — ダンジョンや世界樹の内部など、画像の範囲外にいるものは描かず、「マップ範囲外 N 件」と件数だけ出します
- **位置がずれたら** — `frontend/index.html` の `WORLD_MAP_CONFIG`（座標の範囲と反転）を直します。DevTools のコンソールで `window.worldMapDebug = true` にすると、クリックした位置のワールド座標とマップ座標が出ます

座標の変換は Palworld 1.0 の式（`map_x = (world_y + 18) / 725`、`map_y = (world_x + 375247) / 725`）を使っています。ファストトラベル 157 地点で位置が合うことを確かめてあります。

## 構成図の画像

構成図タブは、画面のフォルダに `assets/diagram.png` か `assets/diagram.webp` があれば、それを表示します（`.png` が優先）。無いときは置き方の案内を出します。

置き場所はサーバーの `/usr/share/palworld-manager/www/assets/` です。座標マップの画像と同じく、`install.sh` で manager を更新しても引き継がれます。

```bash
sudo install -D -m 0644 diagram.png /usr/share/palworld-manager/www/assets/diagram.png
```

```bash
sudo restorecon -R /usr/share/palworld-manager/www/assets
```

- **見られる人** — 構成図には内部の IP アドレスやホスト名が写るので、ログインしている人にだけ配ります。nginx が `auth_request` で manager の `/api/auth/check` に確かめ、ログインしていなければ 401 を返します。Cloudflare Tunnel 経由でも同じです
- **差し替え** — 同じ名前で上書きしたあと、タブの「読み直す」を押します。ブラウザーには古い画像を残さないよう `no-cache` で配ります
- **大きさ** — 幅に合わせて縮めて出します。「原寸で見る」で原寸にし、スクロールして見られます。「別のタブで開く」で画像だけを開けます
- **リポジトリには入れない** — `frontend/assets/` は `.gitignore` に入れてあり、配布物にも含めていません

## ファイル構成

```
palworld-manager/
├── manager/                  # Rust の manager（axum + tokio）
│   ├── Cargo.toml
│   └── src/
│       ├── main.rs           # 起動、CLI、ルーティング
│       ├── setup.rs          # 初期設定と本体の導入ジョブ
│       ├── auth.rs           # ログイン、セッション、総当たり対策
│       ├── config.rs         # config.json
│       ├── server.rs         # Palworld REST API の中継
│       ├── system.rs         # 起動・停止・メトリクス・通知
│       ├── maintenance.rs    # 安全な再起動・更新
│       ├── schedule.rs ほか  # 再起動予約、終了日時、ランキング、履歴、バックアップなど
│       └── ...
├── frontend/                 # 画面（nginx が配る静的ファイル）
│   ├── index.html            # ダッシュボードとワークスペース
│   ├── setup.html            # 初期設定
│   ├── login.html
│   ├── settings.html
│   ├── ui/                   # 共通の CSS と JavaScript
│   └── tests/                # 画面のテスト（node --test）
├── deploy/
│   ├── install.sh            # 導入・更新スクリプト
│   ├── nginx/                # nginx の設定
│   ├── systemd/              # palworld-manager.service、palworld.service
│   └── polkit/               # palworld.service の操作を許すルール
├── tools/
│   └── mock_palworld.py      # REST API のモック（開発用）
├── docs/
│   └── images/               # README の画面画像
├── .github/workflows/        # テストと配布物の作成
├── LICENSE
└── README.md
```

## 開発

Windows や macOS でも動かせます。Linux 以外では、本体の導入と systemctl の操作は飛ばされ、ログにその旨が出ます。

```bash
cd manager
```

```bash
cargo test
```

```bash
cargo run --release -- serve --listen 127.0.0.1:18080 --data-dir ../.preview-data --www ../frontend
```

`--www` を付けると、画面も manager から配ります（本番では nginx が配るので付けません）。ブラウザで `http://127.0.0.1:18080/` を開き、初期設定のトークンは `.preview-data/setup-token` にあります。

Palworld 本体が無くても画面を試せるように、REST API のモックがあります。Python の標準ライブラリだけで動きます。初期設定で REST API のポートと AdminPassword をモックに合わせてください。

```bash
python tools/mock_palworld.py --port 18212 --password <AdminPassword>
```

画面のテストは Node.js で動かします。

```bash
node --test frontend/tests/
```

## 配布物の作り方

GitHub Actions（`.github/workflows/release.yml`）が、push と pull request のたびにテストを流し、musl の静的バイナリと画面、`deploy/` をまとめた `tar.gz` を作ります。`v` から始まるタグを push すると、GitHub Releases に載せます。

```bash
git tag v3.1.6-rhel9
```

```bash
git push origin v3.1.6-rhel9
```

## License

MIT License。詳しくは [LICENSE](LICENSE) を見てください。

> [!note] マップ画像は対象外
> 座標マップに使うワールドマップ画像はポケットペア社の著作物で、このライセンスの対象外です。詳しくは「[座標マップのマップ画像](#座標マップのマップ画像)」を見てください。
