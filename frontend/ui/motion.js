// 画面の動きのうち、CSS だけでは付けられないものを受け持つ。
// 既存の描画処理には手を入れず、DOM の変化を見てクラスを付け外しするだけにする。
// 「視差効果を減らす」設定の端末では何もしない（途中で設定が変わっても追従する）。
'use strict';

(() => {
  const reduceQuery = window.matchMedia ? window.matchMedia('(prefers-reduced-motion: reduce)') : null;
  const reduced = () => !!(reduceQuery && reduceQuery.matches);

  /** アニメーションのクラスを付け、終わったら外す。付け直しでも最初から流れるようにする */
  function play(node, cls, delayMs = 0) {
    if (reduced() || !node || !node.classList) return;
    node.classList.remove(cls);
    void node.offsetWidth; // 付け直したときにアニメーションを最初から流すため、いったん描画を確定させる
    if (delayMs) node.style.animationDelay = delayMs + 'ms';
    node.classList.add(cls);
    const done = (e) => {
      if (e && e.target !== node) return;
      node.classList.remove(cls);
      if (delayMs) node.style.animationDelay = '';
      node.removeEventListener('animationend', done);
    };
    node.addEventListener('animationend', done);
    // 画面に出ていない要素は animationend が来ないので、時間で外す
    setTimeout(done, 1200 + delayMs);
  }

  /* ── グラフ：初めて描いたときと、タブを開いたときに線を引くように出す ── */
  const chartSvgs = Array.from(document.querySelectorAll('svg.history-chart, svg.sparkline'));
  const armedUntil = new WeakMap();   // この時刻までに描き直されたら動かす
  const drawTimers = new WeakMap();
  const drawn = new WeakSet();        // 一度でも中身が描かれたグラフ

  function hasContent(svg) {
    return !!svg.querySelector('polyline, polygon, path');
  }
  function startDraw(svg) {
    if (reduced()) return;
    svg.classList.remove('m-draw');
    void svg.getBoundingClientRect();
    svg.classList.add('m-draw');
    clearTimeout(drawTimers.get(svg));
    drawTimers.set(svg, setTimeout(() => svg.classList.remove('m-draw'), 1300));
  }
  function armCharts(root) {
    const until = Date.now() + 1500;
    for (const svg of chartSvgs) {
      if (!root.contains(svg)) continue;
      armedUntil.set(svg, until);
      if (hasContent(svg)) startDraw(svg);
    }
  }
  const chartObserver = new MutationObserver((records) => {
    const touched = new Set(records.map(r => r.target.closest ? r.target.closest('svg') : null).filter(Boolean));
    for (const svg of touched) {
      // マウスを乗せたときの目盛り線の出し入れには反応しない
      if (!hasContent(svg)) continue;
      const first = !drawn.has(svg);
      drawn.add(svg);
      if (first || (armedUntil.get(svg) || 0) > Date.now()) {
        armedUntil.delete(svg);
        startDraw(svg);
      }
    }
  });
  for (const svg of chartSvgs) {
    if (hasContent(svg)) drawn.add(svg);
    chartObserver.observe(svg, { childList: true });
  }

  /* ── タブ：開いたタブのグラフを描き直すときに動かす ── */
  const panelObserver = new MutationObserver((records) => {
    for (const r of records) {
      const panel = r.target;
      const wasActive = (r.oldValue || '').split(/\s+/).includes('active');
      if (panel.classList.contains('active') && !wasActive) armCharts(panel);
    }
  });
  for (const panel of document.querySelectorAll('.tab-panel')) {
    panelObserver.observe(panel, { attributes: true, attributeFilter: ['class'], attributeOldValue: true });
  }

  /* ── 表と一覧：新しく増えた行だけ動かす ──
     定期更新で全部を描き直しても、前回あった行は動かさない（毎回光らないように）。
     行の見分けは、先頭のセルの文字で行う。 */
  const listState = new WeakMap(); // コンテナ → 前回の行の署名の集合
  function rowKey(node) {
    if (node.dataset && node.dataset.key) return node.dataset.key;
    const first = node.firstElementChild;
    const text = (first && node.tagName === 'TR' ? first.textContent : node.textContent) || '';
    return node.tagName + ':' + text.trim().slice(0, 120);
  }
  function scanList(container) {
    const items = Array.from(container.children).filter(n => n.nodeType === 1);
    const keys = items.map(rowKey);
    const prev = listState.get(container);
    listState.set(container, new Set(keys));
    if (!prev || reduced()) return;
    const firstFill = prev.size === 0 || (prev.size === 1 && items.length > 1 && !keys.some(k => prev.has(k)));
    let order = 0;
    items.forEach((node, i) => {
      if (prev.has(keys[i])) return;
      // 「データがありません」などの空表示や読み込み中の表示は動かさない
      if (node.classList.contains('note') || node.querySelector('td[colspan]') && items.length === 1) return;
      const delay = firstFill ? Math.min(order, 12) * 28 : 0;
      order++;
      play(node, node.tagName === 'TR' ? 'm-row-in' : 'm-item-in', delay);
    });
  }
  const listObserver = new MutationObserver((records) => {
    const targets = new Set(records.map(r => r.target));
    for (const t of targets) if (listState.has(t)) scanList(t);
  });
  const listContainers = [
    ...document.querySelectorAll('tbody'),
    ...['backup-list', 'schedule-list', 'schedule-log', 'file-tree', 'cmd-list', 'editor-tabs']
      .map(id => document.getElementById(id)).filter(Boolean),
  ];
  for (const c of listContainers) {
    scanList(c);
    // 中身が「読み込み中」だけのときは、最初の描画で順に出す
    if (c.children.length <= 1) listState.set(c, new Set());
    listObserver.observe(c, { childList: true });
  }

  /* ── ログ：追加された行を左から滑り込ませる ── */
  const logContainer = document.getElementById('log-container');
  if (logContainer) {
    new MutationObserver((records) => {
      if (reduced()) return;
      const added = [];
      for (const r of records) for (const n of r.addedNodes) if (n.nodeType === 1) added.push(n);
      // 一度に大量に来たとき（最初の読み込みなど）は末尾の 30 行だけ動かす
      added.slice(-30).forEach(n => play(n, 'm-line-in'));
    }).observe(logContainer, { childList: true });
  }

  /* ── 数値：変わったら軽くちらつかせ、「–」から数値になったときは数え上げる ── */
  const PLACEHOLDERS = new Set(['', '–', '-', '—', '確認中...', '計測中']);
  const counting = new WeakMap(); // 要素 → { expected, raf }
  const lastText = new WeakMap();

  function countUp(node, to) {
    const m = /^(\D*?)(-?\d[\d,]*(?:\.\d+)?)(.*)$/s.exec(to);
    if (!m) return false;
    const [, prefix, numText, suffix] = m;
    const target = Number(numText.replace(/,/g, ''));
    if (!Number.isFinite(target) || target === 0) return false;
    const decimals = (numText.split('.')[1] || '').length;
    const grouped = numText.includes(',');
    const format = (v) => {
      const fixed = v.toFixed(decimals);
      return grouped ? Number(fixed).toLocaleString('ja-JP', { minimumFractionDigits: decimals, maximumFractionDigits: decimals }) : fixed;
    };
    const start = performance.now();
    const duration = 600;
    const state = { expected: null, raf: 0 };
    counting.set(node, state);
    const step = (now) => {
      // 数え上げの途中で本来の更新が来たら、そちらを優先してやめる
      if (counting.get(node) !== state || (state.expected !== null && node.textContent !== state.expected)) return;
      const t = Math.min(1, (now - start) / duration);
      const eased = 1 - Math.pow(1 - t, 3);
      state.expected = t < 1 ? prefix + format(target * eased) + suffix : to;
      node.textContent = state.expected;
      if (t < 1) state.raf = requestAnimationFrame(step);
      else counting.delete(node);
    };
    state.raf = requestAnimationFrame(step);
    return true;
  }

  const valueObserver = new MutationObserver((records) => {
    const nodes = new Set(records.map(r => (r.target.nodeType === 3 ? r.target.parentElement : r.target)));
    for (const node of nodes) {
      if (!node) continue;
      const text = node.textContent.trim();
      const state = counting.get(node);
      if (state && node.textContent === state.expected) continue; // 自分で書いた途中の値
      if (state) { cancelAnimationFrame(state.raf); counting.delete(node); }
      const before = lastText.get(node);
      lastText.set(node, text);
      if (before === undefined || before === text || reduced()) continue;
      if (PLACEHOLDERS.has(before) && countUp(node, node.textContent)) continue;
      play(node, 'm-tick');
    }
  });
  for (const node of document.querySelectorAll('.kpi-value, .m-value')) {
    lastText.set(node, node.textContent.trim());
    valueObserver.observe(node, { childList: true, characterData: true, subtree: true });
  }

  /* ── パンくず：タブ名が変わったら入れ替わるように出す ── */
  const crumb = document.getElementById('bc-current');
  if (crumb) {
    new MutationObserver(() => play(crumb, 'm-swap')).observe(crumb, { childList: true, characterData: true, subtree: true });
  }

  /* ── 更新ボタン：押したらアイコンを一回転させる ── */
  for (const id of ['dashboard-reload', 'explorer-refresh']) {
    const btn = document.getElementById(id);
    if (btn) btn.addEventListener('click', () => play(btn, 'm-spinning'));
  }
})();
