'use strict';

const $ = selector => document.querySelector(selector);
const tauri = window.__TAURI__;
const invoke = (command, args) => tauri.core.invoke(command, args);
const connect = $('#connect');
const receive = $('#receive');
const fileActions = $('#file-actions');
const folderBrowser = $('#folder-browser');
const members = $('#members');
const search = $('#search');
const sort = $('#sort');
const collator = new Intl.Collator(undefined, {numeric: true, sensitivity: 'base'});
const seed = $('#seed');
const seedStart = $('#seed-start');
const removeFile = $('#remove');
const deleteButton = $('#delete-file');
let pendingRemoval;
const invite = $('#invite');
const addButton = $('#add-form button');
const narrow = matchMedia('(max-width: 759px)');
const wide = matchMedia('(min-width: 980px)');
const dismissed = new Set();
const terminal = new Set(['complete', 'declined', 'cancelled', 'failed']);
const internetRunMs = 15_000;
const internetRunBytes = 64 * 1024 * 1024;
const routes = new Map([
  ['Apple direct TLS', 'Apple Direct'],
  ['LAN TLS', 'Local network'],
  ['Direct QUIC (local IP)', 'Local network'],
  ['Direct QUIC (public IP)', 'Direct internet'],
  ['Relay QUIC', 'Internet relay'],
  ['QUIC', 'QUIC'],
  ['USB', 'USB'],
  ['Mixed paths', 'Mixed paths']
]);
const shortId = id => id.slice(0, 6).toUpperCase();
const asset = name => 'assets/icons.svg#' + name;
let state, activeOffer, toastTimer, dragTarget, resendId;
let browsing = false;
let searching = false;

function size(bytes) {
  const unit = Math.min(4, Math.floor(Math.log10(Math.max(1, bytes)) / 3));
  const amount = Number((bytes / 1000 ** unit).toFixed(2));
  return amount + ' ' + ['B', 'KB', 'MB', 'GB', 'TB'][unit];
}

function volume(t, bytes) {
  if (t.internet_trial) {
    if (terminal.has(t.phase)) return t.bytes ? size(t.bytes) : 'Speed test';
    if (t.phase !== 'transferring') return '2 × 15 s';
    return Math.floor(Math.min(t.elapsed_ms || 0, internetRunMs) / 1000) + ' of 15 s';
  }
  const total = size(t.size);
  if (!['transferring', 'paused'].includes(t.phase)) return total;
  const current = size(bytes);
  if (current === total) return total;
  const [n, unit] = current.split(' ');
  const sent = total.endsWith(' ' + unit) ? n : n + ' ' + unit;
  return sent + ' of ' + total;
}

function elapsed(ms) {
  if (!Number.isFinite(ms) || ms < 0) return '';
  if (ms < 1) return '<1 ms';
  if (ms < 1000) return ms + ' ms';
  if (ms < 60_000) return Number((ms / 1000).toFixed(2)) + ' s';
  const seconds = Math.round(ms / 1000);
  const hours = Math.floor(seconds / 3600);
  return (hours ? hours + 'h ' : '') + Math.floor(seconds / 60) % 60 + 'm ' + seconds % 60 + 's';
}

function speed(t, bytes) {
  if (!['complete', 'transferring'].includes(t.phase) || !(t.elapsed_ms > 0)) return '';
  const rate = (bytes - (t.resumed_bytes || 0)) * 1000 / t.elapsed_ms;
  if (rate <= 0) return '';
  const value = rate < 1 ? '<1 B/s' : rate < 1000 ? Math.round(rate) + ' B/s'
    : rate < 1e6 ? (rate / 1e3).toFixed(1) + ' KB/s'
    : rate < 1e9 ? (rate / 1e6).toFixed(1) + ' MB/s' : (rate / 1e9).toFixed(1) + ' GB/s';
  if (t.phase === 'complete' || t.internet_trial) return value;
  const remaining = (t.size - bytes) / rate;
  if (t.elapsed_ms < 1500 || remaining < 1) return value;
  const eta = remaining >= 3600 ? Math.ceil(remaining / 3600) + 'h'
    : remaining >= 60 ? Math.ceil(remaining / 60) + 'm' : Math.ceil(remaining) + 's';
  return (narrow.matches ? '' : value + ' · ') + eta + (t.apple_trial ? ' left this run' : ' left');
}

function alertIn(node, message) {
  node.textContent = message;
  node.hidden = !message;
}

function notify(message) {
  clearTimeout(toastTimer);
  alertIn($('#toast'), message);
  toastTimer = setTimeout(() => { $('#toast').hidden = true; }, 4000);
}

function updateList(container, entries, template, update) {
  const nodes = new Map(Array.from(container.children, node => [node.dataset.id, node]));
  entries.forEach((entry, i) => {
    const key = String(entry.id);
    let node = nodes.get(key);
    if (!node) {
      node = template.content.firstElementChild.cloneNode(true);
      node.dataset.id = key;
    }
    nodes.delete(key);
    update(node, entry);
    if (container.children[i] !== node) container.insertBefore(node, container.children[i] || null);
  });
  for (const node of nodes.values()) {
    observer?.unobserve(node);
    node.remove();
  }
}

const recipients = new Set();
let submitting = false, picking = false;

function deviceType(name, kind) {
  if (['iphone','tablet','smartphone','laptop','monitor'].includes(kind)) return kind;
  if (/ipad|tablet|galaxy tab/i.test(name)) return 'tablet';
  if (/iphone/i.test(name)) return 'iphone';
  if (/phone|pixel|android|galaxy|oneplus|xiaomi|ios/i.test(name)) return 'smartphone';
  if (/laptop|book|notebook|thinkpad/i.test(name)) return 'laptop';
  return 'monitor';
}

function choice() {
  const t = resendId != null && fileFor(resendId);
  return t ? {names: [filename(t)], size: t.size} : state?.selection;
}

function limit() {
  return choice()?.names.length > 1 ? 1 : state.max_recipients || 4;
}

function percentOf(t) {
  const fraction = t.internet_trial
    ? Math.max((t.elapsed_ms || 0) / internetRunMs, t.bytes / internetRunBytes)
    : (t.bytes + (t.pending_bytes || 0)) / (t.size || 1);
  return Math.min(t.internet_trial ? 100 : 99, Math.floor(100 * fraction));
}


function illustrate(badge, name, hint) {
  const kind = deviceType(name, hint);
  if (badge.dataset.kind === kind) return;
  badge.dataset.kind = kind;
  badge.querySelector('picture')?.remove();
  const picture = $('#illustration').content.firstElementChild.cloneNode(true);
  if (['iphone','smartphone','monitor'].includes(kind)) {
    picture.querySelector('source').srcset = 'assets/devices/' + kind + '-dark.svg';
  } else picture.querySelector('source').remove();
  picture.querySelector('img').src = 'assets/devices/' + kind + '.svg';
  badge.prepend(picture);
}

function deviceProgress(node, peer) {
  const moving = state.transfers.some(t => t.peer_id === peer.id && ['transferring','paused'].includes(t.phase));
  const busy = state.packing?.includes(peer.id);
  const status = busy ? 'Preparing…' : node.classList.contains('duplicate') ? shortId(peer.id) : '';
  const meta = node.querySelector('.meta');
  if (meta.textContent !== status || meta.hidden === Boolean(status)) alertIn(meta, status);
  node.classList.toggle('busy', moving);
}

