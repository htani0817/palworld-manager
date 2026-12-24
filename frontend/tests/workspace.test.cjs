// ブラウザーやネットワークを使わず、編集内容と非同期応答の扱いを検証する。
const {test} = require('node:test');
const assert = require('node:assert/strict');
const vm = require('node:vm');
const fs = require('node:fs');
const path = require('node:path');

function setup() {
  const nodes = new Map();
  const node = () => ({
    children: [], value: '', textContent: '', disabled: false, className: '',
    append(...items) { this.children.push(...items); },
    attrs: {}, setAttribute(name, value) { this.attrs[name] = value; }, getAttribute(name) { return this.attrs[name] ?? null; },
    addEventListener() {}, querySelectorAll() { return []; }, contains() { return false; },
    classList: {toggle() {}, add() {}, remove() {}},
  });
  const context = vm.createContext({
    TAB_LABELS: {}, Map, console, Date, Number, Object, String, JSON, Promise,
    document: {getElementById(id) { if (!nodes.has(id)) nodes.set(id, node()); return nodes.get(id); }, querySelectorAll() { return []; }},
    el(tag, options = {}, children = []) { return Object.assign(node(), {tag, textContent: options.text || '', children}); },
    clear(target) { target.children = []; },
    toast() {}, api: async () => { throw new Error('API not configured'); },
  });
  vm.runInContext(fs.readFileSync(path.join(__dirname, '../ui/workspace.js'), 'utf8'), context);
  return {context, nodes, run: code => vm.runInContext(code, context)};
}

test('容量の不明値を0として表示しない', () => {
  const {run} = setup();
  assert.equal(run('formatBytes(null)'), '–');
  assert.equal(run('formatBytes(0)'), '0 B');
  assert.equal(run('formatBytes(1536)'), '1.5 KiB');
});

test('カスタム対象の空行を除去し、順番を保つ', () => {
  const {run} = setup();
  assert.equal(run('JSON.stringify(selectedBackupPaths("custom", "config/Engine.ini\\n\\n saves/world.sav "))'), '["config/Engine.ini","saves/world.sav"]');
});

test('タブ切替で未保存のエディター内容を失わない', () => {
  const {run, nodes} = setup();
  run(`workspace.editors.set('config/Engine.ini', {path:'config/Engine.ini',content:'FPS=60',original:'FPS=60',revision:'abc',dirty:false}); workspace.activeEditor='config/Engine.ini'; renderEditor();`);
  nodes.get('editor-content').value = 'FPS=90';
  run('editorChanged()');
  run(`workspace.editors.set('config/Game.ini', {path:'config/Game.ini',content:'Players=32',original:'Players=32',dirty:false}); workspace.activeEditor='config/Game.ini'; renderEditor(); workspace.activeEditor='config/Engine.ini'; renderEditor();`);
  assert.equal(nodes.get('editor-content').value, 'FPS=90');
  assert.equal(run(`workspace.editors.get('config/Engine.ini').dirty`), true);
});

test('保存競合時は編集内容と元リビジョンを維持する', async () => {
  const {run, context} = setup();
  context.api = async () => { throw new Error('conflict'); };
  run(`workspace.editors.set('config/Engine.ini', {path:'config/Engine.ini',content:'FPS=90',original:'FPS=60',revision:'old',dirty:true}); workspace.activeEditor='config/Engine.ini';`);
  await run('saveWorkspaceFile()');
  assert.equal(run(`workspace.editors.get(workspace.activeEditor).content`), 'FPS=90');
  assert.equal(run(`workspace.editors.get(workspace.activeEditor).revision`), 'old');
  assert.equal(run(`workspace.editors.get(workspace.activeEditor).dirty`), true);
});

test('保存成功時だけ未保存マークを消してリビジョンを更新する', async () => {
  const {run, context} = setup();
  let calls = 0;
  context.api = async (method, route, body) => { calls++; assert.equal(body.content, 'FPS=90'); return {revision:'new'}; };
  run(`workspace.editors.set('config/Engine.ini', {path:'config/Engine.ini',content:'FPS=90',original:'FPS=60',revision:'old',dirty:true}); workspace.activeEditor='config/Engine.ini';`);
  await run('saveWorkspaceFile()');
  await run('saveWorkspaceFile()');
  assert.equal(calls, 1);
  assert.equal(run(`workspace.editors.get(workspace.activeEditor).revision`), 'new');
  assert.equal(run(`workspace.editors.get(workspace.activeEditor).dirty`), false);
});

