// ログイン・初期設定・設定ページで共通に使う関数
'use strict';

document.documentElement.dataset.theme = localStorage.getItem('pal_theme') || 'light';

/** API を呼ぶ。失敗したら detail を message にした Error を投げる（status 付き） */
async function pmApi(method, path, body) {
  // Cloudflare Access などの前段のログインが切れたとき、ログイン画面への転送ではなく 401 を返してもらう
  const opts = { method, cache: 'no-store', credentials: 'same-origin', headers: { 'X-Requested-With': 'XMLHttpRequest' } };
  if (body !== undefined) {
    opts.headers['Content-Type'] = 'application/json';
    opts.body = JSON.stringify(body);
  }
  let res;
  try {
    res = await fetch(path, opts);
  } catch (e) {
    const err = new Error('manager に接続できません。サービスが動いているか確かめてください');
    err.status = 0;
    throw err;
  }
  const data = await res.json().catch(() => ({}));
  if ([502, 503, 504].includes(res.status) && !data.detail) {
    // nginx まで届いたが、その先の manager に中継できなかった（manager 自身の 502 には detail がある）
    const err = new Error('manager に届きません（HTTP ' + res.status + '）。サーバーで systemctl status palworld-manager と /var/log/nginx/error.log を確かめてください');
    err.status = res.status;
    throw err;
  }
  if (res.status === 401 && !data.detail) {
    // manager 自身の 401 には detail がある。無ければ前段の認証が返したもの
    const err = new Error('Cloudflare Access など、手前のログインが切れています。このページを読み込み直してください');
    err.status = res.status;
    throw err;
  }
  if (!res.ok) {
    const err = new Error(data.detail || res.statusText || '処理に失敗しました');
    err.status = res.status;
    throw err;
  }
  return data;
}

/** メッセージ欄に表示する。text が空なら隠す */
function pmMsg(id, text, type = 'error') {
  const node = document.getElementById(id);
  if (!node) return;
  node.textContent = text || '';
  node.className = 'msg ' + type + (text ? '' : ' hidden');
}

function pmVal(id) {
  return document.getElementById(id).value;
}

/** 導入ジョブの状態を表示する（setup.html と settings.html で共用） */
function pmRenderInstall(snap, ids) {
  const labels = { idle: '未実行', running: '導入中', done: '完了', failed: '失敗' };
  const steps = { download: 'SteamCMD と本体をダウンロード中', config: '設定ファイルを準備中', start: 'サーバーを起動中', verify: '起動を確かめています' };
  const dot = document.getElementById(ids.dot);
  const label = document.getElementById(ids.label);
  const log = document.getElementById(ids.log);
  dot.className = 'dot ' + ({ running: 'run', done: 'ok', failed: 'err' }[snap.state] || '');
  let text = labels[snap.state] || snap.state;
  if (snap.state === 'running' && steps[snap.step]) text += '（' + steps[snap.step] + '）';
  if (snap.state === 'failed' && snap.error) text += ': ' + snap.error;
  label.textContent = text;
  const lines = snap.log || [];
  log.textContent = lines.length ? lines.join('\n') : 'まだログはありません';
  log.scrollTop = log.scrollHeight;
}

/** ログイン切れなら login.html へ移る */
function pmToLogin() {
  location.replace('login.html?next=' + encodeURIComponent(location.pathname.split('/').pop() || ''));
}
