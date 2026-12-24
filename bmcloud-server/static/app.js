const authSection = document.getElementById('auth');
const panelSection = document.getElementById('panel');
const emailInput = document.getElementById('email');
const passwordInput = document.getElementById('password');
const authMsg = document.getElementById('auth-msg');
const msg = document.getElementById('msg');
const newDeviceInput = document.getElementById('new-device-name');
const addDeviceBtn = document.getElementById('add-device-btn');
const newTokenBox = document.getElementById('new-token');
const newTokenName = document.getElementById('new-token-name');
const newTokenValue = document.getElementById('new-token-value');
const copyTokenBtn = document.getElementById('copy-token-btn');
const copyMsg = document.getElementById('copy-msg');
const apiTokenBtn = document.getElementById('api-token-btn');
const apiTokenBox = document.getElementById('api-token-box');
const apiTokenValue = document.getElementById('api-token-value');
const apiCopyMsg = document.getElementById('copy-api-msg');
const jobsPanel = document.getElementById('jobs-panel');
const jobsTable = document.getElementById('jobs');
const jobsBody = document.getElementById('jobs-body');
const jobsMsg = document.getElementById('jobs-msg');
const flashDeviceSelect = document.getElementById('flash-device');
const flashSelfInput = document.getElementById('flash-self');
const firmwareFileInput = document.getElementById('firmware-file');
const firmwareFileName = document.getElementById('firmware-file-name');
const flashBtn = document.getElementById('flash-btn');
const monPanel = document.getElementById('monitoring-panel');
const monSummary = document.getElementById('mon-summary');
const monBody = document.getElementById('mon-body');
const streamPanel = document.getElementById('stream-panel');
const streamTitle = document.getElementById('stream-title');
const streamOut = document.getElementById('stream-out');
const streamInput = document.getElementById('stream-input');
const streamSendBtn = document.getElementById('stream-send-btn');
const streamCloseBtn = document.getElementById('stream-close-btn');
const streamMsg = document.getElementById('stream-msg');

async function api(path, method, body) {
    const headers = {};
    if (body !== undefined) headers['Content-Type'] = 'application/json';
    return fetch(path, {
        method,
        headers,
        body: body === undefined ? undefined : JSON.stringify(body)
    });
}

function setMsg(text) {
    msg.textContent = text;
    msg.hidden = text === '';
}

function authError(text) {
    authMsg.textContent = text;
    authMsg.className = 'err';
}

function clearAuthMsg() {
    authMsg.textContent = '';
    authMsg.className = '';
}

async function doRegister() {
    clearAuthMsg();
    const resp = await api('/register', 'POST', {
        email: emailInput.value.trim(),
        password: passwordInput.value
    });
    if (resp.status === 201) {
        await doLogin();
        return;
    }
    const err = await resp.json().catch(() => null);
    authError(err ? err.error : 'Registration failed');
}

async function doLogin() {
    clearAuthMsg();
    const resp = await api('/login', 'POST', {
        email: emailInput.value.trim(),
        password: passwordInput.value
    }, false);
    if (resp.status !== 200) {
        const err = await resp.json().catch(() => null);
        authError(err ? err.error : 'Log in failed');
        return;
    }
    enter();
}

let pollTimer = null;
let editing = null; // id of the device whose name is currently being renamed
let devicesById = new Map(); // last known devices, to resolve names in the jobs table
let lastJobs = []; // last known jobs, for the monitoring view

async function poll() {
    try {
        await load();
        await loadJobs();
        renderMonitoring();
    } catch (e) {
        setMsg('Server unreachable');
    }
    pollTimer = setTimeout(poll, 5000); // schedule the next poll only after this one finishes
}

function enter() {
    passwordInput.value = '';
    authSection.hidden = true;
    document.getElementById('logout-btn').hidden = false;
    panelSection.hidden = false;
    monPanel.hidden = false;
    jobsPanel.hidden = false;
    pollTimer = setTimeout(poll, 0)
}