function drawDevice(node, peer) {
  const selected = recipients.has(peer.id);
  const pending = choice();
  const name = peer.name;
  const duplicate = state.peers.some(other => other.id !== peer.id && other.name === name);
  const label = duplicate ? name + ' · ' + shortId(peer.id) : name;
  node.className = 'device ' + deviceType(name, peer.kind);
  illustrate(node.querySelector('.badge'), name, peer.kind);
  node.classList.toggle('drag', node === dragTarget);
  node.classList.toggle('remote', !peer.nearby);
  node.classList.toggle('duplicate', duplicate);
  node.querySelector('strong').textContent = name;
  const send = node.querySelector('.send-file');
  if (pending) send.setAttribute('aria-pressed', String(selected));
  else send.removeAttribute('aria-pressed');
  const action = pending ? selected ? 'Deselect ' : 'Select ' : state.combined_picker
    ? 'Send a file or folder to ' : 'Send a file to ';
  send.title = action + name + ' · ' + shortId(peer.id);
  send.setAttribute('aria-label', (pending ? '' : action) + label + (peer.nearby ? ', nearby' : ', saved, internet'));
  if (!pending && state.packing?.includes(peer.id)) {
    send.title = 'Cancel folder preparation';
    send.setAttribute('aria-label', send.title);
  }
  send.disabled = submitting || Boolean(pending?.error);
  const full = pending && limit() > 1 && recipients.size >= limit() && !selected;
  send.setAttribute('aria-disabled', String(Boolean(full || send.disabled)));
  if (full) send.title = 'Select up to ' + limit() + ' devices';
  deviceProgress(node, peer);
}


async function preview(node, token) {
  const key = token == null ? 'file-' + node.dataset.id : 'selection-' + token;
  if (node.dataset.preview === key) return;
  node.dataset.preview = key;
  try {
    const data = token == null ? await invoke('thumbnail', {id: Number(node.dataset.id)})
      : await invoke('selection_thumbnail', {token});
    if (!data?.byteLength && !data?.length) return;
    const bytes = new Uint8Array(data);
    const blob = new Blob([bytes], {type: bytes[0] === 255 ? 'image/jpeg' : 'image/png'});
    const url = URL.createObjectURL(blob);
    const image = new Image();
    image.alt = '';
    image.onload = image.onerror = () => URL.revokeObjectURL(url);
    image.src = url;
    await image.decode();
    if (node.isConnected && node.dataset.preview === key) node.querySelector('.file-icon').append(image);
  } catch {
    // Keep the type icon for files without previews.
  }
}

const observer = new IntersectionObserver(entries => {
  for (const entry of entries) {
    if (entry.isIntersecting) {
      observer.unobserve(entry.target);
      preview(entry.target);
    }
  }
}, {rootMargin:'120px'});

function filename(t) {
  if (receivedFile(t)) return t.saved_as?.split(/[\\/]/).pop() || t.file;
  return t.folder ? t.file.replace(/\.zip$/i, '') || t.file : t.file;
}

function drawFile(node, transfer) {
  drawItem(node, filename(transfer), transfer.folder, transfer.internet_trial);
}

function drawItem(node, file, folder, trial) {
  const box = node.querySelector('.file-icon');
  const icon = trial ? 'gauge' : folder ? 'directory'
    : /\.(zip|gz|7z|tar|rar|xz)$/i.test(file) ? 'file-archive'
    : /\.(mp4|m4v|mov|mkv|webm|avi)$/i.test(file) ? 'film'
    : /\.(png|jpe?g|webp|gif|heic|avif|svg)$/i.test(file) ? 'image'
    : /\.(mp3|m4a|flac|wav|ogg|aac|opus)$/i.test(file) ? 'file-music'
    : /\.(epub|pdf|mobi|cbz|azw3)$/i.test(file) ? 'book'
    : /\.(apk|aab|apks|xapk)$/i.test(file) ? 'package' : 'file';
  box.className = 'file-icon ' + icon + (icon === 'file-archive' ? ' violet' : '');
  box.querySelector('use').setAttribute('href', asset(icon));
  const name = node.querySelector('strong');
  name.textContent = name.title = file;
  const ext = file.match(/\.([a-z0-9]{1,4})$/i)?.[1];
  box.dataset.ext = folder || trial ? '' : (ext || '').toUpperCase();
}

function drawAction(button, action, text, file, icon) {
  button.dataset.action = action;
  button.className = 'action ' + action;
  button.title = text;
  button.setAttribute('aria-label', text + ' ' + file);
  button.querySelector('use').setAttribute('href', asset(icon));
}

function receivedFile(t) {
  return !t.internet_trial && t.incoming && t.phase === 'complete';
}

function canSeed(t) {
  return receivedFile(t) && !t.folder && t.can_seed;
}

function drawSharing(node, t) {
  const sources = node.querySelector('.sources');
  const multiple = !t.internet_trial && t.incoming && t.sources > 1 && ['transferring', 'paused', 'complete'].includes(t.phase);
  alertIn(sources, [multiple && t.sources + ' sources', t.seeding && 'Sharing'].filter(Boolean).join(' · '));
  sources.title = t.helper_bytes ? size(t.helper_bytes) + ' from other devices' : '';
}

function trialLabel(t) {
  if (t.internet_trial) {
    if (['connecting', 'waiting', 'offered'].includes(t.phase)) return '1 helper, then 8 helpers';
    if (terminal.has(t.phase) && t.phase !== 'complete') return '';
    return t.internet_trial === 1 ? 'Run 1 of 2 · 1 helper' : 'Run 2 of 2 · 8 helpers';
  }
  if (!t.apple_trial || terminal.has(t.phase)) return '';
  if (['connecting', 'waiting', 'offered'].includes(t.phase)) return 'Apple direct speed test';
  const run = t.apple_trial === 7 ? 'Final timed transfer' : 'Test ' + t.apple_trial + ' of 6';
  const helpers = t.virtual_helpers;
  return 'Apple direct · ' + run + (helpers ? ' · ' + helpers + (helpers === 1 ? ' helper' : ' helpers') : '');
}

function peerName(t) {
  return state.peers.find(p => p.id === t.peer_id)?.name || t.peer;
}

