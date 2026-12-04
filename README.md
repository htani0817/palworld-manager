# Palworld Server Manager

Palworld 専用サーバーをブラウザから管理する UI です。サーバーの OS ごとにブランチを分けています。main ブランチには、この案内だけを置いています。

## OS ごとのブランチ

| サーバーの OS | ブランチ |
| --- | --- |
| Ubuntu Server | [ft/ubuntu-server](https://github.com/htani0817/palworld-manager/tree/ft/ubuntu-server) |
| RHEL 9 | [ft/rhel9](https://github.com/htani0817/palworld-manager/tree/ft/rhel9) |

機能、導入手順、更新手順は、それぞれのブランチの README に書いています。

## 取得するとき

使う OS のブランチを指定してクローンします。

Ubuntu Server の場合:

```bash
git clone -b ft/ubuntu-server https://github.com/htani0817/palworld-manager.git
```

RHEL 9 の場合:

```bash
git clone -b ft/rhel9 https://github.com/htani0817/palworld-manager.git
```

## ライセンス

[MIT License](LICENSE)