async function doLogout() {
    await closeStream();
    await api('/logout', 'POST');
    document.getElementById('logout-btn').hidden = true;
    authSection.hidden = false;
    panelSection.hidden = true;
    monPanel.hidden = true;
    monSummary.textContent = '';
    monBody.replaceChildren();
    jobsPanel.hidden = true;
    jobsTable.hidden = true;
    jobsBody.replaceChildren();
    newTokenBox.hidden = true;
    setMsg('');
    jobsMsg.textContent = '';
    firmwareFileInput.value = '';
    renderFileName();
    apiTokenBox.hidden = true;
    apiTokenValue.textContent = '';

    clearTimeout(pollTimer);
    pollTimer = null;
}

function timeAgo(unixSec) {
    const s = Math.floor(Date.now() / 1000) - unixSec;
    if (s < 60) return 'just now';
    const m = Math.floor(s / 60);
    if (m < 60) return m + ' min ago';
    const h = Math.floor(m / 60);
    if (h < 24) return h + ' h ago';
    return Math.floor(h / 24) + ' days ago';
}

async function load() {
    if (editing !== null) return; // do not refresh devices while a rename is active
    const resp = await api('/devices', 'GET');
    if (resp.status === 401) {
        authSection.hidden = false;
        panelSection.hidden = true;
        monPanel.hidden = true;
        jobsPanel.hidden = true;
        authError('Session expired, log in again');
        return;
    }
    const devices = await resp.json();
    devicesById = new Map(devices.map((d) => [d.id, d]));
    renderDeviceSelect(devices);
}

function makeNameSpan(d) {
    const span = document.createElement('span');
    span.className = 'device-name';
    span.textContent = d.name;
    span.title = 'click to rename';
    span.addEventListener('click', () => startRename(d.id, d.name, span));
    return span;
}

function startRename(id, oldName, span) {
    if (editing !== null) return; // another name is already being edited
    editing = id;

    const input = document.createElement('input');
    input.className = 'device-name-input';
    input.value = oldName;
    span.replaceWith(input);
    input.focus();
    input.select();

    input.addEventListener('keydown', (e) => {
        if (e.key === 'Enter') {
            e.preventDefault();
            input.blur(); // save
        } else if (e.key === 'Escape') {
            input.value = oldName; // blur will see the old name and skip the request
            input.blur();
        }
    });
    input.addEventListener('blur', () => finishRename(id, oldName, input));
}

function finishRename(id, oldName, input) {
    editing = null;
    const newName = input.value.trim();
    // Empty or unchanged name - just restore the text, no request needed.
    if (newName === '' || newName === oldName) {
        input.replaceWith(makeNameSpan({ id, name: oldName }));
        return;
    }
    // Optimistically show the new name; the request is sent in parallel.
    input.replaceWith(makeNameSpan({ id, name: newName }));
    api('/device/' + id, 'PATCH', { name: newName })
        .then((resp) => {
            setMsg(resp.status === 204 ? '' : 'Failed to rename device ' + id);
        })
        .catch(() => {
            setMsg('Server unreachable');
        });
}

async function deleteDevice(id, btn) {
    btn.disabled = true;
    try {
        const resp = await api('/device/' + id, 'DELETE');
        if (resp.status === 204) {
            setMsg('');
            await load();
            await loadJobs();
            renderMonitoring();
            return;
        }
        setMsg('Failed to delete device ' + id);
    } catch (e) {
        setMsg('Server unreachable');
    } finally {
        btn.disabled = false;
    }
}

async function createDevice() {
    const name = newDeviceInput.value.trim();
    if (name === '') {
        setMsg('Enter a device name');
        newDeviceInput.focus();
        return;
    }
    addDeviceBtn.disabled = true;
    try {
        const resp = await api('/devices', 'POST', { name });
        if (resp.status === 201) {
            const body = await resp.json(); // { device, token } - the token is never shown again
            setMsg('');
            newDeviceInput.value = '';
            newTokenName.textContent = body.device.name;
            newTokenValue.textContent = body.token;
            newTokenBox.hidden = false;
            await load();
            return;
        }
        const err = await resp.json().catch(() => null);
        setMsg(err ? err.error : 'Failed to create device');
    } catch (e) {
        setMsg('Server unreachable');
    } finally {
        addDeviceBtn.disabled = false;
    }
}

