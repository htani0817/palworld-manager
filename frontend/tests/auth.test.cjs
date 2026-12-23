// ネットワークを使わず、ログイン・設定ページ共通の API 呼び出しを検証する。
const {test} = require('node:test');
const assert = require('node:assert/strict');
const vm = require('node:vm');
const fs = require('node:fs');
const path = require('node:path');

function setup(status, body) {
  const calls = [];
  const context = vm.createContext({
    document: {documentElement: {dataset: {}}},
    localStorage: {getItem() { return null; }},
    fetch: async (url, options) => {
      calls.push({url, options});
      return {
        status, ok: status >= 200 && status < 300, statusText: '',
        json: async () => { if (body === undefined) throw new SyntaxError('not json'); return body; },
      };
    },
  });
  vm.runInContext(fs.readFileSync(path.join(__dirname, '../ui/auth.js'), 'utf8'), context);
  return {calls, run: code => vm.runInContext(code, context)};
}

test('前段の認証に、転送ではなく 401 を返してもらうヘッダーを付ける', async () => {
  const {calls, run} = setup(200, {});
  await run('pmApi("POST", "/api/auth/login", {password: "x"})');
  assert.equal(calls[0].options.headers['X-Requested-With'], 'XMLHttpRequest');
  assert.equal(calls[0].options.headers['Content-Type'], 'application/json');
});

test('manager の 401 は、その理由をそのまま伝える', async () => {
  const {run} = setup(401, {detail: 'パスワードが違います'});
  await assert.rejects(run('pmApi("POST", "/api/auth/login", {})'), {message: 'パスワードが違います', status: 401});
});

test('前段の認証切れの 401 は、読み込み直しを案内する', async () => {
  const {run} = setup(401);
  await assert.rejects(run('pmApi("GET", "/api/auth/state")'), error => error.status === 401 && /読み込み直して/.test(error.message));
});