function drawTransfer(node, t) {
  const peer = node.querySelector('.peer');
  const current = peerName(t);
  if (peer.textContent !== current) {
    const prefix = t.internet_trial ? 'With ' : t.incoming ? 'From ' : 'To ';
    peer.textContent = current;
    peer.setAttribute('aria-label', prefix + current);
    peer.parentElement.dataset.direction = prefix;
    peer.title = prefix + current + ' · ' + shortId(t.peer_id);
  }
  const progress = node.querySelector('progress');
  const phase = node.querySelector('.phase');
  const active = t.phase === 'transferring';
  const paused = t.phase === 'paused';
  const bytes = (active || paused) && !t.internet_trial
    ? Math.min(t.size, t.bytes + (t.pending_bytes || 0)) : t.bytes;
  const detail = narrow.matches ? 'compact' : wide.matches ? 'wide' : 'regular';
  const trial = trialLabel(t);
  const name = filename(t);
  const stage = [t.phase, t.paused_by_peer, trial, t.folder, name].join('/');
  if (node.dataset.route !== (t.route || '')) {
    node.dataset.route = t.route || '';
    const route = node.querySelector('.route');
    alertIn(route, routes.get(t.route) || '');
    route.title = node.dataset.route;
  }
  const sharing = [t.can_seed, t.seeding, t.sources, t.helper_bytes].join('/');
  if (node.dataset.phase !== stage || node.dataset.sharing !== sharing) {
    node.dataset.sharing = sharing;
    drawSharing(node, t);
  }
  if (node.dataset.phase === stage && node.dataset.bytes === String(bytes)
      && node.dataset.confirmed === String(t.bytes)
      && node.dataset.elapsed === String(t.elapsed_ms) && node.dataset.detail === detail) return;
  node.dataset.detail = detail;
  node.dataset.bytes = bytes;
  node.dataset.confirmed = t.bytes;
  node.dataset.elapsed = t.elapsed_ms;
  node.querySelector('.amount').textContent = volume(t, bytes);
  alertIn(node.querySelector('.speed'), speed(t, bytes));

  if (active || paused) {
    const percent = percentOf(t);
    progress.value = percent;
    const label = percent === 0 && bytes > 0 ? '<1%' : percent + '%';
    progress.setAttribute('aria-valuetext', label + (bytes > t.bytes ? ', verification pending' : ''));
    if (active) phase.textContent = label;
  }
  if (node.dataset.phase === stage) return;
  node.dataset.phase = stage;
  node.className = 'transfer surface ' + t.phase;
  const label = node.querySelector('.trial');
  if (label.textContent !== trial) alertIn(label, trial);
  drawFile(node, t);
  node.classList.toggle('incoming', t.incoming);
  const info = node.querySelector('.info');
  info.hidden = t.phase !== 'complete';
  info.title = 'Transfer details';
  info.setAttribute('aria-label', info.title + ' for ' + name);
  progress.hidden = !active && !paused;
  progress.setAttribute('aria-label', (trial || 'Transfer') + ' progress for ' + name);
  if (!active) {
    phase.textContent = {
      connecting: 'Connecting', waiting: 'Waiting', offered: 'Incoming', preparing: 'Preparing',
      paused: t.paused_by_peer ? 'Paused by peer' : 'Paused', verifying: 'Verifying', extracting: 'Extracting',
      complete: t.internet_trial ? 'Complete' : t.incoming ? 'Received' : 'Sent',
      declined: 'Declined', cancelled: 'Cancelled', failed: 'Failed'
    }[t.phase];
  }
  alertIn(node.querySelector('.failure'), t.error);
  const button = node.querySelector('.action');
  const trash = node.querySelector('.trash');
  const stop = node.querySelector('.stop');
  const target = node.querySelector('.file-target');
  const more = node.querySelector('.more');
  const received = receivedFile(t);
  node.classList.toggle('received-folder', Boolean(received && t.folder));
  node.classList.toggle('can-open', received);
  const reveal = node.querySelector('.reveal-actions');
  reveal.hidden = !received;
  reveal.setAttribute('aria-label', 'Show actions for ' + name);
  reveal.setAttribute('aria-controls', t.folder ? 'actions-' + t.id : 'file-actions');
  if (!t.folder) reveal.setAttribute('aria-haspopup', 'dialog');
  node.querySelector('.actions').id = 'actions-' + t.id;
  const share = node.querySelector('.quick-share');
  share.hidden = !received || t.folder || !state.can_share;
  share.title = 'Share ' + name;
  share.setAttribute('aria-label', share.title);
  target.hidden = !received;
  trash.hidden = !received;
  more.hidden = !received || Boolean(t.folder);
  node.querySelector('.browse').toggleAttribute('hidden', !(received && t.folder));
  if (!t.incoming && !t.internet_trial && !t.folder && !['cancelled','declined','failed'].includes(t.phase)) observer.observe(node);
  if (t.internet_trial && !terminal.has(t.phase) && t.phase !== 'offered') {
    button.hidden = true;
    stop.hidden = false;
    stop.title = 'Stop internet speed test';
    stop.setAttribute('aria-label', stop.title);
    return;
  }
  button.hidden = received || t.phase === 'extracting' || Boolean(t.paused_by_peer);
  stop.hidden = !(active && t.can_pause || paused);
  stop.setAttribute('aria-label', 'Stop transfer of ' + name);
  if (received) {
    target.title = (t.folder ? 'Browse folder ' : androidPackage(t) ? 'File actions for ' : 'Open ') + name;
    if (t.folder || androidPackage(t)) target.setAttribute('aria-haspopup', 'dialog');
    else target.removeAttribute('aria-haspopup');
    target.setAttribute('aria-label', target.title);
    trash.title = t.folder ? 'Delete folder' : 'Delete file';
    trash.setAttribute('aria-label', trash.title + ' ' + name);
    if (t.folder) return;
    more.title = 'More actions for ' + name;
    more.setAttribute('aria-label', more.title);
    observer.observe(node);
  } else if (terminal.has(t.phase)) {
    drawAction(button, 'dismiss', sentFolder(t) ? 'Remove transfer for' : 'Dismiss', name, 'x');
  } else if (t.phase === 'offered') {
    drawAction(button, 'review', 'Review', name, 'download');
  } else if (paused) {
    drawAction(button, 'resume', 'Resume', name, 'play');
  } else if (active && t.can_pause) {
    drawAction(button, 'pause', 'Pause', name, 'pause');
  } else {
    drawAction(button, 'cancel', 'Stop transfer of', name, 'x');
  }
}

function review() {
  const offers = state.transfers.filter(t => t.phase === 'offered');
  if (receive.open && !offers.some(t => t.id === activeOffer)) {
    receive.close();
    activeOffer = undefined;
  }
  if (seed.open && !state.transfers.some(t => t.id === Number(seed.dataset.id) && canSeed(t) && !t.seeding)) {
    seed.close();
  }
  if (fileActions.open && !fileFor(Number(fileActions.dataset.id))) fileActions.close();
  if (removeFile.open && !pendingRemoval?.busy && !currentRemoval()) removeFile.close();
  if (folderBrowser.open && !fileFor(directory.id)?.folder) folderBrowser.close();
  if (!offers.length || $('dialog[open]')) return;
  const t = offers.at(-1);
  activeOffer = t.id;
  const internet = Boolean(t.internet_trial);
  const trial = internet || Boolean(t.apple_trial);
  const accept = $('#accept');
  accept.disabled = $('#decline').disabled = false;
  accept.title = trial ? 'Start test' : 'Accept';
  accept.setAttribute('aria-label', accept.title);
  accept.textContent = accept.title;
  $('#receive-title').textContent = internet ? 'Test internet speed?' : trial ? 'Test Apple direct speed?'
    : (t.folder ? 'Folder from ' : 'File from ') + t.peer;
  illustrate($('#receive .badge'), t.peer, state.peers.find(p => p.id === t.peer_id)?.kind);
  $('#trial-consent').hidden = !trial || internet;
  $('#internet-consent').hidden = !internet;
  const consent = internet ? 'internet-consent' : 'trial-consent';
  const others = t.group_size - 1;
  alertIn($('#group-consent'), others > 0
    ? 'While downloading, this device can share verified pieces with ' + (others === 1 ? 'one other recipient.' : 'up to ' + others + ' other recipients.')
    : '');
  receive.setAttribute('aria-describedby', 'sender offer-file' + (trial ? ' ' + consent : others > 0 ? ' group-consent' : ''));
  const route = routes.get(t.route);
  $('#sender').textContent = [trial ? t.peer : '', 'Device ID ' + shortId(t.peer_id), route].filter(Boolean).join(' · ');
  drawFile($('#offer-file'), t);
  const destination = $('#location').textContent.split(' › ').at(-1).replace(/^~\//, '');
  $('#offer-file .meta').textContent = internet
    ? '1 helper, then 8 helpers · 15 s each'
    : trial ? size(t.size) + ' per transfer · Up to ' + size(7 * t.size) + ' total'
    : size(t.size) + ' · Saves to ' + destination;
  $('#decision-error').hidden = true;
  $('#toast').hidden = true;
  receive.showModal();
}

function showTransfers() {
  for (const id of dismissed) {
    if (!state.transfers.some(t => t.id === id)) dismissed.delete(id);
  }
  const entries = state.transfers.filter(t => !dismissed.has(t.id));
  const files = entries.filter(receivedFile);
  $('#file-tools').hidden = !searching;
  $('footer').hidden = !browsing;
  const title = browsing ? 'Received' : 'Transfers';
  if ($('#files-title').textContent !== title) $('#files-title').textContent = title;

  $('#history').classList.toggle('library', browsing);
  const active = entries.filter(t => !terminal.has(t.phase));
  let history = entries.filter(t => terminal.has(t.phase));
  if (browsing) history = files;
  if (searching) {
    const query = search.value.trim().toLocaleLowerCase();
    if (query) history = history.filter(t =>
      [filename(t), t.peer, peerName(t)]
        .some(value => value?.toLocaleLowerCase().includes(query)));
    if (sort.value === 'name') history.sort((a, b) => collator.compare(filename(a), filename(b)));
    if (sort.value === 'size') history.sort((a, b) => b.size - a.size);
  }
  $('#live').hidden = browsing;

  $('#history').setAttribute('aria-label', browsing ? 'Received files' : 'Transfer history');
  const template = $('#transfer-template');
  updateList($('#live'), active, template, drawTransfer);
  updateList($('#history'), history, template, drawTransfer);
  if (openTray && !openTray.isConnected) openTray = null;
  if (gesture && !gesture.row.isConnected) gesture = null;
  const empty = searching && search.value.trim() ? 'No matching files'
    : browsing ? 'No received files' : 'No transfers yet';
  const blank = !history.length && (browsing || !active.length);
  $('.blank').hidden = !blank;
  if (blank && $('#no-files').textContent !== empty) $('#no-files').textContent = empty;

  review();
}

function showFiles(enabled) {
  if (!state) return;
  closeTray();
  browsing = enabled;
  $('#received').setAttribute('aria-pressed', browsing);
  $('#received').title = browsing ? 'All files' : 'Received files';
  if (!enabled && searching) toggleSearch(false);
  else showTransfers();
}

function toggleSearch(enabled) {
  searching = enabled;
  $('#find').setAttribute('aria-expanded', String(enabled));
  $('#find use').setAttribute('href', asset(enabled ? 'x' : 'search'));
  $('#find').title = enabled ? 'Close search' : 'Search files';
  $('#find').setAttribute('aria-label', $('#find').title);
  if (!enabled) search.value = '';
  showTransfers();
  if (enabled) search.focus();
}

$('#received').onclick = () => showFiles(!browsing);
$('#find').onclick = () => { if (state) toggleSearch(!searching); };
document.addEventListener('keydown', event => {
  if (!state || $('dialog[open]')) return;
  if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === 'f') {
    event.preventDefault();
    toggleSearch(true);
  }
  if (event.key !== 'Escape' || openTray) return;
  if (choice()) discard();
  else if (searching) {
    toggleSearch(false);
    $('#find').focus();
  }
});