test('保存処理中の再送信を拒否する', async () => {
  const {run, context} = setup(); let resolve, calls = 0;
  context.api = () => { calls++; return new Promise(done => { resolve = done; }); };
  run(`workspace.editors.set('config/Engine.ini', {path:'config/Engine.ini',content:'x',original:'y',revision:'old',dirty:true}); workspace.activeEditor='config/Engine.ini';`);
  const first = run('saveWorkspaceFile()');
  await run('saveWorkspaceFile()');
  assert.equal(calls, 1); resolve({revision: 'new'}); await first;
});

test('遅れて返ったフォルダ一覧で最新の表示を上書きしない', async () => {
  const {run, context, nodes} = setup(); const responses = [];
  context.api = () => new Promise(resolve => responses.push(resolve));
  const old = run(`loadWorkspaceFiles('config')`);
  const recent = run(`loadWorkspaceFiles('saves')`);
  responses[1]({entries: []}); await recent;
  const row = nodes.get('files-tbody').children[0];
  responses[0]({entries: [{name:'old.ini',path:'config/old.ini',modified_at:0,editable:true}]}); await old;
  assert.equal(nodes.get('files-tbody').children[0], row);
  assert.equal(nodes.get('files-location').textContent, 'saves');
});

test('CRLFファイルをブラウザーで開いても改行だけで未保存扱いにしない', async () => {
  const {run, context, nodes} = setup();
  context.api = async () => ({path:'config/Engine.ini', content:'[Engine]\r\nFPS=60\r\n', revision:'original'});
  await run(`openWorkspaceFile('config/Engine.ini')`);
  nodes.get('editor-content').value = '[Engine]\nFPS=60\n';
  run('editorChanged()');
  assert.equal(run(`workspace.editors.get(workspace.activeEditor).dirty`), false);
});

test('遅れて開いたファイルが最後に選んだタブを奪わない', async () => {
  const {run, context} = setup(); const responses = [];
  context.api = () => new Promise(resolve => responses.push(resolve));
  const older = run(`openWorkspaceFile('config/Engine.ini')`);
  const newer = run(`openWorkspaceFile('config/Game.ini')`);
  responses[1]({path:'config/Game.ini',content:'game',revision:'game'}); await newer;
  responses[0]({path:'config/Engine.ini',content:'engine',revision:'engine'}); await older;
  assert.equal(run('workspace.activeEditor'), 'config/Game.ini');
  assert.equal(run('workspace.editors.size'), 2);
});

// index.html のインラインスクリプトから、名前の付いた範囲だけを取り出して動かす。
function indexSource(from, to) {
  const html = fs.readFileSync(path.join(__dirname, '../index.html'), 'utf8').replace(/\r\n/g, '\n');
  const start = html.indexOf(from), end = html.indexOf(to, start);
  assert.ok(start >= 0 && end > start, from + ' が見つからない');
  return html.slice(start, end);
}

test('一覧を描き直しても、同じ項目へフォーカスを戻す', () => {
  const {run, context, nodes} = setup();
  const focused = [];
  const item = (key, generation) => ({getAttribute: () => key, focus() { focused.push(generation + ':' + key); }});
  const list = run(`wsNode('list')`);
  let items = [item('a', '前'), item('b', '前')];
  list.contains = target => items.includes(target);
  list.querySelectorAll = () => items;
  context.redraw = () => { items = [item('a', '後'), item('b', '後')]; };
  context.document.activeElement = items[1];
  run(`redrawKeepingFocus(wsNode('list'), redraw)`);
  assert.deepEqual(focused, ['後:b']);
  context.document.activeElement = nodes.get('editor-content');
  run(`redrawKeepingFocus(wsNode('list'), redraw)`);
  assert.deepEqual(focused, ['後:b'], '一覧の外にあるフォーカスは動かさない');
});

test('モーダルを閉じると、開く前の場所へフォーカスを戻す', () => {
  const {run, context, nodes} = setup();
  let notify, hidden = true;
  const place = name => ({name, isConnected: true, focus() { context.document.activeElement = this; }});
  const opener = place('開いたボタン'), first = place('最初の欄'), other = place('モーダル内の別の欄');
  const modal = {setAttribute() {}, hasAttribute: () => true, querySelector: () => first};
  const overlay = {querySelector: () => modal, addEventListener() {}, classList: {contains: () => hidden}};
  context.MutationObserver = class { constructor(callback) { notify = callback; } observe() {} };
  context.document.querySelectorAll = () => [overlay];
  context.document.querySelector = () => hidden ? null : overlay;
  run('installModalAccessibility()');
  context.document.activeElement = opener;
  hidden = false; notify();
  assert.equal(context.document.activeElement, first);
  assert.equal(nodes.get('app').inert, true);
  other.focus(); notify(); // 開いたまま、開閉と関係のない class が変わった場合
  assert.equal(context.document.activeElement, other);
  hidden = true; notify();
  assert.equal(context.document.activeElement, opener);
  assert.equal(nodes.get('app').inert, false);
});

