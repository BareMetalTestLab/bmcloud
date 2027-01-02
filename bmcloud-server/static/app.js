const authSection = document.getElementById('auth');
const emailInput = document.getElementById('email');
const passwordInput = document.getElementById('password');
const authMsg = document.getElementById('auth-msg');
const appWindow = document.getElementById('app-window');
const winTabs = document.getElementById('win-tabs');
const winViews = {
    account: document.getElementById('win-account'),
    devices: document.getElementById('win-devices'),
    jobs: document.getElementById('win-jobs'),
};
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
const devicesMsg = document.getElementById('devices-msg');
const devicesBody = document.getElementById('devices-body');
const jobDeviceSelect = document.getElementById('job-device');
const deviceInfo = document.getElementById('device-info');
const jobsMsg = document.getElementById('jobs-msg');
const deviceJobsTable = document.getElementById('device-jobs');
const deviceJobsBody = document.getElementById('device-jobs-body');
const dutFileInput = document.getElementById('dut-file');
const standFileInput = document.getElementById('stand-file');
const terminalsBox = document.getElementById('terminals');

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
let devicesById = new Map(); // last known devices, to resolve names in views
let lastJobs = []; // last known jobs, for the devices and jobs views
let activeWin = 'devices';
let jobDeviceId = null; // the device selected in the jobs window

async function poll() {
    try {
        await load();
        await loadJobs();
        renderDevices();
        renderJobWindow();
    } catch (e) {
        setMsg('Server unreachable');
    }
    pollTimer = setTimeout(poll, 5000); // schedule the next poll only after this one finishes
}

function enter() {
    passwordInput.value = '';
    authSection.hidden = true;
    document.getElementById('logout-btn').hidden = false;
    appWindow.hidden = false;
    switchWin(activeWin);
    pollTimer = setTimeout(poll, 0)
}

async function doLogout() {
    closeAllStreams();
    await api('/logout', 'POST');
    document.getElementById('logout-btn').hidden = true;
    appWindow.hidden = true;
    authSection.hidden = false;
    devicesBody.replaceChildren();
    devicesMsg.textContent = '';
    deviceJobsBody.replaceChildren();
    jobDeviceId = null;
    activeWin = 'devices';
    newTokenBox.hidden = true;
    setMsg('');
    apiTokenBox.hidden = true;
    apiTokenValue.textContent = '';

    clearTimeout(pollTimer);
    pollTimer = null;
}

// ------------------------------------------------------------- window system

function switchWin(name) {
    activeWin = name;
    for (const [key, view] of Object.entries(winViews)) {
        view.hidden = key !== name;
    }
    for (const btn of winTabs.children) {
        btn.classList.toggle('active', btn.dataset.win === name);
    }
}

winTabs.addEventListener('click', (e) => {
    const btn = e.target.closest('button[data-win]');
    if (btn) switchWin(btn.dataset.win);
});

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
        appWindow.hidden = true;
        authSection.hidden = false;
        authError('Session expired, log in again');
        return;
    }
    const devices = await resp.json();
    devicesById = new Map(devices.map((d) => [d.id, d]));
    if (jobDeviceId !== null && !devicesById.has(jobDeviceId)) {
        jobDeviceId = null; // the selected device is gone
    }
    renderJobDeviceSelect();
}

async function loadJobs() {
    const resp = await api('/jobs', 'GET');
    if (resp.status === 401) {
        appWindow.hidden = true;
        authSection.hidden = false;
        authError('Session expired, log in again');
        return;
    }
    // A 500 body is JSON too - without this check it masquerades as an
    // empty job list and blows up the render.
    if (resp.status !== 200) {
        setMsg('Failed to load jobs');
        return;
    }
    lastJobs = await resp.json();
}

