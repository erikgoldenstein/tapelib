// Tapelib Premiere Pro UXP Panel talking to local `tapelib-bridge-v1`.
const state = {
  baseUrl: 'http://127.0.0.1:17443',
  token: ''
};

const $ = (id) => document.getElementById(id);
const log = (msg) => {
  const el = $('log');
  el.textContent = `[${new Date().toLocaleTimeString()}] ${msg}\n` + el.textContent;
};

async function bridgeFetch(method, path, body) {
  const headers = {
    Authorization: `Bearer ${state.token}`,
    Accept: 'application/json'
  };
  let payload;
  if (body !== undefined) {
    headers['Content-Type'] = 'application/json';
    payload = JSON.stringify(body);
  }
  const res = await fetch(`${state.baseUrl}${path}`, { method, headers, body: payload });
  const text = await res.text();
  if (!res.ok) throw new Error(`${res.status} ${text}`);
  return text ? JSON.parse(text) : {};
}

async function importIntoPremiere(paths, markersByPath) {
  try {
    const ppro = require('premierepro');
    const project = await ppro.Project.getActiveProject();
    if (!project) {
      log('Open a Premiere Pro project first; files checked out on disk.');
      return;
    }
    await project.importFiles(paths, true, await project.getRootItem(), false);
    log(`Imported ${paths.length} proxy file(s) into Premiere Pro project.`);
    if (markersByPath && Object.keys(markersByPath).length > 0) {
      log('Tip: FCP7 XML / OTIO select exports automatically include all Tapelib clip markers.');
    }
  } catch (e) {
    log(`Checked out ${paths.length} proxy file(s). Premiere UXP import skipped: ${e.message}`);
  }
}

async function refreshAll() {
  try {
    const st = await bridgeFetch('GET', '/v1/status');
    const pill = $('status-pill');
    pill.textContent = st.connected ? 'Connected' : 'Bridge Offline';
    pill.className = st.connected ? 'pill ok' : 'pill';

    const [shoots, selects] = await Promise.all([
      bridgeFetch('GET', '/v1/shoots'),
      bridgeFetch('GET', '/v1/selects')
    ]);

    const shootsEl = $('shoots-list');
    shootsEl.innerHTML = '';
    for (const sh of shoots.slice(0, 30)) {
      const li = document.createElement('li');
      const label = document.createElement('span');
      label.textContent = `${sh.name || sh.suggested_name || sh.id.slice(0, 10)} (${(sh.clips || []).length})`;
      const btn = document.createElement('button');
      btn.textContent = 'Import Proxies';
      btn.onclick = async () => {
        try {
          log(`Checking out shoot ${sh.id.slice(0, 10)}…`);
          const rep = await bridgeFetch('POST', '/v1/checkout', { shoot_id: sh.id });
          const paths = (rep.items || []).map((i) => i.path);
          await importIntoPremiere(paths);
        } catch (err) {
          log(`Checkout failed: ${err.message}`);
        }
      };
      li.append(label, btn);
      shootsEl.append(li);
    }

    const selEl = $('selects-list');
    selEl.innerHTML = '';
    for (const reel of selects) {
      const li = document.createElement('li');
      const label = document.createElement('span');
      label.textContent = `${reel.name} (${(reel.items || []).length})`;
      const btn = document.createElement('button');
      btn.textContent = 'Import XML + Proxies';
      btn.onclick = async () => {
        try {
          log(`Checking out select reel "${reel.name}"…`);
          const res = await bridgeFetch('POST', '/v1/selects/checkout', {
            reel_id: reel.id,
            format: 'fcp7'
          });
          const paths = [...(res.checkout?.items || []).map((i) => i.path), res.timeline_path].filter(Boolean);
          await importIntoPremiere(paths);
          log(`Select timeline written to ${res.timeline_path}`);
        } catch (err) {
          log(`Select checkout failed: ${err.message}`);
        }
      };
      li.append(label, btn);
      selEl.append(li);
    }
    log(`Loaded ${shoots.length} shoots and ${selects.length} select reels.`);
  } catch (e) {
    $('status-pill').textContent = 'Error';
    $('status-pill').className = 'pill';
    log(`Bridge error: ${e.message}`);
  }
}

async function runSearch() {
  const q = $('search-input').value.trim();
  if (!q) return;
  try {
    const hits = await bridgeFetch('GET', `/v1/search?q=${encodeURIComponent(q)}`);
    const list = $('search-results');
    list.innerHTML = '';
    for (const h of hits.slice(0, 25)) {
      const li = document.createElement('li');
      const name = (h.clip?.primary || h.clip?.id || '').split('/').pop();
      const span = document.createElement('span');
      const speech = h.speech_hits?.[0]?.text ? ` · "${h.speech_hits[0].text.slice(0, 36)}"` : '';
      span.textContent = `${name}${speech}`;
      const btn = document.createElement('button');
      btn.textContent = 'Import';
      btn.onclick = async () => {
        const rep = await bridgeFetch('POST', '/v1/checkout', { contents: [h.clip.id] });
        await importIntoPremiere((rep.items || []).map((i) => i.path));
      };
      li.append(span, btn);
      list.append(li);
    }
    log(`Search "${q}" returned ${hits.length} clip(s).`);
  } catch (e) {
    log(`Search failed: ${e.message}`);
  }
}

$('btn-connect').onclick = () => {
  state.baseUrl = $('bridge-url').value.trim().replace(/\/+$/, '') || state.baseUrl;
  state.token = $('bridge-token').value.trim();
  refreshAll();
};
$('btn-refresh').onclick = refreshAll;
$('btn-search').onclick = runSearch;
$('btn-send-project').onclick = async () => {
  const path = $('project-path').value.trim();
  if (!path) return;
  try {
    const sent = await bridgeFetch('POST', '/v1/projects/send', { path });
    log(`Queued full-res render for "${sent.name}" (${(sent.assets || []).length} originals).`);
  } catch (e) {
    log(`Render submit failed: ${e.message}`);
  }
};

// Auto-discover tapelib-bridge.json on macOS (`~/Library/Application Support/tapelib/`) or Linux (`$XDG_RUNTIME_DIR`).
(async function autoDiscoverBridge() {
  try {
    const uxpFs = require('uxp').storage.localFileSystem;
    const os = require('os');
    const home = typeof os?.homedir === 'function' ? os.homedir() : '';
    const candidates = [
      ...(home ? [`${home}/Library/Application Support/tapelib/tapelib-bridge.json`] : []),
      ...(process?.env?.XDG_RUNTIME_DIR ? [`${process.env.XDG_RUNTIME_DIR}/tapelib-bridge.json`] : [])
    ];
    for (const p of candidates) {
      try {
        const entry = await uxpFs.getEntryWithUrl(`file://${p}`);
        const raw = await entry.read();
        const info = JSON.parse(raw);
        if (info.http_url && info.token) {
          state.baseUrl = info.http_url.replace(/\/+$/, '');
          state.token = info.token;
          $('bridge-url').value = state.baseUrl;
          $('bridge-token').value = state.token;
          log(`Auto-discovered Tapelib bridge at ${state.baseUrl}`);
          await refreshAll();
          return;
        }
      } catch {
        // Try next candidate
      }
    }
  } catch {
    // Browser preview or non-UXP environment: user can enter URL & token manually.
  }
})();