search.oninput = sort.onchange = () => { if (state) showTransfers(); };

function fileFor(id) {
  return state?.transfers.find(t => t.id === id && receivedFile(t));
}

let directory;

function memberRow(entry) {
  const row = $('#member-template').content.firstElementChild.cloneNode(true);
  const {name, folder} = entry;
  drawItem(row, name, folder);
  const type = name.match(/\.([a-z0-9]{1,10})$/i)?.[1].toUpperCase();
  row.querySelector('.meta').textContent = folder ? 'Folder' : [type, size(entry.size)].filter(Boolean).join(' · ');
  row.querySelector('.browse').toggleAttribute('hidden', !folder);
  const share = row.querySelector('.share-member');
  share.hidden = folder || !state.can_share;
  share.title = 'Share ' + name;
  share.setAttribute('aria-label', share.title);
  if (folder) row.dataset.folder = '';
  return row;
}

async function browseFolder(t, path = '', returnTo) {
  const here = {id: t.id, path};
  directory = here;
  const parts = [filename(t), ...(path ? path.split('/') : [])];
  const parent = t.saved_as?.split(/[\\/]/).slice(0, -1);
  const location = !parent || !state.inbox || parent.join('/') === state.inbox.replaceAll('\\', '/')
    ? $('#location').textContent : parent.at(-1);
  const back = $('#back');
  back.hidden = !path;
  $('#delete-folder').hidden = Boolean(path);
  if (path) {
    back.title = 'Back to ' + parts.at(-2);
    back.setAttribute('aria-label', back.title);
  }
  $('.folder-bar .file-icon').hidden = Boolean(path);
  $('#folder-title').textContent = $('#folder-title').title = parts.pop();
  $('#folder-path bdi').textContent = $('#folder-path').title = [location, ...parts].filter(Boolean).join(' › ');
  $('#folder-error').hidden = $('#toast').hidden = true;
  members.replaceChildren();
  alertIn($('#folder-status'), 'Loading…');
  if (!folderBrowser.open) folderBrowser.showModal();
  else (path ? back : $('#close-folder')).focus();
  try {
    const entries = await invoke('list_folder', here);
    if (directory !== here || !folderBrowser.open) return;
    const items = entries.filter(({name}) => name && name !== '.' && name !== '..' && !/[\\/\0]/.test(name));
    items.sort((a, b) => Number(b.folder) - Number(a.folder) || collator.compare(a.name, b.name));
    const fragment = document.createDocumentFragment();
    let previous;
    for (const item of items) {
      const row = memberRow(item);
      if (item.name === returnTo) previous = row.querySelector('.open-member');
      fragment.append(row);
    }
    alertIn($('#folder-status'), items.length ? '' : 'This folder is empty.');
    members.append(fragment);
    members.scrollTop = 0;
    previous?.focus();
  } catch (error) {
    if (directory !== here) return;
    $('#folder-status').hidden = true;
    alertIn($('#folder-error'), String(error) || 'Couldn’t open this folder.');
  }
}

$('#back').onclick = () => {
  const t = fileFor(directory.id);
  const parts = directory.path.split('/');
  const name = parts.pop();
  if (t?.folder) browseFolder(t, parts.join('/'), name);
};
$('#delete-folder').onclick = () => {
  if (!folderBrowser.open || !directory || directory.path) return;
  const t = fileFor(directory.id);
  if (t?.folder) confirmDelete(t);
};
$('#close-folder').onclick = () => folderBrowser.close();
folderBrowser.onclose = () => {
  if (folderBrowser.open) return;
  directory = undefined;
  members.replaceChildren();
  if (state) review();
};
members.onclick = async event => {
  const button = event.target.closest('button');
  if (!button || button.disabled || !directory) return;
  const here = directory;
  const t = fileFor(here.id);
  if (!t?.folder) return;
  const row = button.closest('li');
  const name = row.querySelector('strong').textContent;
  const path = here.path ? here.path + '/' + name : name;
  if (row.hasAttribute('data-folder')) return browseFolder(t, path);
  button.disabled = true;
  $('#folder-error').hidden = true;
  try {
    await invoke(button.matches('.share-member') ? 'share_member' : 'open_member', {id: t.id, path});
  } catch (error) {
    if (directory === here) alertIn($('#folder-error'), String(error) || 'This file is unavailable.');
  } finally {
    button.disabled = false;
  }
};

function drawDevices() {
  const {peers, packing} = state;
  for (const id of recipients) {
    if (!peers.some(p => p.id === id) && !submitting) recipients.delete(id);
  }
  const pending = choice();
  $('#empty').hidden = peers.length > 0;
  $('#devices').hidden = !peers.length;
  $('#discovery').textContent = state.discovery ? 'Looking for devices' : 'Discovery unavailable';
  alertIn($('#guidance'), state.discovery ? '' : 'Allow local network access or add a device.');
  $('#compose').hidden = !pending;
  $('.device-heading h1').textContent = pending ? limit() === 1 ? 'Choose device' : 'Choose devices' : 'Devices';
  $('.device-heading nav').hidden = Boolean(pending && peers.length);
  if (!pending) delete $('#selection').dataset.preview;
  $('#pick-file').disabled = $('#pick-folder').disabled = picking || submitting || Boolean(pending);
  $('#pick-folder').hidden = !state.can_send_folder;
  if (pending) {
    const {names, error, folders} = pending;
    const card = $('#selection');
    const title = error || (names.length === 1 ? names[0] : names.length + ' items');
    const key = resendId != null ? 'resend-' + resendId : 'stage-' + pending.token;
    if (card.dataset.selection !== key || !card.dataset.preview) {
      card.dataset.selection = key;
      card.dataset.preview = 'none';
      card.querySelector('.file-icon img')?.remove();
      card.classList.toggle('folder', Boolean(folders));
      drawItem(card, title, Boolean(folders));
      if (!error && names.length === 1 && !folders) {
        if (resendId != null) card.dataset.id = resendId;
        preview(card, pending.token);
      }
    }
    const preparing = submitting && folders && packing?.includes([...recipients][0]);
    const meta = error ? '' : preparing ? 'Preparing folder…' : names.length > 1
      ? names.join(', ') : folders ? 'Folder' : size(pending.size);
    if (card.querySelector('.meta').textContent !== meta) alertIn(card.querySelector('.meta'), meta);
    card.querySelector('button').disabled = submitting;
    $('#cancel-packing').hidden = !preparing;
    const send = $('#send-group');
    send.disabled = submitting || !recipients.size || Boolean(error);
    const count = recipients.size;
    send.querySelector('span').hidden = !count;
    send.querySelector('span').textContent = count;
    send.setAttribute('aria-label', count ? 'Send to ' + count + (count === 1 ? ' device' : ' devices') : 'Select devices to send');
  }
  updateList($('#devices'), peers, $('#device-template'), drawDevice);
}