test('ログ画面を開いていない間も、待ち行列は最大件数を超えない', () => {
  const context = vm.createContext({MAX_LOG: 1000, document: {getElementById: () => ({classList: {contains: () => false}})}});
  vm.runInContext(indexSource('let appendLogQueue = [];', 'function clearLogs()'), context);
  vm.runInContext(`for (let i = 0; i < 2500; i++) appendLog('line ' + i)`, context);
  assert.equal(vm.runInContext('appendLogQueue.length', context), 1000);
  assert.equal(vm.runInContext('appendLogQueue[0][0]', context), 'line 1500');
  assert.equal(vm.runInContext('appendLogQueue[999][0]', context), 'line 2499');
});

test('影響の大きいコマンドは確認を挟み、待機0秒を60秒に変えない', () => {
  const context = vm.createContext({});
  vm.runInContext(indexSource('const COMMANDS = [', 'function buildCommandList()') + `
    globalThis.confirmed = COMMANDS.filter(cmd => cmd.confirm).map(cmd => cmd.id).join();
    globalThis.waits = ['0', '', 'abc', '-5', '90'].map(wait => COMMANDS.find(cmd => cmd.id === 'shutdown').body({wait}).wait_time).join();`, context);
  assert.equal(context.confirmed, 'kick,ban,shutdown,stop');
  assert.equal(context.waits, '0,60,60,60,90');
});

const backupId = n => String(n).padStart(32, '0');
function backupSetup() {
  const env = setup();
  env.context.ids = [1, 2, 3, 4].map(backupId);
  env.run(`workspace.backups = ids.map(id => ({id, label: 'b', archive_bytes: 1, file_count: 1})); workspace.backupPick = new Set();`);
  env.picked = () => env.run('JSON.stringify([...workspace.backupPick].map(Number).sort())');
  return env;
}

test('一覧を作り直してもスクロール位置を保つ', () => {
  const {run, nodes, context} = backupSetup();
  run('renderBackups()');
  nodes.get('backup-list').scrollTop = 700;
  // ブラウザーと同じく、空にした時点で位置が 0 に戻る
  context.clear = target => { target.children = []; target.scrollTop = 0; };
  run('renderBackups()');
  assert.equal(nodes.get('backup-list').scrollTop, 700);
});

test('複数選択は 1 件ずつの切り替えと Shift での範囲選択ができる', () => {
  const {run, picked} = backupSetup();
  run('pickBackup(ids[0], false)'); run('pickBackup(ids[2], true)');
  assert.equal(picked(), '[1,2,3]');
  run('pickBackup(ids[1], false)');
  assert.equal(picked(), '[1,3]');
  run('toggleAllBackups()'); assert.equal(picked(), '[1,2,3,4]');
  run('toggleAllBackups()'); assert.equal(picked(), '[]');
});

test('まとめて削除で残った分だけ選択したままにする', async () => {
  const {run, context, picked} = backupSetup();
  let left = context.ids.map(id => ({id, label: 'b', archive_bytes: 1, file_count: 1})), sent;
  context.openModal = (title, body, done) => { context.confirmed = done; };
  context.api = async (method, route, body) => {
    if (route === '/api/backups/delete') {
      sent = body.ids; left = left.filter(item => item.id !== backupId(1));
      return {trashed: [backupId(1)], failed: [{id: backupId(2), detail: 'x'}]};
    }
    if (route === '/api/backups') return {backups: left};
    return {id: backupId(2), label: 'b', files: [], archive_bytes: 1};
  };
  run('workspace.backupId = ids[0]; pickBackup(ids[0], false); pickBackup(ids[1], false); confirmPickedBackups()');
  assert.equal(sent, undefined); // 確認するまで送らない
  await context.confirmed();
  assert.equal(sent.length, 2);
  assert.equal(picked(), '[2]');
  assert.notEqual(run('workspace.backupId'), backupId(1));
});