async function loadJobs() {
    const resp = await api('/jobs', 'GET');
    if (resp.status === 401) {
        authSection.hidden = false;
        panelSection.hidden = true;
        monPanel.hidden = true;
        jobsPanel.hidden = true;
        authError('Session expired, log in again');
        return;
    }
    const jobs = await resp.json();
    lastJobs = jobs;
    jobsMsg.textContent = jobs.length === 0 ? 'No jobs yet' : '';
    jobsTable.hidden = false;
    jobsBody.replaceChildren();
    for (const j of jobs) {
        const tr = document.createElement('tr');

        const idTd = document.createElement('td');
        idTd.textContent = j.job_id;
        tr.appendChild(idTd);

        const deviceTd = document.createElement('td');
        deviceTd.textContent = devicesById.get(j.device_id)?.name ?? '#' + j.device_id;
        tr.appendChild(deviceTd);

        const fwTd = document.createElement('td');
        fwTd.textContent = j.fw_name;
        tr.appendChild(fwTd);

        const targetTd = document.createElement('td');
        targetTd.textContent = j.self_update ? 'stand' : 'dut';
        tr.appendChild(targetTd);

        const statusTd = document.createElement('td');
        statusTd.textContent = j.status;
        statusTd.className = j.status;
        tr.appendChild(statusTd);

        const errTd = document.createElement('td');
        errTd.textContent = j.error ?? '';
        tr.appendChild(errTd);

        const delTd = document.createElement('td');
        const del = document.createElement('button');
        del.textContent = '✕';
        del.title = 'delete job';
        del.className = 'device-del';
        del.addEventListener('click', () => deleteJob(j.job_id, del));
        delTd.appendChild(del);
        tr.appendChild(delTd);

        jobsBody.appendChild(tr);
    }
}

async function deleteJob(id, btn) {
    btn.disabled = true;
    try {
        const resp = await api('/job/' + id, 'DELETE');
        if (resp.status === 204) {
            setMsg('');
            await loadJobs();
            renderMonitoring(); // lastJobs feeds the "last job" cell there
            return;
        }
        setMsg('Failed to delete job ' + id);
    } catch (e) {
        setMsg('Server unreachable');
    } finally {
        btn.disabled = false;
    }
}

// The monitoring view is derived from the same polls as the CRUD tables:
// devicesById (the latest /devices) and lastJobs (the latest /jobs).
function renderMonitoring() {
    if (editing !== null) return; // do not rebuild the table while a rename is active
    const devices = [...devicesById.values()];
    if (devices.length === 0) {
        monSummary.textContent = 'No devices yet';
        monBody.replaceChildren();
        return;
    }
    const online = devices.filter((d) => d.ws_connected_since !== null).length;
    monSummary.textContent = online + '/' + devices.length + ' online';

    // jobs come newest first - the first one per device is its last job
    const lastJob = new Map();
    for (const j of lastJobs) {
        if (!lastJob.has(j.device_id)) lastJob.set(j.device_id, j);
    }

    monBody.replaceChildren();
    for (const d of devices) {
        const tr = document.createElement('tr');

        const nameTd = document.createElement('td');
        nameTd.appendChild(makeNameSpan(d));
        tr.appendChild(nameTd);

        const stateTd = document.createElement('td');
        stateTd.textContent = d.state;
        stateTd.className = d.state;
        tr.appendChild(stateTd);

        tr.appendChild(makeSeenCell(d));
        tr.appendChild(makePeripheralsCell(d));
        tr.appendChild(makeLastJobCell(lastJob.get(d.id)));
        tr.appendChild(makeDeleteCell(d));
        monBody.appendChild(tr);
    }
}

// Online shows no time; offline shows when the socket last dropped.
function makeSeenCell(d) {
    const td = document.createElement('td');
    if (d.ws_connected_since !== null) {
        const dot = document.createElement('span');
        dot.className = 'ws-dot on';
        td.title = 'socket live since ' + timeAgo(d.ws_connected_since);
        td.appendChild(dot);
        return td;
    }
    td.textContent = d.last_seen === null ? '—' : timeAgo(d.last_seen);
    return td;
}