function focusSelection() {
  window.scrollTo(0,0);
  ($('#devices button:enabled') || $('#selection button')).focus({preventScroll:true});
}

function render(next) {
  const selectionChanged = state?.selection?.token !== next.selection?.token;
  const peersChanged = !state || selectionChanged || state.discovery !== next.discovery
    || JSON.stringify(state.packing) !== JSON.stringify(next.packing)
    || JSON.stringify(state.peers) !== JSON.stringify(next.peers);
  state = next;
  const clearResend = resendId != null && (!fileFor(resendId) || (selectionChanged && state.selection));
  if (clearResend) resendId = undefined;
  if (selectionChanged || clearResend) recipients.clear();
  if ($('#name').textContent !== state.name) $('#name').textContent = state.name;
  $('#identity').setAttribute('aria-label', 'Copy invite for ' + state.name);
  $('#identity').disabled = $('#add').disabled = false;
  $('#add').title = 'Add device · ' + state.name;
  $('#folder').hidden = !state.choose_folder;
  $('#downloads').hidden = !state.can_reveal || state.choose_folder;
  const folder = state.inbox?.split(/[\\/]/).pop();
  const destination = state.inbox_label || (state.choose_folder ? folder || 'Downloads' : 'Downloads/Parcel');
  $('#folder').title = 'Change download folder · ' + destination;
  $('#folder').setAttribute('aria-label', $('#folder').title);
  $('#downloads').title = 'Open ' + destination;
  $('#location').textContent = destination;
  $('#location').title = destination;
  $('#activity').hidden = false;
  if (peersChanged || clearResend) drawDevices();
  else state.peers.forEach((peer, i) => deviceProgress($('#devices').children[i], peer));
  showTransfers();
  if (selectionChanged && state.selection && !$('dialog[open]')) focusSelection();
}

let timer, reading = false, refresh = false;
async function poll() {
  clearTimeout(timer);
  if (reading) {
    refresh = true;
    return;
  }
  reading = true;
  try {
    const next = await invoke('snapshot');
    if (!refresh) render(next);
  } catch (error) {
    $('#identity').disabled = $('#add').disabled = $('#pick-file').disabled = $('#pick-folder').disabled = true;
    $('#devices').replaceChildren();
    $('#compose').hidden = true;
    $('#activity').hidden = true;
    $('#empty').hidden = false;
    $('#discovery').textContent = 'Parcel is unavailable';
    alertIn($('#guidance'), String(error));
    state = undefined;
  } finally {
    reading = false;
    const busy = state?.transfers.some(t => !terminal.has(t.phase) && t.phase !== 'paused');
    timer = setTimeout(poll, refresh ? 0 : busy ? 300 : 1000);
    refresh = false;
  }
}

async function run(button, command, args) {
  if (button.disabled) return;
  button.disabled = true;
  try {
    return await invoke(command, args) !== false;
  } catch (error) {
    notify(String(error));
  } finally {
    button.disabled = false;
    poll();
  }
}

const lastWarm = new WeakMap();
function warmDevice(tile) {
  if (!tile || !tauri || !state || tile.classList.contains('packing') || $('#devices').inert) return;
  const now = performance.now();
  if (now - (lastWarm.get(tile) ?? -Infinity) < 1500) return;
  lastWarm.set(tile, now);
  invoke('warm_peer', {peer: tile.dataset.id}).catch(() => {});
}

for (const type of ['pointerdown', 'focusin', 'dragenter']) {
  $('#devices').addEventListener(type, event => {
    if (type === 'pointerdown' && (event.button !== 0 || !event.isPrimary)) return;
    warmDevice(event.target.closest('.device'));
  });
}

$('#devices').addEventListener('click', async event => {
  const button = event.target.closest('.send-file');
  if (!button || !state || submitting || picking) return;
  const peer = button.closest('.device').dataset.id;
  if (!choice()) {
    if (state.packing?.includes(peer)) return run(button, 'cancel_packing', {peer});
    if (await run(button, 'pick_file', {peer})) showFiles(false);
    return;
  }
  if (!recipients.delete(peer)) {
    if (limit() === 1) recipients.clear();
    if (recipients.size >= limit()) return notify('Choose up to ' + limit() + ' devices');
    recipients.add(peer);
  }
  drawDevices();
});

async function stage(folder, dropped = false) {
  if (picking || submitting || !state || choice()) return;
  picking = true;
  drawDevices();
  try {
    await invoke(dropped ? 'stage_drop' : 'pick_for_group', dropped ? {} : {folder});
  } catch (error) {
    notify(String(error));
  } finally {
    picking = false;
    if (state) drawDevices();
    poll();
  }
}

$('#pick-file').onclick = () => stage(false);
$('#pick-folder').onclick = () => stage(true);
$('#cancel-packing').onclick = event => run(event.currentTarget, 'cancel_packing', {peer:[...recipients][0]});

async function discard() {
  if (!choice() || submitting) return;
  if (resendId != null) {
    resendId = undefined;
    recipients.clear();
    drawDevices();
  } else {
    const token = state.selection.token;
    if (!await run($('#selection button'), 'clear_selection', {token})) return;
    if (state?.selection?.token === token) {
      state.selection = null;
      recipients.clear();
      drawDevices();
    }
  }
  $('#pick-file').focus();
}

$('#selection button').onclick = discard;
$('#send-group').onclick = async () => {
  if (submitting || !recipients.size || !choice() || choice().error) return;
  const peers = [...recipients];
  const id = resendId;
  const selection = state.selection;
  submitting = true;
  drawDevices();
  try {
    if (id != null) await invoke('resend_file', {id, peers});
    else if (selection.names.length > 1) await invoke('share_selection', {token: selection.token, peer: peers[0]});
    else await invoke('send_selection', {token: selection.token, peers});
    if (id != null && resendId === id) resendId = undefined;
    if (selection && state?.selection?.token === selection.token) state.selection = null;
    recipients.clear();
    $('#toast').hidden = true;
    drawDevices();
    showFiles(false);
    if (!choice()) $('#files-title').focus({preventScroll:true});
  } catch (error) {
    notify(String(error));
  } finally {
    submitting = false;
    if (state) drawDevices();
    poll();
  }
};

function androidPackage(t) {
  return state.choose_folder && /\.(apk|xapk|apks|aab)$/i.test(filename(t));
}

function showFileActions(t, message = '') {
  if (t.folder || !fileFor(t.id) || $('dialog[open]')) return;
  fileActions.dataset.id = t.id;
  drawFile(fileActions, t);
  const extension = filename(t).match(/\.([a-z0-9]{1,10})$/i)?.[1].toUpperCase();
  $('#file-info').textContent = [extension, size(t.size), 'From ' + peerName(t)].filter(Boolean).join(' · ');
  alertIn($('#file-note'), androidPackage(t)
    ? 'Android apps can’t run on this device. You can still share the original file or save a copy.'
    : message);
  for (const command of ['share', 'export', 'move', 'reveal']) {
    fileActions.querySelector('[data-action="' + command + '_file"]').hidden = !state['can_' + command];
  }
  const seeding = fileActions.querySelector('[data-action="seed"]');
  seeding.hidden = !canSeed(t);
  seeding.querySelector('span').textContent = t.seeding ? 'Stop helping send' : 'Help send this file…';
  $('#toast').hidden = true;
  fileActions.showModal();
}