// ---------------------------------------------------------- account window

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
        if (resp.status === 200 || resp.status === 201) { // 200 = same name existed, token rotated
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

// ---------------------------------------------------------- devices window

// A plain overview: clicking a row opens the device in the jobs window.
function renderDevices() {
    if (editing !== null) return; // do not rebuild the table while a rename is active
    const devices = [...devicesById.values()];
    if (devices.length === 0) {
        devicesMsg.textContent = 'No devices yet';
        devicesBody.replaceChildren();
        return;
    }
    const online = devices.filter((d) => d.ws_connected_since !== null).length;
    devicesMsg.textContent = online + '/' + devices.length + ' online';

    // jobs come newest first - the first one per device is its last job
    const lastJob = new Map();
    for (const j of lastJobs) {
        if (!lastJob.has(j.device_id)) lastJob.set(j.device_id, j);
    }

    devicesBody.replaceChildren();
    for (const d of devices) {
        const tr = document.createElement('tr');
        tr.title = 'open this device in the jobs window';
        tr.addEventListener('click', () => openJobsOf(d.id));

        const nameTd = document.createElement('td');
        nameTd.appendChild(makeNameSpan(d));
        tr.appendChild(nameTd);

        const stateTd = document.createElement('td');
        stateTd.textContent = d.state;
        stateTd.className = d.state;
        tr.appendChild(stateTd);

        const periTd = document.createElement('td');
        periTd.textContent = d.peripherals.join(', ');
        if (d.peripherals.length === 0) periTd.className = 'muted';
        tr.appendChild(periTd);

        tr.appendChild(makeSeenCell(d));
        tr.appendChild(makeLastJobCell(lastJob.get(d.id)));

        const delTd = document.createElement('td');
        const del = document.createElement('button');
        del.textContent = '✕';
        del.title = 'delete device';
        del.className = 'device-del';
        del.addEventListener('click', (e) => {
            e.stopPropagation(); // the row click opens the jobs window instead
            deleteDevice(d.id, del);
        });
        delTd.appendChild(del);
        tr.appendChild(delTd);

        devicesBody.appendChild(tr);
    }
}

async function deleteDevice(id, btn) {
    btn.disabled = true;
    try {
        const resp = await api('/device/' + id, 'DELETE');
        if (resp.status === 204) {
            setMsg('');
            await load(); // drops jobDeviceId if it was this device
            await loadJobs();
            renderDevices();
            renderJobWindow();
            return;
        }
        setMsg('Failed to delete device ' + id);
    } catch (e) {
        setMsg('Server unreachable');
    } finally {
        btn.disabled = false;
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

// ------------------------------------------------------------- jobs window

function openJobsOf(id) {
    jobDeviceId = id;
    jobDeviceSelect.value = String(id);
    renderJobWindow();
    switchWin('jobs');
}

// Rebuilt on every devices refresh; keeps the current selection if the device still exists.
function renderJobDeviceSelect() {
    const prev = jobDeviceId;
    jobDeviceSelect.replaceChildren();
    for (const d of devicesById.values()) {
        const opt = document.createElement('option');
        opt.value = d.id;
        opt.textContent = d.name;
        jobDeviceSelect.appendChild(opt);
    }
    if (prev !== null && devicesById.has(prev)) {
        jobDeviceSelect.value = String(prev);
    } else if (jobDeviceSelect.firstChild) {
        jobDeviceId = Number(jobDeviceSelect.firstChild.value);
        jobDeviceSelect.value = jobDeviceSelect.firstChild.value;
    }
}

jobDeviceSelect.addEventListener('change', () => {
    jobDeviceId = Number(jobDeviceSelect.value);
    renderJobWindow();
});

function renderJobWindow() {
    if (editing !== null) return; // a rename is active in this very window
    const d = jobDeviceId === null ? null : devicesById.get(jobDeviceId);
    if (!d) {
        deviceInfo.textContent = 'No device - create one in the Account window';
        jobsMsg.textContent = '';
        deviceJobsTable.hidden = true;
        deviceJobsBody.replaceChildren();
        return;
    }


    const seen = d.ws_connected_since !== null
        ? 'online since ' + timeAgo(d.ws_connected_since)
        : (d.last_seen === null ? 'never seen' : 'last seen ' + timeAgo(d.last_seen));
    deviceInfo.replaceChildren();
    deviceInfo.append(seen + ' · ');

    // peripherals are clickable here - a chip opens the terminal window
    if (d.peripherals.length === 0) {
        deviceInfo.append('no peripherals');
    }
    for (const p of d.peripherals) {
        const chip = document.createElement('button');
        chip.type = 'button';
        chip.className = 'peri';
        chip.textContent = p;
        chip.title = 'open a stream';
        if (termFor(d.id, p)) chip.classList.add('on');
        chip.addEventListener('click', () => openStream(d.id, p));
        deviceInfo.append(chip, ' ');
    }

    const jobs = lastJobs.filter((j) => j.device_id === d.id);
    jobsMsg.textContent = jobs.length === 0 ? 'No jobs yet' : '';
    deviceJobsTable.hidden = false;
    deviceJobsBody.replaceChildren();
    for (const j of jobs) {
        const tr = document.createElement('tr');

        const idTd = document.createElement('td');
        idTd.textContent = j.job_id;
        tr.appendChild(idTd);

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

        deviceJobsBody.appendChild(tr);
    }
}

async function deleteJob(id, btn) {
    btn.disabled = true;
    try {
        const resp = await api('/job/' + id, 'DELETE');
        if (resp.status === 204) {
            jobsMsg.textContent = '';
            await loadJobs();
            renderDevices(); // lastJobs feeds the "last job" cell there
            renderJobWindow();
            return;
        }
        jobsMsg.textContent = 'Failed to delete job ' + id;
    } catch (e) {
        jobsMsg.textContent = 'Server unreachable';
    } finally {
        btn.disabled = false;
    }
}

// -------------------------------------------------- device rename (Devices)

function makeNameSpan(d) {
    const span = document.createElement('span');
    span.className = 'device-name';
    span.textContent = d.name;
    span.title = 'click to rename';
    span.addEventListener('click', (e) => {
        e.stopPropagation(); // the row click opens the jobs window instead
        if (editing === null) startRename(d.id, d.name, span);
    });
    return span;
}

function startRename(id, oldName, span) {
    editing = id;

    const input = document.createElement('input');
    input.className = 'device-name-input';
    input.value = oldName;
    input.addEventListener('click', (e) => e.stopPropagation());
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
    span.replaceWith(input);
    input.focus();
    input.select();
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

// -------------------------------------------------------------- the flash

// The flash endpoint takes the raw file as the body and its name in the query -
// the shared api() helper only speaks JSON, so this one is a plain fetch.
// The job starts the moment a file is picked: DUT or the stand itself.
async function createJob(deviceId, file, selfUpdate) {
    jobsMsg.textContent = 'uploading ' + file.name + ' · ' + formatSize(file.size);
    try {
        let url = '/device/' + deviceId + '/flash?name=' + encodeURIComponent(file.name);
        if (selfUpdate) url += '&self_update=true';
        const resp = await fetch(url, {
            method: 'POST',
            headers: { 'Content-Type': 'application/octet-stream' },
            body: file
        });
        if (resp.status === 201) {
            jobsMsg.textContent = '';
            await loadJobs();
            renderDevices();
            renderJobWindow();
            return;
        }
        const err = await resp.json().catch(() => null);
        jobsMsg.textContent = err ? err.error : 'Failed to create job';
    } catch (e) {
        jobsMsg.textContent = 'Server unreachable';
    }
}

// Picking the same file again must fire change again - hence the value reset.
dutFileInput.addEventListener('change', () => {
    const file = dutFileInput.files[0];
    if (file && jobDeviceId !== null) createJob(jobDeviceId, file, false);
    dutFileInput.value = '';
});
standFileInput.addEventListener('change', () => {
    const file = standFileInput.files[0];
    if (file && jobDeviceId !== null) createJob(jobDeviceId, file, true);
    standFileInput.value = '';
});

function formatSize(bytes) {
    if (bytes < 1024) return bytes + ' B';
    if (bytes < 1024 * 1024) return (bytes / 1024).toFixed(1) + ' KB';
    return (bytes / (1024 * 1024)).toFixed(1) + ' MB';
}

// -------------------------------------------------------------- terminals

// Open streams, stream_id → terminal. The WS subscription is the lease:
// dropping it (✕, tab, logout) closes the stream on the server and
// releases the peripheral on the stand. Several can be open at once.
const terminals = new Map();

function termFor(deviceId, periph) {
    for (const t of terminals.values()) {
        if (t.deviceId === deviceId && t.periph === periph && t.ws.readyState === WebSocket.OPEN) return t;
    }
    return null;
}

async function openStream(deviceId, periph) {
    const existing = termFor(deviceId, periph);
    if (existing) {
        existing.box.scrollIntoView({ behavior: 'smooth', block: 'nearest' });
        existing.input.focus();
        return;
    }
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

        const term = makeTerminal(deviceId, periph, body.stream_id);
        const proto = location.protocol === 'https:' ? 'wss' : 'ws';
        term.ws = new WebSocket(proto + '://' + location.host + '/streams/' + body.stream_id + '/ws');
        term.ws.onmessage = (e) => onStreamFrame(term, e);
        term.ws.onclose = () => onStreamClosed(term);
        terminals.set(body.stream_id, term);

        setTermMsg(term, devicesById.get(deviceId)?.state === 'offline'
            ? 'device offline - the stream opens on its reconnect'
            : '');
        term.box.scrollIntoView({ behavior: 'smooth', block: 'nearest' });
        term.input.focus();
        renderJobWindow(); // light up the chip of the open terminal
    } catch (e) {
        setMsg('Server unreachable');
    }
}

function makeTerminal(deviceId, periph, streamId) {
    const term = {
        id: streamId, deviceId, periph, ws: null,
        decoder: new TextDecoder(), // lossy: invalid UTF-8 becomes U+FFFD, the log stays readable
        ansiFg: null, ansiBold: false,
    };

    const box = document.createElement('div');
    box.className = 'terminal';

    const title = document.createElement('p');
    title.className = 'term-title mon-summary';
    const name = devicesById.get(deviceId)?.name ?? '#' + deviceId;
    title.append(name + ' · ' + periph + ' · stream #' + streamId);
    const closeBtn = document.createElement('button');
    closeBtn.textContent = '✕';
    closeBtn.title = 'close stream';
    closeBtn.className = 'device-del';
    closeBtn.addEventListener('click', () => closeStream(term));
    title.appendChild(closeBtn);

    const out = document.createElement('pre');
    out.className = 'term-out';

    const controls = document.createElement('p');
    controls.className = 'stream-controls';
    const input = document.createElement('input');
    input.placeholder = 'send a line to the device';
    const sendBtn = document.createElement('button');
    sendBtn.textContent = 'Send';
    sendBtn.addEventListener('click', () => sendStream(term));
    input.addEventListener('keydown', (e) => {
        if (e.key === 'Enter') {
            e.preventDefault();
            sendStream(term);
        }
    });
    controls.append(input, sendBtn);

    const msg = document.createElement('p');
    msg.className = 'mon-summary';

    box.append(title, out, controls, msg);
    terminalsBox.appendChild(box);

    term.box = box;
    term.out = out;
    term.input = input;
    term.msg = msg;
    return term;
}

function setTermMsg(term, text) {
    term.msg.textContent = text;
}

function onStreamFrame(term, e) {
    let frame;
    try {
        frame = JSON.parse(e.data);
    } catch (err) {
        return;
    }
    if (frame.error) {
        setTermMsg(term, frame.error);
        return;
    }
    if (!frame.chunks) return;
    appendChunks(term, frame.chunks);
    setTermMsg(term, '');
}

// An unexpected drop: the block keeps its log; the chip click reopens.
function onStreamClosed(term) {
    if (!terminals.has(term.id)) return; // closed by the user already
    terminals.delete(term.id);
    setTermMsg(term, 'stream closed');
    // the server closes the row on the socket drop; DELETE is the synchronous
    // belt-and-braces so the peripheral frees up even before that lands
    api('/streams/' + term.id, 'DELETE').catch(() => null);
    renderJobWindow();
}

function appendChunks(term, chunks) {
    if (chunks.length === 0) return;
    let text = '';
    for (const c of chunks) {
        // stream:true keeps multi-byte characters split across chunks decodable
        text += term.decoder.decode(hexToBytes(c.data), { stream: true });
    }
    text += term.decoder.decode(); // flush
    appendRendered(term, text);
}

// ANSI SGR state persists across the chunks of one terminal — a color
// holds until the next reset, exactly like in a real terminal.
function applySgr(term, codes) {
    if (codes === '') codes = '0';
    for (const code of codes.split(';')) {
        if (code === '0') {
            term.ansiFg = null;
            term.ansiBold = false;
        } else if (code === '1') {
            term.ansiBold = true;
        } else if (code === '22') {
            term.ansiBold = false;
        } else if ((code >= '30' && code <= '37') || (code >= '90' && code <= '97')) {
            term.ansiFg = code;
        } else if (code === '39') {
            term.ansiFg = null;
        }
    }
}

function appendRendered(term, text) {
    for (const part of text.split(/(\x1b\[[0-9;]*m)/)) {
        if (part === '') continue;
        if (part.startsWith('\x1b[')) {
            applySgr(term, part.slice(2, -1));
            continue;
        }
        const span = document.createElement('span');
        span.className = (term.ansiBold ? 'ansi-bold ' : '') + (term.ansiFg ? 'ansi-fg' + term.ansiFg : '');
        // other CSI sequences (cursor moves, clears) are dropped; CRLF folds to LF
        span.textContent = part.replace(/\x1b\[[0-9;?]*[A-Za-z]/g, '').replace(/\r\n?/g, '\n');
        term.out.appendChild(span);
    }
    while (term.out.childNodes.length > 2000) term.out.removeChild(term.out.firstChild);
    term.out.scrollTop = term.out.scrollHeight;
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

function sendStream(term) {
    if (!terminals.has(term.id) || term.input.value === '') return;
    try {
        term.ws.send(JSON.stringify({ data: bytesToHex(new TextEncoder().encode(term.input.value + '\n')) }));
        term.input.value = '';
        setTermMsg(term, ''); // failures arrive as error frames
    } catch (e) {
        setTermMsg(term, 'send failed');
    }
    term.input.focus();
}

function closeStream(term) {
    if (!terminals.has(term.id)) return;
    terminals.delete(term.id); // this terminal's onclose becomes a no-op
    try { term.ws.close(); } catch (e) { /* already dead */ }
    term.box.remove();
    // The server closes the row on the socket drop; DELETE is the synchronous
    // belt-and-braces so the peripheral frees up even before that lands.
    api('/streams/' + term.id, 'DELETE').catch(() => null);
    renderJobWindow();
}

function closeAllStreams() {
    for (const term of [...terminals.values()]) closeStream(term);
}

// ---------------------------------------------------------- tokens, clipboard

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

// ---------------------------------------------------------------- listeners

document.getElementById('login-btn').addEventListener('click', doLogin);
document.getElementById('register-btn').addEventListener('click', doRegister);
document.getElementById('logout-btn').addEventListener('click', doLogout);
addDeviceBtn.addEventListener('click', createDevice);
copyTokenBtn.addEventListener('click', copyToken);
apiTokenBtn.addEventListener('click', createApiToken);
document.getElementById('copy-api-token-btn').addEventListener('click', copyApiToken);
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