function makeDeleteCell(d) {
    const td = document.createElement('td');
    const del = document.createElement('button');
    del.textContent = '✕';
    del.title = 'delete device';
    del.className = 'device-del';
    del.addEventListener('click', () => deleteDevice(d.id, del));
    td.appendChild(del);
    return td;
}

function makePeripheralsCell(d) {
    const td = document.createElement('td');
    if (d.peripherals.length === 0) {
        td.textContent = '—';
        td.className = 'muted';
        return td;
    }
    for (const p of d.peripherals) {
        const chip = document.createElement('button');
        chip.type = 'button';
        chip.className = 'peri';
        chip.textContent = p;
        chip.title = 'open a stream';
        if (stream && stream.deviceId === d.id && stream.periph === p) chip.classList.add('on');
        chip.addEventListener('click', () => openStream(d.id, p));
        td.appendChild(chip);
    }
    return td;
}

function makeLastJobCell(j) {
    const td = document.createElement('td');
    if (!j) {
        td.textContent = '—';
        td.className = 'muted';
        return td;
    }
    const status = document.createElement('span');
    status.textContent = j.status;
    status.className = j.status; // reuses the job status colors
    td.appendChild(status);
    const target = j.self_update ? 'stand: ' + j.fw_name : j.fw_name;
    td.appendChild(document.createTextNode(' · ' + target + ' · ' + timeAgo(j.updated_at)));
    if (j.error) td.title = j.error;
    return td;
}

// Rebuilt on every devices refresh; keeps the current selection if the device still exists.
function renderDeviceSelect(devices) {
    const prev = flashDeviceSelect.value;
    flashDeviceSelect.replaceChildren();
    for (const d of devices) {
        const opt = document.createElement('option');
        opt.value = d.id;
        opt.textContent = d.name;
        flashDeviceSelect.appendChild(opt);
    }
    if (prev !== '' && devices.some((d) => String(d.id) === prev)) {
        flashDeviceSelect.value = prev;
    }
}

// -------------------------------------------------------------- stream terminal

// The one stream the terminal panel follows: { id, deviceId, periph, ws }.
// The WS subscription is the lease: dropping it (Close, tab, logout) closes
// the stream on the server and releases the peripheral on the stand.
let stream = null;
const streamDecoder = new TextDecoder(); // lossy: invalid UTF-8 becomes U+FFFD, the log stays readable

function setStreamMsg(text) {
    streamMsg.textContent = text;
}

async function openStream(deviceId, periph) {
    if (stream && stream.deviceId === deviceId && stream.periph === periph) {
        streamPanel.hidden = false; // already open - just bring the panel up
        streamInput.focus();
        return;
    }
    if (stream) await closeStream(); // one terminal at a time - switching closes the old one
    try {
        let resp = await api('/devices/' + deviceId + '/streams', 'POST', { periph });
        if (resp.status === 409) {
            const err = await resp.json().catch(() => null);
            // an orphaned row (a session that died without its WS lease) is taken over
            if (err && err.stream_id !== undefined && !err.live) {
                await api('/streams/' + err.stream_id, 'DELETE').catch(() => null);
                resp = await api('/devices/' + deviceId + '/streams', 'POST', { periph });
            }
        }
        if (resp.status !== 201) {
            const err = await resp.json().catch(() => null);
            setMsg(err ? err.error : 'Failed to open ' + periph);
            return;
        }
        const body = await resp.json();

        const proto = location.protocol === 'https:' ? 'wss' : 'ws';
        const ws = new WebSocket(proto + '://' + location.host + '/streams/' + body.stream_id + '/ws');
        stream = { id: body.stream_id, deviceId, periph, ws };
        ws.onmessage = (e) => onStreamFrame(e);
        ws.onclose = () => onStreamClosed(body.stream_id);

        const name = devicesById.get(deviceId)?.name ?? '#' + deviceId;
        streamTitle.textContent = name + ' · ' + periph + ' · stream #' + body.stream_id;
        streamOut.textContent = '';
        ansiFg = null; // the color state of the previous stream must not leak in
        ansiBold = false;
        setStreamMsg(devicesById.get(deviceId)?.state === 'offline'
            ? 'device offline - the stream opens on its reconnect'
            : '');
        streamPanel.hidden = false;
        streamInput.focus();
        renderMonitoring(); // light up the chip of the active stream
    } catch (e) {
        setMsg('Server unreachable');
    }
}

