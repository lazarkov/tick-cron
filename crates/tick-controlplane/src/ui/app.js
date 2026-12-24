// tickd web UI: a read-only view over the admin JSON API. No dependencies, no build step.
// Every value from the API reaches the page through textContent or text nodes, never as markup.
'use strict';
(function () {
  const TOKEN_KEY = 'tickd.adminToken';
  const REFRESH_MS = 30000;
  const RUNS_LIMIT = 100;
  const $ = (id) => document.getElementById(id);

  const state = {
    jobs: [],
    openAlerts: [],
    view: 'jobs',
    jobId: '',
    lastOk: 0,
    timer: 0,
    busy: false,
    again: false,
    expanded: new Set(),
    collapsed: new Set(),
  };

  // ---- DOM helpers ----

  function el(tag, props, ...kids) {
    const e = document.createElement(tag);
    if (props) {
      for (const [k, v] of Object.entries(props)) {
        if (v == null || v === false) continue;
        if (k === 'class') e.className = v;
        else if (k === 'text') e.textContent = String(v);
        else if (k === 'href') {
          // Only in-page links are ever generated.
          if (String(v).startsWith('#')) e.setAttribute('href', v);
        } else if (k.startsWith('on') && typeof v === 'function') e.addEventListener(k.slice(2), v);
        else e.setAttribute(k, v === true ? '' : String(v));
      }
    }
    for (const c of kids.flat(Infinity)) {
      if (c == null || c === false) continue;
      e.append(c instanceof Node ? c : document.createTextNode(String(c)));
    }
    return e;
  }

  function show(id, on) { $(id).hidden = !on; }

  // ---- API ----

  class AuthError extends Error {}

  function token() { return sessionStorage.getItem(TOKEN_KEY) || ''; }

  async function api(path) {
    const r = await fetch(path, {
      headers: { 'Authorization': 'Bearer ' + token(), 'Accept': 'application/json' },
      cache: 'no-store',
      credentials: 'omit',
      redirect: 'error',
    });
    let body = null;
    try { body = await r.json(); } catch (_) { body = null; }
    const msg = body && typeof body.error === 'string' ? body.error : 'HTTP ' + r.status;
    if (r.status === 401 || r.status === 403) throw new AuthError(msg);
    if (!r.ok) throw new Error(msg);
    return body;
  }

  const enc = encodeURIComponent;

  // ---- formatting ----

  function fmtTime(s) {
    if (!s) return '';
    const d = new Date(s);
    return isNaN(d.getTime()) ? String(s) : d.toLocaleString();
  }

  function span(sec) {
    const a = Math.abs(sec);
    if (a < 1) return a < 0.001 ? '0s' : Math.round(a * 1000) + 'ms';
    if (a < 90) return Math.round(a) + 's';
    if (a < 5400) return Math.round(a / 60) + 'm';
    if (a < 129600) return (a / 3600).toFixed(a < 36000 ? 1 : 0).replace(/\.0$/, '') + 'h';
    return Math.round(a / 86400) + 'd';
  }

  function rel(s) {
    const t = new Date(s).getTime();
    if (isNaN(t)) return String(s);
    const diff = (t - Date.now()) / 1000;
    if (Math.abs(diff) < 5) return 'now';
    return diff < 0 ? span(diff) + ' ago' : 'in ' + span(diff);
  }

  function timeEl(s, cls) {
    if (!s) return el('span', { class: 'muted' }, '\u2014');
    return el('time', { datetime: s, title: fmtTime(s), class: cls }, rel(s));
  }

  function runSeconds(r) {
    if (!r || !r.started || !r.finished) return null;
    const d = (new Date(r.finished) - new Date(r.started)) / 1000;
    return isNaN(d) || d < 0 ? null : d;
  }

  function durationText(r) {
    const d = runSeconds(r);
    if (d != null) return span(d);
    return r && r.status === 'started' ? 'running' : '';
  }

  function jobName(j) { return j.name || j.id; }

  const RUN_TONE = { succeeded: 'ok', failed: 'bad', timed_out: 'bad', skipped: 'warn', started: 'info', observed: 'info' };
  const RUN_LABEL = { succeeded: 'succeeded', failed: 'failed', timed_out: 'timed out', skipped: 'skipped', started: 'running', observed: 'observed' };
  const KIND_LABEL = { failed: 'failing', missed: 'missed', late: 'late', too_long: 'running too long' };
  const KIND_TONE = { failed: 'bad', missed: 'bad', late: 'warn', too_long: 'warn' };
  const KIND_ORDER = ['failed', 'missed', 'too_long', 'late'];

  function badge(label, tone, title) {
    return el('span', { class: 'badge ' + (tone || 'muted'), title: title }, label);
  }

  function runBadge(r) {
    return badge(RUN_LABEL[r.status] || r.status, RUN_TONE[r.status] || 'muted');
  }

  function overdue(j) {
    if (!j.next_expected) return false;
    return new Date(j.next_expected).getTime() < Date.now() - 60000;
  }

  // The headline state of a job: open alerts first, then the last run.
  function jobState(j) {
    const kinds = j.open_alerts || [];
    for (const k of KIND_ORDER) {
      if (kinds.includes(k)) return { label: KIND_LABEL[k], tone: KIND_TONE[k], problem: true };
    }
    if (j.schedule_error) return { label: 'schedule error', tone: 'bad', problem: true, title: j.schedule_error };
    const r = j.last_run;
    if (!r) return { label: 'no runs yet', tone: 'muted', problem: false };
    const tone = RUN_TONE[r.status] || 'muted';
    return { label: RUN_LABEL[r.status] || r.status, tone: tone, problem: tone === 'bad' };
  }

  // ---- auth ----

  function signedIn(on) {
    show('login', !on);
    show('tabs', on);
    show('actions', on);
    if (!on) {
      for (const v of ['jobs', 'job', 'alerts', 'audit']) show('view-' + v, false);
      show('banner', false);
      $('token').focus();
    }
  }

  function signOut(msg) {
    sessionStorage.removeItem(TOKEN_KEY);
    clearInterval(state.timer);
    state.timer = 0;
    state.jobs = [];
    state.openAlerts = [];
    $('login-error').textContent = msg || '';
    signedIn(false);
  }

  async function login(ev) {
    ev.preventDefault();
    const t = $('token').value.trim();
    if (!t) return;
    sessionStorage.setItem(TOKEN_KEY, t);
    $('token').value = '';
    $('login-error').textContent = '';
    await start();
  }

  async function start() {
    signedIn(true);
    clearInterval(state.timer);
    state.timer = setInterval(() => { if (!document.hidden) refresh(); }, REFRESH_MS);
    await refresh();
  }

  // ---- routing ----

  function parseHash() {
    const h = location.hash.replace(/^#/, '');
    if (h.startsWith('job=')) {
      let id = '';
      try { id = decodeURIComponent(h.slice(4)); } catch (_) { id = ''; }
      return id ? { view: 'job', jobId: id } : { view: 'jobs', jobId: '' };
    }
    if (h === 'alerts' || h === 'audit') return { view: h, jobId: '' };
    return { view: 'jobs', jobId: '' };
  }

  function route() {
    const r = parseHash();
    if (r.view !== state.view || r.jobId !== state.jobId) state.expanded.clear();
    state.view = r.view;
    state.jobId = r.jobId;
    for (const a of document.querySelectorAll('#tabs a')) {
      const v = a.getAttribute('data-view');
      a.classList.toggle('active', v === state.view || (v === 'jobs' && state.view === 'job'));
    }
    if (!token()) return;
    if (state.timer) refresh(); else start();
  }

  // ---- refresh ----

  async function refresh() {
    if (!token()) return;
    if (state.busy) { state.again = true; return; }
    state.busy = true;
    state.again = false;
    $('refresh').disabled = true;
    try {
      const [jobs, open] = await Promise.all([api('/v1/jobs'), api('/v1/alerts?open=true')]);
      state.jobs = Array.isArray(jobs) ? jobs : [];
      state.openAlerts = Array.isArray(open) ? open : [];
      updateAlertCount();
      for (const v of ['jobs', 'job', 'alerts', 'audit']) show('view-' + v, v === state.view);
      if (state.view === 'jobs') renderJobs();
      else if (state.view === 'job') await renderJob(state.jobId);
      else if (state.view === 'alerts') await renderAlerts();
      else await renderAudit();
      state.lastOk = Date.now();
      $('updated').textContent = 'Updated ' + new Date().toLocaleTimeString();
      show('banner', false);
    } catch (e) {
      if (e instanceof AuthError) {
        signOut('The token was rejected (' + e.message + '). Check TICKD_ADMIN_TOKEN.');
      } else {
        $('banner').textContent = 'Could not reach tickd: ' + (e && e.message ? e.message : e) +
          '. Showing the last data; retrying every 30 s.';
        show('banner', true);
      }
    } finally {
      state.busy = false;
      $('refresh').disabled = false;
      if (state.again && token()) refresh();
    }
  }

  function updateAlertCount() {
    const n = state.openAlerts.length;
    const c = $('alert-count');
    c.textContent = String(n);
    c.hidden = n === 0;
    document.title = n ? '(' + n + ') tickd' : 'tickd';
  }

  // ---- jobs view ----

  function tile(n, label, tone) {
    return el('div', { class: 'tile ' + (n > 0 ? tone || '' : '') }, el('div', { class: 'n' }, String(n)), el('div', { class: 'l' }, label));
  }

  function matches(j, q) {
    if (!q) return true;
    const hay = [j.id, j.name, j.host, j.command, j.schedule, j.source, j.user].join('\n').toLowerCase();
    return hay.includes(q);
  }

  function renderJobs() {
    const jobs = state.jobs;
    const hosts = new Map();
    for (const j of jobs) {
      const h = j.host || '(no host)';
      if (!hosts.has(h)) hosts.set(h, []);
      hosts.get(h).push(j);
    }
    let failing = 0, lateMissed = 0, healthy = 0, running = 0;
    for (const j of jobs) {
      const k = j.open_alerts || [];
      if (k.includes('failed') || j.schedule_error) failing++;
      if (k.includes('late') || k.includes('missed') || k.includes('too_long')) lateMissed++;
      if (!jobState(j).problem) healthy++;
      if (j.last_run && j.last_run.status === 'started') running++;
    }
    $('summary').replaceChildren(
      tile(hosts.size, 'hosts'),
      tile(jobs.length, 'jobs'),
      tile(healthy, 'healthy', 'ok'),
      tile(failing, 'failing', 'bad'),
      tile(lateMissed, 'late, missed or too long', 'warn'),
      tile(running, 'running now'),
      tile(state.openAlerts.length, 'open alerts', 'bad'),
    );

    const q = $('filter').value.trim().toLowerCase();
    const sf = $('status-filter').value;
    const out = [];
    for (const h of [...hosts.keys()].sort()) {
      const all = hosts.get(h);
      const list = all.filter((j) => matches(j, q) && (sf === 'all' || (sf === 'problems') === jobState(j).problem))
        .sort((a, b) => (jobState(b).problem - jobState(a).problem) || jobName(a).localeCompare(jobName(b)));
      if (!list.length) continue;
      const problems = all.filter((j) => jobState(j).problem).length;
      const collapsed = state.collapsed.has(h);
      const toggle = el('button', { type: 'button', class: 'toggle', 'aria-expanded': String(!collapsed) },
        el('span', { class: 'caret', 'aria-hidden': 'true' }, collapsed ? '\u25b8' : '\u25be'), h);
      toggle.addEventListener('click', () => {
        if (state.collapsed.has(h)) state.collapsed.delete(h); else state.collapsed.add(h);
        renderJobs();
      });
      const stats = el('div', { class: 'stats' },
        badge(all.length + (all.length === 1 ? ' job' : ' jobs'), 'muted'),
        problems ? badge(problems + (problems === 1 ? ' problem' : ' problems'), 'bad') : badge('all healthy', 'ok'));
      const rows = list.map(jobRow);
      out.push(el('div', { class: 'card host' + (collapsed ? ' collapsed' : '') },
        el('div', { class: 'host-head' }, toggle, stats),
        el('div', { class: 'scroll' }, el('table', null,
          el('thead', null, el('tr', null,
            el('th', null, 'Job'), el('th', { class: 'hide-sm' }, 'Schedule'), el('th', null, 'Last run'),
            el('th', { class: 'hide-sm' }, 'Duration'), el('th', null, 'Next expected'), el('th', null, 'Status'))),
          el('tbody', null, rows)))));
    }
    if (!out.length) {
      out.push(el('div', { class: 'card empty' }, jobs.length
        ? 'No jobs match the filter.'
        : 'No jobs yet. Agents push their inventory with PUT /v1/hosts/{host}/jobs.'));
    }
    $('hosts').replaceChildren(...out);
  }

  function jobRow(j) {
    const st = jobState(j);
    const r = j.last_run;
    const href = '#job=' + enc(j.id);
    const tz = j.timezone ? el('span', { class: 'sub' }, j.timezone) : null;
    const late = overdue(j) && !(j.open_alerts || []).length;
    const tr = el('tr', { class: 'clickable' },
      el('td', null, el('a', { href: href }, jobName(j)), j.name && j.name !== j.id ? el('span', { class: 'sub mono' }, j.id) : null),
      el('td', { class: 'hide-sm' }, j.schedule ? el('code', null, j.schedule) : el('span', { class: 'muted' }, 'heartbeat / none'), tz),
      el('td', { class: 'nowrap' }, r ? [timeEl(r.started), ' ', runBadge(r)] : el('span', { class: 'muted' }, 'never')),
      el('td', { class: 'hide-sm nowrap' }, r ? durationText(r) : ''),
      el('td', { class: 'nowrap' }, timeEl(j.next_expected), late ? [' ', badge('overdue', 'warn', 'The expected run has not been reported yet')] : null),
      el('td', null, badge(st.label, st.tone, st.title)),
    );
    tr.addEventListener('click', (ev) => {
      if (ev.target instanceof Element && ev.target.closest('a')) return;
      location.hash = href;
    });
    return tr;
  }

  // ---- job detail ----

  function prop(k, v) {
    if (v == null || v === '' || (Array.isArray(v) && !v.length)) return [];
    return [el('dt', null, k), el('dd', null, v)];
  }

  // The job's resolved alert routes: destination names and what they reach, never secrets.
  function routeList(plan) {
    if (!plan || !Array.isArray(plan.routes)) return [];
    const rows = plan.routes.map((r) => el('div', null, el('code', null, r.route), ' \u2014 ', r.description));
    if (!rows.length) rows.push(el('div', { class: 'muted' }, 'nowhere (no destinations configured)'));
    for (const msg of plan.rejected || []) rows.push(el('div', { class: 'error' }, msg));
    if (plan.fallback) rows.push(el('div', { class: 'muted small' }, 'Rejected routes fall back to the default route ', el('code', null, plan.default || '(empty)'), '.'));
    else if (plan.annotation == null) rows.push(el('div', { class: 'muted small' }, 'default route (no alert= annotation)'));
    return rows;
  }

  async function renderJob(id) {
    const j = state.jobs.find((x) => x.id === id);
    const [runs, alerts, plan] = await Promise.all([
      api('/v1/jobs/' + enc(id) + '/runs?limit=' + RUNS_LIMIT).catch((e) => {
        if (e instanceof AuthError) throw e;
        return { error: e.message };
      }),
      api('/v1/alerts?job=' + enc(id)),
      j ? api('/v1/jobs/' + enc(id) + '/routes').catch((e) => {
        if (e instanceof AuthError) throw e;
        return null;
      }) : null,
    ]);
    const box = $('view-job');
    const back = el('a', { href: '#jobs' }, '\u2190 All jobs');
    if (!j && (!Array.isArray(runs) || !runs.length)) {
      box.replaceChildren(back, el('div', { class: 'card empty' }, 'Unknown job ', el('code', null, id), '.'));
      return;
    }
    const head = el('div', { class: 'detail-head' }, el('h1', null, j ? jobName(j) : id));
    if (j) {
      const st = jobState(j);
      head.append(badge(st.label, st.tone, st.title), j.host ? badge(j.host, 'muted') : '');
    }
    const ann = j && j.annotations ? Object.entries(j.annotations).map(([k, v]) => el('div', null, el('code', null, k + '=' + v))) : [];
    const props = el('dl', { class: 'props' },
      prop('ID', el('code', null, id)),
      j ? [
        prop('Host', j.host),
        prop('Schedule', j.schedule ? [el('code', null, j.schedule), j.timezone ? ' (' + j.timezone + ')' : ''] : 'none (heartbeat or one-off)'),
        prop('Command', j.command ? el('code', null, j.command) : ''),
        prop('User', j.user),
        prop('Source', j.source),
        prop('Annotations', ann),
        prop('Alerts go to', routeList(plan)),
        prop('First seen', j.first_seen ? [fmtTime(j.first_seen), ' (', rel(j.first_seen), ')'] : ''),
        prop('Next expected', j.next_expected ? [fmtTime(j.next_expected), ' (', rel(j.next_expected), ')'] : ''),
        prop('Schedule error', j.schedule_error ? el('span', { class: 'error' }, j.schedule_error) : ''),
      ] : prop('Status', 'no longer in any host inventory'),
    );

    const jobAlerts = Array.isArray(alerts) ? alerts : [];
    const openA = jobAlerts.filter((a) => !a.resolved);
    const alertBox = el('div', { class: 'card' }, el('h2', null, 'Alerts'),
      jobAlerts.length ? alertTable(jobAlerts.slice(0, 20), false) : el('p', { class: 'muted' }, 'No alerts for this job.'));

    let history;
    if (!Array.isArray(runs)) {
      history = el('p', { class: 'error' }, 'Could not load runs: ' + runs.error);
    } else if (!runs.length) {
      history = el('p', { class: 'muted' }, 'No runs reported yet.');
    } else {
      history = [runStrip(runs), runTable(runs)];
    }
    box.replaceChildren(
      back,
      head,
      el('div', { class: 'grid2' }, el('div', { class: 'card' }, el('h2', null, 'Definition'), props), alertBox),
      el('h3', null, 'Run history', Array.isArray(runs) ? el('span', { class: 'muted small' }, ' (last ' + runs.length + ')') : ''),
      el('div', { class: 'card' }, history),
    );
    if (openA.length) document.title = '(' + openA.length + ') ' + (j ? jobName(j) : id) + ' \u2014 tickd';
  }

  // A strip of the latest runs, oldest left; bar height follows duration.
  function runStrip(runs) {
    const list = runs.slice(0, 60).reverse();
    const max = Math.max(1, ...list.map((r) => runSeconds(r) || 0));
    return el('div', { class: 'strip', role: 'img', 'aria-label': 'Recent run outcomes, oldest first' },
      list.map((r) => {
        const d = runSeconds(r);
        const pct = d == null ? 30 : Math.max(20, Math.round((d / max) * 100));
        const s = el('span', { class: RUN_TONE[r.status] || 'muted', title: fmtTime(r.started) + ': ' + (RUN_LABEL[r.status] || r.status) + (d != null ? ' in ' + span(d) : '') });
        s.style.height = pct + '%';
        return s;
      }));
  }

  function runTable(runs) {
    const rows = [];
    for (const r of runs) {
      const hasOut = !!(r.stdout_tail || r.stderr_tail || (r.assertions && r.assertions.length));
      const open = state.expanded.has(r.id);
      const failedChecks = (r.assertions || []).filter((a) => !a.ok).length;
      let toggle = el('span', { class: 'muted' }, '\u2014');
      if (hasOut) {
        toggle = el('button', { type: 'button', class: 'link', 'aria-expanded': String(open) }, open ? 'Hide' : 'Show');
        toggle.addEventListener('click', () => {
          if (state.expanded.has(r.id)) state.expanded.delete(r.id); else state.expanded.add(r.id);
          refreshJobOnly();
        });
      }
      rows.push(el('tr', null,
        el('td', { class: 'nowrap' }, el('time', { datetime: r.started, title: r.started }, fmtTime(r.started)), el('span', { class: 'sub' }, rel(r.started))),
        el('td', null, runBadge(r), r.attempt > 1 ? el('span', { class: 'sub' }, 'attempt ' + r.attempt) : null),
        el('td', { class: 'hide-sm' }, r.status === 'started' ? '' : String(r.exit_code)),
        el('td', { class: 'nowrap' }, durationText(r)),
        el('td', null, r.reason || '', failedChecks ? el('span', { class: 'sub error' }, failedChecks + ' failed check' + (failedChecks > 1 ? 's' : '')) : null,
          r.scheduled ? el('span', { class: 'sub' }, 'scheduled ' + fmtTime(r.scheduled)) : null),
        el('td', null, toggle),
      ));
      if (hasOut && open) {
        const cell = el('td', { colspan: '6' });
        if (r.assertions && r.assertions.length) {
          cell.append(el('div', { class: 'out-label' }, 'Checks'));
          for (const a of r.assertions) {
            cell.append(el('div', null, badge(a.ok ? 'ok' : 'failed', a.ok ? 'ok' : 'bad'), ' ', el('code', null, a.key), a.detail ? ' ' + a.detail : ''));
          }
        }
        if (r.stdout_tail) cell.append(el('div', { class: 'out-label' }, 'stdout (tail)'), el('pre', null, r.stdout_tail));
        if (r.stderr_tail) cell.append(el('div', { class: 'out-label' }, 'stderr (tail)'), el('pre', null, r.stderr_tail));
        rows.push(el('tr', { class: 'output' }, cell));
      }
    }
    return el('div', { class: 'scroll' }, el('table', null,
      el('thead', null, el('tr', null, el('th', null, 'Started'), el('th', null, 'Status'), el('th', { class: 'hide-sm' }, 'Exit'),
        el('th', null, 'Duration'), el('th', null, 'Details'), el('th', null, 'Output'))),
      el('tbody', null, rows)));
  }

  function refreshJobOnly() {
    renderJob(state.jobId).catch((e) => {
      if (e instanceof AuthError) signOut('The token was rejected (' + e.message + ').');
    });
  }

  // ---- alerts ----

  function alertTable(list, withJob) {
    const byId = new Map(state.jobs.map((j) => [j.id, j]));
    const rows = list.map((a) => {
      const j = byId.get(a.job_id);
      const end = a.resolved ? new Date(a.resolved) : new Date();
      const openFor = span((end - new Date(a.opened)) / 1000);
      return el('tr', null,
        el('td', { class: 'nowrap' }, timeEl(a.opened)),
        withJob ? el('td', null, el('a', { href: '#job=' + enc(a.job_id) }, j ? jobName(j) : a.job_id), j && j.host ? el('span', { class: 'sub' }, j.host) : null) : null,
        el('td', null, badge(KIND_LABEL[a.kind] || a.kind, a.resolved ? 'muted' : KIND_TONE[a.kind])),
        el('td', null, a.message || ''),
        el('td', { class: 'nowrap' }, a.resolved ? ['resolved ', timeEl(a.resolved)] : badge('open', 'bad'), el('span', { class: 'sub' }, (a.resolved ? 'lasted ' : 'for ') + openFor)),
      );
    });
    return el('div', { class: 'scroll' }, el('table', null,
      el('thead', null, el('tr', null, el('th', null, 'Opened'), withJob ? el('th', null, 'Job') : null, el('th', null, 'Kind'), el('th', null, 'Message'), el('th', null, 'State'))),
      el('tbody', null, rows)));
  }

  async function renderAlerts() {
    const all = $('show-resolved').checked;
    const list = all ? await api('/v1/alerts') : state.openAlerts;
    const sorted = (Array.isArray(list) ? list : []).slice().sort((a, b) => String(b.opened).localeCompare(String(a.opened)));
    $('alerts').replaceChildren(el('div', { class: 'card' }, sorted.length
      ? alertTable(sorted.slice(0, 500), true)
      : el('div', { class: 'empty' }, all ? 'No alerts recorded.' : 'No open alerts. All quiet.')));
  }

  // ---- audit ----

  async function renderAudit() {
    const sel = $('audit-host');
    const cur = sel.value;
    const hosts = [...new Set(state.jobs.map((j) => j.host).filter(Boolean))].sort();
    if (cur && !hosts.includes(cur)) hosts.push(cur);
    sel.replaceChildren(el('option', { value: '' }, 'All hosts'), hosts.map((h) => el('option', { value: h }, h)));
    sel.value = cur;
    const limit = $('audit-limit').value;
    const entries = await api('/v1/audit?limit=' + enc(limit) + (cur ? '&host=' + enc(cur) : ''));
    const list = Array.isArray(entries) ? entries : [];
    const rows = list.map((e) => el('tr', null,
      el('td', { class: 'nowrap' }, el('time', { datetime: e.at, title: e.at }, fmtTime(e.at)), el('span', { class: 'sub' }, rel(e.at))),
      el('td', null, e.host || ''),
      el('td', { class: 'hide-sm' }, e.actor || ''),
      el('td', null, badge(e.action || '', e.action === 'removed' ? 'warn' : e.action === 'added' ? 'ok' : 'info')),
      el('td', null, e.job_id ? el('a', { href: '#job=' + enc(e.job_id) }, e.job_id) : '', el('span', { class: 'sub' }, e.message || '')),
    ));
    $('audit').replaceChildren(el('div', { class: 'card' }, list.length
      ? el('div', { class: 'scroll' }, el('table', null,
        el('thead', null, el('tr', null, el('th', null, 'At'), el('th', null, 'Host'), el('th', { class: 'hide-sm' }, 'Actor'), el('th', null, 'Action'), el('th', null, 'Job and change'))),
        el('tbody', null, rows)))
      : el('div', { class: 'empty' }, 'The audit log is empty.')));
  }

  // ---- wiring ----

  function init() {
    $('login-form').addEventListener('submit', login);
    $('signout').addEventListener('click', () => signOut(''));
    $('refresh').addEventListener('click', () => refresh());
    $('filter').addEventListener('input', () => renderJobs());
    $('status-filter').addEventListener('change', () => renderJobs());
    $('show-resolved').addEventListener('change', () => refresh());
    $('audit-host').addEventListener('change', () => refresh());
    $('audit-limit').addEventListener('change', () => refresh());
    window.addEventListener('hashchange', route);
    document.addEventListener('visibilitychange', () => {
      if (!document.hidden && token() && Date.now() - state.lastOk > REFRESH_MS) refresh();
    });
    const r = parseHash();
    state.view = r.view;
    state.jobId = r.jobId;
    for (const a of document.querySelectorAll('#tabs a')) {
      const v = a.getAttribute('data-view');
      a.classList.toggle('active', v === state.view || (v === 'jobs' && state.view === 'job'));
    }
    if (token()) start(); else signedIn(false);
  }

  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', init);
  else init();
})();