function sentFolder(t) {
  return t?.folder && !t.incoming && t.phase === 'complete';
}

function currentRemoval() {
  if (!pendingRemoval) return false;
  if (pendingRemoval.historyOnly) {
    return state?.transfers.some(t => t.id === pendingRemoval.id && sentFolder(t));
  }
  const t = fileFor(pendingRemoval.id);
  return t && t.saved_as === pendingRemoval.path && Boolean(t.folder) === pendingRemoval.folder;
}

function revokeRemoval(request) {
  if (request?.token) invoke('cancel_folder_delete', {id: request.id, token: request.token}).catch(() => {});
}

function itemSummary(item, t) {
  drawFile(item, t);
  item.querySelector('.meta').textContent = size(t.size);
  item.querySelector('img')?.remove();
  item.dataset.id = t.id;
  delete item.dataset.preview;
  if (!t.folder && receivedFile(t)) preview(item);
}

async function confirmDelete(t) {
  const historyOnly = sentFolder(t);
  if (removeFile.open || (!historyOnly && !fileFor(t.id))) return;
  const request = {id: t.id, path: t.saved_as, folder: Boolean(t.folder), historyOnly};
  pendingRemoval = request;
  removeFile.classList.toggle('history-only', Boolean(historyOnly));
  const action = historyOnly ? 'Remove transfer' : t.folder ? 'Delete folder' : 'Delete file';
  $('#delete-title').textContent = action + '?';
  $('#delete-message').textContent = historyOnly
    ? 'This removes the transfer from history. Both devices keep their copies.'
    : t.folder ? 'This permanently deletes the folder and everything inside it from this device.'
    : 'This permanently deletes the file from this device.';
  itemSummary($('#delete-item'), t);
  deleteButton.textContent = action;
  deleteButton.setAttribute('aria-label', action);
  deleteButton.disabled = request.folder && !historyOnly;
  $('#delete-error').hidden = $('#toast').hidden = true;
  removeFile.showModal();
  if (!request.folder || historyOnly) return;
  try {
    request.token = await invoke('prepare_folder_delete', {id: t.id});
    if (!removeFile.open || pendingRemoval !== request) return revokeRemoval(request);
    if (!request.token) throw new Error('Reopen the folder and try again.');
    deleteButton.disabled = false;
  } catch (error) {
    if (pendingRemoval === request) alertIn($('#delete-error'), String(error));
  }
}

$('#file-actions .close').onclick = () => fileActions.close();
fileActions.onclose = () => { if (state) review(); };
fileActions.addEventListener('click', async event => {
  const button = event.target.closest('button[data-action]');
  if (!button) return;
  const id = Number(fileActions.dataset.id);
  const t = fileFor(id);
  fileActions.close();
  if (!t) return;
  const action = button.dataset.action;
  if (action === 'resend') {
    if (choice()) return notify('Clear the current selection first');
    recipients.clear();
    resendId = id;
    drawDevices();
    focusSelection();
  } else if (action === 'info') {
    showInfo(t);
  } else if (action === 'delete') {
    confirmDelete(t);
  } else if (action === 'seed' && canSeed(t)) {
    if (t.seeding) return run(button, 'set_seeding', {id, enabled: false});
    seed.dataset.id = id;
    itemSummary($('#seed-file'), t);
    $('#seed-error').hidden = true;
    seed.showModal();
  } else if (await run(button, action, {id})) {
    if (action === 'move_file') notify('File moved');
    if (action === 'export_file') notify('Copy saved');
  }
});

const touchRows = matchMedia('(any-pointer: coarse), (max-width: 759px)');
const historyList = $('#history');
let openTray, gesture, suppressTap;
new ResizeObserver(() => {
  if (openTray) revealTray(openTray, true);
}).observe(historyList);

function revealTray(row, show) {
  const toggle = row.querySelector('.reveal-actions');
  toggle.setAttribute('aria-expanded', String(show));
  toggle.setAttribute('aria-label', (show ? 'Hide' : 'Show') + ' actions for ' + row.querySelector('strong').textContent);
  toggle.querySelector('use').setAttribute('href', asset(show ? 'x' : 'more'));
  row.style.setProperty('--offset', show ? -row.querySelector('.actions').offsetWidth + 'px' : '0px');
  row.classList.toggle('revealed', show);
  openTray = show ? row : null;
}

function closeTray(focus = false) {
  if (!openTray) return;
  const row = openTray;
  revealTray(row, false);
  if (focus) row.querySelector('.reveal-actions').focus({preventScroll: true});
}

touchRows.addEventListener('change', () => closeTray());
document.addEventListener('pointerdown', event => {
  suppressTap = null;
  if (openTray && !openTray.contains(event.target)) closeTray();
}, true);
document.addEventListener('focusin', event => {
  if (openTray && !openTray.contains(event.target)) closeTray();
});
document.addEventListener('keydown', event => {
  if (event.key === 'Escape' && openTray && !$('dialog[open]')) {
    event.preventDefault();
    closeTray(true);
  }
});

historyList.addEventListener('pointerdown', event => {
  const row = event.target.closest('.can-open');
  if (!row || !event.isPrimary || event.button || !touchRows.matches || event.target.closest('.actions')) return;
  gesture = {row, id: event.pointerId, x: event.clientX, y: event.clientY,
    width: row.querySelector('.actions').offsetWidth, wasOpen: row === openTray};
});
historyList.addEventListener('pointermove', event => {
  if (!gesture || event.pointerId !== gesture.id) return;
  const {row, x, y, width, wasOpen} = gesture;
  const dx = event.clientX - x;
  const dy = event.clientY - y;
  if (!gesture.dragging) {
    if (Math.max(Math.abs(dx), Math.abs(dy)) < 9) return;
    if (Math.abs(dx) < Math.abs(dy) * 1.35 || (!wasOpen && dx > 0)) {
      gesture = null;
      return;
    }
    row.setPointerCapture(event.pointerId);
    row.classList.add('swiping');
    gesture.dragging = true;
  }
  const drag = Math.max(-width, Math.min(0, (wasOpen ? -width : 0) + dx));
  row.style.setProperty('--offset', drag + 'px');
});

function endSwipe(event) {
  if (!gesture || event.pointerId !== gesture.id) return;
  const {row, x, width, wasOpen, dragging} = gesture;
  gesture = null;
  if (!dragging) return;
  row.classList.remove('swiping');
  const distance = (event.clientX - x) * (wasOpen ? 1 : -1);
  const changed = event.type === 'pointerup' && distance >= Math.min(46, width * .45);
  revealTray(row, changed ? !wasOpen : wasOpen);
  suppressTap = row;
}
historyList.addEventListener('pointerup', endSwipe);
historyList.addEventListener('pointercancel', endSwipe);
historyList.addEventListener('lostpointercapture', event => {
  if (event.target === gesture?.row) endSwipe(event);
});
historyList.addEventListener('click', event => {
  const row = event.target.closest('.can-open');
  if (!row || !touchRows.matches) return;
  if (suppressTap === row && event.detail) {
    suppressTap = null;
  } else if (event.target.closest('.reveal-actions')) {
    const t = fileFor(Number(row.dataset.id));
    if (t && !t.folder && row !== openTray) showFileActions(t);
    else revealTray(row, row !== openTray);
  } else if (row === openTray && !event.target.closest('.actions')) {
    closeTray();
  } else return;
  event.preventDefault();
  event.stopPropagation();
});