function onStreamFrame(e) {
    if (!stream) return;
    let frame;
    try {
        frame = JSON.parse(e.data);
    } catch (err) {
        return;
    }
    if (frame.error) {
        setStreamMsg(frame.error);
        return;
    }
    if (!frame.chunks) return;
    appendChunks(frame.chunks);
    setStreamMsg('');
}

// An unexpected drop: the panel stays with its log; the chip click reopens.
function onStreamClosed(id) {
    if (!stream || stream.id !== id) return; // a close of an already-replaced terminal
    stream = null;
    setStreamMsg('stream closed');
    // the server closes the row on the drop; this covers a socket that never attached
    api('/streams/' + id, 'DELETE').catch(() => null);
    renderMonitoring();
}

function appendChunks(chunks) {
    if (chunks.length === 0) return;
    let text = '';
    for (const c of chunks) {
        // stream:true keeps multi-byte characters split across chunks decodable
        text += streamDecoder.decode(hexToBytes(c.data), { stream: true });
    }
    text += streamDecoder.decode(); // flush
    appendRendered(text);
}

// ANSI SGR state persists across chunks — a color holds until the next reset,
// exactly like in a real terminal.
let ansiFg = null;
let ansiBold = false;

function applySgr(codes) {
    if (codes === '') codes = '0';
    for (const code of codes.split(';')) {
        if (code === '0') {
            ansiFg = null;
            ansiBold = false;
        } else if (code === '1') {
            ansiBold = true;
        } else if (code === '22') {
            ansiBold = false;
        } else if ((code >= '30' && code <= '37') || (code >= '90' && code <= '97')) {
            ansiFg = code;
        } else if (code === '39') {
            ansiFg = null;
        }
    }
}

