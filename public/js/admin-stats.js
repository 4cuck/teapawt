(() => {
  'use strict';

  const REFRESH_INTERVAL_SECONDS = 30;
  const FETCH_TIMEOUT_MS = 15000;
  const SVG_NS = 'http://www.w3.org/2000/svg';

  const VIEWBOX_WIDTH = 760;
  const PLOT_LEFT = 16;
  const PLOT_RIGHT = 744;
  const PLOT_WIDTH = 728;
  const PLOT_BOTTOM = 240;
  const PLOT_HEIGHT = 224;
  const CLICK_MAX_DRAG_PX = 6;
  const BRUSH_MIN_DRAG_PX = 8;

  let remaining = REFRESH_INTERVAL_SECONDS;
  let activeRefreshController = null;
  let refreshSequence = 0;
  let dashboardRefreshing = false;
  let accountActionInFlight = false;
  // Account auto-buy: unsaved edits to its settings, and a request in flight.
  let autobuyDirty = false;
  let autobuyBusy = false;
  // Anti-DDoS: the same two for its settings page.
  let gateDirty = false;
  let gateBusy = false;
  // Search pacing: the same two for /admin/stats/pacing.
  let pacingDirty = false;
  let pacingBusy = false;
  // Optional what-if account count typed in the search-pacing capacity preview.
  let pacingSimAccounts = null;
  let viewPacingSimAccounts = null;
  // Residential proxies: the same two for /admin/stats/proxies.
  let proxiesDirty = false;
  let proxiesBusy = false;
  // Android keyboxes: the same two for /admin/stats/keyboxes.
  let keyboxDirty = false;
  let keyboxBusy = false;
  // Content locker ads: the same two for /admin/stats/ads.
  let adsDirty = false;
  let adsBusy = false;

  // Persistent & live interactive chart state.
  let smoothWindow = 1;
  let chartGroup = 'all';
  let inspectorExpanded = false;
  let refreshPausedByUser = false;
  let routeSort = { column: 1, descending: true };
  let pointerOverCharts = false;
  let pinnedMinute = null;
  let hoverMinute = null;
  let chartState = null;
  let dragState = null;
  let hoverRafId = 0;
  let pendingHover = null;
  let pinHandledOnPointerUp = false;
  let suppressNextClick = false;
  const boundHitAreas = new WeakSet();

  function setHidden(element, isHidden) {
    if (!element) return;
    const hide = Boolean(isHidden);
    element.hidden = hide;
    if (hide) {
      element.setAttribute('hidden', '');
    } else {
      element.removeAttribute('hidden');
    }
  }

  function getMain(root) {
    const scope = root || document;
    return scope.getElementById('admin-stats-main') || scope.querySelector('main.admin-stats');
  }

  function isDashboardPage() {
    const main = getMain(document);
    if (!main) return false;
    const page = main.dataset.page;
    return (
      page === 'dashboard' ||
      page === 'overview' ||
      page === 'autobuy' ||
      page === 'recent' ||
      page === 'antiddos' ||
      page === 'pacing' ||
      page === 'proxies' ||
      page === 'grok' ||
      page === 'keyboxes'
    );
  }

  function isMultiRowAccountPage() {
    const page = getMain(document)?.dataset.page;
    return page === 'out' || page === 'recent';
  }

  function isRecentEditing() {
    if (accountActionInFlight) return true;
    if (document.querySelector('tr.admin-inline-editor:not([hidden])')) return true;
    const active = document.activeElement;
    return Boolean(
      active instanceof Element &&
      active.matches('input, select, textarea') &&
      active.closest('#recent-filters, .admin-inline-ct0-box')
    );
  }

  function isAutobuyEditing() {
    if (autobuyDirty || autobuyBusy) return true;
    const active = document.activeElement;
    return Boolean(
      active instanceof Element &&
      active.matches('input, select, textarea') &&
      active.closest('#autobuy-settings, #autobuy-manual, #autobuy-login')
    );
  }

  function isGateEditing() {
    if (gateDirty || gateBusy) return true;
    const active = document.activeElement;
    return Boolean(
      active instanceof Element &&
      active.matches('input, select, textarea') &&
      active.closest('#gate-settings, #search-gate-card')
    );
  }

  function isPacingEditing() {
    if (pacingDirty || pacingBusy) return true;
    const active = document.activeElement;
    return Boolean(
      active instanceof Element &&
      active.matches('input, select, textarea') &&
      active.closest('#pacing-settings, #view-pacing-settings, #filter-sync-settings, #search-check-settings, #refused-settings, #method-settings')
    );
  }

  function isProxiesEditing() {
    if (proxiesDirty || proxiesBusy) return true;
    const active = document.activeElement;
    return Boolean(
      active instanceof Element &&
      active.matches('input, select, textarea') &&
      active.closest('#proxies-settings')
    );
  }

  // A refresh would empty a half-pasted keybox and put the brand back to its
  // default, which would tag the next submission as the wrong phone.
  function isKeyboxEditing() {
    if (keyboxDirty || keyboxBusy) return true;
    const active = document.activeElement;
    return Boolean(
      active instanceof Element &&
      active.matches('input, select, textarea') &&
      active.closest('#keybox-submit, #keybox-filters')
    );
  }

  function isAdsEditing() {
    if (adsDirty || adsBusy) return true;
    const active = document.activeElement;
    return Boolean(
      active instanceof Element &&
      active.matches('input, select, textarea') &&
      active.closest('#ads-settings')
    );
  }

  function isRefreshPaused() {
    return Boolean(
      refreshPausedByUser ||
      pointerOverCharts ||
      pinnedMinute !== null ||
      (chartState && chartState.isZoomed) ||
      isAutobuyEditing() ||
      isRecentEditing() ||
      isGateEditing() ||
      isPacingEditing() ||
      isProxiesEditing() ||
      isKeyboxEditing() ||
      isAdsEditing()
    );
  }

  function resolveSessionId(trigger) {
    if (trigger) {
      if (trigger.dataset.session) return trigger.dataset.session;
      if (trigger.dataset.sessionId) return trigger.dataset.sessionId;
      const scoped = trigger.closest('[data-session], [data-session-id]');
      if (scoped) {
        if (scoped.dataset.session) return scoped.dataset.session;
        if (scoped.dataset.sessionId) return scoped.dataset.sessionId;
      }
    }
    const main = getMain(document);
    if (main) {
      if (main.dataset.session) return main.dataset.session;
      if (main.dataset.sessionId) return main.dataset.sessionId;
    }
    const match = window.location.pathname.match(/^\/admin\/stats\/sessions\/([^/?#]+)/);
    return match ? decodeURIComponent(match[1]) : null;
  }

  function applyNoticeTone(element, tone) {
    if (!element) return;
    element.classList.remove('admin-notice--ok', 'admin-notice--warn', 'admin-notice--error');
    element.classList.add('admin-notice');
    if (tone === 'ok') {
      element.classList.add('admin-notice--ok');
    } else if (tone === 'warn') {
      element.classList.add('admin-notice--warn');
    } else if (tone === 'error') {
      element.classList.add('admin-notice--error');
    }
  }

  function setStatusBanner(element, message, tone) {
    if (!element) return;
    if (!message) {
      element.textContent = '';
      setHidden(element, true);
      return;
    }
    element.textContent = message;
    applyNoticeTone(element, tone);
    setHidden(element, false);
  }

  // Reuse formatters across table rows, refreshes and pointer movements.
  const timeFormats = new Map();
  function localTimeLabel(date, mode = 'full') {
    try {
      if (!timeFormats.has(mode)) {
        timeFormats.set(mode, new Intl.DateTimeFormat(undefined, {
          year: mode === 'full' ? 'numeric' : undefined,
          month: mode === 'clock' ? undefined : '2-digit',
          day: mode === 'clock' ? undefined : '2-digit',
          hour: '2-digit',
          minute: '2-digit',
          second: mode === 'minute' ? undefined : '2-digit',
          hour12: true,
          timeZoneName: 'short'
        }));
      }
      return timeFormats.get(mode).format(date);
    } catch (error) {
      return date.toLocaleString();
    }
  }

  // Rewrite every <time datetime="…Z"> to the viewer's local time, keeping the
  // original UTC string as a hover title. The datetime attribute (machine UTC)
  // is left untouched, so this is idempotent across auto-refreshes.
  function localizeTimes(root) {
    const scope = root && typeof root.querySelectorAll === 'function' ? root : document;
    const nodes = scope.querySelectorAll('time[datetime]');
    for (const node of nodes) {
      const iso = node.getAttribute('datetime');
      if (!iso) continue;
      const date = new Date(iso);
      if (Number.isNaN(date.getTime())) continue;
      const original = node.dataset.utc || node.textContent.trim();
      node.dataset.utc = original;
      const mode = node.closest('.stats-header') ? 'clock'
        : node.closest('.admin-verdict-main, #stats-rows') ? 'minute' : 'full';
      node.textContent = localTimeLabel(date, mode);
      if (original) node.title = original;
    }
  }

  function getErrorBanner() {
    return (
      document.getElementById('stats-status') ||
      document.getElementById('autobuy-status') ||
      document.getElementById('recent-status') ||
      document.getElementById('gate-status') ||
      document.getElementById('out-status') ||
      document.getElementById('investigation-status') ||
      document.getElementById('account-action-status') ||
      document.getElementById('ct0-status') ||
      document.getElementById('probe-status')
    );
  }

  function getAccountStatusElement(contextElement) {
    if (contextElement) {
      const inlineBox = contextElement.closest('.admin-inline-ct0-box, .admin-ct0-panel');
      if (inlineBox) {
        const localStatus = inlineBox.querySelector('.admin-inline-ct0-status, #ct0-status');
        if (localStatus) return localStatus;
      }
    }
    return (
      document.getElementById('account-action-status') ||
      document.getElementById('recent-status') ||
      document.getElementById('out-status') ||
      document.getElementById('probe-status')
    );
  }

  function syncCountdownText() {
    const countdown = document.getElementById('stats-countdown');
    if (!countdown) return;
    const toggle = document.getElementById('stats-refresh-toggle');
    const paused = isRefreshPaused();
    if (!toggle) {
      countdown.textContent = paused ? 'Paused' : `${remaining}s`;
      return;
    }
    const stale = document.querySelector('#stats-status.admin-notice--error:not([hidden])');
    setHidden(toggle, false);
    toggle.setAttribute('aria-pressed', String(!refreshPausedByUser));
    toggle.title = refreshPausedByUser ? 'Resume automatic refresh'
      : paused ? 'Waiting while you inspect or edit. Click to pause automatic refresh.'
        : 'Pause automatic refresh';
    toggle.dataset.state = paused ? 'paused' : stale ? 'retry' : 'live';
    countdown.textContent = dashboardRefreshing ? 'Updating…'
      : refreshPausedByUser ? 'Paused'
        : paused ? 'On hold' : `${stale ? 'Retry' : 'Auto'} · ${remaining}s`;
  }

  // ── Formatting & Time-Series Math (matching src/views/admin_stats.rs) ──────

  function pad2(num) {
    return String(num).padStart(2, '0');
  }

  function formatPanelVal(value, unit) {
    if (!Number.isFinite(value)) return '—';
    if (unit === 'ms') {
      return `${Math.round(value)} ms`;
    }
    if (unit === '%' || (value > 0 && value < 0.1)) {
      const label = value > 0 && value < 0.01 ? '<0.01' : (Math.round(value * 100) / 100).toFixed(2);
      return unit === '%' ? `${label}%` : label;
    }
    if (value >= 100 || Math.abs(value - Math.round(value)) < 0.05) {
      return `${Math.round(value)}`;
    }
    return (Math.round(value * 10) / 10).toFixed(1);
  }

  function formatLatency(value, samples) {
    const mean = formatPanelVal(value, 'ms');
    return samples > 0 ? `${mean} (n=${samples})` : mean;
  }

  // Compact chart-axis label in the viewer's local time, with an a/p marker.
  function axisTimeLabel(unixSeconds, includeDate) {
    if (!Number.isFinite(unixSeconds)) return '';
    const date = new Date(Math.trunc(unixSeconds) * 1000);
    if (Number.isNaN(date.getTime())) return '';
    const rawHours = date.getHours();
    const marker = rawHours >= 12 ? 'p' : 'a';
    const hour12 = ((rawHours + 11) % 12) + 1;
    const hours = pad2(hour12);
    const minutes = pad2(date.getMinutes());
    if (includeDate) {
      const month = pad2(date.getMonth() + 1);
      const day = pad2(date.getDate());
      return `${month}-${day} ${hours}:${minutes}${marker}`;
    }
    return `${hours}:${minutes} ${marker === 'p' ? 'PM' : 'AM'}`;
  }

  const METRICS = [
    'incoming', 'answered', 'empty', 'rejected', 'rate_limited', 'failed',
    'other', 'challenged', 'error_rate', 'answered_latency', 'latency'
  ];

  function parseSeriesRows(rawJson) {
    if (!rawJson) return [];
    let parsed;
    try {
      parsed = JSON.parse(rawJson);
    } catch {
      return [];
    }
    if (!Array.isArray(parsed)) return [];
    const samples = [];
    for (const row of parsed) {
      if (!Array.isArray(row) || row.length < 11) continue;
      // Older pages have only the all-completed mean at index 10. Never
      // infer measured answers from the outcome rate or coerce null to zero.
      const completedSamples = row[12] ?? null;
      const answeredSamples = row[13] ?? 0;
      const admitted = row[15] ?? (row[2] + row[5] + row[6]);
      samples.push({
        minute: Number(row[0]) || 0,
        incoming: Number(row[1]) || 0,
        answered: Number(row[2]) || 0,
        empty: Number(row[3]) || 0,
        rejected: Number(row[4]) || 0,
        rate_limited: Number(row[5]) || 0,
        failed: Number(row[6]) || 0,
        other: Number(row[7]) || 0,
        challenged: Number(row[8]) || 0,
        error_rate: admitted > 0 && Number.isFinite(row[9]) ? row[9] : null,
        latency: Number.isFinite(row[10]) && completedSamples !== 0 ? row[10] : null,
        answered_latency: Number.isFinite(row[11]) && answeredSamples > 0 ? row[11] : null,
        latency_samples: completedSamples,
        answered_latency_samples: answeredSamples,
        recorded_minutes: row[14] ?? null,
        admitted
      });
    }
    samples.sort((a, b) => a.minute - b.minute);
    return samples;
  }

  // Match the server's denominators, including partial hours. Never take the
  // arithmetic mean of fault percentages from differently sized samples.
  function metricStats(samples, key, start = 0, end = samples.length) {
    const timing = key === 'latency' || key === 'answered_latency';
    const countKey = timing ? `${key}_samples` : key === 'error_rate' ? 'admitted' : 'recorded_minutes';
    let sum = 0;
    let count = 0;
    let knownCount = true;
    for (let i = start; i < end; i += 1) {
      const item = samples[i];
      if (!Number.isFinite(item[key])) continue;
      const weight = item[countKey];
      if (weight === null) {
        // Legacy chart rows can only be averaged by point. Don't report a
        // number of points as the number of requests in the inspector.
        knownCount = false;
        sum += item[key];
        count += 1;
      } else {
        const total = item[key] * weight;
        // The raw means come from integer counts or milliseconds. Older
        // hourly rows lack the number of recorded minutes for their rates.
        sum += timing || item.recorded_minutes !== null ? Math.round(total) : total;
        count += weight;
      }
    }
    return { mean: count > 0 ? sum / count : null, count: knownCount ? count : null };
  }

  function computeSmoothedSamples(rawSamples, windowSize, maxGap) {
    if (windowSize <= 1 || rawSamples.length === 0) {
      return rawSamples.slice();
    }

    // Three-point moving average. Missing neighbors, missing measurements
    // and the edges of a zoom selection are all hard boundaries.
    return rawSamples.map((sample, index) => {
      const before = rawSamples[index - 1];
      const after = rawSamples[index + 1];
      const lo = before && sample.minute - before.minute <= maxGap ? index - 1 : index;
      const hi = after && after.minute - sample.minute <= maxGap ? index + 2 : index + 1;
      const smoothed = { ...sample };
      for (const key of METRICS) {
        if (sample[key] === null) continue;
        const stats = metricStats(rawSamples, key, lo, hi);
        smoothed[key] = stats.mean;
        if (key === 'latency' || key === 'answered_latency') {
          smoothed[`${key}_samples`] = stats.count;
        }
      }
      return smoothed;
    });
  }

  function lowerBoundMinute(samples, targetMinute) {
    let lo = 0;
    let hi = samples.length;
    while (lo < hi) {
      const mid = (lo + hi) >>> 1;
      if (samples[mid].minute < targetMinute) {
        lo = mid + 1;
      } else {
        hi = mid;
      }
    }
    return lo;
  }

  function upperBoundMinute(samples, targetMinute) {
    let lo = 0;
    let hi = samples.length;
    while (lo < hi) {
      const mid = (lo + hi) >>> 1;
      if (samples[mid].minute <= targetMinute) {
        lo = mid + 1;
      } else {
        hi = mid;
      }
    }
    return lo;
  }

  function findSampleByMinute(samples, minute) {
    if (minute === null || minute === undefined) return null;
    const idx = lowerBoundMinute(samples, minute);
    if (idx < samples.length && samples[idx].minute === minute) {
      return samples[idx];
    }
    return null;
  }

  function findNearestVisibleSample(state, targetUnix) {
    const samples = state.displaySamples;
    const index = lowerBoundMinute(samples, targetUnix);
    const prev = samples[index - 1];
    const next = samples[index];
    const nearest = !prev || (next && next.minute - targetUnix < targetUnix - prev.minute) ? next : prev;
    // Don't snap to a distant reading when the pointer is in a data gap.
    return nearest && Math.abs(targetUnix - nearest.minute) <= state.maxGap / 2 ? nearest : null;
  }

  function xAtMinute(state, minute) {
    const span = Math.max(0, state.zoomEnd - state.zoomStart);
    const spanDenom = Math.max(60, span);
    const clamped = Math.min(Math.max(minute - state.zoomStart, 0), span);
    return PLOT_LEFT + PLOT_WIDTH * (clamped / spanDenom);
  }

  function yAtValue(value, maximum) {
    const maxSafe = Math.max(1, maximum);
    const clamped = Math.min(Math.max(value, 0), maxSafe);
    return PLOT_BOTTOM - PLOT_HEIGHT * (clamped / maxSafe);
  }

  function clientXToViewX(svg, clientX) {
    const rect = svg.getBoundingClientRect();
    let rawViewX;
    if (rect.width > 0) {
      rawViewX = ((clientX - rect.left) / rect.width) * VIEWBOX_WIDTH;
    } else {
      rawViewX = clientX;
    }
    return Math.min(Math.max(rawViewX, PLOT_LEFT), PLOT_RIGHT);
  }

  function viewXToUnix(state, viewX) {
    const span = Math.max(0, state.zoomEnd - state.zoomStart);
    const spanDenom = Math.max(60, span);
    const ratio = (viewX - PLOT_LEFT) / PLOT_WIDTH;
    return state.zoomStart + ratio * spanDenom;
  }

  // ── Synchronized Inspector, Crosshair, Pinning, Brush Zoom & Redraw ────────

  function isPanelVisible(panel) {
    return Boolean(panel && panel.figure && panel.figure.isConnected && !panel.figure.closest('[hidden]'));
  }

  function buildInspectorItem(label, valueText) {
    const item = document.createElement('div');
    item.className = 'admin-inspector-item';
    const dt = document.createElement('span');
    dt.className = 'admin-inspector-label';
    dt.textContent = label;
    const dd = document.createElement('strong');
    dd.className = 'admin-inspector-value';
    dd.textContent = valueText;
    item.replaceChildren(dt, dd);
    return item;
  }

  function renderInspector(sample, locked) {
    if (!chartState) return;
    const { displaySamples, scrubber, inspectorTime, inspectorValues } = chartState;
    const point = sample || displaySamples.at(-1);
    if (!point || !scrubber || !inspectorTime) return;
    const date = new Date(point.minute * 1000);
    const time = localTimeLabel(date, 'minute');
    const mode = locked ? 'Pinned' : sample ? 'Inspect' : 'Latest';
    const rate = key => formatPanelVal(point[key], 'req/min');
    const faults = formatPanelVal(point.error_rate, '%');
    inspectorTime.textContent = `${mode} · ${time}`;
    inspectorTime.title = date.toISOString();
    scrubber.value = String(lowerBoundMinute(displaySamples, point.minute));
    scrubber.setAttribute('aria-valuetext',
      `${time}, ${rate('incoming')} incoming, ${rate('answered')} answered per minute, ` +
      `${faults} faults, ${formatPanelVal(point.answered_latency, 'ms')} answered latency`
    );

    if (!inspectorExpanded || !inspectorValues) return;
    inspectorValues.replaceChildren(
      buildInspectorItem('Incoming/min', rate('incoming')),
      buildInspectorItem('Answered/min', `${rate('answered')} (${rate('empty')} empty)`),
      buildInspectorItem('Fault share', faults),
      buildInspectorItem('Other 429s / failed per min', `${rate('rate_limited')} / ${rate('failed')}`),
      buildInspectorItem('Answered latency', formatLatency(point.answered_latency, point.answered_latency_samples)),
      buildInspectorItem('All latency', formatLatency(point.latency, point.latency_samples)),
      buildInspectorItem('Denied / challenged per min', `${rate('rejected')} / ${rate('challenged')}`),
      buildInspectorItem('Other/min', rate('other'))
    );
  }

  function syncPinnedRowHighlight() {
    const tbody = document.getElementById('stats-rows');
    if (!tbody) return;
    const step = chartState?.hourly ? 3600 : 60;
    for (const row of tbody.querySelectorAll('tr[data-minute]')) {
      const minute = Number(row.dataset.minute);
      row.classList.toggle('is-highlighted',
        pinnedMinute !== null && minute >= pinnedMinute && minute < pinnedMinute + step
      );
    }
  }

  function syncChartGroup() {
    if (!chartState) return;
    const { content, panels } = chartState;
    content.dataset.chartView = chartGroup;
    for (const button of content.querySelectorAll('[data-chart-group]')) {
      button.setAttribute('aria-pressed', String(button.dataset.chartGroup === chartGroup));
    }
    for (const { figure } of panels) {
      setHidden(figure, chartGroup !== 'all' && figure.dataset.category !== chartGroup);
    }
    setHidden(content.querySelector('#stats-outcomes'), chartGroup !== 'all' && chartGroup !== 'outcomes');
  }

  function syncToolbarButtons() {
    if (!chartState) return;
    const { content, scrubber, displaySamples, isZoomed } = chartState;
    for (const button of content.querySelectorAll('[data-smooth]')) {
      button.setAttribute('aria-pressed', String(Number(button.dataset.smooth) === smoothWindow));
    }
    if (scrubber) {
      scrubber.max = String(Math.max(0, displaySamples.length - 1));
      scrubber.disabled = displaySamples.length < 2;
    }
    // Keep the slider width stable while dragging it to pin a point.
    const unpin = content.querySelector('#chart-unpin');
    const reset = content.querySelector('#chart-reset-zoom');
    if (unpin) unpin.disabled = pinnedMinute === null;
    if (reset) reset.disabled = !isZoomed;
    document.getElementById('chart-values-toggle')?.setAttribute('aria-expanded', String(inspectorExpanded));
    setHidden(chartState.inspectorValues, !inspectorExpanded);
  }

  function hideCrosshairAndHover() {
    if (!chartState) return;
    for (const panel of chartState.panels) {
      setHidden(panel.crosshair, true);
      setHidden(panel.hoverRing, true);
      setHidden(panel.hoverDot, true);
      setHidden(panel.hoverVal, true);
      setHidden(panel.statLast, false);
      if (panel.lastLabel) panel.lastLabel.textContent = 'Last';
    }
    renderInspector(null, false);
  }

  function renderSynchronizedSample(sample, locked) {
    if (!chartState || !sample) {
      hideCrosshairAndHover();
      return;
    }

    // If zoomed and the sample lies outside [zoomStart, zoomEnd], hide hover markers.
    if (
      chartState.isZoomed &&
      (sample.minute < chartState.zoomStart || sample.minute > chartState.zoomEnd)
    ) {
      hideCrosshairAndHover();
      return;
    }

    const cx = xAtMinute(chartState, sample.minute);
    const cxStr = cx.toFixed(2);
    const label = axisTimeLabel(sample.minute, chartState.includeDate);

    for (const panel of chartState.panels) {
      if (!isPanelVisible(panel)) continue;
      const value = sample[panel.key];

      if (panel.crosshair) {
        panel.crosshair.setAttribute('x1', cxStr);
        panel.crosshair.setAttribute('x2', cxStr);
        setHidden(panel.crosshair, false);
      }
      if (panel.hoverVal) {
        panel.hoverVal.textContent = formatPanelVal(value, panel.unit);
        if (panel.lastLabel) panel.lastLabel.textContent = label;
        setHidden(panel.statLast, true);
        setHidden(panel.hoverVal, false);
      }
      if (!Number.isFinite(value)) {
        setHidden(panel.hoverRing, true);
        setHidden(panel.hoverDot, true);
        continue;
      }
      const cyStr = yAtValue(value, panel.maximum).toFixed(2);
      if (panel.hoverRing) {
        panel.hoverRing.setAttribute('cx', cxStr);
        panel.hoverRing.setAttribute('cy', cyStr);
        setHidden(panel.hoverRing, false);
      }
      if (panel.hoverDot) {
        panel.hoverDot.setAttribute('cx', cxStr);
        panel.hoverDot.setAttribute('cy', cyStr);
        setHidden(panel.hoverDot, false);
      }
    }

    renderInspector(sample, locked);
  }

  function syncActiveInspection() {
    if (!chartState) return;
    if (pinnedMinute !== null) {
      const pinnedSample = findSampleByMinute(chartState.displaySamples, pinnedMinute);
      if (pinnedSample) {
        renderSynchronizedSample(pinnedSample, true);
        return;
      }
    }
    if (pointerOverCharts && hoverMinute !== null) {
      const hoveredSample = findSampleByMinute(chartState.displaySamples, hoverMinute);
      if (hoveredSample) {
        renderSynchronizedSample(hoveredSample, false);
        return;
      }
    }
    hideCrosshairAndHover();
  }

  function hideAllBrushes() {
    if (!chartState) return;
    for (const panel of chartState.panels) {
      if (panel.brush) {
        panel.brush.setAttribute('x', String(PLOT_LEFT));
        panel.brush.setAttribute('width', '0');
        setHidden(panel.brush, true);
      }
    }
  }

  function renderBrushAcrossPanels(startViewX, currentViewX) {
    if (!chartState) return;
    const x = Math.min(startViewX, currentViewX);
    const width = Math.max(1, Math.abs(currentViewX - startViewX));
    const xStr = x.toFixed(2);
    const widthStr = width.toFixed(2);
    for (const panel of chartState.panels) {
      if (!isPanelVisible(panel) || !panel.brush) continue;
      panel.brush.setAttribute('x', xStr);
      panel.brush.setAttribute('width', widthStr);
      setHidden(panel.brush, false);
    }
  }

  function computePanelMaximum(panel, visibleSamples) {
    let peak = 0;
    for (const sample of visibleSamples) {
      const val = sample[panel.key];
      if (Number.isFinite(val) && val > peak) peak = val;
    }
    const thresholdFloor = panel.threshold !== null ? panel.threshold : 0;
    return Math.max(peak, thresholdFloor, 1);
  }

  function updateTimeAxis(panel, state) {
    const midUnix = Math.floor((state.zoomStart + state.zoomEnd) / 2);
    panel.xaxisStart.textContent = axisTimeLabel(state.zoomStart, state.includeDate);
    panel.xaxisMid.textContent = axisTimeLabel(midUnix, state.includeDate);
    panel.xaxisEnd.textContent = axisTimeLabel(state.zoomEnd, state.includeDate);
  }

  function redrawPanel(panel, state, visibleSamples, rawSamples) {
    const unit = panel.unit;
    let peak = null;
    const count = visibleSamples.length;
    const latest = count > 0 ? visibleSamples[count - 1][panel.key] : null;

    for (let i = 0; i < count; i += 1) {
      const val = visibleSamples[i][panel.key];
      if (!Number.isFinite(val)) continue;
      if (peak === null || val > peak) peak = val;
    }

    // Use each request once in the selected range, even when the displayed
    // points are overlapping three-point averages.
    const mean = metricStats(rawSamples, panel.key).mean;
    const thresholdFloor = panel.threshold !== null ? panel.threshold : 0;
    const maximum = Math.max(peak ?? 0, thresholdFloor, 1);
    panel.maximum = maximum;

    setHidden(panel.empty, peak !== null);
    setHidden(panel.chart, peak === null);
    setHidden(panel.xaxis, peak === null);

    const segments = [];
    let prevMinute = null;
    for (let i = 0; i < count; i += 1) {
      const sample = visibleSamples[i];
      const val = sample[panel.key];
      if (!Number.isFinite(val)) {
        prevMinute = null;
        continue;
      }
      const pt = {
        x: xAtMinute(state, sample.minute),
        y: yAtValue(val, maximum)
      };
      if (
        prevMinute !== null &&
        sample.minute - prevMinute <= state.maxGap &&
        segments.length > 0
      ) {
        segments[segments.length - 1].push(pt);
      } else {
        segments.push([pt]);
      }
      prevMinute = sample.minute;
    }

    const lineParts = [];
    const areaParts = [];
    const dotNodes = [];

    for (const seg of segments) {
      if (seg.length === 1) {
        const circle = document.createElementNS(SVG_NS, 'circle');
        circle.setAttribute('class', 'stats-dot');
        circle.setAttribute('cx', seg[0].x.toFixed(2));
        circle.setAttribute('cy', seg[0].y.toFixed(2));
        circle.setAttribute('r', '4');
        dotNodes.push(circle);
        continue;
      }
      if (seg.length > 1) {
        const first = seg[0];
        const last = seg[seg.length - 1];
        let lineSeg = `M${first.x.toFixed(2)} ${first.y.toFixed(2)}`;
        for (let i = 1; i < seg.length; i += 1) {
          lineSeg += ` L${seg[i].x.toFixed(2)} ${seg[i].y.toFixed(2)}`;
        }
        lineParts.push(lineSeg);
        areaParts.push(
          `${lineSeg} L${last.x.toFixed(2)} ${PLOT_BOTTOM} L${first.x.toFixed(2)} ${PLOT_BOTTOM} Z`
        );
      }
    }

    if (panel.line) {
      panel.line.setAttribute('d', lineParts.join(' '));
    }
    if (panel.area) {
      panel.area.setAttribute('d', areaParts.join(' '));
    }
    if (panel.dots) {
      panel.dots.replaceChildren(...dotNodes);
    }
    if (panel.thresholdEl && panel.threshold !== null) {
      const thY = yAtValue(panel.threshold, maximum);
      panel.thresholdEl.setAttribute('d', `M${PLOT_LEFT} ${thY.toFixed(2)} H${PLOT_RIGHT}`);
    }

    if (panel.axisMax) {
      panel.axisMax.textContent = formatPanelVal(maximum, unit);
    }
    if (panel.axisMid) {
      panel.axisMid.textContent = formatPanelVal(maximum / 2, unit);
    }

    updateTimeAxis(panel, state);
    if (panel.statLast) {
      panel.statLast.textContent = formatPanelVal(latest, unit);
    }
    if (panel.statAvg) {
      panel.statAvg.textContent = formatPanelVal(mean, unit);
    }
    if (panel.statPeak) {
      panel.statPeak.textContent = formatPanelVal(peak, unit);
    }
  }

  function redrawAllPanels() {
    if (!chartState) return;
    const { rawSamples, zoomStart, zoomEnd, maxGap } = chartState;
    const selected = rawSamples.slice(
      lowerBoundMinute(rawSamples, zoomStart), upperBoundMinute(rawSamples, zoomEnd)
    );
    chartState.displaySamples = computeSmoothedSamples(selected, smoothWindow, maxGap);
    for (const panel of chartState.panels) {
      redrawPanel(panel, chartState, chartState.displaySamples, selected);
    }
    syncToolbarButtons();
    syncActiveInspection();
  }

  function flushPendingHover() {
    if (hoverRafId) {
      window.cancelAnimationFrame(hoverRafId);
      hoverRafId = 0;
    }
    const next = pendingHover;
    pendingHover = null;
    if (!next || !chartState) return;

    const viewX = clientXToViewX(next.svg, next.clientX);
    if (dragState && dragState.brushing) {
      renderBrushAcrossPanels(dragState.startViewX, viewX);
    }

    const targetUnix = viewXToUnix(chartState, viewX);
    const nearest = findNearestVisibleSample(chartState, targetUnix);
    const minute = nearest?.minute ?? null;
    if (minute === hoverMinute) return;
    hoverMinute = minute;

    if (pinnedMinute === null) {
      renderSynchronizedSample(nearest, false);
    }
  }

  function scheduleHoverUpdate(svg, clientX) {
    pendingHover = { svg, clientX };
    if (hoverRafId) return;
    hoverRafId = window.requestAnimationFrame(() => {
      hoverRafId = 0;
      flushPendingHover();
    });
  }

  function setPinnedMinute(nextMinute) {
    pinnedMinute = nextMinute;
    syncPinnedRowHighlight();
    syncToolbarButtons();
    syncActiveInspection();
    syncCountdownText();
  }

  function unpinSample() {
    if (pinnedMinute === null) return;
    setPinnedMinute(null);
  }

  function togglePinAtClientX(svg, clientX) {
    if (!chartState || chartState.displaySamples.length === 0) return;
    const viewX = clientXToViewX(svg, clientX);
    const targetUnix = viewXToUnix(chartState, viewX);
    const nearest = findNearestVisibleSample(chartState, targetUnix);
    if (!nearest) return;

    hoverMinute = nearest.minute;
    if (pinnedMinute === nearest.minute) {
      setPinnedMinute(null);
    } else {
      setPinnedMinute(nearest.minute);
    }
  }

  function applyZoomRange(minViewX, maxViewX) {
    if (!chartState) return;
    const rawStart = Math.round(viewXToUnix(chartState, minViewX));
    const rawEnd = Math.round(viewXToUnix(chartState, maxViewX));
    const minStep = chartState.hourly ? 3600 : 60;

    let nextStart = Math.max(chartState.windowStart, Math.min(rawStart, chartState.windowEnd));
    let nextEnd = Math.max(chartState.windowStart, Math.min(rawEnd, chartState.windowEnd));
    if (nextEnd < nextStart) {
      const swap = nextStart;
      nextStart = nextEnd;
      nextEnd = swap;
    }

    if (nextEnd - nextStart < minStep) {
      const center = Math.round((nextStart + nextEnd) / 2);
      nextStart = Math.max(chartState.windowStart, center - Math.ceil(minStep / 2));
      nextEnd = Math.min(chartState.windowEnd, nextStart + minStep);
      nextStart = Math.max(chartState.windowStart, nextEnd - minStep);
    }

    if (lowerBoundMinute(chartState.rawSamples, nextStart) >= upperBoundMinute(chartState.rawSamples, nextEnd)) {
      return;
    }
    chartState.zoomStart = nextStart;
    chartState.zoomEnd = nextEnd;
    chartState.isZoomed =
      nextStart > chartState.windowStart || nextEnd < chartState.windowEnd;

    if (
      pinnedMinute !== null &&
      (pinnedMinute < chartState.zoomStart || pinnedMinute > chartState.zoomEnd)
    ) {
      pinnedMinute = null;
      syncPinnedRowHighlight();
    }

    redrawAllPanels();
    syncCountdownText();
  }

  function resetZoom() {
    if (!chartState || !chartState.isZoomed) return;
    chartState.zoomStart = chartState.windowStart;
    chartState.zoomEnd = chartState.windowEnd;
    chartState.isZoomed = false;
    hideAllBrushes();
    redrawAllPanels();
    syncCountdownText();
  }

  function setSmoothMode(nextWindow) {
    smoothWindow = nextWindow === 3 ? 3 : 1;
    redrawAllPanels();
  }

  function finishPointerGesture(event, cancelled) {
    if (!dragState || dragState.pointerId !== event.pointerId) return;
    const active = dragState;
    dragState = null;

    try {
      active.hitArea.releasePointerCapture(event.pointerId);
    } catch {
      // Synthetic pointer events may not hold capture.
    }

    flushPendingHover();
    hideAllBrushes();

    if (cancelled) {
      return;
    }

    const dxPx = Math.abs(event.clientX - active.startClientX);
    if (active.brushing || dxPx >= BRUSH_MIN_DRAG_PX) {
      const endViewX = clientXToViewX(active.svg, event.clientX);
      const minViewX = Math.min(active.startViewX, endViewX);
      const maxViewX = Math.max(active.startViewX, endViewX);
      suppressNextClick = true;
      window.setTimeout(() => {
        suppressNextClick = false;
      }, 0);
      applyZoomRange(minViewX, maxViewX);
      if (pointerOverCharts) {
        scheduleHoverUpdate(active.svg, event.clientX);
        flushPendingHover();
      }
      return;
    }

    if (dxPx < CLICK_MAX_DRAG_PX) {
      pinHandledOnPointerUp = true;
      window.setTimeout(() => {
        pinHandledOnPointerUp = false;
      }, 0);
      togglePinAtClientX(active.svg, event.clientX);
    }
  }

  function bindHitAreaListeners(hitArea, svg) {
    if (!hitArea || !svg || boundHitAreas.has(hitArea)) return;
    boundHitAreas.add(hitArea);

    hitArea.addEventListener('pointerenter', () => {
      if (!pointerOverCharts) {
        pointerOverCharts = true;
        syncCountdownText();
      }
    });

    hitArea.addEventListener('pointerdown', (event) => {
      if (typeof event.button === 'number' && event.button !== 0) return;
      pinHandledOnPointerUp = false;
      suppressNextClick = false;
      pointerOverCharts = true;
      syncCountdownText();

      const startViewX = clientXToViewX(svg, event.clientX);
      dragState = {
        pointerId: event.pointerId,
        hitArea,
        svg,
        startClientX: event.clientX,
        startViewX,
        brushing: false
      };

      try {
        hitArea.setPointerCapture(event.pointerId);
      } catch {
        // Ignore when dispatched synthetically without active browser pointer id.
      }
    });

    hitArea.addEventListener('pointermove', (event) => {
      if (!pointerOverCharts) {
        pointerOverCharts = true;
        syncCountdownText();
      }
      if (dragState && dragState.pointerId === event.pointerId) {
        const dxPx = Math.abs(event.clientX - dragState.startClientX);
        if (dxPx >= BRUSH_MIN_DRAG_PX) {
          dragState.brushing = true;
          renderBrushAcrossPanels(dragState.startViewX, clientXToViewX(svg, event.clientX));
        }
      }
      scheduleHoverUpdate(svg, event.clientX);
    });

    hitArea.addEventListener('pointerup', (event) => {
      finishPointerGesture(event, false);
    });

    hitArea.addEventListener('pointercancel', (event) => {
      finishPointerGesture(event, true);
    });

    hitArea.addEventListener('pointerleave', () => {
      if (dragState && dragState.hitArea === hitArea) return;
      flushPendingHover();
      pointerOverCharts = false;
      hoverMinute = null;
      if (pinnedMinute === null) {
        hideCrosshairAndHover();
      }
      syncCountdownText();
    });

    hitArea.addEventListener('click', (event) => {
      if (suppressNextClick) {
        suppressNextClick = false;
        return;
      }
      if (pinHandledOnPointerUp) {
        pinHandledOnPointerUp = false;
        return;
      }
      togglePinAtClientX(svg, event.clientX);
    });

    hitArea.addEventListener('dblclick', (event) => {
      event.preventDefault();
      resetZoom();
    });
  }

  function initCharts() {
    if (hoverRafId) {
      window.cancelAnimationFrame(hoverRafId);
      hoverRafId = 0;
    }
    pendingHover = null;
    dragState = null;
    pointerOverCharts = false;
    hoverMinute = null;

    const main = getMain(document);
    const content = main ? main.querySelector('.admin-stats-content[data-series]') : null;
    if (!content) {
      pinnedMinute = null;
      chartState = null;
      return;
    }

    const rawSamples = parseSeriesRows(content.dataset.series);
    const hourly = content.dataset.hourly === 'true';
    const includeDate = content.dataset.includeDate === 'true';
    const maxGap = hourly ? 3600 : 60;

    let windowStart = Number.parseInt(content.dataset.windowStart || '', 10);
    let windowEnd = Number.parseInt(content.dataset.windowEnd || '', 10);
    if (!Number.isFinite(windowStart) || !Number.isFinite(windowEnd)) {
      windowStart = rawSamples.length > 0 ? rawSamples[0].minute : 0;
      windowEnd = rawSamples.length > 0 ? rawSamples[rawSamples.length - 1].minute : 0;
    }

    // A manual refresh can move the window. Retain a selection only while
    // its timestamps are still in the new dataset.
    const keepZoom = chartState?.isZoomed && chartState.hourly === hourly &&
      chartState.zoomStart >= windowStart && chartState.zoomEnd <= windowEnd &&
      lowerBoundMinute(rawSamples, chartState.zoomStart) < upperBoundMinute(rawSamples, chartState.zoomEnd);
    if (!findSampleByMinute(rawSamples, pinnedMinute)) pinnedMinute = null;
    const panels = [];

    for (const figure of content.querySelectorAll('figure.admin-panel')) {
      const svg = figure.querySelector('svg.admin-panel-svg');
      if (!svg) continue;
      const key = figure.dataset.panelKey || '';
      const unit = figure.dataset.unit || '';
      const rawThreshold = figure.dataset.threshold;
      const parsedThreshold =
        rawThreshold !== undefined && rawThreshold !== '' ? Number(rawThreshold) : Number.NaN;
      const threshold = Number.isFinite(parsedThreshold) ? parsedThreshold : null;
      const hitArea = svg.querySelector('.stats-hit-area');

      const panelObj = {
        figure,
        svg,
        key,
        unit,
        threshold,
        maximum: 1,
        empty: figure.querySelector('[data-panel-empty]'),
        chart: figure.querySelector('.admin-chart'),
        xaxis: figure.querySelector('.admin-panel-xaxis'),
        hoverVal: figure.querySelector('[data-hover-val]'),
        lastLabel: figure.querySelector('[data-last-label]'),
        statLast: figure.querySelector('dd[data-stat="last"]'),
        statAvg: figure.querySelector('dd[data-stat="avg"]'),
        statPeak: figure.querySelector('dd[data-stat="peak"]'),
        axisMax: figure.querySelector('[data-axis="max"]'),
        axisMid: figure.querySelector('[data-axis="mid"]'),
        xaxisStart: figure.querySelector('[data-xaxis="start"]'),
        xaxisMid: figure.querySelector('[data-xaxis="mid"]'),
        xaxisEnd: figure.querySelector('[data-xaxis="end"]'),
        thresholdEl: svg.querySelector('path.stats-threshold'),
        area: svg.querySelector('path.stats-area'),
        line: svg.querySelector('path.stats-line'),
        dots: svg.querySelector('g.stats-dots'),
        brush: svg.querySelector('rect.stats-brush'),
        crosshair: svg.querySelector('line.stats-crosshair'),
        hoverRing: svg.querySelector('circle.stats-hover-ring'),
        hoverDot: svg.querySelector('circle.stats-hover-dot'),
        hitArea
      };

      panelObj.maximum = computePanelMaximum(panelObj, rawSamples);
      panels.push(panelObj);

      if (hitArea) {
        bindHitAreaListeners(hitArea, svg);
      }
    }

    chartState = {
      content,
      rawSamples,
      displaySamples: rawSamples,
      windowStart,
      windowEnd,
      zoomStart: keepZoom ? chartState.zoomStart : windowStart,
      zoomEnd: keepZoom ? chartState.zoomEnd : windowEnd,
      isZoomed: Boolean(keepZoom),
      hourly,
      includeDate,
      maxGap,
      panels,
      scrubber: content.querySelector('#chart-scrub'),
      inspectorTime: content.querySelector('#inspector-time'),
      inspectorValues: content.querySelector('#inspector-values')
    };

    chartState.scrubber?.addEventListener('input', event => {
      const point = chartState.displaySamples[event.target.valueAsNumber];
      if (point) setPinnedMinute(point.minute);
    });
    const timezone = content.querySelector('#chart-timezone');
    if (timezone) timezone.textContent = Intl.DateTimeFormat().resolvedOptions().timeZone || 'Local time';
    syncChartGroup();
    syncPinnedRowHighlight();
    if (keepZoom || smoothWindow > 1) {
      redrawAllPanels();
    } else {
      // Keep the server-rendered paths, but localize even the initial axes.
      for (const panel of panels) updateTimeAxis(panel, chartState);
      syncToolbarButtons();
      syncActiveInspection();
    }
    initRouteTable(content);
    content.classList.add('stats-ready');
  }

  function initRouteTable(content) {
    const table = content.querySelector('#origin-timings table');
    if (!table) return;
    const headings = [...table.tHead.rows[0].cells];
    const body = table.tBodies[0];
    const sort = () => {
      const { column, descending } = routeSort;
      for (const th of headings) th.removeAttribute('aria-sort');
      headings[column].setAttribute('aria-sort', descending ? 'descending' : 'ascending');
      const value = row => {
        const cell = row.cells[column];
        return column === 0 ? cell.textContent : Number(cell.dataset.sort ?? cell.textContent);
      };
      const rows = [...body.rows].sort((a, b) => {
        const diff = column === 0 ? value(a).localeCompare(value(b)) : value(a) - value(b);
        return descending ? -diff : diff;
      });
      body.replaceChildren(...rows);
    };
    headings.forEach((th, column) => {
      const button = document.createElement('button');
      const byTime = body.rows[0]?.cells[column].hasAttribute('data-sort');
      button.type = 'button';
      button.id = `stats-sort-${column}`;
      button.textContent = th.textContent;
      button.setAttribute('aria-label', `Sort by ${th.textContent}${byTime ? ' p95' : ''}`);
      button.addEventListener('click', () => {
        const descending = routeSort.column === column ? !routeSort.descending : column !== 0;
        routeSort = { column, descending };
        sort();
      });
      th.replaceChildren(button);
    });
    sort();
  }

  // ── Live Refresh & Existing Account / Probe / Cookie Handlers ──────────────

  function preserveOpenDetails(currentMain, incomingMain) {
    const states = new Map();
    for (const details of currentMain.querySelectorAll('details[id]')) {
      states.set(details.id, details.open);
    }
    if (states.size === 0) return;
    for (const nextDetails of incomingMain.querySelectorAll('details[id]')) {
      if (states.has(nextDetails.id)) {
        nextDetails.open = states.get(nextDetails.id);
      }
    }
  }

  function syncDataset(target, source) {
    for (const key of Object.keys(target.dataset)) {
      if (!(key in source.dataset)) {
        delete target.dataset[key];
      }
    }
    for (const [key, value] of Object.entries(source.dataset)) {
      target.dataset[key] = value;
    }
  }

  function rememberStatsPosition(main) {
    if (!chartState) return () => {};
    const active = document.activeElement;
    const focusId = main.contains(active) ? active.id : '';
    const scroll = [...main.querySelectorAll('.admin-details[id] > .admin-stats-table-scroll')]
      .map(node => [node.parentElement.id, node.scrollLeft, node.scrollTop]);
    return () => {
      for (const [id, left, top] of scroll) {
        const node = document.getElementById(id)?.querySelector('.admin-stats-table-scroll');
        if (node) {
          node.scrollLeft = left;
          node.scrollTop = top;
        }
      }
      if (focusId) document.getElementById(focusId)?.focus({ preventScroll: true });
    };
  }

  async function refreshMain(url, automatic = false) {
    const targetUrl = url || window.location.href;
    const seq = ++refreshSequence;

    if (activeRefreshController) {
      activeRefreshController.abort();
    }
    const controller = new AbortController();
    activeRefreshController = controller;
    const timeoutId = window.setTimeout(() => controller.abort(), FETCH_TIMEOUT_MS);

    try {
      const response = await fetch(targetUrl, {
        credentials: 'same-origin',
        cache: 'no-store',
        headers: {
          'Accept': 'text/html'
        },
        signal: controller.signal
      });

      if (seq !== refreshSequence) return false;

      if (response.status === 401 || response.status === 403) {
        throw new Error(
          'Administrator authorization is required to refresh this view. Sign in again if your session expired.'
        );
      }
      if (!response.ok) {
        throw new Error(
          `Could not refresh view (HTTP ${response.status}). Displayed figures are from the last successful load.`
        );
      }

      const html = await response.text();
      if (seq !== refreshSequence) return false;
      // The user may have started inspecting a point or paused after the
      // request began. Do not replace their view underneath them.
      if (automatic && (document.hidden || isRefreshPaused())) return false;

      const parsed = new DOMParser().parseFromString(html, 'text/html');
      const currentMain = getMain(document);
      const incomingMain = getMain(parsed);

      if (!currentMain || !incomingMain) {
        throw new Error('Could not locate main content container in refreshed response.');
      }

      const restorePosition = rememberStatsPosition(currentMain);
      preserveOpenDetails(currentMain, incomingMain);
      syncDataset(currentMain, incomingMain);
      currentMain.replaceChildren(...incomingMain.childNodes);
      // The auto-buy, Anti-DDoS, and search-pacing forms now hold what the server holds.
      autobuyDirty = false;
      gateDirty = false;
      pacingDirty = false;
      proxiesDirty = false;
      keyboxDirty = false;
      adsDirty = false;

      const outerStatus = document.getElementById('stats-status');
      if (outerStatus && !currentMain.contains(outerStatus)) {
        outerStatus.textContent = '';
        setHidden(outerStatus, true);
      }

      if (parsed.title) {
        document.title = parsed.title;
      }

      initCharts();
      localizeTimes(currentMain);
      initPacingEstimator();
      restorePosition();

      if (isDashboardPage()) {
        syncCountdownText();
      }

      return true;
    } catch (error) {
      if (controller.signal.aborted && seq !== refreshSequence) {
        return false;
      }
      const message =
        error instanceof Error && error.name !== 'AbortError'
          ? error.message
          : 'Refresh timed out before the server responded. Displayed figures are from the last successful load.';
      setStatusBanner(getErrorBanner(), message, 'error');
      return false;
    } finally {
      window.clearTimeout(timeoutId);
      if (activeRefreshController === controller) {
        activeRefreshController = null;
      }
    }
  }

  async function runDashboardRefresh(automatic = false) {
    if (dashboardRefreshing) return;
    dashboardRefreshing = true;
    remaining = REFRESH_INTERVAL_SECONDS;
    syncCountdownText();

    const refreshBtn = document.getElementById('stats-refresh-now');
    if (refreshBtn) {
      refreshBtn.disabled = true;
    }

    try {
      await refreshMain(window.location.href, automatic);
    } finally {
      dashboardRefreshing = false;
      const latestBtn = document.getElementById('stats-refresh-now');
      if (latestBtn) {
        latestBtn.disabled = false;
      }
      syncCountdownText();
    }
  }

  function snapshotAccountButtons() {
    const buttons = document.querySelectorAll(
      '#run-probe, #run-search-probe, #move-pool-search, #move-pool-search-pass, #move-pool-view, #save-ct0, #save-ct0-probe, #save-ct0-search-probe, #resurrect-ct0, #resurrect-all-ct0, .admin-resurrect-ct0, .admin-resurrect-all-ct0, .admin-out-probe, .admin-ct0-submit, [data-page="account"] button[data-pool], .admin-actions-card button[data-pool], .admin-inline-ct0-box button[data-pool]'
    );
    const priorDisabled = new Map();
    for (const btn of buttons) {
      priorDisabled.set(btn, btn.disabled);
      btn.disabled = true;
    }
    return priorDisabled;
  }

  function restoreAccountButtons(priorDisabled) {
    for (const [btn, wasDisabled] of priorDisabled.entries()) {
      if (btn.isConnected) {
        btn.disabled = wasDisabled;
      }
    }
  }

  function formatProbeSummary(result) {
    const mode = result && result.mode === 'search' ? 'Search probe' : 'Health probe';
    const verdict = result && typeof result.verdict === 'string' ? result.verdict : 'error';
    const beforePool = result && result.before && result.before.pool ? result.before.pool : 'unknown';
    const afterPool = result && result.after && result.after.pool ? result.after.pool : beforePool;
    const notes = [];
    if (result && result.reinstated) {
      notes.push('reinstated — stored verdict cleared');
    } else {
      notes.push('stored verdict unchanged');
    }
    if (result && result.verified_search) {
      notes.push('SearchTimeline verified');
    }
    let summary = `${mode} verdict: ${verdict} (${beforePool} -> ${afterPool}; ${notes.join(', ')}).`;
    if (result && typeof result.detail === 'string' && result.detail.trim() !== '') {
      summary += ` ${result.detail.trim()}`;
    }
    return summary;
  }

  function probeTone(verdict) {
    if (verdict === 'alive') return 'ok';
    if (verdict === 'settings refused' || verdict === 'search empty') return 'warn';
    return 'error';
  }

  async function readErrorMessage(response, fallbackMessage) {
    try {
      const text = (await response.text()).trim();
      if (text && !text.startsWith('<!DOCTYPE') && !text.startsWith('<html')) {
        return text;
      }
    } catch {
      // Fall back to status-derived message below.
    }
    if (response.status === 401 || response.status === 403) {
      return 'Administrator authorization is required for this action.';
    }
    if (response.status === 404) {
      return 'This account is not in the active runtime pool.';
    }
    return fallbackMessage;
  }

  async function handleRunProbe(button) {
    if (accountActionInFlight) return;
    const id = resolveSessionId(button);
    const mode = button.dataset.probeMode === 'search' ? 'search' : 'health';
    const statusTarget = getAccountStatusElement(button);
    const pageBanner =
      document.getElementById('account-action-status') ||
      document.getElementById('recent-status') ||
      document.getElementById('out-status') ||
      document.getElementById('probe-status');
    if (!id) {
      setStatusBanner(statusTarget, 'Could not determine account session ID.', 'error');
      return;
    }

    accountActionInFlight = true;
    const priorDisabled = snapshotAccountButtons();
    const label = mode === 'search' ? 'Running live SearchTimeline probe against X...' : 'Running live health probe against X...';
    setStatusBanner(statusTarget, label, 'warn');
    if (pageBanner && pageBanner !== statusTarget) {
      setStatusBanner(pageBanner, `Account #${id}: ${label}`, 'warn');
    }

    try {
      const response = await fetch(`/admin/stats/sessions/${encodeURIComponent(id)}/probe`, {
        method: 'POST',
        credentials: 'same-origin',
        cache: 'no-store',
        headers: {
          'Content-Type': 'application/json',
          'Accept': 'application/json'
        },
        body: JSON.stringify({ mode })
      });

      if (!response.ok) {
        const errMsg = await readErrorMessage(response, `Probe failed (HTTP ${response.status}).`);
        throw new Error(errMsg);
      }

      const result = await response.json();
      const summary = formatProbeSummary(result);
      const displayMsg = isMultiRowAccountPage() ? `Account #${id}: ${summary}` : summary;
      const tone = probeTone(result.verdict);

      setStatusBanner(statusTarget, displayMsg, tone);
      await refreshMain(window.location.href);
      const freshBanner =
        document.getElementById('account-action-status') ||
        document.getElementById('recent-status') ||
        document.getElementById('out-status') ||
        document.getElementById('probe-status');
      setStatusBanner(freshBanner, displayMsg, tone);
    } catch (error) {
      const message = error instanceof Error ? error.message : 'Live probe could not run.';
      setStatusBanner(statusTarget, message, 'error');
      if (pageBanner && pageBanner !== statusTarget) {
        setStatusBanner(pageBanner, `Account #${id}: ${message}`, 'error');
      }
    } finally {
      restoreAccountButtons(priorDisabled);
      accountActionInFlight = false;
      syncCountdownText();
    }
  }

  async function handleSaveCt0(button) {
    if (accountActionInFlight) return;
    const id = resolveSessionId(button);
    const container = button.closest('.admin-ct0-panel, .admin-inline-ct0-box');
    const input = container ? container.querySelector('.admin-ct0-input, #ct0-input') : null;
    const statusTarget = getAccountStatusElement(button);
    const pageBanner =
      document.getElementById('ct0-status') ||
      document.getElementById('recent-status') ||
      document.getElementById('out-status') ||
      document.getElementById('account-action-status');

    if (!id || !input) {
      setStatusBanner(statusTarget, 'Could not locate account ct0 input.', 'error');
      return;
    }

    const rawCt0 = input.value.trim();
    if (!rawCt0) {
      setStatusBanner(statusTarget, 'Paste a ct0 cookie value before saving.', 'warn');
      input.focus();
      return;
    }

    const probeMode = (button.dataset.probe || '').trim();
    const multiRow = isMultiRowAccountPage();

    accountActionInFlight = true;
    const priorDisabled = snapshotAccountButtons();
    const pendingMsg = probeMode
      ? `Saving new ct0 and running live ${probeMode} probe against X...`
      : 'Saving new ct0 to memory and PostgreSQL...';
    setStatusBanner(statusTarget, pendingMsg, 'warn');
    if (pageBanner && pageBanner !== statusTarget) {
      setStatusBanner(pageBanner, `Account #${id}: ${pendingMsg}`, 'warn');
    }

    try {
      const response = await fetch(`/admin/stats/sessions/${encodeURIComponent(id)}/ct0`, {
        method: 'POST',
        credentials: 'same-origin',
        cache: 'no-store',
        headers: {
          'Content-Type': 'application/json',
          'Accept': 'application/json'
        },
        body: JSON.stringify({
          ct0: rawCt0,
          probe: probeMode || null
        })
      });

      if (!response.ok) {
        const errMsg = await readErrorMessage(response, `Could not update ct0 (HTTP ${response.status}).`);
        throw new Error(errMsg);
      }

      const result = await response.json();
      const parts = [
        `Saved ct0 (${result.ct0_len} chars)${result.cleared_ct0_dead ? ' and cleared stale CSRF flag' : ''}.`
      ];
      let tone = 'ok';
      if (result.probe) {
        parts.push(formatProbeSummary(result.probe));
        tone = probeTone(result.probe.verdict);
      }
      const message = multiRow ? `Account #${id}: ${parts.join(' ')}` : parts.join(' ');

      await refreshMain(window.location.href);
      const freshBanner =
        document.getElementById('ct0-status') ||
        document.getElementById('recent-status') ||
        document.getElementById('out-status') ||
        document.getElementById('account-action-status');
      setStatusBanner(freshBanner, message, tone);
    } catch (error) {
      const message = error instanceof Error ? error.message : 'Could not update ct0.';
      setStatusBanner(statusTarget, message, 'error');
      if (pageBanner && pageBanner !== statusTarget) {
        setStatusBanner(pageBanner, `Account #${id}: ${message}`, 'error');
      }
    } finally {
      restoreAccountButtons(priorDisabled);
      accountActionInFlight = false;
      syncCountdownText();
    }
  }

  async function handleResurrectCt0(button) {
    if (accountActionInFlight) return;
    const id = resolveSessionId(button);
    const statusTarget = getAccountStatusElement(button);
    const pageBanner =
      document.getElementById('ct0-status') ||
      document.getElementById('account-action-status') ||
      document.getElementById('recent-status') ||
      document.getElementById('out-status');
    if (!id) {
      setStatusBanner(statusTarget, 'Could not determine account session ID.', 'error');
      return;
    }

    accountActionInFlight = true;
    const priorDisabled = snapshotAccountButtons();
    const pending = 'Asking account settings for a ct0, then turning search safety off...';
    setStatusBanner(statusTarget, pending, 'warn');
    if (pageBanner && pageBanner !== statusTarget) {
      setStatusBanner(pageBanner, `Account #${id}: ${pending}`, 'warn');
    }

    try {
      const response = await fetch(`/admin/stats/sessions/${encodeURIComponent(id)}/ct0/resurrect`, {
        method: 'POST',
        credentials: 'same-origin',
        cache: 'no-store',
        headers: { 'Accept': 'application/json' }
      });
      if (!response.ok) {
        const errMsg = await readErrorMessage(response, `Could not resurrect ct0 (HTTP ${response.status}).`);
        throw new Error(errMsg);
      }
      const result = await response.json();
      const message = result.detail || (result.ok ? 'ct0 resurrected.' : 'ct0 was not resurrected.');
      const display = isMultiRowAccountPage() ? `Account #${id}: ${message}` : message;
      // The ct0 can be resurrected while the settings write after it is not
      // made. That is a warning: the account is back, with one thing left.
      const tone = !result.ok ? 'error' : result.filters_cleared ? 'ok' : 'warn';
      await refreshMain(window.location.href);
      const freshBanner =
        document.getElementById('ct0-status') ||
        document.getElementById('account-action-status') ||
        document.getElementById('recent-status') ||
        document.getElementById('out-status');
      setStatusBanner(freshBanner, display, tone);
    } catch (error) {
      const message = error instanceof Error ? error.message : 'Could not resurrect ct0.';
      setStatusBanner(statusTarget, message, 'error');
      if (pageBanner && pageBanner !== statusTarget) {
        setStatusBanner(pageBanner, `Account #${id}: ${message}`, 'error');
      }
    } finally {
      restoreAccountButtons(priorDisabled);
      accountActionInFlight = false;
      syncCountdownText();
    }
  }

  async function handleResurrectAllCt0(button) {
    if (accountActionInFlight) return;
    const statusTarget =
      document.getElementById('stats-status') ||
      document.getElementById('out-status') ||
      document.getElementById('probe-status');
    accountActionInFlight = true;
    const priorDisabled = snapshotAccountButtons();
    setStatusBanner(statusTarget, 'Starting resurrection of every dead ct0...', 'warn');
    try {
      const response = await fetch('/admin/stats/ct0/resurrect', {
        method: 'POST',
        credentials: 'same-origin',
        cache: 'no-store',
        headers: { 'Accept': 'application/json' }
      });
      if (!response.ok) {
        const errMsg = await readErrorMessage(response, `Could not start resurrection (HTTP ${response.status}).`);
        throw new Error(errMsg);
      }
      const result = await response.json();
      const started = Number(result.started) || 0;
      const message = started === 0
        ? 'No dead ct0 accounts to resurrect.'
        : `Resurrecting ${started} dead ct0 account${started === 1 ? '' : 's'} from account settings. This continues in the background.`;
      setStatusBanner(statusTarget, message, started === 0 ? 'warn' : 'ok');
    } catch (error) {
      const message = error instanceof Error ? error.message : 'Could not start resurrection.';
      setStatusBanner(statusTarget, message, 'error');
    } finally {
      restoreAccountButtons(priorDisabled);
      accountActionInFlight = false;
      syncCountdownText();
    }
  }

  async function handleQuickCopyCookies(button) {
    const id = resolveSessionId(button);
    const username = (button.dataset.username || '').trim();
    const statusTarget =
      document.getElementById('cookie-status') ||
      document.getElementById('recent-status') ||
      document.getElementById('out-status') ||
      getErrorBanner();
    if (!id) return;

    const label = username ? `@${username} (#${id})` : `Account #${id}`;
    button.disabled = true;
    setStatusBanner(statusTarget, `Fetching Cookie-Editor JSON for ${label}...`, 'warn');

    try {
      const response = await fetch(`/admin/stats/sessions/${encodeURIComponent(id)}/cookies`, {
        credentials: 'same-origin',
        cache: 'no-store',
        headers: {
          'Accept': 'application/json'
        }
      });
      if (!response.ok) {
        const errMsg = await readErrorMessage(
          response,
          `Cookie export is unavailable for ${label}.`
        );
        throw new Error(errMsg);
      }
      const cookies = await response.json();
      const jsonText = JSON.stringify(cookies, null, 2);

      try {
        await navigator.clipboard.writeText(jsonText);
        setStatusBanner(
          statusTarget,
          `Copied Cookie-Editor JSON for ${label} (${cookies.length} cookies). Import into Cookie-Editor in your browser and keep credentials private.`,
          'ok'
        );
      } catch {
        const text = document.getElementById('cookie-json');
        const output = document.getElementById('cookie-export');
        if (text && output) {
          text.value = jsonText;
          setHidden(output, false);
          text.focus();
          text.select();
          setStatusBanner(
            statusTarget,
            `Clipboard blocked by browser. Cookie-Editor JSON for ${label} is selected below — copy it manually.`,
            'warn'
          );
        } else {
          setStatusBanner(
            statusTarget,
            `Clipboard unavailable in this browser context. Use the JSON download link or open Inspect for ${label}.`,
            'warn'
          );
        }
      }
    } catch (error) {
      const message = error instanceof Error ? error.message : 'Cookie export failed.';
      setStatusBanner(statusTarget, message, 'error');
    } finally {
      if (button.isConnected) {
        button.disabled = false;
      }
    }
  }

  function toggleInlineCt0Row(sessionId, forceOpen) {
    const row = document.querySelector(`tr[data-ct0-row="${CSS.escape(String(sessionId))}"]`);
    if (!row) return;
    const shouldOpen = forceOpen === undefined ? row.hidden : Boolean(forceOpen);
    setHidden(row, !shouldOpen);
    const toggleBtn = document.querySelector(
      `.admin-out-toggle-ct0[data-session="${CSS.escape(String(sessionId))}"]`
    );
    if (toggleBtn) {
      toggleBtn.setAttribute('aria-expanded', shouldOpen ? 'true' : 'false');
    }
    if (shouldOpen) {
      const input = row.querySelector('.admin-ct0-input');
      if (input) {
        input.focus();
      }
    }
    syncCountdownText();
  }

  async function handleMovePool(button) {
    if (accountActionInFlight) return;
    const id = resolveSessionId(button);
    const targetPool =
      button.dataset.pool ||
      (button.id === 'move-pool-search'
        ? 'search'
        : button.id === 'move-pool-search-pass'
          ? 'search-pass'
          : button.id === 'move-pool-view'
            ? 'view'
            : '');
    const statusTarget = getAccountStatusElement(button);
    const pageBanner =
      document.getElementById('account-action-status') ||
      document.getElementById('recent-status') ||
      document.getElementById('out-status');

    if (!id || (targetPool !== 'search' && targetPool !== 'search-pass' && targetPool !== 'view')) {
      setStatusBanner(statusTarget, 'Invalid target pool or session ID.', 'error');
      return;
    }

    accountActionInFlight = true;
    const priorDisabled = snapshotAccountButtons();
    const pendingMsg = `Moving account to the ${targetPool} pool...`;
    setStatusBanner(statusTarget, pendingMsg, 'warn');
    if (pageBanner && pageBanner !== statusTarget) {
      setStatusBanner(pageBanner, `Account #${id}: ${pendingMsg}`, 'warn');
    }

    try {
      const response = await fetch(`/admin/stats/sessions/${encodeURIComponent(id)}/pool`, {
        method: 'POST',
        credentials: 'same-origin',
        cache: 'no-store',
        headers: {
          'Content-Type': 'application/json',
          'Accept': 'application/json'
        },
        body: JSON.stringify({ pool: targetPool })
      });

      if (!response.ok) {
        const errMsg = await readErrorMessage(response, `Could not move account pool (HTTP ${response.status}).`);
        throw new Error(errMsg);
      }

      const result = await response.json();
      const finalPool = result && result.pool ? result.pool : targetPool;
      const baseMsg = `Account moved to the ${finalPool} pool.`;
      const message = isMultiRowAccountPage() ? `Account #${id}: ${baseMsg}` : baseMsg;

      await refreshMain(window.location.href);
      const freshBanner =
        document.getElementById('account-action-status') ||
        document.getElementById('recent-status') ||
        document.getElementById('out-status');
      setStatusBanner(freshBanner, message, 'ok');
    } catch (error) {
      const message = error instanceof Error ? error.message : 'Could not move account pool.';
      setStatusBanner(statusTarget, message, 'error');
      if (pageBanner && pageBanner !== statusTarget) {
        setStatusBanner(pageBanner, `Account #${id}: ${message}`, 'error');
      }
    } finally {
      restoreAccountButtons(priorDisabled);
      accountActionInFlight = false;
      syncCountdownText();
    }
  }

  async function handleInvestigationRefresh(button) {
    button.disabled = true;
    const uri = button.dataset.uri || window.location.href;
    try {
      await refreshMain(uri);
    } finally {
      if (button.isConnected) {
        button.disabled = false;
      }
      const freshBtn = document.getElementById('investigation-refresh');
      if (freshBtn) {
        freshBtn.disabled = false;
      }
    }
  }

  async function handleConfirmCookies(button) {
    const id = resolveSessionId(button);
    const confirmation = document.getElementById('cookie-confirmation');
    const output = document.getElementById('cookie-export');
    const text = document.getElementById('cookie-json');
    const status = document.getElementById('cookie-status');
    const reveal = document.getElementById('show-cookies');
    if (!id || !output || !text || !status) return;

    button.disabled = true;
    status.textContent = 'Loading current cookies...';
    setHidden(status, false);

    try {
      const response = await fetch(`/admin/stats/sessions/${encodeURIComponent(id)}/cookies`, {
        credentials: 'same-origin',
        cache: 'no-store',
        headers: {
          'Accept': 'application/json'
        }
      });
      if (!response.ok) {
        const errMsg = await readErrorMessage(
          response,
          'Cookie export is unavailable for this account.'
        );
        throw new Error(errMsg);
      }
      const cookies = await response.json();
      text.value = JSON.stringify(cookies, null, 2);
      if (confirmation) setHidden(confirmation, true);
      if (reveal) setHidden(reveal, true);
      setHidden(output, false);
      status.textContent = 'Credentials revealed. Keep them private.';
    } catch (error) {
      status.textContent = error instanceof Error ? error.message : 'Cookie export failed.';
    } finally {
      if (button.isConnected) {
        button.disabled = false;
      }
    }
  }

  async function handleCopyCookies() {
    const text = document.getElementById('cookie-json');
    const status = document.getElementById('cookie-status');
    if (!text || !status) return;
    setHidden(status, false);
    try {
      await navigator.clipboard.writeText(text.value);
      status.textContent = 'Cookie JSON copied.';
    } catch {
      text.focus();
      text.select();
      status.textContent = 'Clipboard unavailable. The JSON is selected; copy it manually.';
    }
  }

  // ── Account auto-buy: settings, checks, manual orders ─────────────────────

  const AUTOBUY_NUMBERS = [
    ['threshold_per_minute', 'Buy under'],
    ['target_per_minute', 'Refill to'],
    ['view_threshold_accounts', 'View-clean buy under'],
    ['view_target_accounts', 'View-clean refill to'],
    ['sustain_minutes', 'Stay under for'],
    ['cooldown_minutes', 'Between rounds'],
    ['check_seconds', 'Look every'],
    ['min_order', 'Smallest order'],
    ['max_order', 'Largest order'],
    ['trial_order', 'Trial order'],
    ['public_share_percent', 'Public pool share'],
    ['max_unit_price_usd', 'Highest price each'],
    ['daily_budget_usd', 'Daily budget'],
    ['reserve_usd', 'Keep in wallet'],
    ['low_balance_usd', 'Warn under']
  ];

  function autobuyBanner() {
    return document.getElementById('autobuy-status');
  }

  // Reads the settings form. A field left empty is reported instead of being
  // sent as zero, which for a budget or a reserve would mean something.
  function collectAutobuySettings(root) {
    const settings = {};
    for (const [name, label] of AUTOBUY_NUMBERS) {
      const input = root.querySelector(`[data-autobuy="${name}"]`);
      const raw = input ? input.value.trim() : '';
      const value = raw === '' ? Number.NaN : Number(raw);
      if (!Number.isFinite(value)) {
        return { error: `"${label}" needs a number.`, input };
      }
      settings[name] = value;
    }
    const enabled = root.querySelector('[data-autobuy="enabled"]');
    settings.enabled = Boolean(enabled && enabled.checked);
    const dest = root.querySelector('[data-autobuy="destination"]');
    settings.destination = dest ? dest.value : 'search';
    settings.platforms = Array.from(root.querySelectorAll('[data-autobuy-platform]'))
      .filter((box) => box.checked)
      .map((box) => box.dataset.autobuyPlatform);
    const filter = root.querySelector('[data-autobuy="product_filter"]');
    settings.product_filter = filter ? filter.value.trim() : '';
    const coupon = root.querySelector('[data-autobuy="coupon_code"]');
    settings.coupon_code = coupon ? coupon.value.trim() : '';
    return { settings };
  }

  // A JSON post to an administrator action. Rejects with the server's own
  // sentence when it gave one.
  async function postJson(path, body, signal) {
    const response = await fetch(path, {
      method: 'POST',
      credentials: 'same-origin',
      cache: 'no-store',
      signal,
      headers: {
        'Content-Type': 'application/json',
        'Accept': 'application/json'
      },
      body: body === undefined ? '' : JSON.stringify(body)
    });
    if (!response.ok) {
      let message = '';
      try {
        message = (await response.text()).trim();
      } catch {
        // Fall back to the status below.
      }
      if (!message || message.startsWith('<')) {
        message = response.status === 401 || response.status === 403
          ? 'Administrator authorization is required for this action.'
          : `The request failed (HTTP ${response.status}).`;
      }
      throw new Error(message);
    }
    return response.json();
  }

  // One auto-buy action at a time: disable its buttons, say what is
  // happening, post, then reload the section and say what happened.
  async function runAutobuyAction(pending, path, body, fallback) {
    if (autobuyBusy) return;
    autobuyBusy = true;
    const buttons = Array.from(document.querySelectorAll(
      '#autobuy-save, #autobuy-discard, #autobuy-check, #autobuy-buy, .autobuy-allow, ' +
      '.autobuy-dismiss, #autobuy-login-start, .autobuy-login-cancel'
    ));
    const wasDisabled = buttons.map((button) => button.disabled);
    for (const button of buttons) {
      button.disabled = true;
    }
    setStatusBanner(autobuyBanner(), pending, 'warn');
    syncCountdownText();
    try {
      const result = await postJson(path, body);
      const message = result && typeof result.message === 'string' && result.message
        ? result.message
        : fallback;
      await refreshMain(window.location.href);
      setStatusBanner(autobuyBanner(), message, 'ok');
    } catch (error) {
      const message = error instanceof Error ? error.message : 'The request failed.';
      setStatusBanner(autobuyBanner(), message, 'error');
      buttons.forEach((button, index) => {
        if (button.isConnected) {
          button.disabled = wasDisabled[index];
        }
      });
    } finally {
      autobuyBusy = false;
      syncCountdownText();
    }
  }

  function handleAutobuySave() {
    const root = document.getElementById('autobuy-settings');
    if (!root) return;
    const { settings, error, input } = collectAutobuySettings(root);
    if (error) {
      setStatusBanner(autobuyBanner(), error, 'error');
      if (input) input.focus();
      return;
    }
    if (settings.platforms.length === 0) {
      setStatusBanner(autobuyBanner(), 'Choose at least one platform to buy from.', 'error');
      return;
    }
    void runAutobuyAction(
      'Saving the auto-buy settings...',
      '/admin/stats/autobuy/settings',
      settings,
      'Settings saved.'
    );
  }

  function handleAutobuyBuy() {
    const input = document.getElementById('autobuy-quantity');
    const quantity = input ? Number.parseInt(input.value, 10) : Number.NaN;
    const most = input ? Number.parseInt(input.max, 10) || 5000 : 5000;
    if (!Number.isInteger(quantity) || quantity < 1 || quantity > most) {
      setStatusBanner(autobuyBanner(), `Enter how many accounts to buy, from 1 to ${most}.`, 'error');
      if (input) input.focus();
      return;
    }
    const destEl = document.getElementById('autobuy-buy-destination');
    const destination = destEl ? destEl.value : undefined;
    const destLabel = destination === 'view' ? 'view pools (view-clean / view-pass)' : 'search pools (search / search-pass)';
    const sure = window.confirm(
      `Order ${quantity} X account${quantity === 1 ? '' : 's'} into ${destLabel} now? ` +
      'The wallet is charged as soon as the seller accepts.'
    );
    if (!sure) return;
    const payload = destination ? { quantity, destination } : { quantity };
    void runAutobuyAction(
      `Ordering ${quantity} account${quantity === 1 ? '' : 's'} into ${destLabel}...`,
      '/admin/stats/autobuy/buy',
      payload,
      'The order was placed.'
    );
  }

  // Account lines in the X Login box: non-empty lines that look like
  // user:pass:2fa. Matches what the server keeps, so the count and the cost
  // shown line up with what is charged.
  function loginLines(box) {
    return box.value
      .split('\n')
      .map((line) => line.trim())
      .filter((line) => line && !line.startsWith('#') && (line.match(/:/g) || []).length >= 2);
  }

  // Keep the estimate under the box in step with what is typed.
  function updateLoginEstimate() {
    const box = document.getElementById('autobuy-login-lines');
    const estimate = document.getElementById('autobuy-login-estimate');
    if (!box || !estimate) return;
    const lines = loginLines(box);
    const unit = Number.parseFloat(box.dataset.loginUnit || '0') || 0;
    const max = Number.parseInt(box.dataset.loginMax || '5000', 10) || 5000;
    if (lines.length === 0) {
      estimate.textContent = `Up to ${max.toLocaleString()} lines a job.`;
      return;
    }
    const cost = (lines.length * unit).toLocaleString(undefined, {
      style: 'currency',
      currency: 'USD',
      minimumFractionDigits: 2,
      maximumFractionDigits: 4
    });
    const over = lines.length > max ? ` — over the ${max.toLocaleString()} line limit` : '';
    estimate.textContent =
      `${lines.length.toLocaleString()} account${lines.length === 1 ? '' : 's'}, ` +
      `up to ${cost} reserved${over}.`;
  }

  function handleLoginStart() {
    const box = document.getElementById('autobuy-login-lines');
    if (!box) return;
    const lines = loginLines(box);
    const max = Number.parseInt(box.dataset.loginMax || '5000', 10) || 5000;
    if (lines.length === 0) {
      setStatusBanner(
        autobuyBanner(),
        'Paste at least one username:password:2fa_secret line.',
        'error'
      );
      box.focus();
      return;
    }
    if (lines.length > max) {
      setStatusBanner(
        autobuyBanner(),
        `That is ${lines.length.toLocaleString()} lines; a job takes at most ${max.toLocaleString()}.`,
        'error'
      );
      return;
    }
    const unit = Number.parseFloat(box.dataset.loginUnit || '0') || 0;
    const cost = (lines.length * unit).toLocaleString(undefined, {
      style: 'currency',
      currency: 'USD',
      minimumFractionDigits: 2,
      maximumFractionDigits: 4
    });
    const destEl = document.getElementById('autobuy-login-destination');
    const destination = destEl ? destEl.value : undefined;
    const destLabel = destination === 'view' ? 'view pools (view-clean / view-pass)' : 'search pools (search / search-pass)';
    const sure = window.confirm(
      `Sign in ${lines.length.toLocaleString()} account${lines.length === 1 ? '' : 's'} into ${destLabel} now? ` +
      `Up to ${cost} is reserved; you are charged only for logins that succeed or definitely fail.`
    );
    if (!sure) return;
    const payload = destination
      ? { accounts: lines.join('\n'), destination }
      : { accounts: lines.join('\n') };
    void runAutobuyAction(
      `Submitting ${lines.length.toLocaleString()} account${lines.length === 1 ? '' : 's'} to X Login...`,
      '/admin/stats/autobuy/logins',
      payload,
      'The login job was queued.'
    );
  }

  // Anything typed or ticked in the settings is an unsaved edit: the page
  // stops refreshing over it until it is saved or discarded.
  function noteAutobuyEdit(event) {
    const target = event.target instanceof Element ? event.target : null;
    if (!target || !target.closest('#autobuy-settings')) return;
    if (!autobuyDirty) {
      autobuyDirty = true;
      syncCountdownText();
    }
  }
  document.addEventListener('input', noteAutobuyEdit);
  document.addEventListener('change', noteAutobuyEdit);

  // Keep the X Login cost estimate in step with the pasted lines.
  document.addEventListener('input', (event) => {
    if (event.target instanceof Element && event.target.id === 'autobuy-login-lines') {
      updateLoginEstimate();
    }
  });

  // ── Anti-DDoS settings (/admin/stats/antiddos) ───────────────────────────

  const GATE_NUMBERS = [
    ['flood_percent', 'Flood share'],
    ['flood_window_minutes', 'Measured over'],
    ['flood_hold_minutes', 'Hold'],
    ['sustained_percent', 'Sustained share'],
    ['sustained_minutes', 'Sustained for'],
    ['pass_minutes', 'A solved check lasts'],
    ['surge_per_minute', 'Surge rate']
  ];
  const GATE_SWITCHES = ['enabled', 'automatic', 'everyone', 'cloudflare_turnstile'];
  const GATE_LISTS = ['blocked_asns', 'watched_countries'];

  // The Anti-DDoS page's own banner, or the overview's: a check that went up
  // by itself can be lifted from the card there as well.
  function gateBanner() {
    return document.getElementById('gate-status') || document.getElementById('stats-status');
  }

  // Reads the settings form. Every field is sent: the server refuses a form
  // with one missing rather than put it back to a default. The two lists go
  // as typed, and the server says which entry it cannot read.
  function collectGateSettings(root) {
    const settings = {};
    for (const [name, label] of GATE_NUMBERS) {
      const input = root.querySelector(`[data-gate="${name}"]`);
      const raw = input ? input.value.trim() : '';
      const value = raw === '' ? Number.NaN : Number(raw);
      if (!Number.isFinite(value)) {
        return { error: `"${label}" needs a number.`, input };
      }
      settings[name] = value;
    }
    for (const name of GATE_SWITCHES) {
      const box = root.querySelector(`[data-gate="${name}"]`);
      settings[name] = Boolean(box && box.checked);
    }
    for (const name of GATE_LISTS) {
      const input = root.querySelector(`[data-gate="${name}"]`);
      settings[name] = input ? input.value.trim() : '';
    }
    return { settings };
  }

  // One Anti-DDoS action at a time: disable its buttons, say what is
  // happening, post, then reload the page's content and say what happened.
  // Nothing here restarts anything: the server acts on the next request.
  async function runGateAction(pending, path, body, fallback) {
    if (gateBusy) return;
    gateBusy = true;
    const buttons = Array.from(document.querySelectorAll(
      '#gate-save, #gate-discard, #gate-lift, #gate-reset, #gate-cf-toggle, #gate-cf-sync-ips'
    ));
    const wasDisabled = buttons.map((button) => button.disabled);
    for (const button of buttons) {
      button.disabled = true;
    }
    setStatusBanner(gateBanner(), pending, 'warn');
    syncCountdownText();
    try {
      const result = await postJson(path, body);
      const message = result && typeof result.message === 'string' && result.message
        ? result.message
        : fallback;
      await refreshMain(window.location.href);
      setStatusBanner(gateBanner(), message, 'ok');
    } catch (error) {
      const message = error instanceof Error ? error.message : 'The request failed.';
      setStatusBanner(gateBanner(), message, 'error');
      buttons.forEach((button, index) => {
        if (button.isConnected) {
          button.disabled = wasDisabled[index];
        }
      });
    } finally {
      gateBusy = false;
      syncCountdownText();
    }
  }

  function handleGateSave() {
    const root = document.getElementById('gate-settings');
    if (!root) return;
    const { settings, error, input } = collectGateSettings(root);
    if (error) {
      setStatusBanner(gateBanner(), error, 'error');
      if (input) input.focus();
      return;
    }
    // Ticked now and not when the page was loaded: this one puts a check in
    // front of every visitor, so a stray click is asked about first.
    const everyone = root.querySelector('[data-gate="everyone"]');
    if (settings.enabled && everyone && everyone.checked && !everyone.defaultChecked) {
      const sure = window.confirm(
        'Ask every visitor without a pass to solve a check, starting now? ' +
        'It stays up until "Check every visitor" is unticked and saved.'
      );
      if (!sure) return;
    }
    void runGateAction(
      'Saving the Anti-DDoS settings...',
      '/admin/stats/antiddos/settings',
      settings,
      'Settings saved.'
    );
  }

  // Lifting and going back to the file both reload the form, so edits not
  // yet saved would be lost without a word.
  function gateEditsMayGo() {
    return !gateDirty || window.confirm(
      'The settings have changes that are not saved, and this will discard them. Go on?'
    );
  }

  function handleGateLift() {
    if (!gateEditsMayGo()) return;
    void runGateAction(
      'Lifting the check...',
      '/admin/stats/antiddos/lift',
      undefined,
      'The check is down.'
    );
  }

  function handleGateReset() {
    if (!gateEditsMayGo()) return;
    const sure = window.confirm(
      'Forget the settings saved here and go back to [antiDdos] in the configuration file?'
    );
    if (!sure) return;
    void runGateAction(
      'Going back to the configuration file...',
      '/admin/stats/antiddos/reset',
      undefined,
      'The configuration file\'s settings are in force.'
    );
  }

  function handleGateCloudflareToggle(button) {
    if (!gateEditsMayGo()) return;
    const nextEnabled = button.getAttribute('data-cf-next') === 'true';
    const label = nextEnabled ? 'Turn ON' : 'Turn OFF';
    const sure = window.confirm(
      nextEnabled
        ? 'Turn ON Cloudflare Edge Turnstile (Managed Challenge) across all Teapot domains? Search Pass holders and API keys remain exempt.'
        : 'Turn OFF Cloudflare Edge Turnstile across all Teapot domains right now?'
    );
    if (!sure) return;
    void runGateAction(
      `${label} Cloudflare Edge Turnstile across all zones...`,
      '/admin/stats/antiddos/cloudflare',
      { enabled: nextEnabled },
      nextEnabled
        ? 'Cloudflare Edge Turnstile turned ON.'
        : 'Cloudflare Edge Turnstile turned OFF.'
    );
  }

  function handleGateCloudflareSyncIps() {
    void runGateAction(
      'Syncing active Search Pass whitelisted IPs to Cloudflare...',
      '/admin/stats/antiddos/cloudflare/sync-ips',
      undefined,
      'Search Pass IPs synced to Cloudflare.'
    );
  }

  // ── Search pacing settings (/admin/stats/pacing) ─────────────────────────

  const PACING_NUMBERS = [
    ['min_interval_secs', 'Minimum interval (sec)'],
    ['daily_cap', 'UTC daily cap per account'],
    ['warmup_days', 'Warm-up duration (UTC days)'],
    ['warmup_start_percent', 'Day-0 warm-up share (%)']
  ];

  const PACING_INTERVAL_MAX = 86400;

  function formatPacingInterval(secs) {
    const whole = Math.max(0, Math.round(secs));
    if (whole < 60) return `${whole} s`;
    if (whole >= 3600) {
      const hours = Math.floor(whole / 3600);
      const remMins = Math.floor((whole % 3600) / 60);
      const remSecs = whole % 60;
      if (remMins === 0 && remSecs === 0) return `${hours} hr (${whole} s)`;
      if (remSecs === 0) return `${hours}h ${remMins}m (${whole} s)`;
      return `${hours}h ${remMins}m ${remSecs}s (${whole} s)`;
    }
    const mins = Math.floor(whole / 60);
    const rem = whole % 60;
    return rem === 0 ? `${mins} min (${whole} s)` : `${mins}m ${rem}s (${whole} s)`;
  }

  function formatPacingMinutesInput(secs) {
    const whole = Math.max(0, Math.round(secs));
    if (whole === 0) return '0';
    if (whole % 60 === 0) return String(whole / 60);
    return (whole / 60).toFixed(2).replace(/0+$/, '').replace(/\.$/, '');
  }

  function formatPacingRate(perMin) {
    if (!Number.isFinite(perMin) || perMin <= 0) return '0';
    if (perMin >= 100) return Math.round(perMin).toLocaleString('en-US');
    if (perMin >= 10) return perMin.toFixed(1);
    return perMin.toFixed(2);
  }

  function pacingModeMeta(mode) {
    if (mode === 'post') return { calls15m: 50, label: 'POST (50/15m)' };
    if (mode === 'both') return { calls15m: 100, label: 'POST + GET (100/15m)' };
    return { calls15m: 50, label: 'GET (50/15m)' };
  }

  function readPacingDraft(root) {
    const num = (name, fallback) => {
      const el = root.querySelector(`[data-pacing="${name}"]`);
      if (!el) return fallback;
      const v = Number(el.value.trim());
      return Number.isFinite(v) && v >= 0 ? v : fallback;
    };
    const enabledEl = root.querySelector('[data-pacing="enabled"]');
    const modeEl = root.querySelector('[data-pacing="request_mode"]');
    return {
      enabled: Boolean(enabledEl && enabledEl.checked),
      requestMode: modeEl ? modeEl.value : 'get',
      minIntervalSecs: Math.min(PACING_INTERVAL_MAX, Math.round(num('min_interval_secs', 0))),
      dailyCap: Math.round(num('daily_cap', 0)),
      warmupDays: Math.round(num('warmup_days', 0)),
      warmupStartPct: Math.min(100, Math.max(5, num('warmup_start_percent', 15)))
    };
  }

  function syncPacingIntervalPresets(root, secs) {
    const buttons = root.querySelectorAll('[data-pacing-interval]');
    for (const button of buttons) {
      const preset = Number(button.getAttribute('data-pacing-interval'));
      button.classList.toggle('admin-btn--primary', Number.isFinite(preset) && preset === secs);
    }
  }

  function syncPacingAccountPresets(estimator, liveAccounts, activeAccounts) {
    const buttons = estimator.querySelectorAll('[data-pacing-accounts]');
    for (const button of buttons) {
      const raw = button.getAttribute('data-pacing-accounts');
      const isLive = raw === 'live';
      const target = isLive ? liveAccounts : Number(raw);
      const selected = isLive
        ? pacingSimAccounts === null || activeAccounts === liveAccounts
        : pacingSimAccounts !== null && activeAccounts === target;
      button.classList.toggle('admin-btn--primary', selected);
    }
  }

  function updatePacingEstimator() {
    const root = document.getElementById('pacing-settings');
    const estimator = document.getElementById('pacing-estimator');
    if (!root || !estimator) return;

    const draft = readPacingDraft(root);
    const liveAccounts = Math.max(
      0,
      Math.round(Number(estimator.getAttribute('data-live-accounts')) || 0)
    );
    const accountsInput = document.getElementById('pacing-calc-accounts');
    let accounts = liveAccounts;
    if (accountsInput) {
      const raw = Number(accountsInput.value.trim());
      accounts = Number.isFinite(raw) && raw >= 0 ? Math.round(raw) : 0;
    }

    syncPacingIntervalPresets(root, draft.minIntervalSecs);
    syncPacingAccountPresets(estimator, liveAccounts, accounts);

    const modeMeta = pacingModeMeta(draft.requestMode);
    const modePerAcctMin = modeMeta.calls15m / 15;
    const unpacedPerMin = accounts * modePerAcctMin;

    const rateFor = (frac) => {
      const clamped = Math.min(1, Math.max(0.05, frac));
      let intervalMax = Number.POSITIVE_INFINITY;
      let intervalAvg = Number.POSITIVE_INFINITY;
      if (draft.minIntervalSecs > 0) {
        const effMin = Math.max(1, Math.ceil(draft.minIntervalSecs / clamped));
        intervalMax = 60 / effMin;
        intervalAvg = 60 / (effMin * 1.2);
      }
      const effCap = draft.dailyCap > 0
        ? Math.max(1, Math.floor(draft.dailyCap * clamped))
        : null;
      const maxMin = Math.min(modePerAcctMin, intervalMax);
      const avgMin = Math.min(modePerAcctMin, intervalAvg);
      const sustainedMin = effCap !== null
        ? Math.min(avgMin, effCap / 1440)
        : avgMin;
      return { maxMin, avgMin, sustainedMin, effCap };
    };

    const mature = rateFor(1);
    const day0Frac = draft.warmupDays > 0 ? draft.warmupStartPct / 100 : 1;
    const day0 = rateFor(day0Frac);

    const matureMaxPerMin = accounts * mature.maxMin;
    const matureAvgPerMin = accounts * mature.avgMin;
    const matureSustainedPerMin = accounts * mature.sustainedMin;
    const maturePerDay = mature.effCap !== null
      ? Math.min(matureAvgPerMin * 1440, accounts * mature.effCap)
      : matureAvgPerMin * 1440;
    const maturePerHour = Math.min(matureAvgPerMin * 60, maturePerDay);
    const day0MaxPerMin = accounts * day0.maxMin;
    const day0AvgPerMin = accounts * day0.avgMin;

    const intervalBinds =
      draft.minIntervalSecs > 0 && (60 / draft.minIntervalSecs) < modePerAcctMin;
    const dailyBinds =
      mature.effCap !== null && (mature.effCap / 1440) < mature.avgMin;
    let bottleneck = `X ${modeMeta.label} quota`;
    if (dailyBinds) {
      bottleneck = `UTC daily cap (${draft.dailyCap}/acct/day sustained)`;
    } else if (intervalBinds) {
      bottleneck = `Min interval (1 search / ${formatPacingInterval(draft.minIntervalSecs)})`;
    }

    estimator.classList.toggle('pacing-estimator--active', draft.enabled);

    const modeBadge = document.getElementById('pacing-calc-mode-badge');
    if (modeBadge) {
      modeBadge.textContent = draft.enabled ? 'Pacing ON' : 'Preview · pacing OFF';
      modeBadge.className = draft.enabled
        ? 'admin-badge admin-badge--ok'
        : 'admin-badge admin-badge--neutral';
    }

    const headlineEl = document.getElementById('pacing-calc-headline');
    if (headlineEl) {
      const acctStr = accounts.toLocaleString('en-US');
      if (draft.enabled) {
        headlineEl.textContent =
          `${formatPacingRate(matureMaxPerMin)} / min max · ${formatPacingRate(matureSustainedPerMin)} / min avg (with 1.0x–1.4x jitter) across ${acctStr} search accounts`;
      } else {
        headlineEl.textContent =
          `Pacing is OFF (unpaced ceiling: ${formatPacingRate(unpacedPerMin)} / min). With these settings enabled: ${formatPacingRate(matureMaxPerMin)} / min max · ${formatPacingRate(matureSustainedPerMin)} / min avg across ${acctStr} accounts.`;
      }
    }

    const setText = (id, text) => {
      const el = document.getElementById(id);
      if (el) el.textContent = text;
    };
    setText('pacing-calc-max-min', `${formatPacingRate(matureMaxPerMin)} / min`);
    setText('pacing-calc-avg-min', `${formatPacingRate(matureSustainedPerMin)} / min`);
    setText(
      'pacing-calc-day',
      `${formatPacingRate(maturePerHour)} / hr · ${formatPacingRate(maturePerDay)} / UTC day`
    );
    setText(
      'pacing-calc-day0',
      draft.warmupDays > 0
        ? `${formatPacingRate(day0AvgPerMin)} / min avg (${formatPacingRate(day0MaxPerMin)} max · ${Math.round(draft.warmupStartPct)}% start)`
        : 'Same as mature (warm-up off)'
    );
    setText(
      'pacing-calc-pace',
      draft.minIntervalSecs > 0
        ? `1 search / ${formatPacingInterval(draft.minIntervalSecs)} min · ${formatPacingInterval(draft.minIntervalSecs * 1.2)} avg`
        : `No artificial wait (${modeMeta.label})`
    );
    setText('pacing-calc-bottleneck', bottleneck);
    setText('pacing-calc-unpaced', `${formatPacingRate(unpacedPerMin)} / min (${modeMeta.label})`);
  }

  function readViewPacingDraft(root) {
    const num = (name, fallback) => {
      const el = root.querySelector(`[data-view-pacing="${name}"]`);
      if (!el) return fallback;
      const v = Number(el.value.trim());
      return Number.isFinite(v) && v >= 0 ? v : fallback;
    };
    const enabledEl = root.querySelector('[data-view-pacing="enabled"]');
    return {
      enabled: Boolean(enabledEl && enabledEl.checked),
      minIntervalSecs: Math.min(PACING_INTERVAL_MAX, Math.round(num('min_interval_secs', 0))),
      dailyCap: Math.round(num('daily_cap', 0)),
      warmupDays: Math.round(num('warmup_days', 0)),
      warmupStartPct: Math.min(100, Math.max(5, num('warmup_start_percent', 15)))
    };
  }

  function syncViewPacingIntervalPresets(root, secs) {
    const buttons = root.querySelectorAll('[data-view-pacing-interval]');
    for (const button of buttons) {
      const preset = Number(button.getAttribute('data-view-pacing-interval'));
      button.classList.toggle('admin-btn--primary', Number.isFinite(preset) && preset === secs);
    }
  }

  function syncViewPacingAccountPresets(estimator, liveAccounts, activeAccounts) {
    const buttons = estimator.querySelectorAll('[data-view-pacing-accounts]');
    for (const button of buttons) {
      const raw = button.getAttribute('data-view-pacing-accounts');
      const isLive = raw === 'live';
      const target = isLive ? liveAccounts : Number(raw);
      const selected = isLive
        ? viewPacingSimAccounts === null || activeAccounts === liveAccounts
        : viewPacingSimAccounts !== null && activeAccounts === target;
      button.classList.toggle('admin-btn--primary', selected);
    }
  }

  function updateViewPacingEstimator() {
    const root = document.getElementById('view-pacing-settings');
    const estimator = document.getElementById('view-pacing-estimator');
    if (!root || !estimator) return;

    const draft = readViewPacingDraft(root);
    const liveAccounts = Math.max(
      0,
      Math.round(Number(estimator.getAttribute('data-live-accounts')) || 0)
    );
    const accountsInput = document.getElementById('view-pacing-calc-accounts');
    let accounts = liveAccounts;
    if (accountsInput) {
      const raw = Number(accountsInput.value.trim());
      accounts = Number.isFinite(raw) && raw >= 0 ? Math.round(raw) : 0;
    }

    syncViewPacingIntervalPresets(root, draft.minIntervalSecs);
    syncViewPacingAccountPresets(estimator, liveAccounts, accounts);

    const modePerAcctMin = 500 / 15;
    const unpacedPerMin = accounts * modePerAcctMin;

    const rateFor = (frac) => {
      const clamped = Math.min(1, Math.max(0.05, frac));
      let intervalMax = Number.POSITIVE_INFINITY;
      let intervalAvg = Number.POSITIVE_INFINITY;
      if (draft.minIntervalSecs > 0) {
        const effMin = Math.max(1, Math.ceil(draft.minIntervalSecs / clamped));
        intervalMax = 60 / effMin;
        intervalAvg = 60 / (effMin * 1.2);
      }
      const effCap = draft.dailyCap > 0
        ? Math.max(1, Math.floor(draft.dailyCap * clamped))
        : null;
      const maxMin = Math.min(modePerAcctMin, intervalMax);
      const avgMin = Math.min(modePerAcctMin, intervalAvg);
      const sustainedMin = effCap !== null
        ? Math.min(avgMin, effCap / 1440)
        : avgMin;
      return { maxMin, avgMin, sustainedMin, effCap };
    };

    const mature = rateFor(1);
    const day0Frac = draft.warmupDays > 0 ? draft.warmupStartPct / 100 : 1;
    const day0 = rateFor(day0Frac);

    const matureMaxPerMin = accounts * mature.maxMin;
    const matureAvgPerMin = accounts * mature.avgMin;
    const matureSustainedPerMin = accounts * mature.sustainedMin;
    const maturePerDay = mature.effCap !== null
      ? Math.min(matureAvgPerMin * 1440, accounts * mature.effCap)
      : matureAvgPerMin * 1440;
    const maturePerHour = Math.min(matureAvgPerMin * 60, maturePerDay);
    const day0MaxPerMin = accounts * day0.maxMin;
    const day0AvgPerMin = accounts * day0.avgMin;

    const intervalBinds =
      draft.minIntervalSecs > 0 && (60 / draft.minIntervalSecs) < modePerAcctMin;
    const dailyBinds =
      mature.effCap !== null && (mature.effCap / 1440) < mature.avgMin;
    let bottleneck = 'X view-clean quota (500/15m)';
    if (dailyBinds) {
      bottleneck = `UTC daily cap (${draft.dailyCap}/acct/day sustained)`;
    } else if (intervalBinds) {
      bottleneck = `Min interval (1 call / ${formatPacingInterval(draft.minIntervalSecs)})`;
    }

    estimator.classList.toggle('pacing-estimator--active', draft.enabled);

    const modeBadge = document.getElementById('view-pacing-calc-mode-badge');
    if (modeBadge) {
      modeBadge.textContent = draft.enabled ? 'Pacing ON' : 'Preview · pacing OFF';
      modeBadge.className = draft.enabled
        ? 'admin-badge admin-badge--ok'
        : 'admin-badge admin-badge--neutral';
    }

    const headlineEl = document.getElementById('view-pacing-calc-headline');
    if (headlineEl) {
      const acctStr = accounts.toLocaleString('en-US');
      if (draft.enabled) {
        headlineEl.textContent =
          `${formatPacingRate(matureMaxPerMin)} / min max · ${formatPacingRate(matureSustainedPerMin)} / min avg (with 1.0x–1.4x jitter) across ${acctStr} clean view accounts`;
      } else {
        headlineEl.textContent =
          `View-clean pacing is OFF (unpaced ceiling: ${formatPacingRate(unpacedPerMin)} / min). With these settings enabled: ${formatPacingRate(matureMaxPerMin)} / min max · ${formatPacingRate(matureSustainedPerMin)} / min avg across ${acctStr} accounts.`;
      }
    }

    const setText = (id, text) => {
      const el = document.getElementById(id);
      if (el) el.textContent = text;
    };
    setText('view-pacing-calc-max-min', `${formatPacingRate(matureMaxPerMin)} / min`);
    setText('view-pacing-calc-avg-min', `${formatPacingRate(matureSustainedPerMin)} / min`);
    setText(
      'view-pacing-calc-day',
      `${formatPacingRate(maturePerHour)} / hr · ${formatPacingRate(maturePerDay)} / UTC day`
    );
    setText(
      'view-pacing-calc-day0',
      draft.warmupDays > 0
        ? `${formatPacingRate(day0AvgPerMin)} / min avg (${formatPacingRate(day0MaxPerMin)} max · ${Math.round(draft.warmupStartPct)}% start)`
        : 'Same as mature (warm-up off)'
    );
    setText(
      'view-pacing-calc-pace',
      draft.minIntervalSecs > 0
        ? `1 call / ${formatPacingInterval(draft.minIntervalSecs)} min · ${formatPacingInterval(draft.minIntervalSecs * 1.2)} avg`
        : 'No artificial wait (500/15m)'
    );
    setText('view-pacing-calc-bottleneck', bottleneck);
    setText('view-pacing-calc-unpaced', `${formatPacingRate(unpacedPerMin)} / min (500/15m)`);
  }

  function initViewPacingEstimator() {
    const estimator = document.getElementById('view-pacing-estimator');
    if (!estimator) return;
    const accountsInput = document.getElementById('view-pacing-calc-accounts');
    if (accountsInput && viewPacingSimAccounts !== null) {
      accountsInput.value = String(viewPacingSimAccounts);
    }
    updateViewPacingEstimator();
  }

  function initPacingEstimator() {
    const estimator = document.getElementById('pacing-estimator');
    if (estimator) {
      const accountsInput = document.getElementById('pacing-calc-accounts');
      if (accountsInput && pacingSimAccounts !== null) {
        accountsInput.value = String(pacingSimAccounts);
      }
      updatePacingEstimator();
    }
    initViewPacingEstimator();
  }

  function pacingBanner() {
    return document.getElementById('pacing-status') || document.getElementById('stats-status');
  }

  function collectPacingSettings(root) {
    const settings = {};
    for (const [name, label] of PACING_NUMBERS) {
      const input = root.querySelector(`[data-pacing="${name}"]`);
      const raw = input ? input.value.trim() : '';
      const value = raw === '' ? Number.NaN : Number(raw);
      if (!Number.isFinite(value)) {
        return { error: `"${label}" needs a number.`, input };
      }
      settings[name] = value;
    }
    const enabled = root.querySelector('[data-pacing="enabled"]');
    settings.enabled = Boolean(enabled && enabled.checked);
    const mode = root.querySelector('[data-pacing="request_mode"]');
    settings.request_mode = mode ? mode.value : 'get';
    settings.use_post = settings.request_mode === 'post';
    return { settings };
  }

  async function runPacingAction(pending, path, body, fallback) {
    if (pacingBusy) return;
    pacingBusy = true;
    const buttons = Array.from(document.querySelectorAll(
      '#pacing-save, #pacing-discard, #pacing-reset, #view-pacing-save, #view-pacing-discard, #view-pacing-reset, #filter-sync-save, #filter-sync-discard, #filter-sync-reset, #filter-sync-run, #search-check-save, #search-check-discard, #search-check-reset, #search-check-run, #refused-save, #refused-discard, #refused-reset, #method-save, #method-discard, #method-reset, [data-send-as], [data-raw-searches]'
    ));
    const wasDisabled = buttons.map((button) => button.disabled);
    for (const button of buttons) {
      button.disabled = true;
    }
    setStatusBanner(pacingBanner(), pending, 'warn');
    syncCountdownText();
    try {
      const result = await postJson(path, body);
      const message = result && typeof result.message === 'string' && result.message
        ? result.message
        : fallback;
      await refreshMain(window.location.href);
      setStatusBanner(pacingBanner(), message, 'ok');
    } catch (error) {
      const message = error instanceof Error ? error.message : 'The request failed.';
      setStatusBanner(pacingBanner(), message, 'error');
      buttons.forEach((button, index) => {
        if (button.isConnected) {
          button.disabled = wasDisabled[index];
        }
      });
    } finally {
      pacingBusy = false;
      syncCountdownText();
    }
  }

  function handlePacingSave() {
    const root = document.getElementById('pacing-settings');
    if (!root) return;
    const { settings, error, input } = collectPacingSettings(root);
    if (error) {
      setStatusBanner(pacingBanner(), error, 'error');
      if (input) input.focus();
      return;
    }
    void runPacingAction(
      'Saving search pacing settings...',
      '/admin/stats/pacing/settings',
      settings,
      'Search pacing settings saved.'
    );
  }

  function handleViewPacingSave() {
    const root = document.getElementById('view-pacing-settings');
    if (!root) return;
    const enabled = root.querySelector('[data-view-pacing="enabled"]');
    const num = (name, label) => {
      const el = root.querySelector(`[data-view-pacing="${name}"]`);
      const raw = el ? el.value.trim() : '';
      const val = raw === '' ? Number.NaN : Number(raw);
      if (!Number.isFinite(val)) return { error: `"${label}" needs a whole number.`, input: el };
      return { value: val };
    };
    const interval = num('min_interval_secs', 'Minimum interval (seconds)');
    if (interval.error) { setStatusBanner(pacingBanner(), interval.error, 'error'); if (interval.input) interval.input.focus(); return; }
    const cap = num('daily_cap', 'UTC daily cap');
    if (cap.error) { setStatusBanner(pacingBanner(), cap.error, 'error'); if (cap.input) cap.input.focus(); return; }
    const warmup = num('warmup_days', 'Warm-up ramp length');
    if (warmup.error) { setStatusBanner(pacingBanner(), warmup.error, 'error'); if (warmup.input) warmup.input.focus(); return; }
    const startPct = num('warmup_start_percent', 'Day-0 warm-up share (%)');
    if (startPct.error) { setStatusBanner(pacingBanner(), startPct.error, 'error'); if (startPct.input) startPct.input.focus(); return; }
    void runPacingAction(
      'Saving view-clean pacing settings...',
      '/admin/stats/pacing/view/settings',
      {
        enabled: Boolean(enabled && enabled.checked),
        min_interval_secs: interval.value,
        daily_cap: cap.value,
        warmup_days: warmup.value,
        warmup_start_percent: startPct.value
      },
      'View-clean pacing settings saved.'
    );
  }

  function handleViewPacingReset() {
    const sure = window.confirm(
      'Forget the saved view-clean pacing settings and go back to [viewPacing] in the configuration file?'
    );
    if (!sure) return;
    void runPacingAction(
      'Resetting view-clean pacing to configuration file...',
      '/admin/stats/pacing/view/reset',
      undefined,
      'The configuration file\'s view-clean pacing settings are in force.'
    );
  }

  function handlePacingReset() {
    if (pacingDirty && !window.confirm(
      'The settings have changes that are not saved, and this will discard them. Go on?'
    )) {
      return;
    }
    const sure = window.confirm(
      'Forget the settings saved here and go back to [searchPacing] in the configuration file?'
    );
    if (!sure) return;
    void runPacingAction(
      'Going back to the configuration file...',
      '/admin/stats/pacing/reset',
      undefined,
      'The configuration file\'s settings are in force.'
    );
  }

  // ── GraphQL request methods (/admin/stats/pacing) ────────────────────────

  // One <select> per query: GET, POST or both. The server renders them with
  // the query's name, whether its POST window is its own or the shared one,
  // and the configuration file's verb for it.
  const METHOD_VERBS = ['get', 'post', 'both'];
  // How many names a sentence spells out before it gives the count alone.
  const METHOD_NAMED = 6;

  function methodSelects() {
    const root = document.getElementById('method-settings');
    return root ? Array.from(root.querySelectorAll('select[data-method-op]')) : [];
  }

  // The names of the queries set to one verb, in the order they are listed.
  function methodNames(selects, verb) {
    return selects
      .filter((select) => select.value === verb)
      .map((select) => select.getAttribute('data-method-op'));
  }

  function noteMethodEdit() {
    if (!pacingDirty) {
      pacingDirty = true;
      syncCountdownText();
    }
    updateMethodSummary();
  }

  // What the selects come to, in the words the server uses once it is saved
  // (`graphql_methods::describe`).
  function describeMethods(selects, sharedWindow) {
    const total = selects.length;
    const post = methodNames(selects, 'post');
    const both = methodNames(selects, 'both');
    const get = total - post.length - both.length;
    let text;
    if (get === total) {
      text = `All ${total} queries go out as GET.`;
    } else if (post.length === total) {
      text = `All ${total} queries go out as POST.`;
    } else if (both.length === total) {
      text = `All ${total} queries go out both ways, as POST and as GET in turn.`;
    } else {
      const parts = [];
      if (post.length > 0) parts.push(`${post.length} as POST`);
      if (both.length > 0) parts.push(`${both.length} both ways`);
      if (get > 0) parts.push(`${get} as GET`);
      text = `${total} queries: ${parts.join(', ')}.`;
      if (post.length > 0 && post.length <= METHOD_NAMED) {
        text += ` POST: ${post.join(', ')}.`;
      }
      if (both.length > 0 && both.length <= METHOD_NAMED) {
        text += ` Both ways: ${both.join(', ')}.`;
      }
    }
    const shared = (select) => select.getAttribute('data-method-window') === 'shared';
    const sharing = selects.filter((select) => select.value !== 'get' && shared(select)).length;
    if (sharing > 1) {
      const alone = selects.filter((select) => select.value === 'post' && shared(select)).length;
      text += ` ${sharing} queries draw their POSTs from the one window of ${sharedWindow} per account per 15 minutes`;
      if (alone === 0) {
        text += ', and go on as GET once it is spent.';
      } else if (alone === sharing) {
        text += ', and have no other way out once it is spent.';
      } else {
        text += `; ${alone} of them ${alone === 1 ? 'has' : 'have'} no other way out once it is spent.`;
      }
    }
    return text;
  }

  function updateMethodSummary() {
    const summary = document.getElementById('method-summary');
    const root = document.getElementById('method-settings');
    if (!summary || !root) return;
    const text = describeMethods(
      methodSelects(),
      root.getAttribute('data-method-shared-window') || ''
    );
    summary.textContent = `${text} Not saved yet.`;
  }

  // Every query one way, or each as the configuration file has it.
  function applyMethodPreset(preset) {
    const selects = methodSelects();
    if (selects.length === 0) return;
    for (const select of selects) {
      const verb = preset === 'file' ? select.getAttribute('data-method-file') : preset;
      if (METHOD_VERBS.includes(verb)) {
        select.value = verb;
      }
    }
    noteMethodEdit();
  }

  function handleMethodSave() {
    const selects = methodSelects();
    if (selects.length === 0) return;
    void runPacingAction(
      'Saving request methods...',
      '/admin/stats/pacing/methods/settings',
      { post: methodNames(selects, 'post'), both: methodNames(selects, 'both') },
      'Request methods saved.'
    );
  }

  // A choice with a button for each answer, in force at a click. The pressed
  // one is in force already.
  function handleChoice(button, pending, path, body, fallback) {
    if (button.getAttribute('aria-pressed') === 'true') return;
    if (pacingDirty && !window.confirm(
      'The settings have changes that are not saved, and this will discard them. Go on?'
    )) {
      return;
    }
    void runPacingAction(pending, path, body, fallback);
  }

  function handleSendAs(button) {
    handleChoice(
      button,
      'Changing the client...',
      '/admin/stats/pacing/client',
      { sendAs: button.getAttribute('data-send-as') },
      'The client was changed.'
    );
  }

  function handleRawSearches(button) {
    handleChoice(
      button,
      'Changing raw API searches...',
      '/admin/stats/pacing/raw',
      { rawSearches: button.getAttribute('data-raw-searches') },
      'Raw API searches were changed.'
    );
  }

  function handleMethodReset() {
    if (pacingDirty && !window.confirm(
      'The settings have changes that are not saved, and this will discard them. Go on?'
    )) {
      return;
    }
    const sure = window.confirm(
      'Forget the request methods saved here and go back to [graphqlMethods] in the configuration file?'
    );
    if (!sure) return;
    void runPacingAction(
      'Going back to the configuration file...',
      '/admin/stats/pacing/methods/reset',
      undefined,
      'The configuration file\'s request methods are in force.'
    );
  }

  // ── Accounts X keeps refusing (/admin/stats/pacing) ───────────────────

  // The whole numbers of the form, by the name each is saved under.
  const REFUSED_NUMBERS = [
    ['max_rest_mins', 'Longest rest (minutes)'],
    ['move_after', 'Refusals in a row before a move'],
    ['min_stay_hours', 'Hours an account stays after a move'],
    ['max_per_hour', 'Most accounts moved in an hour']
  ];
  // Where each pool's accounts go.
  const REFUSED_POOLS = ['view_clean_to', 'search_pass_to', 'search_to'];

  function notePacingEdit() {
    if (!pacingDirty) {
      pacingDirty = true;
      syncCountdownText();
    }
  }

  // The rest preset that matches what is typed is the one marked.
  function syncRefusedRestPresets(root) {
    const input = root.querySelector('[data-refused="max_rest_mins"]');
    const mins = input ? Number(input.value.trim()) : Number.NaN;
    for (const button of root.querySelectorAll('[data-refused-rest]')) {
      const preset = Number(button.getAttribute('data-refused-rest'));
      button.classList.toggle('admin-btn--primary', Number.isFinite(mins) && preset === mins);
    }
  }

  function collectRefusedSettings(root) {
    const settings = {};
    for (const [name, label] of REFUSED_NUMBERS) {
      const input = root.querySelector(`[data-refused="${name}"]`);
      const raw = input ? input.value.trim() : '';
      const value = raw === '' ? Number.NaN : Number(raw);
      if (!Number.isFinite(value)) {
        return { error: `"${label}" needs a whole number.`, input };
      }
      settings[name] = value;
    }
    for (const name of REFUSED_POOLS) {
      const select = root.querySelector(`[data-refused="${name}"]`);
      settings[name] = select ? select.value : 'off';
    }
    const moving = root.querySelector('[data-refused="move_enabled"]');
    settings.move_enabled = Boolean(moving && moving.checked);
    return { settings };
  }

  function handleRefusedSave() {
    const root = document.getElementById('refused-settings');
    if (!root) return;
    const { settings, error, input } = collectRefusedSettings(root);
    if (error) {
      setStatusBanner(pacingBanner(), error, 'error');
      if (input) input.focus();
      return;
    }
    void runPacingAction(
      'Saving the settings for refused accounts...',
      '/admin/stats/pacing/refused/settings',
      settings,
      'Settings for refused accounts saved.'
    );
  }

  function handleRefusedReset() {
    if (pacingDirty && !window.confirm(
      'The settings have changes that are not saved, and this will discard them. Go on?'
    )) {
      return;
    }
    const sure = window.confirm(
      'Forget the settings saved here and go back to [refusedAccounts] in the configuration file?'
    );
    if (!sure) return;
    void runPacingAction(
      'Going back to the configuration file...',
      '/admin/stats/pacing/refused/reset',
      undefined,
      'The configuration file\'s settings for refused accounts are in force.'
    );
  }

  // ── NSFW filter sync pacing (/admin/stats/pacing) ──────────────────────

  function formatFilterSyncInputSecs(ms) {
    if (ms === 0) return '0';
    if (ms % 1000 === 0) return String(ms / 1000);
    return (ms / 1000).toFixed(2).replace(/0+$/, '').replace(/\.$/, '');
  }

  function syncFilterSyncPresets(root) {
    const resiEl = root.querySelector('[data-filter-sync="residential_secs"]');
    const otherEl = root.querySelector('[data-filter-sync="non_residential_secs"]');
    const resiMs = resiEl ? Math.round(Number(resiEl.value.trim()) * 1000) : Number.NaN;
    const otherMs = otherEl ? Math.round(Number(otherEl.value.trim()) * 1000) : Number.NaN;
    for (const btn of root.querySelectorAll('[data-filter-sync-resi]')) {
      const preset = Number(btn.getAttribute('data-filter-sync-resi'));
      btn.classList.toggle('admin-btn--primary', Number.isFinite(resiMs) && preset === resiMs);
    }
    for (const btn of root.querySelectorAll('[data-filter-sync-other]')) {
      const preset = Number(btn.getAttribute('data-filter-sync-other'));
      btn.classList.toggle('admin-btn--primary', Number.isFinite(otherMs) && preset === otherMs);
    }
  }

  function collectFilterSyncSettings(root) {
    const readMs = (field, label) => {
      const input = root.querySelector(`[data-filter-sync="${field}"]`);
      const raw = input ? input.value.trim() : '';
      const secs = raw === '' ? Number.NaN : Number(raw);
      if (!Number.isFinite(secs) || secs < 0 || secs > 60) {
        return { error: `"${label}" must be between 0 and 60 seconds.`, input };
      }
      return { ms: Math.round(secs * 1000), input };
    };
    const resi = readMs('residential_secs', 'Residential proxy interval');
    if (resi.error) return resi;
    const other = readMs('non_residential_secs', 'Non-residential proxy interval');
    if (other.error) return other;
    return {
      settings: {
        residential_gap_ms: resi.ms,
        non_residential_gap_ms: other.ms
      }
    };
  }

  function handleFilterSyncSave() {
    const root = document.getElementById('filter-sync-settings');
    if (!root) return;
    const { settings, error, input } = collectFilterSyncSettings(root);
    if (error) {
      setStatusBanner(pacingBanner(), error, 'error');
      if (input) input.focus();
      return;
    }
    void runPacingAction(
      'Saving NSFW filter sync pacing...',
      '/admin/stats/pacing/filters/settings',
      settings,
      'NSFW filter sync pacing saved.'
    );
  }

  function handleFilterSyncReset() {
    if (pacingDirty && !window.confirm(
      'The settings have changes that are not saved, and this will discard them. Go on?'
    )) {
      return;
    }
    void runPacingAction(
      'Resetting NSFW filter sync pacing to defaults...',
      '/admin/stats/pacing/filters/reset',
      undefined,
      'NSFW filter sync pacing reset to defaults (1s / 3s).'
    );
  }

  function handleFilterSyncRun() {
    void runPacingAction(
      'Waking NSFW filter sync...',
      '/admin/stats/pacing/filters/run',
      undefined,
      'NSFW filter sync woken.'
    );
  }

  // ── Search verification pacing (/admin/stats/pacing) ──────────────────

  function syncSearchCheckPresets(root) {
    const resiEl = root.querySelector('[data-search-check="residential_secs"]');
    const otherEl = root.querySelector('[data-search-check="non_residential_secs"]');
    const resiMs = resiEl ? Math.round(Number(resiEl.value.trim()) * 1000) : Number.NaN;
    const otherMs = otherEl ? Math.round(Number(otherEl.value.trim()) * 1000) : Number.NaN;
    for (const btn of root.querySelectorAll('[data-search-check-resi]')) {
      const preset = Number(btn.getAttribute('data-search-check-resi'));
      btn.classList.toggle('admin-btn--primary', Number.isFinite(resiMs) && preset === resiMs);
    }
    for (const btn of root.querySelectorAll('[data-search-check-other]')) {
      const preset = Number(btn.getAttribute('data-search-check-other'));
      btn.classList.toggle('admin-btn--primary', Number.isFinite(otherMs) && preset === otherMs);
    }
  }

  function collectSearchCheckSettings(root) {
    const readMs = (field, label) => {
      const input = root.querySelector(`[data-search-check="${field}"]`);
      const raw = input ? input.value.trim() : '';
      const secs = raw === '' ? Number.NaN : Number(raw);
      if (!Number.isFinite(secs) || secs < 0 || secs > 60) {
        return { error: `"${label}" must be between 0 and 60 seconds.`, input };
      }
      return { ms: Math.round(secs * 1000), input };
    };
    const resi = readMs('residential_secs', 'Residential proxy interval');
    if (resi.error) return resi;
    const other = readMs('non_residential_secs', 'Non-residential proxy interval');
    if (other.error) return other;
    return {
      settings: {
        residential_gap_ms: resi.ms,
        non_residential_gap_ms: other.ms
      }
    };
  }

  function handleSearchCheckSave() {
    const root = document.getElementById('search-check-settings');
    if (!root) return;
    const { settings, error, input } = collectSearchCheckSettings(root);
    if (error) {
      setStatusBanner(pacingBanner(), error, 'error');
      if (input) input.focus();
      return;
    }
    void runPacingAction(
      'Saving search verification pacing...',
      '/admin/stats/pacing/search-check/settings',
      settings,
      'Search verification pacing saved.'
    );
  }

  function handleSearchCheckReset() {
    if (pacingDirty && !window.confirm(
      'The settings have changes that are not saved, and this will discard them. Go on?'
    )) {
      return;
    }
    void runPacingAction(
      'Resetting search verification pacing to defaults...',
      '/admin/stats/pacing/search-check/reset',
      undefined,
      'Search verification pacing reset to defaults (1s / 3s).'
    );
  }

  function handleSearchCheckRun() {
    void runPacingAction(
      'Waking search verification...',
      '/admin/stats/pacing/search-check/run',
      undefined,
      'Search verification woken.'
    );
  }

  // ── Residential proxies (/admin/stats/proxies) ────────────────────────

  function proxiesBanner() {
    return document.getElementById('proxies-status') || document.getElementById('stats-status');
  }

  function providerField(row, name) {
    const field = row.querySelector(`[data-field="${name}"]`);
    return field ? field.value.trim() : '';
  }

  function providerNumber(row, name, label, allowBlank) {
    const raw = providerField(row, name);
    if (raw === '' && allowBlank) return { value: null };
    const value = raw === '' ? Number.NaN : Number(raw);
    if (!Number.isFinite(value)) {
      return { error: `"${label}" needs a number.` };
    }
    return { value };
  }

  function collectProviders(root) {
    const providers = [];
    for (const row of root.querySelectorAll('[data-provider-row]')) {
      const port = providerNumber(row, 'port', 'Port', false);
      if (port.error) return port;
      const sticky = providerNumber(row, 'sticky_port_max', 'Sticky port max', true);
      if (sticky.error) return sticky;
      const ttl = providerNumber(row, 'session_ttl_minutes', 'Session TTL minutes', false);
      if (ttl.error) return ttl;
      const latency = providerNumber(row, 'latency_ms', 'Max latency ms', true);
      if (latency.error) return latency;
      const enabledField = row.querySelector('[data-field="enabled"]');
      const latencyEnabledField = row.querySelector('[data-field="latency_enabled"]');
      providers.push({
        id: providerField(row, 'id'),
        name: providerField(row, 'name'),
        kind: providerField(row, 'kind'),
        enabled: Boolean(enabledField && enabledField.checked),
        host: providerField(row, 'host'),
        port: port.value,
        sticky_port_max: sticky.value,
        username: providerField(row, 'username'),
        password: providerField(row, 'password'),
        country: providerField(row, 'country') || 'US',
        state: providerField(row, 'state'),
        city: providerField(row, 'city'),
        session_ttl_minutes: ttl.value,
        latency_ms: latency.value,
        latency_enabled: latencyEnabledField ? Boolean(latencyEnabledField.checked) : true
      });
    }
    const enabled = root.querySelector('[data-proxies="enabled"]');
    const maintainSignup = root.querySelector('[data-proxies="maintain_signup_ip"]');
    const taperField = root.querySelector('[data-proxies="taper_after_searches"]');
    let taper_after_searches = 100;
    if (taperField) {
      const raw = taperField.value.trim();
      const parsed = raw === '' ? 100 : Number(raw);
      if (!Number.isFinite(parsed) || !Number.isInteger(parsed) || parsed < 0 || parsed > 100000) {
        return { error: 'Taper off after searches must be a whole number between 0 and 100000.' };
      }
      taper_after_searches = parsed;
    }
    return {
      settings: {
        enabled: Boolean(enabled && enabled.checked),
        maintain_signup_ip: maintainSignup ? Boolean(maintainSignup.checked) : true,
        taper_after_searches,
        providers
      }
    };
  }

  async function runProxiesAction(pending, path, body, fallback) {
    if (proxiesBusy) return;
    proxiesBusy = true;
    const buttons = Array.from(document.querySelectorAll(
      '#proxies-save, #proxies-discard, #proxies-reset, #provider-add, [data-provider-kick], [data-provider-restore]'
    ));
    const wasDisabled = buttons.map((button) => button.disabled);
    for (const button of buttons) {
      button.disabled = true;
    }
    setStatusBanner(proxiesBanner(), pending, 'warn');
    syncCountdownText();
    try {
      const result = await postJson(path, body);
      const message = result && typeof result.message === 'string' && result.message
        ? result.message
        : fallback;
      await refreshMain(window.location.href);
      setStatusBanner(proxiesBanner(), message, 'ok');
    } catch (error) {
      const message = error instanceof Error ? error.message : 'The request failed.';
      setStatusBanner(proxiesBanner(), message, 'error');
      buttons.forEach((button, index) => {
        if (button.isConnected) {
          button.disabled = wasDisabled[index];
        }
      });
    } finally {
      proxiesBusy = false;
      syncCountdownText();
    }
  }

  // ── Grok Plus accounts (/admin/stats/grok) ───────────────────────────

  let grokBusy = false;

  function grokBanner() {
    return document.getElementById('grok-status') || document.getElementById('stats-status');
  }

  async function runGrokAction(pending, path, body, fallback) {
    if (grokBusy) return;
    grokBusy = true;
    const buttons = Array.from(document.querySelectorAll(
      '[data-grok-retry], [data-grok-remove]'
    ));
    const wasDisabled = buttons.map((button) => button.disabled);
    for (const button of buttons) {
      button.disabled = true;
    }
    setStatusBanner(grokBanner(), pending, 'warn');
    syncCountdownText();
    try {
      const result = await postJson(path, body);
      const message = result && typeof result.message === 'string' && result.message
        ? result.message
        : fallback;
      await refreshMain(window.location.href);
      setStatusBanner(grokBanner(), message, 'ok');
    } catch (error) {
      const message = error instanceof Error ? error.message : 'The request failed.';
      setStatusBanner(grokBanner(), message, 'error');
      buttons.forEach((button, index) => {
        if (button.isConnected) {
          button.disabled = wasDisabled[index];
        }
      });
    } finally {
      grokBusy = false;
      syncCountdownText();
    }
  }

  function downloadJson(filename, data) {
    const blob = new Blob([JSON.stringify(data, null, 2)], { type: 'application/json' });
    const url = URL.createObjectURL(blob);
    const link = document.createElement('a');
    link.href = url;
    link.download = filename;
    document.body.appendChild(link);
    link.click();
    link.remove();
    setTimeout(() => URL.revokeObjectURL(url), 1000);
  }

  async function handleGrokExport(id) {
    if (grokBusy) return;
    grokBusy = true;
    setStatusBanner(grokBanner(), 'Exporting cookies...', 'warn');
    syncCountdownText();
    try {
      const result = await postJson('/admin/stats/grok/export', { id });
      const cookies = result && result.cookies;
      if (!Array.isArray(cookies)) {
        throw new Error('No cookies were returned for this account.');
      }
      const filename = (result && result.filename) || `grok-${id}.json`;
      downloadJson(filename, cookies);
      setStatusBanner(
        grokBanner(),
        `Exported ${cookies.length} cookie(s) to ${filename}. Import it with a browser cookie extension to test.`,
        'ok'
      );
    } catch (error) {
      const message = error instanceof Error ? error.message : 'The export failed.';
      setStatusBanner(grokBanner(), message, 'error');
    } finally {
      grokBusy = false;
      syncCountdownText();
    }
  }

  // ── Android keyboxes (/admin/stats/keyboxes) ─────────────────────────

  function keyboxBanner() {
    return document.getElementById('keyboxes-status') || document.getElementById('stats-status');
  }

  let keyboxAbort = null;

  function keyboxActionButtons() {
    return Array.from(document.querySelectorAll(
      '[data-keybox-submit], [data-keybox-bulk], [data-keybox-archive], [data-keybox-bulk-action], [data-keybox-enable], [data-keybox-disable], [data-keybox-role], [data-keybox-reset], [data-keybox-delete]'
    ));
  }

  // One keybox action at a time. `keepDraft` carries a keybox still being
  // pasted across the reload an action on another keybox causes.
  async function runKeyboxAction(pending, path, body, fallback, keepDraft) {
    if (keyboxBusy) return;
    keyboxBusy = true;
    const buttons = keyboxActionButtons();
    const wasDisabled = buttons.map((button) => button.disabled);
    for (const button of buttons) {
      button.disabled = true;
    }
    setStatusBanner(keyboxBanner(), pending, 'warn');
    syncCountdownText();
    try {
      const result = await postJson(path, body);
      const message = result && typeof result.message === 'string' && result.message
        ? result.message
        : fallback;
      const draft = keepDraft && keyboxDirty
        ? {
            brand: document.getElementById('keybox-brand')?.value,
            xml: document.getElementById('keybox-xml')?.value
          }
        : null;
      await refreshMain(window.location.href);
      if (draft) {
        const brand = document.getElementById('keybox-brand');
        const xml = document.getElementById('keybox-xml');
        if (brand && draft.brand) brand.value = draft.brand;
        if (xml && draft.xml) xml.value = draft.xml;
        keyboxDirty = true;
      }
      setStatusBanner(keyboxBanner(), message, 'ok');
    } catch (error) {
      const message = error instanceof Error ? error.message : 'The request failed.';
      setStatusBanner(keyboxBanner(), message, 'error');
      buttons.forEach((button, index) => {
        if (button.isConnected) {
          button.disabled = wasDisabled[index];
        }
      });
    } finally {
      keyboxBusy = false;
      syncCountdownText();
    }
  }

  function handleKeyboxSubmit() {
    const brand = document.getElementById('keybox-brand')?.value || 'auto';
    const xml = document.getElementById('keybox-xml')?.value.trim() || '';
    if (!xml) {
      setStatusBanner(keyboxBanner(), 'Paste an AndroidAttestation keybox XML first.', 'error');
      return;
    }
    void runKeyboxAction(
      'Checking and storing the keybox...',
      '/admin/stats/keyboxes/submit',
      { brand, xml },
      'Keybox added.',
      false
    );
  }

  function collectSelectedKeyboxFiles() {
    const filesInput = document.getElementById('keybox-files');
    const folderInput = document.getElementById('keybox-folder');
    const picked = [];
    if (filesInput && filesInput.files) {
      for (const f of filesInput.files) picked.push(f);
    }
    if (folderInput && folderInput.files) {
      for (const f of folderInput.files) {
        const name = (f.name || '').toLowerCase();
        if (name.endsWith('.xml') || name.endsWith('.txt')) {
          picked.push(f);
        }
      }
    }
    return picked;
  }

  // Chunked bulk upload: slice up to 400 files / ~2.5 MB per HTTP POST so
  // uploading 150k-350k files from a browser never runs out of memory or hits
  // proxy/request timeouts, with live progress and a Cancel button.
  async function handleKeyboxBulk() {
    if (keyboxBusy) return;
    const files = collectSelectedKeyboxFiles();
    if (!files.length) {
      setStatusBanner(keyboxBanner(), 'Choose keybox .xml files or a folder first.', 'error');
      return;
    }
    const brand = document.getElementById('keybox-brand')?.value || 'auto';
    const buttons = keyboxActionButtons();
    const cancelBtn = document.querySelector('[data-keybox-cancel]');
    keyboxBusy = true;
    keyboxAbort = new AbortController();
    for (const b of buttons) b.disabled = true;
    if (cancelBtn) cancelBtn.hidden = false;
    syncCountdownText();

    const MAX_FILES_PER_BATCH = 400;
    const MAX_BYTES_PER_BATCH = 2.5 * 1024 * 1024;
    let idx = 0;
    let batchNum = 0;
    let totalAdded = 0;
    let totalDup = 0;
    let totalInvalid = 0;
    let emptyFiles = 0;
    const startedMs = Date.now();
    let cancelled = false;

    try {
      while (idx < files.length) {
        if (keyboxAbort.signal.aborted) {
          cancelled = true;
          break;
        }
        const batchFiles = [];
        let batchBytes = 0;
        while (idx < files.length && batchFiles.length < MAX_FILES_PER_BATCH) {
          const f = files[idx];
          if (batchFiles.length > 0 && batchBytes + (f.size || 0) > MAX_BYTES_PER_BATCH) {
            break;
          }
          batchFiles.push(f);
          batchBytes += f.size || 0;
          idx++;
        }
        batchNum++;

        const texts = await Promise.all(batchFiles.map((f) => f.text()));
        const xmls = texts.filter((t) => t && t.trim());
        emptyFiles += texts.length - xmls.length;

        const elapsedSec = Math.max(0.1, (Date.now() - startedMs) / 1000);
        const rate = Math.round(idx / elapsedSec);
        const etaSec = rate > 0 ? Math.round((files.length - idx) / rate) : 0;
        setStatusBanner(
          keyboxBanner(),
          `Uploading batch ${batchNum}: ${idx.toLocaleString()} / ${files.length.toLocaleString()} files ` +
            `(${totalAdded.toLocaleString()} added, ${totalDup.toLocaleString()} dup, ${totalInvalid.toLocaleString()} invalid · ` +
            `${rate}/s, ~${etaSec}s left)...`,
          'warn'
        );

        if (xmls.length > 0) {
          const res = await postJson(
            '/admin/stats/keyboxes/submit-bulk',
            { brand, xmls },
            keyboxAbort.signal
          );
          if (res && typeof res.added === 'number') totalAdded += res.added;
          if (res && typeof res.duplicate === 'number') totalDup += res.duplicate;
          if (res && typeof res.invalid === 'number') totalInvalid += res.invalid;
        }
      }

      const finalMsg =
        `${cancelled ? 'Upload cancelled after' : 'Import complete:'} ${idx.toLocaleString()} / ${files.length.toLocaleString()} file(s) — ` +
        `${totalAdded.toLocaleString()} added, ${totalDup.toLocaleString()} duplicate, ${totalInvalid.toLocaleString()} invalid` +
        (emptyFiles ? `, ${emptyFiles.toLocaleString()} empty.` : '.');
      await refreshMain(window.location.href);
      setStatusBanner(keyboxBanner(), finalMsg, cancelled ? 'warn' : 'ok');
    } catch (error) {
      if (error && error.name === 'AbortError') {
        await refreshMain(window.location.href);
        setStatusBanner(
          keyboxBanner(),
          `Upload cancelled at ${idx.toLocaleString()} / ${files.length.toLocaleString()} files (${totalAdded.toLocaleString()} added, ${totalDup.toLocaleString()} dup).`,
          'warn'
        );
      } else {
        const message = error instanceof Error ? error.message : 'Bulk upload failed.';
        setStatusBanner(
          keyboxBanner(),
          `${message} (Progress before failure: ${totalAdded.toLocaleString()} added, ${totalDup.toLocaleString()} dup.)`,
          'error'
        );
        for (const b of buttons) {
          if (b.isConnected) b.disabled = false;
        }
      }
    } finally {
      keyboxAbort = null;
      keyboxBusy = false;
      const curCancel = document.querySelector('[data-keybox-cancel]');
      if (curCancel) curCancel.hidden = true;
      syncCountdownText();
    }
  }

  async function handleKeyboxArchive() {
    if (keyboxBusy) return;
    const input = document.getElementById('keybox-archive');
    const file = input && input.files && input.files[0];
    if (!file) {
      setStatusBanner(keyboxBanner(), 'Choose a .tar, .tar.gz, .tgz, .tar.zst, or .xml archive first.', 'error');
      return;
    }
    const brand = document.getElementById('keybox-brand')?.value || 'auto';
    const buttons = keyboxActionButtons();
    const cancelBtn = document.querySelector('[data-keybox-cancel]');
    keyboxBusy = true;
    keyboxAbort = new AbortController();
    for (const b of buttons) b.disabled = true;
    if (cancelBtn) cancelBtn.hidden = false;
    syncCountdownText();

    const sizeMb = (file.size / (1024 * 1024)).toFixed(1);
    setStatusBanner(
      keyboxBanner(),
      `Uploading and importing ${file.name} (${sizeMb} MB) — large archives may take 1–3 minutes...`,
      'warn'
    );

    try {
      const response = await fetch(
        '/admin/stats/keyboxes/submit-archive?brand=' + encodeURIComponent(brand),
        {
          method: 'POST',
          credentials: 'same-origin',
          cache: 'no-store',
          signal: keyboxAbort.signal,
          headers: { 'Accept': 'application/json' },
          body: file
        }
      );
      if (!response.ok) {
        let msg = '';
        try {
          msg = (await response.text()).trim();
        } catch {
          // ignore
        }
        throw new Error(msg && !msg.startsWith('<') ? msg : `Archive upload failed (HTTP ${response.status}).`);
      }
      const result = await response.json();
      const message = result && typeof result.message === 'string' ? result.message : 'Archive imported.';
      await refreshMain(window.location.href);
      setStatusBanner(keyboxBanner(), message, 'ok');
    } catch (error) {
      if (error && error.name === 'AbortError') {
        setStatusBanner(keyboxBanner(), 'Archive upload cancelled.', 'warn');
      } else {
        const message = error instanceof Error ? error.message : 'Archive upload failed.';
        setStatusBanner(keyboxBanner(), message, 'error');
      }
      for (const b of buttons) {
        if (b.isConnected) b.disabled = false;
      }
    } finally {
      keyboxAbort = null;
      keyboxBusy = false;
      const curCancel = document.querySelector('[data-keybox-cancel]');
      if (curCancel) curCancel.hidden = true;
      syncCountdownText();
    }
  }

  function handleKeyboxCancel() {
    if (keyboxAbort) {
      keyboxAbort.abort();
    }
  }

  function handleKeyboxBulkAction(action, triggerBtn) {
    const holder = triggerBtn.closest('[data-keybox-filtered-count]');
    const filteredCount = Number(holder?.dataset.keyboxFilteredCount || '0');
    const brand = holder?.dataset.keyboxBrand || '';
    const kind = holder?.dataset.keyboxKind || '';
    const status = holder?.dataset.keyboxStatus || '';
    const q = holder?.dataset.keyboxQ || '';

    if (action === 'delete') {
      if (!filteredCount) {
        setStatusBanner(keyboxBanner(), 'No matching keyboxes to delete.', 'warn');
        return;
      }
      if (!window.confirm(`Delete all ${filteredCount.toLocaleString()} matching keybox(es) and their private keys? This cannot be undone.`)) {
        return;
      }
    } else if (action === 'prune_dead') {
      if (!window.confirm('Delete all expired, revoked, and permanently refused keyboxes matching the active brand/search filter?')) {
        return;
      }
    }

    const label = {
      enable: 'Enabling matching keyboxes...',
      disable: 'Disabling matching keyboxes...',
      reset: 'Resetting cooldowns on matching keyboxes...',
      prune_dead: 'Pruning dead keyboxes...',
      delete: `Deleting ${filteredCount.toLocaleString()} matching keyboxes...`
    }[action] || 'Applying bulk action...';

    void runKeyboxAction(
      label,
      '/admin/stats/keyboxes/bulk-action',
      {
        action,
        brand: brand || null,
        kind: kind || null,
        status: status || null,
        q: q || null
      },
      'Bulk keybox action completed.',
      true
    );
  }

  function updateKeyboxFileCount() {
    const label = document.getElementById('keybox-files-count');
    if (!label) return;
    const files = collectSelectedKeyboxFiles();
    const archInput = document.getElementById('keybox-archive');
    const arch = archInput && archInput.files && archInput.files[0];
    const parts = [];
    if (files.length) {
      parts.push(`${files.length.toLocaleString()} XML/TXT file(s) ready`);
    }
    if (arch) {
      parts.push(`Archive: ${arch.name} (${(arch.size / (1024 * 1024)).toFixed(1)} MB)`);
    }
    label.textContent = parts.join(' · ');
  }

  // ── X Android app version (/admin/stats/version) ─────────────────────

  let versionBusy = false;

  function versionBanner() {
    return document.getElementById('version-status') || document.getElementById('stats-status');
  }

  async function runVersionAction(pending, path, body, fallback) {
    if (versionBusy) return;
    versionBusy = true;
    const buttons = Array.from(document.querySelectorAll(
      '[data-version-save], [data-version-reset], [data-version-refresh], [data-version-apply-ids]'
    ));
    const wasDisabled = buttons.map((button) => button.disabled);
    for (const button of buttons) {
      button.disabled = true;
    }
    setStatusBanner(versionBanner(), pending, 'warn');
    syncCountdownText();
    try {
      const result = await postJson(path, body);
      const message = result && typeof result.message === 'string' && result.message
        ? result.message
        : fallback;
      await refreshMain(window.location.href);
      setStatusBanner(versionBanner(), message, 'ok');
    } catch (error) {
      const message = error instanceof Error ? error.message : 'The request failed.';
      setStatusBanner(versionBanner(), message, 'error');
      buttons.forEach((button, index) => {
        if (button.isConnected) {
          button.disabled = wasDisabled[index];
        }
      });
    } finally {
      versionBusy = false;
      syncCountdownText();
    }
  }

  // ── Liveness (/admin/stats/liveness) ─────────────────────────────────

  let livenessBusy = false;

  function livenessBanner() {
    return document.getElementById('liveness-status') || document.getElementById('stats-status');
  }

  async function handleLivenessSave() {
    if (livenessBusy) return;
    livenessBusy = true;
    const enabled = document.getElementById('liveness-enabled')?.value === 'on';
    const mode = document.getElementById('liveness-mode')?.value || 'light';
    const button = document.querySelector('[data-liveness-save]');
    if (button) button.disabled = true;
    setStatusBanner(livenessBanner(), 'Saving...', 'warn');
    try {
      const result = await postJson('/admin/stats/liveness/save', { enabled, mode });
      const message = result && typeof result.message === 'string' && result.message
        ? result.message
        : 'Saved.';
      await refreshMain(window.location.href);
      setStatusBanner(livenessBanner(), message, 'ok');
    } catch (error) {
      const message = error instanceof Error ? error.message : 'The request failed.';
      setStatusBanner(livenessBanner(), message, 'error');
      if (button) button.disabled = false;
    } finally {
      livenessBusy = false;
    }
  }

  function handleVersionSave() {
    const read = (key) => (document.getElementById(`version-${key}`)?.value || '').trim();
    const version = read('version');
    const build = read('build');
    const version_code = read('version_code');
    if (!version || !build || !version_code) {
      setStatusBanner(versionBanner(), 'Fill in the version, build and version code.', 'error');
      return;
    }
    const query_ids = {};
    document.querySelectorAll('[data-query-id]').forEach((input) => {
      const operation = input.dataset.queryId;
      const id = (input.value || '').trim();
      if (operation && id) query_ids[operation] = id;
    });
    void runVersionAction(
      'Saving the app version...',
      '/admin/stats/version/save',
      { version, build, version_code, query_ids },
      'App version saved.'
    );
  }

  function handleProxiesSave() {
    const root = document.getElementById('proxies-settings');
    if (!root) return;
    const { settings, error } = collectProviders(root);
    if (error) {
      setStatusBanner(proxiesBanner(), error, 'error');
      return;
    }
    void runProxiesAction(
      'Saving residential proxy providers...',
      '/admin/stats/proxies/settings',
      settings,
      'Residential proxy providers saved.'
    );
  }

  function handleProxiesReset() {
    if (proxiesDirty && !window.confirm(
      'The providers have changes that are not saved, and this will discard them. Go on?'
    )) {
      return;
    }
    const sure = window.confirm(
      'Forget the providers saved here and go back to [residentialProxies] in the configuration file?'
    );
    if (!sure) return;
    void runProxiesAction(
      'Going back to the configuration file...',
      '/admin/stats/proxies/reset',
      undefined,
      'The configuration file\'s providers are in force.'
    );
  }

  function handleProviderAdd() {
    const template = document.getElementById('provider-row-template');
    const rows = document.getElementById('provider-rows');
    if (!template || !rows) return;
    rows.appendChild(template.content.cloneNode(true));
    proxiesDirty = true;
    syncCountdownText();
  }

  // ── Content locker settings (/admin/stats/ads) ──────────────────

  const ADS_NUMBERS = [
    ['pass_minutes', 'Unlock lasts (minutes)'],
    ['pass_max_views', 'Max pages per unlock'],
    ['free_views', 'Free pages before first gate'],
    ['auto_redirect_secs', 'Interstitial auto-redirect (sec)'],
    ['min_unlock_secs', 'Min unlock time (sec)']
  ];
  const ADS_SWITCHES = ['enabled', 'gate_home', 'clear_api_key'];
  const ADS_STRINGS = ['mode', 'api_key', 'locker_url', 'title', 'background', 'sub_id'];

  function adsBanner() {
    return document.getElementById('ads-status') || document.getElementById('stats-status');
  }

  function collectAdsSettings(root) {
    const settings = {};
    for (const [name, label] of ADS_NUMBERS) {
      const input = root.querySelector(`[data-ads="${name}"]`);
      const raw = input ? input.value.trim() : '';
      const value = raw === '' ? Number.NaN : Number(raw);
      if (!Number.isFinite(value)) {
        return { error: `"${label}" needs a number.`, input };
      }
      settings[name] = value;
    }
    for (const name of ADS_SWITCHES) {
      const box = root.querySelector(`[data-ads="${name}"]`);
      settings[name] = Boolean(box && box.checked);
    }
    for (const name of ADS_STRINGS) {
      const input = root.querySelector(`[data-ads="${name}"]`);
      settings[name] = input ? input.value.trim() : '';
    }
    return { settings };
  }

  async function runAdsAction(pending, path, body, fallback) {
    if (adsBusy) return;
    adsBusy = true;
    const buttons = Array.from(document.querySelectorAll(
      '#ads-save, #ads-discard, #ads-reset, #ads-recreate, #ads-reset-metrics'
    ));
    const wasDisabled = buttons.map((button) => button.disabled);
    for (const button of buttons) {
      button.disabled = true;
    }
    setStatusBanner(adsBanner(), pending, 'warn');
    syncCountdownText();
    try {
      const result = await postJson(path, body);
      const message = result && typeof result.message === 'string' && result.message
        ? result.message
        : fallback;
      await refreshMain(window.location.href);
      setStatusBanner(adsBanner(), message, 'ok');
    } catch (error) {
      const message = error instanceof Error ? error.message : 'The request failed.';
      setStatusBanner(adsBanner(), message, 'error');
      buttons.forEach((button, index) => {
        if (button.isConnected) {
          button.disabled = wasDisabled[index];
        }
      });
    } finally {
      adsBusy = false;
      syncCountdownText();
    }
  }

  function handleAdsSave() {
    const root = document.getElementById('ads-settings');
    if (!root) return;
    const { settings, error, input } = collectAdsSettings(root);
    if (error) {
      setStatusBanner(adsBanner(), error, 'error');
      if (input) input.focus();
      return;
    }
    void runAdsAction(
      'Saving ad settings...',
      '/admin/stats/ads/settings',
      settings,
      'Ad settings saved.'
    );
  }

  function handleAdsReset() {
    if (adsDirty && !window.confirm(
      'The ad settings have unsaved changes, and this will discard them. Go on?'
    )) {
      return;
    }
    const sure = window.confirm(
      'Forget the ad settings saved here and revert to [ads] in config/teapot.toml?'
    );
    if (!sure) return;
    void runAdsAction(
      'Reverting to config/teapot.toml...',
      '/admin/stats/ads/reset',
      undefined,
      'Reverted to config/teapot.toml.'
    );
  }

  function handleAdsRecreateLocker() {
    if (adsDirty && !window.confirm(
      'You have unsaved form changes. Create a locker using the currently saved API key anyway?'
    )) {
      return;
    }
    void runAdsAction(
      'Creating content locker...',
      '/admin/stats/ads/locker',
      undefined,
      'Created content locker.'
    );
  }

  function handleAdsResetMetrics() {
    void runAdsAction(
      'Resetting ad telemetry counters...',
      '/admin/stats/ads/reset-metrics',
      undefined,
      'Ad telemetry counters reset.'
    );
  }

  let searchGateBusy = false;

  function searchGateBanner() {
    return document.getElementById('stats-status') || document.getElementById('pacing-status');
  }

  async function runSearchGateAction(pending, path, body, fallback) {
    if (searchGateBusy) return;
    searchGateBusy = true;
    const buttons = Array.from(document.querySelectorAll(
      '#search-gate-card button[data-search-gate-mode], #search-gate-reset, #search-gate-card button[data-pool-move-to], #search-gate-card button[data-api-maintenance], #pool-move-any-btn, #pool-move-any-all-btn'
    ));
    const wasDisabled = buttons.map((button) => button.disabled);
    for (const button of buttons) {
      button.disabled = true;
    }
    setStatusBanner(searchGateBanner(), pending, 'warn');
    try {
      const result = await postJson(path, body);
      const message = result && typeof result.message === 'string' && result.message
        ? result.message
        : fallback;
      await refreshMain(window.location.href);
      setStatusBanner(searchGateBanner(), message, 'ok');
    } catch (error) {
      const message = error instanceof Error ? error.message : 'The request failed.';
      setStatusBanner(searchGateBanner(), message, 'error');
      buttons.forEach((button, index) => {
        if (button.isConnected) {
          button.disabled = wasDisabled[index];
        }
      });
    } finally {
      searchGateBusy = false;
    }
  }

  function handlePoolTransfer(button) {
    const to = button.dataset.poolMoveTo || '';
    const isView = to === 'view-clean' || to === 'view-pass';
    if (to !== 'search' && to !== 'search-pass' && !isView) return;
    let count;
    if (button.dataset.poolMoveAll) {
      count = Number.parseInt(button.dataset.poolMoveAll, 10);
    } else {
      const input = document.getElementById(isView ? 'view-pool-move-count' : 'pool-move-count');
      const raw = input ? input.value.trim() : '';
      count = /^\d+$/.test(raw) ? Number.parseInt(raw, 10) : Number.NaN;
      if (!Number.isInteger(count) || count < 1) {
        setStatusBanner(
          document.getElementById('stats-status'),
          'Enter a whole number of at least 1 account to move.',
          'error'
        );
        if (input) input.focus();
        return;
      }
    }
    const dest = to === 'search'
      ? 'public search pool'
      : to === 'search-pass'
        ? 'search-pass pool'
        : to === 'view-pass'
          ? 'view-pass (search-pass only) pool'
          : 'public view-clean pool';
    void runSearchGateAction(
      `Moving up to ${count} accounts to the ${dest}...`,
      '/admin/stats/pools/move',
      { to, count },
      'Accounts moved.'
    );
  }

  function handleAnyPoolTransfer(moveAll) {
    const fromEl = document.getElementById('pool-move-from');
    const toEl = document.getElementById('pool-move-to');
    const countEl = document.getElementById('pool-move-any-count');
    if (!fromEl || !toEl) return;
    const from = fromEl.value;
    const to = toEl.value;
    if (from === to) {
      setStatusBanner(
        document.getElementById('stats-status'),
        'Choose two different pools for From and To.',
        'error'
      );
      return;
    }
    let count;
    if (moveAll) {
      const selectedOpt = fromEl.options[fromEl.selectedIndex];
      const available = selectedOpt ? Number.parseInt(selectedOpt.dataset.poolCount || '0', 10) : 0;
      if (!Number.isInteger(available) || available < 1) {
        setStatusBanner(
          document.getElementById('stats-status'),
          `No accounts available in ${from} to move.`,
          'error'
        );
        return;
      }
      count = available;
    } else {
      const raw = countEl ? countEl.value.trim() : '';
      count = /^\d+$/.test(raw) ? Number.parseInt(raw, 10) : Number.NaN;
      if (!Number.isInteger(count) || count < 1) {
        setStatusBanner(
          document.getElementById('stats-status'),
          'Enter a whole number of at least 1 account to move.',
          'error'
        );
        if (countEl) countEl.focus();
        return;
      }
    }
    void runSearchGateAction(
      `Moving up to ${count} accounts from ${from} to ${to}...`,
      '/admin/stats/pools/move',
      { from, to, count },
      'Accounts moved.'
    );
  }

  function handleApiMaintenance(button) {
    const enabled = button.dataset.apiMaintenance === 'true';
    const pending = enabled
      ? 'Putting all JSON API endpoints into maintenance mode...'
      : 'Re-opening JSON API endpoints...';
    void runSearchGateAction(
      pending,
      '/admin/stats/api-maintenance',
      { enabled },
      enabled ? 'Global API maintenance mode enabled.' : 'Global API maintenance mode disabled.'
    );
  }

  function handleSearchGateMode(button) {
    const mode = button.dataset.searchGateMode || '';
    if (!mode) return;
    if (mode === 'off') {
      const sure = window.confirm(
        'Turn the search gate completely off? Anyone without a Search Pass will be able to search.'
      );
      if (!sure) return;
    }
    void runSearchGateAction(
      'Updating the search gate...',
      '/admin/stats/search-gate',
      { mode },
      'Search gate updated.'
    );
  }

  function handleSearchGateReset() {
    const sure = window.confirm(
      'Forget the saved search-gate setting and use [searchGate] from the configuration file?'
    );
    if (!sure) return;
    void runSearchGateAction(
      'Resetting search gate to configuration file...',
      '/admin/stats/search-gate/reset',
      undefined,
      'Search gate reset to configuration file.'
    );
  }

  // Anything typed or ticked in the settings is an unsaved edit: the page
  // stops refreshing over it until it is saved or discarded.
  function noteGateEdit(event) {
    const target = event.target instanceof Element ? event.target : null;
    if (!target) return;
    if (target.closest('#gate-settings')) {
      if (!gateDirty) {
        gateDirty = true;
        syncCountdownText();
      }
      return;
    }
    if (target.closest('#method-settings')) {
      if (target.matches('select[data-method-op]')) {
        noteMethodEdit();
      }
      return;
    }
    const refusedRoot = target.closest('#refused-settings');
    if (refusedRoot) {
      if (target.matches('[data-refused]')) {
        notePacingEdit();
        syncRefusedRestPresets(refusedRoot);
      }
      return;
    }
    const filterSyncRoot = target.closest('#filter-sync-settings');
    if (filterSyncRoot) {
      if (target.matches('[data-filter-sync]')) {
        notePacingEdit();
        syncFilterSyncPresets(filterSyncRoot);
      }
      return;
    }
    const searchCheckRoot = target.closest('#search-check-settings');
    if (searchCheckRoot) {
      if (target.matches('[data-search-check]')) {
        notePacingEdit();
        syncSearchCheckPresets(searchCheckRoot);
      }
      return;
    }
    if (target.closest('#view-pacing-settings')) {
      if (target.matches('[data-view-pacing-calc="accounts"]')) {
        const raw = Number(target.value.trim());
        viewPacingSimAccounts = Number.isFinite(raw) && raw >= 0 ? Math.round(raw) : 0;
        updateViewPacingEstimator();
        return;
      }
      if (target.matches('[data-view-pacing-helper="min_interval_mins"]')) {
        const secsEl = document.getElementById('view-pacing-min_interval_secs');
        const raw = Number(target.value.trim());
        if (secsEl && Number.isFinite(raw) && raw >= 0) {
          secsEl.value = String(Math.min(PACING_INTERVAL_MAX, Math.round(raw * 60)));
        }
      } else if (target.matches('[data-view-pacing="min_interval_secs"]')) {
        const minsEl = document.getElementById('view-pacing-min_interval_mins');
        const raw = Number(target.value.trim());
        if (minsEl && Number.isFinite(raw) && raw >= 0) {
          minsEl.value = formatPacingMinutesInput(Math.round(raw));
        }
      }
      if (!pacingDirty) {
        pacingDirty = true;
        syncCountdownText();
      }
      updateViewPacingEstimator();
      return;
    }
    if (target.closest('#pacing-settings')) {
      if (target.matches('[data-pacing-calc="accounts"]')) {
        const raw = Number(target.value.trim());
        pacingSimAccounts = Number.isFinite(raw) && raw >= 0 ? Math.round(raw) : 0;
        updatePacingEstimator();
        return;
      }
      if (target.matches('[data-pacing-helper="min_interval_mins"]')) {
        const secsEl = document.getElementById('pacing-min_interval_secs');
        const raw = Number(target.value.trim());
        if (secsEl && Number.isFinite(raw) && raw >= 0) {
          secsEl.value = String(Math.min(PACING_INTERVAL_MAX, Math.round(raw * 60)));
        }
      } else if (target.matches('[data-pacing="min_interval_secs"]')) {
        const minsEl = document.getElementById('pacing-min_interval_mins');
        const raw = Number(target.value.trim());
        if (minsEl && Number.isFinite(raw) && raw >= 0) {
          minsEl.value = formatPacingMinutesInput(raw);
        }
      }
      if (!pacingDirty) {
        pacingDirty = true;
        syncCountdownText();
      }
      updatePacingEstimator();
    }
    if (target.closest('#proxies-settings')) {
      if (!proxiesDirty) {
        proxiesDirty = true;
        syncCountdownText();
      }
    }
    if (target.closest('#keybox-submit')) {
      if (!keyboxDirty) {
        keyboxDirty = true;
        syncCountdownText();
      }
    }
    if (target.closest('#ads-settings')) {
      if (!adsDirty) {
        adsDirty = true;
        syncCountdownText();
      }
    }
  }
  document.addEventListener('input', noteGateEdit);
  document.addEventListener('change', noteGateEdit);
  document.addEventListener('change', (event) => {
    const id = event.target && event.target.id;
    if (id === 'keybox-files' || id === 'keybox-folder' || id === 'keybox-archive') {
      updateKeyboxFileCount();
    }
  });

  document.addEventListener('focusin', syncCountdownText);
  document.addEventListener('focusout', () => {
    // After the focus has landed wherever it is going.
    window.setTimeout(syncCountdownText, 0);
  });

  // Fallback window listeners if a brush drag continues outside hitArea without pointer capture.
  window.addEventListener('pointermove', (event) => {
    if (!dragState || dragState.pointerId !== event.pointerId) return;
    const dxPx = Math.abs(event.clientX - dragState.startClientX);
    if (dxPx >= BRUSH_MIN_DRAG_PX) {
      dragState.brushing = true;
    }
    scheduleHoverUpdate(dragState.svg, event.clientX);
  });

  window.addEventListener('pointerup', (event) => {
    if (!dragState || dragState.pointerId !== event.pointerId) return;
    finishPointerGesture(event, false);
    if (!event.target || !(event.target instanceof Element) || !event.target.closest('.stats-hit-area')) {
      pointerOverCharts = false;
      hoverMinute = null;
      if (pinnedMinute === null) {
        hideCrosshairAndHover();
      }
      syncCountdownText();
    }
  });

  document.addEventListener('keydown', (event) => {
    if (event.key === 'Escape' && pinnedMinute !== null) {
      unpinSample();
      return;
    }
    if (event.key === 'Escape' && chartState?.isZoomed) {
      resetZoom();
      return;
    }
    if (
      event.key === 'Enter' &&
      event.target instanceof Element &&
      event.target.matches('#autobuy-quantity')
    ) {
      event.preventDefault();
      handleAutobuyBuy();
      return;
    }
    if (
      event.key === 'Enter' &&
      event.target instanceof Element &&
      event.target.matches('#autobuy-settings input')
    ) {
      event.preventDefault();
      handleAutobuySave();
      return;
    }
    if (
      event.key === 'Enter' &&
      event.target instanceof Element &&
      event.target.matches('#gate-settings input[type="number"], #gate-settings input[type="text"]')
    ) {
      event.preventDefault();
      handleGateSave();
      return;
    }
    if (
      event.key === 'Enter' &&
      event.target instanceof Element &&
      event.target.matches('.admin-ct0-input, #ct0-input')
    ) {
      event.preventDefault();
      const container = event.target.closest('.admin-ct0-panel, .admin-inline-ct0-box');
      const primaryBtn = container
        ? container.querySelector('.admin-ct0-submit.admin-btn--primary, .admin-ct0-submit')
        : null;
      if (primaryBtn) {
        void handleSaveCt0(primaryBtn);
      }
    }
  });

  // Event delegation on document so all controls survive live HTML swaps.
  document.addEventListener('click', (event) => {
    const target = event.target instanceof Element ? event.target : null;
    if (!target) return;

    const jump = target.closest('.stats-jumps a');
    if (jump) {
      const destination = document.getElementById(jump.hash.slice(1));
      if (destination?.matches('details')) destination.open = true;
      return;
    }

    if (target.closest('#stats-refresh-toggle')) {
      refreshPausedByUser = !refreshPausedByUser;
      syncCountdownText();
      return;
    }

    const groupButton = target.closest('[data-chart-group]');
    if (groupButton) {
      chartGroup = groupButton.dataset.chartGroup;
      syncChartGroup();
      syncActiveInspection();
      return;
    }

    if (target.closest('#chart-values-toggle')) {
      inspectorExpanded = !inspectorExpanded;
      syncToolbarButtons();
      syncActiveInspection();
      return;
    }

    const smoothBtn = target.closest('#chart-mode-raw, #chart-mode-smooth');
    if (smoothBtn) {
      event.preventDefault();
      const requested = Number.parseInt(smoothBtn.dataset.smooth || '1', 10);
      setSmoothMode(requested === 3 ? 3 : 1);
      return;
    }

    const unpinBtn = target.closest('#chart-unpin');
    if (unpinBtn) {
      event.preventDefault();
      unpinSample();
      return;
    }

    const resetZoomBtn = target.closest('#chart-reset-zoom');
    if (resetZoomBtn) {
      event.preventDefault();
      resetZoom();
      return;
    }

    const refreshNowBtn = target.closest('#stats-refresh-now');
    if (refreshNowBtn) {
      event.preventDefault();
      void runDashboardRefresh();
      return;
    }

    if (target.closest('#autobuy-save')) {
      event.preventDefault();
      handleAutobuySave();
      return;
    }

    if (target.closest('#autobuy-discard')) {
      event.preventDefault();
      // Reloading the section puts the stored settings back in the form.
      autobuyDirty = false;
      void refreshMain(window.location.href).then(() => {
        setStatusBanner(autobuyBanner(), 'Unsaved changes discarded.', 'ok');
      });
      return;
    }

    if (target.closest('#autobuy-check')) {
      event.preventDefault();
      void runAutobuyAction(
        'Reading the pools, the wallet and the stock...',
        '/admin/stats/autobuy/check',
        undefined,
        'Checked.'
      );
      return;
    }

    if (target.closest('#autobuy-buy')) {
      event.preventDefault();
      handleAutobuyBuy();
      return;
    }

    if (target.closest('#autobuy-login-start')) {
      event.preventDefault();
      handleLoginStart();
      return;
    }

    const loginCancelBtn = target.closest('.autobuy-login-cancel');
    if (loginCancelBtn) {
      event.preventDefault();
      const job = loginCancelBtn.dataset.job || '';
      if (!/^[0-9]+$/.test(job)) return;
      const sure = window.confirm(
        `Cancel login job #${job}? Lines already signed in are still charged and imported; ` +
        'the rest is refunded.'
      );
      if (!sure) return;
      void runAutobuyAction(
        `Cancelling login job #${job}...`,
        `/admin/stats/autobuy/logins/${job}/cancel`,
        undefined,
        'Cancelling the job.'
      );
      return;
    }

    const allowBtn = target.closest('.autobuy-allow');
    if (allowBtn) {
      event.preventDefault();
      void runAutobuyAction(
        'Allowing the product again...',
        '/admin/stats/autobuy/products/allow',
        {
          platform: allowBtn.dataset.platform || '',
          format_label: allowBtn.dataset.format || '',
          parse_type: allowBtn.dataset.parse || ''
        },
        'Allowed again.'
      );
      return;
    }

    const dismissBtn = target.closest('.autobuy-dismiss');
    if (dismissBtn) {
      event.preventDefault();
      const order = dismissBtn.dataset.order || '';
      if (!/^[0-9]+$/.test(order)) return;
      const sure = window.confirm(
        `Dismiss order #${order}? Do this once you have checked the seller's wallet and order ` +
        'history for it. Buying resumes afterwards.'
      );
      if (!sure) return;
      void runAutobuyAction(
        `Dismissing order #${order}...`,
        `/admin/stats/autobuy/orders/${order}/dismiss`,
        undefined,
        'Dismissed.'
      );
      return;
    }

    if (target.closest('#gate-save')) {
      event.preventDefault();
      handleGateSave();
      return;
    }

    if (target.closest('#gate-discard')) {
      event.preventDefault();
      // Reloading the content puts the settings in force back in the form.
      gateDirty = false;
      void refreshMain(window.location.href).then(() => {
        setStatusBanner(gateBanner(), 'Unsaved changes discarded.', 'ok');
      });
      return;
    }

    if (target.closest('#gate-lift')) {
      event.preventDefault();
      handleGateLift();
      return;
    }

    if (target.closest('#gate-reset')) {
      event.preventDefault();
      handleGateReset();
      return;
    }

    const cfToggleBtn = target.closest('#gate-cf-toggle');
    if (cfToggleBtn) {
      event.preventDefault();
      handleGateCloudflareToggle(cfToggleBtn);
      return;
    }

    if (target.closest('#gate-cf-sync-ips')) {
      event.preventDefault();
      handleGateCloudflareSyncIps();
      return;
    }

    if (target.closest('#ads-save')) {
      event.preventDefault();
      handleAdsSave();
      return;
    }

    if (target.closest('#ads-discard')) {
      event.preventDefault();
      adsDirty = false;
      void refreshMain(window.location.href).then(() => {
        setStatusBanner(adsBanner(), 'Unsaved changes discarded.', 'ok');
      });
      return;
    }

    if (target.closest('#ads-reset')) {
      event.preventDefault();
      handleAdsReset();
      return;
    }

    if (target.closest('#ads-recreate')) {
      event.preventDefault();
      handleAdsRecreateLocker();
      return;
    }

    if (target.closest('#ads-reset-metrics')) {
      event.preventDefault();
      handleAdsResetMetrics();
      return;
    }

    const pacingIntervalBtn = target.closest('[data-pacing-interval]');
    if (pacingIntervalBtn) {
      event.preventDefault();
      const secs = Number(pacingIntervalBtn.getAttribute('data-pacing-interval'));
      if (Number.isFinite(secs) && secs >= 0) {
        const secsEl = document.getElementById('pacing-min_interval_secs');
        const minsEl = document.getElementById('pacing-min_interval_mins');
        if (secsEl) secsEl.value = String(Math.round(secs));
        if (minsEl) minsEl.value = formatPacingMinutesInput(secs);
        if (!pacingDirty) {
          pacingDirty = true;
          syncCountdownText();
        }
        updatePacingEstimator();
      }
      return;
    }

    const pacingAccountsBtn = target.closest('[data-pacing-accounts]');
    if (pacingAccountsBtn) {
      event.preventDefault();
      const estimator = document.getElementById('pacing-estimator');
      const accountsInput = document.getElementById('pacing-calc-accounts');
      const raw = pacingAccountsBtn.getAttribute('data-pacing-accounts');
      if (estimator && accountsInput) {
        if (raw === 'live') {
          pacingSimAccounts = null;
          accountsInput.value = estimator.getAttribute('data-live-accounts') || '0';
        } else {
          const parsed = Number(raw);
          if (Number.isFinite(parsed) && parsed >= 0) {
            pacingSimAccounts = Math.round(parsed);
            accountsInput.value = String(pacingSimAccounts);
          }
        }
        updatePacingEstimator();
      }
      return;
    }

    if (target.closest('#pacing-save')) {
      event.preventDefault();
      handlePacingSave();
      return;
    }

    if (target.closest('#pacing-discard')) {
      event.preventDefault();
      pacingDirty = false;
      void refreshMain(window.location.href).then(() => {
        setStatusBanner(pacingBanner(), 'Unsaved changes discarded.', 'ok');
      });
      return;
    }

    if (target.closest('#pacing-reset')) {
      event.preventDefault();
      handlePacingReset();
      return;
    }

    const viewPacingPreset = target.closest('[data-view-pacing-interval]');
    if (viewPacingPreset) {
      event.preventDefault();
      const raw = Number(viewPacingPreset.getAttribute('data-view-pacing-interval'));
      const secsEl = document.getElementById('view-pacing-min_interval_secs');
      const minsEl = document.getElementById('view-pacing-min_interval_mins');
      if (secsEl && Number.isFinite(raw) && raw >= 0) {
        const secs = Math.round(raw);
        secsEl.value = String(secs);
        if (minsEl) minsEl.value = formatPacingMinutesInput(secs);
        if (!pacingDirty) {
          pacingDirty = true;
          syncCountdownText();
        }
        updateViewPacingEstimator();
      }
      return;
    }

    const viewPacingAccountsBtn = target.closest('[data-view-pacing-accounts]');
    if (viewPacingAccountsBtn) {
      event.preventDefault();
      const estimator = document.getElementById('view-pacing-estimator');
      const accountsInput = document.getElementById('view-pacing-calc-accounts');
      const raw = viewPacingAccountsBtn.getAttribute('data-view-pacing-accounts');
      if (estimator && accountsInput) {
        if (raw === 'live') {
          viewPacingSimAccounts = null;
          accountsInput.value = estimator.getAttribute('data-live-accounts') || '0';
        } else {
          const parsed = Number(raw);
          if (Number.isFinite(parsed) && parsed >= 0) {
            viewPacingSimAccounts = Math.round(parsed);
            accountsInput.value = String(viewPacingSimAccounts);
          }
        }
        updateViewPacingEstimator();
      }
      return;
    }

    if (target.closest('#view-pacing-save')) {
      event.preventDefault();
      handleViewPacingSave();
      return;
    }

    if (target.closest('#view-pacing-discard')) {
      event.preventDefault();
      pacingDirty = false;
      void refreshMain(window.location.href).then(() => {
        setStatusBanner(pacingBanner(), 'Unsaved changes discarded.', 'ok');
      });
      return;
    }

    if (target.closest('#view-pacing-reset')) {
      event.preventDefault();
      handleViewPacingReset();
      return;
    }

    const sendAs = target.closest('[data-send-as]');
    if (sendAs) {
      event.preventDefault();
      handleSendAs(sendAs);
      return;
    }

    const rawSearches = target.closest('[data-raw-searches]');
    if (rawSearches) {
      event.preventDefault();
      handleRawSearches(rawSearches);
      return;
    }

    const methodPreset = target.closest('[data-method-preset]');
    if (methodPreset) {
      event.preventDefault();
      applyMethodPreset(methodPreset.getAttribute('data-method-preset'));
      return;
    }

    if (target.closest('#method-save')) {
      event.preventDefault();
      handleMethodSave();
      return;
    }

    if (target.closest('#method-discard')) {
      event.preventDefault();
      pacingDirty = false;
      void refreshMain(window.location.href).then(() => {
        setStatusBanner(pacingBanner(), 'Unsaved changes discarded.', 'ok');
      });
      return;
    }

    if (target.closest('#method-reset')) {
      event.preventDefault();
      handleMethodReset();
      return;
    }

    const refusedRest = target.closest('[data-refused-rest]');
    if (refusedRest) {
      event.preventDefault();
      const root = refusedRest.closest('#refused-settings');
      const input = root ? root.querySelector('[data-refused="max_rest_mins"]') : null;
      const mins = Number(refusedRest.getAttribute('data-refused-rest'));
      if (input && Number.isFinite(mins) && mins > 0) {
        input.value = String(Math.round(mins));
        notePacingEdit();
        syncRefusedRestPresets(root);
      }
      return;
    }

    if (target.closest('#refused-save')) {
      event.preventDefault();
      handleRefusedSave();
      return;
    }

    if (target.closest('#refused-discard')) {
      event.preventDefault();
      pacingDirty = false;
      void refreshMain(window.location.href).then(() => {
        setStatusBanner(pacingBanner(), 'Unsaved changes discarded.', 'ok');
      });
      return;
    }

    if (target.closest('#refused-reset')) {
      event.preventDefault();
      handleRefusedReset();
      return;
    }

    const filterResiPreset = target.closest('[data-filter-sync-resi]');
    if (filterResiPreset) {
      event.preventDefault();
      const root = filterResiPreset.closest('#filter-sync-settings');
      const input = root ? root.querySelector('[data-filter-sync="residential_secs"]') : null;
      const ms = Number(filterResiPreset.getAttribute('data-filter-sync-resi'));
      if (input && Number.isFinite(ms) && ms >= 0) {
        input.value = formatFilterSyncInputSecs(Math.round(ms));
        notePacingEdit();
        syncFilterSyncPresets(root);
      }
      return;
    }

    const filterOtherPreset = target.closest('[data-filter-sync-other]');
    if (filterOtherPreset) {
      event.preventDefault();
      const root = filterOtherPreset.closest('#filter-sync-settings');
      const input = root ? root.querySelector('[data-filter-sync="non_residential_secs"]') : null;
      const ms = Number(filterOtherPreset.getAttribute('data-filter-sync-other'));
      if (input && Number.isFinite(ms) && ms >= 0) {
        input.value = formatFilterSyncInputSecs(Math.round(ms));
        notePacingEdit();
        syncFilterSyncPresets(root);
      }
      return;
    }

    if (target.closest('#filter-sync-save')) {
      event.preventDefault();
      handleFilterSyncSave();
      return;
    }

    if (target.closest('#filter-sync-discard')) {
      event.preventDefault();
      pacingDirty = false;
      void refreshMain(window.location.href).then(() => {
        setStatusBanner(pacingBanner(), 'Unsaved changes discarded.', 'ok');
      });
      return;
    }

    if (target.closest('#filter-sync-reset')) {
      event.preventDefault();
      handleFilterSyncReset();
      return;
    }

    if (target.closest('#filter-sync-run')) {
      event.preventDefault();
      handleFilterSyncRun();
      return;
    }

    const searchCheckResiPreset = target.closest('[data-search-check-resi]');
    if (searchCheckResiPreset) {
      event.preventDefault();
      const root = searchCheckResiPreset.closest('#search-check-settings');
      const input = root ? root.querySelector('[data-search-check="residential_secs"]') : null;
      const ms = Number(searchCheckResiPreset.getAttribute('data-search-check-resi'));
      if (input && Number.isFinite(ms) && ms >= 0) {
        input.value = formatFilterSyncInputSecs(Math.round(ms));
        notePacingEdit();
        syncSearchCheckPresets(root);
      }
      return;
    }

    const searchCheckOtherPreset = target.closest('[data-search-check-other]');
    if (searchCheckOtherPreset) {
      event.preventDefault();
      const root = searchCheckOtherPreset.closest('#search-check-settings');
      const input = root ? root.querySelector('[data-search-check="non_residential_secs"]') : null;
      const ms = Number(searchCheckOtherPreset.getAttribute('data-search-check-other'));
      if (input && Number.isFinite(ms) && ms >= 0) {
        input.value = formatFilterSyncInputSecs(Math.round(ms));
        notePacingEdit();
        syncSearchCheckPresets(root);
      }
      return;
    }

    if (target.closest('#search-check-save')) {
      event.preventDefault();
      handleSearchCheckSave();
      return;
    }

    if (target.closest('#search-check-discard')) {
      event.preventDefault();
      pacingDirty = false;
      void refreshMain(window.location.href).then(() => {
        setStatusBanner(pacingBanner(), 'Unsaved changes discarded.', 'ok');
      });
      return;
    }

    if (target.closest('#search-check-reset')) {
      event.preventDefault();
      handleSearchCheckReset();
      return;
    }

    if (target.closest('#search-check-run')) {
      event.preventDefault();
      handleSearchCheckRun();
      return;
    }

    if (target.closest('#proxies-save')) {
      event.preventDefault();
      handleProxiesSave();
      return;
    }

    if (target.closest('#proxies-discard')) {
      event.preventDefault();
      proxiesDirty = false;
      void refreshMain(window.location.href).then(() => {
        setStatusBanner(proxiesBanner(), 'Unsaved changes discarded.', 'ok');
      });
      return;
    }

    if (target.closest('#proxies-reset')) {
      event.preventDefault();
      handleProxiesReset();
      return;
    }

    if (target.closest('#provider-add')) {
      event.preventDefault();
      handleProviderAdd();
      return;
    }

    const providerRemove = target.closest('[data-provider-remove]');
    if (providerRemove) {
      event.preventDefault();
      const row = providerRemove.closest('[data-provider-row]');
      if (row) row.remove();
      proxiesDirty = true;
      syncCountdownText();
      return;
    }

    const providerKick = target.closest('[data-provider-kick]');
    if (providerKick) {
      event.preventDefault();
      void runProxiesAction(
        'Kicking provider out of rotation...',
        '/admin/stats/proxies/kick',
        { id: providerKick.dataset.providerKick },
        'Provider kicked out of rotation.'
      );
      return;
    }

    const providerRestore = target.closest('[data-provider-restore]');
    if (providerRestore) {
      event.preventDefault();
      void runProxiesAction(
        'Returning provider to rotation...',
        '/admin/stats/proxies/restore',
        { id: providerRestore.dataset.providerRestore },
        'Provider returned to rotation.'
      );
      return;
    }

    const grokRetry = target.closest('[data-grok-retry]');
    if (grokRetry) {
      event.preventDefault();
      void runGrokAction(
        'Re-queuing Grok account...',
        '/admin/stats/grok/retry',
        { id: Number(grokRetry.dataset.grokRetry) },
        'Grok account re-queued.'
      );
      return;
    }

    const grokExport = target.closest('[data-grok-export]');
    if (grokExport) {
      event.preventDefault();
      void handleGrokExport(Number(grokExport.dataset.grokExport));
      return;
    }

    const grokRemove = target.closest('[data-grok-remove]');
    if (grokRemove) {
      event.preventDefault();
      if (!window.confirm('Remove this Grok account and its stored cookies?')) {
        return;
      }
      void runGrokAction(
        'Removing Grok account...',
        '/admin/stats/grok/remove',
        { id: Number(grokRemove.dataset.grokRemove) },
        'Grok account removed.'
      );
      return;
    }

    if (target.closest('[data-keybox-submit]')) {
      event.preventDefault();
      handleKeyboxSubmit();
      return;
    }

    if (target.closest('[data-keybox-bulk]')) {
      event.preventDefault();
      void handleKeyboxBulk();
      return;
    }

    if (target.closest('[data-keybox-archive]')) {
      event.preventDefault();
      void handleKeyboxArchive();
      return;
    }

    if (target.closest('[data-keybox-cancel]')) {
      event.preventDefault();
      handleKeyboxCancel();
      return;
    }

    const keyboxBulkAction = target.closest('[data-keybox-bulk-action]');
    if (keyboxBulkAction) {
      event.preventDefault();
      handleKeyboxBulkAction(keyboxBulkAction.dataset.keyboxBulkAction, keyboxBulkAction);
      return;
    }

    const keyboxEnable = target.closest('[data-keybox-enable]');
    if (keyboxEnable) {
      event.preventDefault();
      void runKeyboxAction(
        'Enabling keybox...',
        '/admin/stats/keyboxes/enable',
        { id: Number(keyboxEnable.dataset.keyboxEnable) },
        'Keybox enabled.',
        true
      );
      return;
    }

    const keyboxDisable = target.closest('[data-keybox-disable]');
    if (keyboxDisable) {
      event.preventDefault();
      void runKeyboxAction(
        'Disabling keybox...',
        '/admin/stats/keyboxes/disable',
        { id: Number(keyboxDisable.dataset.keyboxDisable) },
        'Keybox disabled.',
        true
      );
      return;
    }

    const keyboxRole = target.closest('[data-keybox-role]');
    if (keyboxRole) {
      event.preventDefault();
      const autoregOnly = keyboxRole.dataset.autoregOnly === 'true';
      void runKeyboxAction(
        autoregOnly ? 'Reserving keybox for autoreg...' : 'Sharing keybox with search...',
        '/admin/stats/keyboxes/role',
        { id: Number(keyboxRole.dataset.keyboxRole), autoreg_only: autoregOnly },
        'Keybox role updated.',
        true
      );
      return;
    }

    const keyboxReset = target.closest('[data-keybox-reset]');
    if (keyboxReset) {
      event.preventDefault();
      void runKeyboxAction(
        'Resetting keybox cooldown/refusals...',
        '/admin/stats/keyboxes/reset',
        { id: Number(keyboxReset.dataset.keyboxReset) },
        'Keybox counters reset.',
        true
      );
      return;
    }

    const keyboxDelete = target.closest('[data-keybox-delete]');
    if (keyboxDelete) {
      event.preventDefault();
      if (!window.confirm('Delete this keybox and its private key? It cannot be recovered from here.')) {
        return;
      }
      void runKeyboxAction(
        'Deleting keybox...',
        '/admin/stats/keyboxes/delete',
        { id: Number(keyboxDelete.dataset.keyboxDelete) },
        'Keybox deleted.',
        true
      );
      return;
    }

    if (target.closest('[data-liveness-save]')) {
      event.preventDefault();
      void handleLivenessSave();
      return;
    }


    if (target.closest('[data-version-save]')) {
      event.preventDefault();
      handleVersionSave();
      return;
    }

    if (target.closest('[data-version-refresh]')) {
      event.preventDefault();
      void runVersionAction(
        'Checking for a newer app. If there is one, reading it can take a few minutes...',
        '/admin/stats/version/refresh',
        undefined,
        'Checked for query id updates.'
      );
      return;
    }

    if (target.closest('[data-version-apply-ids]')) {
      event.preventDefault();
      if (!window.confirm('Put the suggested query ids in force for every account now?')) {
        return;
      }
      void runVersionAction(
        'Applying the suggested query ids...',
        '/admin/stats/version/apply-ids',
        undefined,
        'Suggested query ids applied.'
      );
      return;
    }

    if (target.closest('[data-version-reset]')) {
      event.preventDefault();
      if (!window.confirm('Forget the saved version and use the version compiled into this build?')) {
        return;
      }
      void runVersionAction(
        'Reverting to the compiled version...',
        '/admin/stats/version/reset',
        undefined,
        'Reverted to the compiled version.'
      );
      return;
    }

    const searchGateModeBtn = target.closest('#search-gate-card button[data-search-gate-mode]');
    if (searchGateModeBtn) {
      event.preventDefault();
      handleSearchGateMode(searchGateModeBtn);
      return;
    }

    if (target.closest('#search-gate-reset')) {
      event.preventDefault();
      handleSearchGateReset();
      return;
    }

    const apiMaintBtn = target.closest('#search-gate-card button[data-api-maintenance]');
    if (apiMaintBtn) {
      event.preventDefault();
      handleApiMaintenance(apiMaintBtn);
      return;
    }

    if (target.closest('#pool-move-any-btn')) {
      event.preventDefault();
      handleAnyPoolTransfer(false);
      return;
    }

    if (target.closest('#pool-move-any-all-btn')) {
      event.preventDefault();
      handleAnyPoolTransfer(true);
      return;
    }

    const poolMoveBtn = target.closest('#search-gate-card button[data-pool-move-to]');
    if (poolMoveBtn) {
      event.preventDefault();
      handlePoolTransfer(poolMoveBtn);
      return;
    }

    const investigationBtn = target.closest('#investigation-refresh, #out-refresh');
    if (investigationBtn) {
      event.preventDefault();
      void handleInvestigationRefresh(investigationBtn);
      return;
    }

    const probeBtn = target.closest('#run-probe, #run-search-probe, .admin-out-probe');
    if (probeBtn) {
      event.preventDefault();
      void handleRunProbe(probeBtn);
      return;
    }

    const ct0SubmitBtn = target.closest('.admin-ct0-submit, #save-ct0, #save-ct0-probe, #save-ct0-search-probe');
    if (ct0SubmitBtn) {
      event.preventDefault();
      void handleSaveCt0(ct0SubmitBtn);
      return;
    }

    const resurrectAllBtn = target.closest('#resurrect-all-ct0, .admin-resurrect-all-ct0');
    if (resurrectAllBtn) {
      event.preventDefault();
      void handleResurrectAllCt0(resurrectAllBtn);
      return;
    }

    const resurrectBtn = target.closest('#resurrect-ct0, .admin-resurrect-ct0');
    if (resurrectBtn) {
      event.preventDefault();
      void handleResurrectCt0(resurrectBtn);
      return;
    }

    const toggleCt0Btn = target.closest('.admin-out-toggle-ct0');
    if (toggleCt0Btn) {
      event.preventDefault();
      const id = resolveSessionId(toggleCt0Btn);
      if (id) toggleInlineCt0Row(id);
      return;
    }

    const closeCt0Btn = target.closest('.admin-out-close-ct0');
    if (closeCt0Btn) {
      event.preventDefault();
      const id = resolveSessionId(closeCt0Btn);
      if (id) toggleInlineCt0Row(id, false);
      return;
    }

    const quickCopyBtn = target.closest('#quick-copy-cookies, .admin-out-copy-cookies');
    if (quickCopyBtn) {
      event.preventDefault();
      void handleQuickCopyCookies(quickCopyBtn);
      return;
    }

    const poolBtn = target.closest('#move-pool-search, #move-pool-search-pass, #move-pool-view, button[data-pool]');
    if (poolBtn) {
      event.preventDefault();
      void handleMovePool(poolBtn);
      return;
    }

    const showCookiesBtn = target.closest('#show-cookies');
    if (showCookiesBtn) {
      event.preventDefault();
      const confirmation = document.getElementById('cookie-confirmation');
      const confirmBtn = document.getElementById('confirm-cookies');
      if (confirmation) {
        setHidden(confirmation, false);
      }
      if (confirmBtn) {
        confirmBtn.focus();
      }
      return;
    }

    const confirmCookiesBtn = target.closest('#confirm-cookies');
    if (confirmCookiesBtn) {
      event.preventDefault();
      void handleConfirmCookies(confirmCookiesBtn);
      return;
    }

    const copyCookiesBtn = target.closest('#copy-cookies');
    if (copyCookiesBtn) {
      event.preventDefault();
      void handleCopyCookies();
    }
  });

  // Dashboard 30s countdown & visibility-aware auto-refresh.
  window.setInterval(() => {
    if (!isDashboardPage() || document.hidden || dashboardRefreshing) return;
    if (isRefreshPaused()) {
      syncCountdownText();
      return;
    }
    remaining -= 1;
    if (remaining <= 0) {
      void runDashboardRefresh(true);
    } else {
      syncCountdownText();
    }
  }, 1000);

  document.addEventListener('visibilitychange', () => {
    if (!isDashboardPage() || document.hidden) return;
    if (isRefreshPaused()) {
      syncCountdownText();
      return;
    }
    if (remaining <= 5) {
      void runDashboardRefresh(true);
    } else {
      syncCountdownText();
    }
  });

  initCharts();
  if (chartState && window.location.hash === '#stats-traffic-table') {
    document.getElementById('stats-traffic-table')?.setAttribute('open', '');
  }
  localizeTimes(document);
  initPacingEstimator();

  if (isDashboardPage()) {
    syncCountdownText();
  }
})();