$('#transfers').addEventListener('click', async event => {
  const button = event.target.closest('button[data-action]');
  if (!button || !state) return;
  const id = Number(button.closest('article').dataset.id);
  const t = fileFor(id);
  closeTray(true);
  switch (button.dataset.action) {
    case 'info':
      showInfo(state.transfers.find(item => item.id === id));
      break;
    case 'share_file':
      if (t && !t.folder && state.can_share) await run(button, 'share_file', {id});
      break;
    case 'more':
      if (t) showFileActions(t);
      break;
    case 'open_file':
      if (!t) return;
      if (t.folder) return browseFolder(t);
      if (androidPackage(t)) return showFileActions(t);
      button.disabled = true;
      try {
        await invoke('open_file', {id});
      } catch (error) {
        showFileActions(t, String(error) || 'This device couldn’t open this file.');
      } finally {
        button.disabled = false;
        poll();
      }
      break;
    case 'delete':
      if (t) confirmDelete(t);
      break;
    case 'dismiss': {
      const entry = state.transfers.find(t => t.id === id);
      if (sentFolder(entry)) return confirmDelete(entry);
      dismissed.add(id);
      showTransfers();
      break;
    }
    case 'review':
      review();
      break;
    default:
      run(button, button.dataset.action, { id });
  }
});

function showInfo(t) {
  if (!t) return;
  const dialog = $('#transfer-info');
  dialog.querySelector('p').textContent = filename(t);
  const list = dialog.querySelector('dl');
  list.replaceChildren();
  const fields = [
    [t.incoming ? 'From' : 'To', peerName(t)], ['Size', size(t.size)],
    ['Connection', routes.get(t.route) || t.route], ['Time', elapsed(t.elapsed_ms)],
    ['Average speed', speed(t,t.bytes)], ['Helpers', t.virtual_helpers || t.workers],
    ['Sources', t.incoming && t.sources], ['From other recipients', t.helper_bytes && size(t.helper_bytes)],
    ['Saved in', t.saved_as?.split(/[\\/]/).slice(0,-1).join('/')]
  ];
  for (const [name, value] of fields) {
    if (!value) continue;
    const dt = document.createElement('dt');
    dt.textContent = name;
    const dd = document.createElement('dd');
    dd.textContent = value;
    list.append(dt, dd);
  }
  dialog.showModal();
}

$('#transfer-info .close').onclick = () => $('#transfer-info').close();
$('#transfer-info').onclose = () => { if (state) review(); };

$('#seed-cancel').onclick = () => seed.close();
seed.oncancel = event => { if (seedStart.disabled) event.preventDefault(); };
seed.onclose = () => { if (state) review(); };
seedStart.onclick = async () => {
  if (!seed.open || seedStart.disabled || !state) return;
  const id = Number(seed.dataset.id);
  $('#seed-cancel').disabled = seedStart.disabled = true;
  try {
    await invoke('set_seeding', {id, enabled: true});
    seed.close();
    notify('Sharing until you quit Parcel');
  } catch (error) {
    alertIn($('#seed-error'), String(error));
  } finally {
    $('#seed-cancel').disabled = seedStart.disabled = false;
    poll();
  }
};

$('#keep').onclick = () => removeFile.close();
removeFile.oncancel = event => { if (pendingRemoval?.busy) event.preventDefault(); };
removeFile.onclose = () => {
  if (removeFile.open) return;
  revokeRemoval(pendingRemoval);
  pendingRemoval = undefined;
  if (state) review();
};
deleteButton.onclick = async () => {
  const request = pendingRemoval;
  if (!removeFile.open || deleteButton.disabled || !currentRemoval() || request.busy) return;
  if (request.historyOnly) {
    removeFile.close();
    dismissed.add(request.id);
    showTransfers();
    notify('Transfer removed');
    return;
  }
  request.busy = true;
  $('#keep').disabled = deleteButton.disabled = true;
  try {
    if (request.folder) {
      await invoke('delete_folder', {id: request.id, token: request.token});
      request.token = undefined;
      if (folderBrowser.open && directory.id === request.id) folderBrowser.close();
    } else {
      await invoke('delete_received', {id: request.id});
    }
    removeFile.close();
    notify(request.folder ? 'Folder deleted' : 'File deleted');
  } catch (error) {
    alertIn($('#delete-error'), String(error));
  } finally {
    request.busy = false;
    $('#keep').disabled = false;
    deleteButton.disabled = request.folder;
    poll();
  }
};

async function decide(accept) {
  if (!receive.open || $('#accept').disabled) return;
  const id = activeOffer;
  $('#accept').disabled = $('#decline').disabled = true;
  try {
    await invoke('decide', { id, accept });
    if (accept) showFiles(false);
  } catch (error) {
    if (activeOffer === id) {
      alertIn($('#decision-error'), String(error));
      $('#accept').disabled = $('#decline').disabled = false;
    }
  } finally {
    poll();
  }
}
$('#accept').onclick = () => decide(true);
$('#decline').onclick = () => decide(false);
receive.oncancel = event => {
  event.preventDefault();
  decide(false);
};

function savedDevices() {
  const peers = state.peers.filter(p => p.saved);
  $('#saved').hidden = !peers.length;
  const list = $('#saved div');
  list.replaceChildren();
  for (const peer of peers) {
    const row = document.createElement('div');
    row.className = 'saved-row';
    const label = document.createElement('span');
    label.className = 'truncate';
    label.textContent = peer.name + ' · ' + shortId(peer.id);
    const forget = document.createElement('button');
    forget.title = 'Forget device';
    forget.append($('.close svg').cloneNode(true));
    forget.setAttribute('aria-label', 'Forget ' + label.textContent);
    forget.onclick = async () => {
      forget.disabled = true;
      try {
        await invoke('forget', { peer: peer.id });
        row.remove();
        $('#saved').hidden = !list.children.length;
        poll();
      } catch (error) {
        alertIn($('#add-error'), String(error));
        forget.disabled = false;
      }
    };
    row.append(label, forget);
    list.append(row);
  }
}

let inviteSession = 0, pairing;
async function myCode(session) {
  const qr = $('#qr');
  qr.hidden = $('#qr-error').hidden = true;
  try {
    const rows = await invoke('invite_qr');
    if (session !== inviteSession || !connect.open) return;
    const n = rows?.length;
    if (!n || n > 177 || !rows.every(row => row.length === n)) throw new Error();
    const scale = Math.max(3, Math.floor(640 / (n + 8)));
    qr.width = qr.height = (n + 8) * scale;
    const ctx = qr.getContext('2d');
    ctx.fillStyle = '#fff';
    ctx.fillRect(0, 0, qr.width, qr.height);
    ctx.fillStyle = '#000';
    rows.forEach((row, y) => row.forEach((dark, x) => {
      if (dark) ctx.fillRect((x + 4) * scale, (y + 4) * scale, scale, scale);
    }));
    qr.hidden = false;
  } catch {
    if (session === inviteSession) alertIn($('#qr-error'), 'QR unavailable. Copy the invite instead.');
  }
}

function pairingStep(confirm) {
  connect.classList.toggle('confirming', confirm);
  $('#pair-start').hidden = confirm;
  $('#pair-confirm').hidden = !confirm;
  $('#add-title').textContent = confirm ? 'Add device?' : 'Add device';
  if (confirm) connect.setAttribute('aria-describedby', 'peer-code');
  else connect.removeAttribute('aria-describedby');
  $('#add-error').hidden = true;
  if (confirm) {
    $('#saved').hidden = true;
    $('#pair-back').focus();
  } else {
    pairing = null;
    savedDevices();
  }
  connect.scrollTop = 0;
}

const nameForm = $('#name-form'), nameField = $('#device-name');
const nameHint = $('#name-hint').textContent;
function showDeviceName(name) {
  nameForm.hidden = true;
  $('#rename-device').hidden = false;
  $('#rename-device').setAttribute('aria-label', 'Edit device name, ' + name);
  $('#my-device').textContent = name;
}