function appendRendered(text) {
    for (const part of text.split(/(\x1b\[[0-9;]*m)/)) {
        if (part === '') continue;
        if (part.startsWith('\x1b[')) {
            applySgr(part.slice(2, -1));
            continue;
        }
        const span = document.createElement('span');
        span.className = (ansiBold ? 'ansi-bold ' : '') + (ansiFg ? 'ansi-fg' + ansiFg : '');
        // other CSI sequences (cursor moves, clears) are dropped; CRLF folds to LF
        span.textContent = part.replace(/\x1b\[[0-9;?]*[A-Za-z]/g, '').replace(/\r\n?/g, '\n');
        streamOut.appendChild(span);
    }
    while (streamOut.childNodes.length > 2000) streamOut.removeChild(streamOut.firstChild);
    streamOut.scrollTop = streamOut.scrollHeight;
}

function hexToBytes(hex) {
    const out = new Uint8Array(hex.length / 2);
    for (let i = 0; i < out.length; i++) {
        out[i] = parseInt(hex.substring(i * 2, i * 2 + 2), 16);
    }
    return out;
}

function bytesToHex(bytes) {
    let hex = '';
    for (const b of bytes) hex += b.toString(16).padStart(2, '0');
    return hex;
}

function sendStream() {
    if (!stream || streamInput.value === '') return;
    try {
        stream.ws.send(JSON.stringify({ data: bytesToHex(new TextEncoder().encode(streamInput.value + '\n')) }));
        streamInput.value = '';
        setStreamMsg(''); // failures arrive as error frames
    } catch (e) {
        setStreamMsg('send failed');
    }
    streamInput.focus();
}

async function closeStream() {
    const s = stream;
    if (!s) return;
    stream = null; // this terminal's onclose becomes a no-op
    try { s.ws.close(); } catch (e) { /* already dead */ }
    streamPanel.hidden = true;
    // The server closes the row on the socket drop; DELETE is the synchronous
    // belt-and-braces so the peripheral frees up even before that lands.
    try { await api('/streams/' + s.id, 'DELETE'); } catch (e) { /* already gone */ }
    renderMonitoring();
}

// The flash endpoint takes the raw file as the body and its name in the query -
// the shared api() helper only speaks JSON, so this one is a plain fetch.
async function createJob() {
    const deviceId = flashDeviceSelect.value;
    if (deviceId === '') {
        jobsMsg.textContent = 'No device to flash - create one first';
        return;
    }
    const file = firmwareFileInput.files[0];
    if (!file) {
        jobsMsg.textContent = 'Choose a firmware file';
        return;
    }
    flashBtn.disabled = true;
    try {
        let url = '/device/' + deviceId + '/flash?name=' + encodeURIComponent(file.name);
        if (flashSelfInput.checked) url += '&self_update=true';
        const resp = await fetch(url, {
            method: 'POST',
            headers: { 'Content-Type': 'application/octet-stream' },
            body: file
        });
        if (resp.status === 201) {
            jobsMsg.textContent = '';
            flashSelfInput.checked = false;
            firmwareFileInput.value = '';
            renderFileName();
            await loadJobs();
            return;
        }
        const err = await resp.json().catch(() => null);
        jobsMsg.textContent = err ? err.error : 'Failed to create job';
    } catch (e) {
        jobsMsg.textContent = 'Server unreachable';
    } finally {
        flashBtn.disabled = false;
    }
}

function formatSize(bytes) {
    if (bytes < 1024) return bytes + ' B';
    if (bytes < 1024 * 1024) return (bytes / 1024).toFixed(1) + ' KB';
    return (bytes / (1024 * 1024)).toFixed(1) + ' MB';
}

function renderFileName() {
    const file = firmwareFileInput.files[0];
    firmwareFileName.textContent = file ? file.name + ' · ' + formatSize(file.size) : 'no file chosen';
}

async function copyTextToClipboard(value) {
    try {
        await navigator.clipboard.writeText(value);
        return true;
    } catch (e) {
        // clipboard API needs a secure context (https / localhost) - fall back for plain http
        const ta = document.createElement('textarea');
        ta.value = value;
        document.body.appendChild(ta);
        ta.select();
        const ok = document.execCommand('copy');
        ta.remove();
        return ok;
    }
}

function showCopyResult(msgEl, ok) {
    msgEl.textContent = ok ? 'copied!' : 'copy failed - select it manually';
    clearTimeout(msgEl.copyTimer);
    msgEl.copyTimer = setTimeout(() => { msgEl.textContent = ''; }, 2000);
}

async function copyToken() {
    showCopyResult(copyMsg, await copyTextToClipboard(newTokenValue.textContent));
}

async function copyApiToken() {
    showCopyResult(apiCopyMsg, await copyTextToClipboard(apiTokenValue.textContent));
}

async function createApiToken() {
    apiTokenBtn.disabled = true;
    try {
        const resp = await api('/api-token', 'POST');
        if (resp.status === 201) {
            const body = await resp.json(); // the token is never shown again
            apiTokenValue.textContent = body.token;
            apiTokenBox.hidden = false;
            return;
        }
        setMsg('Failed to generate API token');
    } catch (e) {
        setMsg('Server unreachable');
    } finally {
        apiTokenBtn.disabled = false;
    }
}

document.getElementById('login-btn').addEventListener('click', doLogin);
document.getElementById('register-btn').addEventListener('click', doRegister);
document.getElementById('logout-btn').addEventListener('click', doLogout);
addDeviceBtn.addEventListener('click', createDevice);
copyTokenBtn.addEventListener('click', copyToken);
apiTokenBtn.addEventListener('click', createApiToken);
document.getElementById('copy-api-token-btn').addEventListener('click', copyApiToken);
flashBtn.addEventListener('click', createJob);
firmwareFileInput.addEventListener('change', renderFileName);
streamSendBtn.addEventListener('click', sendStream);
streamCloseBtn.addEventListener('click', closeStream);
streamInput.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') {
        e.preventDefault();
        sendStream();
    }
});
renderFileName();
newDeviceInput.addEventListener('keydown', (e) => {
    if (e.key === 'Enter') {
        e.preventDefault();
        createDevice();
    }
});

async function init() {
    const resp = await api('/devices', 'GET');
    if (resp.status === 200) enter();
}
init();