function validateName() {
  const name = nameField.value.trim();
  const error = !name ? 'Enter a device name.'
    : new TextEncoder().encode(name).length > 96 ? 'Choose a shorter name.'
    : /[\p{Cc}\u2028-\u202e\u2066-\u2069]/u.test(name) ? 'Remove invisible control characters.' : '';
  $('#name-save').disabled = !!error || name === state?.name;
  nameField.setAttribute('aria-invalid', String(!!error));
  $('#name-hint').textContent = error || nameHint;
  $('#name-default').hidden = !state?.default_name || name === state.default_name;
}

$('#rename-device').onclick = () => {
  if (!state) return;
  $('#rename-device').hidden = true;
  nameForm.hidden = false;
  nameField.value = state.name;
  $('#name-default').textContent = 'Use ' + state.default_name;
  validateName();
  nameField.focus();
  nameField.select();
};
nameField.oninput = validateName;
$('#name-default').onclick = () => {
  nameField.value = state.default_name;
  validateName();
  nameField.focus();
};
$('#name-cancel').onclick = () => {
  showDeviceName(state.name);
  $('#rename-device').focus();
};
nameForm.onsubmit = async event => {
  event.preventDefault();
  if ($('#name-save').disabled || nameForm.inert) return;
  const session = inviteSession;
  nameForm.inert = true;
  try {
    const name = await invoke('rename_device', {name: nameField.value.trim()});
    await poll();
    if (session !== inviteSession || !connect.open) return;
    $('#own-code').hidden = true;
    $('#own-code').value = '';
    showDeviceName(name);
    $('#rename-device').focus();
    myCode(++inviteSession);
  } catch (error) {
    if (session === inviteSession) $('#name-hint').textContent = String(error);
  } finally {
    nameForm.inert = false;
  }
};

function openAdd() {
  if (!state || connect.open) return;
  $('#toast').hidden = $('#own-code').hidden = true;
  $('#pair-start').inert = false;
  invite.value = '';
  addButton.disabled = true;
  showDeviceName(state.name);
  $('#my-id').textContent = shortId(state.id);
  $('#saved').open = false;
  $('#scan').hidden = !state.can_scan_qr;
  $('#photo').hidden = !state.can_scan_qr || !state.mobile;
  pairingStep(false);
  connect.showModal();
  myCode(++inviteSession);
}

async function readInvite(source) {
  const panel = $('#pair-start');
  if (!connect.open || panel.inert || panel.hidden) return;
  const session = inviteSession;
  panel.inert = true;
  $('#add-error').hidden = true;
  try {
    const raw = source === 'paste' ? invite.value.trim()
      : source === 'files' ? await invoke('import_invite_qr')
      : await invoke('scan_invite_qr', {image: source === 'photos'});
    if (!raw || session !== inviteSession) return;
    const [id, name] = await invoke('preview_invite', {invite: raw});
    if (session !== inviteSession || !connect.open) return;
    pairing = {raw, name};
    illustrate($('#pair-confirm .badge'), name);
    $('#pair-confirm strong').textContent = name;
    $('#peer-code').textContent = 'Device ID  ' + shortId(id);
    $('#pair-add').setAttribute('aria-label', 'Add ' + name + ' ' + shortId(id));
    pairingStep(true);
  } catch (error) {
    if (session === inviteSession) {
      alertIn($('#add-error'), String(error));
      $('#add-error').scrollIntoView({block:'nearest'});
    }
  } finally {
    if (session === inviteSession) panel.inert = false;
  }
}

$('.brand').onclick = $('#privacy-link').onclick = () => $('#privacy').showModal();
$('#privacy .close').onclick = () => $('#privacy').close();
$('#privacy').onclose = () => { if (state) review(); };
$('#add').onclick = openAdd;
$('#folder').onclick = () => run($('#folder'), 'choose_folder', {});
$('#downloads').onclick = () => run($('#downloads'), 'open_downloads', {});
$('#connect .close').onclick = () => connect.close();
connect.oncancel = event => {
  if (!nameForm.hidden && !pairing) {
    event.preventDefault();
    if (!nameForm.inert) $('#name-cancel').click();
    return;
  }
  if ($('#pair-add').disabled || pairing) event.preventDefault();
  if (pairing && !$('#pair-add').disabled) pairingStep(false);
};
connect.onclose = () => {
  inviteSession++;
  pairing = null;
  $('#qr').width = 1;
  invite.value = $('#own-code').value = '';
  if (state) review();
};
$('#scan').onclick = () => readInvite('camera');
$('#photo').onclick = () => readInvite('photos');
$('#import').onclick = () => readInvite('files');
$('#pair-back').onclick = () => {
  pairingStep(false);
  $('#copy').focus();
};
invite.oninput = () => {
  addButton.disabled = !invite.value.trim();
  $('#add-error').hidden = true;
};
$('#add-form').onsubmit = event => {
  event.preventDefault();
  if (!addButton.disabled) readInvite('paste');
};
$('#pair-add').onclick = async () => {
  if (!pairing || $('#pair-add').disabled) return;
  const {raw, name} = pairing;
  const buttons = connect.querySelectorAll('.close, .pair button');
  buttons.forEach(b => { b.disabled = true; });
  try {
    await invoke('add_device', {invite: raw});
    connect.close();
    notify(name + ' added');
  } catch (error) {
    alertIn($('#add-error'), String(error));
  } finally {
    buttons.forEach(b => { b.disabled = false; });
    poll();
  }
};

let copiedTimer;
$('#identity').onclick = $('#copy').onclick = async event => {
  const icon = event.currentTarget.querySelector('use');
  const session = inviteSession;
  const fromDialog = event.currentTarget === $('#copy');
  const expired = () => session !== inviteSession || (fromDialog && !connect.open);
  try {
    await invoke('copy_invite');
    if (expired()) return;
    if (!connect.open) notify('Invite copied');
    icon.setAttribute('href', asset('check'));
    clearTimeout(copiedTimer);
    copiedTimer = setTimeout(() => {
      for (const use of document.querySelectorAll('#copy use, #identity use')) use.setAttribute('href', asset('copy'));
    }, 1800);
  } catch {
    if (!state || expired()) return;
    if (!connect.open) openAdd();
    const code = $('#own-code');
    code.value = state.invite;
    code.hidden = false;
    code.focus();
    code.select();
  }
};

function drag({ payload }) {
  const { type, position, paths } = payload;
  const tile = position && document.elementFromPoint(position.x / devicePixelRatio, position.y / devicePixelRatio)?.closest('.device');
  const hovering = type === 'enter' || type === 'over';
  const available = state && !choice() && !picking && !submitting && !$('dialog[open]');
  $('.devices-panel').classList.toggle('dropping', Boolean(hovering && available));
  if (!available) {
    dragTarget?.classList.remove('drag');
    dragTarget = null;
    return;
  }
  if (hovering && tile === dragTarget) return;
  dragTarget?.classList.remove('drag');
  if (hovering) {
    dragTarget = tile;
    tile?.classList.add('drag');
    warmDevice(tile);
    return;
  }
  dragTarget = null;
  if (type !== 'drop') return;
  if (paths.length !== 1) return notify('Drop one file or folder at a time.');
  if (!tile) return stage(false, true);
  if (state.packing?.includes(tile.dataset.id)) return;
  showFiles(false);
  run(tile.querySelector('.send-file'), 'send_drop', {peer: tile.dataset.id});
}

for (const layout of [narrow, wide]) {
  layout.addEventListener('change', () => { if (state) showTransfers(); });
}
if (tauri) {
  poll();
  document.addEventListener('visibilitychange', () => { if (!document.hidden) poll(); });
  tauri.webview?.getCurrentWebview().onDragDropEvent(drag).catch(() => {});

} else {
  $('#discovery').textContent = 'Open the Parcel app';
}
