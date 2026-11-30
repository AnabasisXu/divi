'use strict';

var PREVIEW_DEBUG = false;

var els = {};
var conn = null;
var rpc = null;
var rpc_list = null;

// Mount prefix, injected by the shell page. Every request URL is built from it,
// so the client never hardcodes where the app is mounted.
function mount(path) {
    var b = (typeof window !== 'undefined' && window.PREVIEW_MOUNT) || '';
    return b + path;
}

// Sidebar state: current query, loaded rows, paging base/order, selection.
var state = {
    dict: 0,
    dicts: [],
    query: '',
    items: [],
    hasMore: false,
    loading: false,
    selected: -1,
    base: 0,
    desc: false,
    // Alt-toggle regex headword search; state survives reloads.
    regex: false,
    // Total matches for the current query, or null while counting/not counting.
    hits: null,
    // Server message when the regex (or index) cannot be read.
    hitError: '',
    // Alt+V: moving the selection opens the entry instead of waiting for Enter.
    browse: false,
    // Sidebar source: the current dictionary, or -1 when Alt+M merges them all.
    listDict: 0,
    union: false,
    unionFailed: [],
    gen: 0,
    total: 0,
    anchors: [],
    anchor_count: 0,
    anchor_want: 0,
    pendingMove: 0,
    k_id: null,
    // Right-hand chat panel. messages are {role, text, tools, citations};
    // seq invalidates callbacks from a superseded or aborted request.
    ai: {
        open: false,
        messages: [],
        status: 'idle',
        ctrl: null,
        citations: [],
        seq: 0
    }
};

// Sidebar snapshot per dictionary id, restored when switching back.
var dictStates = {};

// Visited entries, for Alt+Left / Alt+Right.
var nav = { items: [], pos: -1 };  // 'history' is a read-only window property

// Dictionary picker: selected row index within the filtered list.
var dictPopSel = 0;

var DEFAULT_WIDTH = 260;
var MIN_WIDTH = 180;
var MAX_WIDTH = 520;

function log() {
    if (PREVIEW_DEBUG && typeof (console) !== 'undefined') {
        [].unshift.call(arguments, '[preview]:');
        console.log.apply(console, arguments);
    }
}

// impl ajax over websocket
function ajax_ws(path, callbacks) {
    if (!callbacks || typeof callbacks != 'object') throw 'TypeError callbacks';
    if (conn != null) conn.close(), conn = null;

    var ws_uri = (window.location.protocol == 'https:' && 'wss://' || 'ws://') + window.location.host + path;
    var socket = new WebSocket(ws_uri);
    conn = socket;

    // Requests issued before the handshake completes are queued, not dropped.
    var pending = [];
    function flush() {
        while (pending.length && socket.readyState === WebSocket.OPEN) {
            socket.send(pending.shift());
        }
    }

    socket.onopen = function (e) {
        flush();
        if (callbacks['onopen']) callbacks['onopen'](e);
    };
    socket.onclose = callbacks['onclose'] || function () { };

    socket.onmessage = function (e) {
        log('recv:', e.data);
        var resp;
        try { resp = JSON.parse(e.data); } catch (err) { return; }
        if (resp.id) {
            var callback = callbacks[resp.id];
            if (callback) {
                delete callbacks[resp.id];
                callback(resp.result, resp.error);
            }
        } else if (resp.event) {
            var handler = callbacks[resp.event];
            if (handler) handler(resp.params, resp);
        } else {
            log('sys_err:', resp.error);
        }
    };

    // Return function used for sending AJAX requests.
    return function (dictId, callback, method) {
        if (typeof callback != 'function') throw 'TypeError callback';
        if (typeof method != 'string') throw 'TypeError method';

        var id;
        do {
            id = Math.floor(Math.random() * 100000);
        } while (callbacks[id]);

        callbacks[id] = callback;
        var params = [].slice.call(arguments, 3);
        var msg = JSON.stringify({ id: id, method: method, dict: dictId, params: params });
        if (socket.readyState === WebSocket.OPEN) {
            socket.send(msg);
        } else if (socket.readyState === WebSocket.CONNECTING) {
            pending.push(msg);
        }
    };
}

function bind_ws() {
    var send = ajax_ws(mount('/api/v1/ws/'), {
        onopen: function () {
            load_initials();
            // The list may have been requested before the handshake finished;
            // it is queued, but a reconnect needs the buckets refreshed.
        },
        onclose: function () {
            log('disconnected.');
            setTimeout(bind_ws, 1000);
        },
        redirect: function (params, resp) {
            log('redirect:', params[0]);
            if (resp && resp.dict !== undefined && resp.dict !== state.dict) {
                switch_dict(resp.dict, true);
            }
            navigate(params[0], true);
        },
        reload: function (params, resp) {
            if (!resp || resp.dict === undefined || resp.dict !== state.dict) return;
            reload_entry();
        }
    });
    // The sidebar may merge every dictionary (-1) while the entry pane keeps
    // showing one of them, so each request names its own source.
    rpc = function (cb, method) {
        var args = [].slice.call(arguments);
        args.unshift(state.dict);
        return send.apply(null, args);
    };
    rpc_list = function (cb, method) {
        var args = [].slice.call(arguments);
        args.unshift(state.listDict);
        return send.apply(null, args);
    };
}

// A CSS/JS file next to the dictionary was saved. Coalesce the burst of events
// an editor save produces, then reload the entry with a cache-busting suffix so
// the stylesheet link picks up the new bytes.
var reloadTimer = null;
function reload_entry() {
    if (!state.k_id) return;
    clearTimeout(reloadTimer);
    reloadTimer = setTimeout(function () {
        if (!state.k_id) return;
        var url = mount('/api/d/' + state.dict + '/item/' + state.k_id) + '?t=' + Date.now();
        els.entry.setAttribute('src', url);
    }, 200);
}

// ------------------------------------------------------------------ results

function clear_list() {
    state.gen++;
    state.items = [];
    state.hasMore = false;
    state.loading = false;
    state.loadGen = -1;
    state.selected = -1;
    els.list.textContent = '';
}

function highlight(word) {
    var frag = document.createDocumentFragment();
    var q = state.query;
    if (!q) {
        frag.appendChild(document.createTextNode(word));
        return frag;
    }
    if (state.regex) {
        return highlight_regex(word, frag);
    }
    var lower = word.toLowerCase();
    var needle = q.toLowerCase();
    var at = 0;
    for (; ;) {
        var hit = lower.indexOf(needle, at);
        if (hit < 0 || !needle) break;
        if (hit > at) frag.appendChild(document.createTextNode(word.slice(at, hit)));
        var mark = document.createElement('mark');
        mark.textContent = word.slice(hit, hit + needle.length);
        frag.appendChild(mark);
        at = hit + needle.length;
    }
    frag.appendChild(document.createTextNode(word.slice(at)));
    return frag;
}

// The browser and the server use different regex engines; a pattern the server
// accepts may still throw here, in which case the row is shown unhighlighted.
function highlight_regex(word, frag) {
    var re;
    try { re = new RegExp(state.query, 'gi'); } catch (e) { re = null; }
    if (!re) {
        frag.appendChild(document.createTextNode(word));
        return frag;
    }
    var at = 0;
    var m;
    while ((m = re.exec(word)) !== null) {
        if (!m[0]) {  // zero-length match: step forward or loop forever
            re.lastIndex++;
            continue;
        }
        if (m.index > at) frag.appendChild(document.createTextNode(word.slice(at, m.index)));
        var mark = document.createElement('mark');
        mark.textContent = m[0];
        frag.appendChild(mark);
        at = m.index + m[0].length;
        if (at >= word.length) break;
    }
    frag.appendChild(document.createTextNode(word.slice(at)));
    return frag;
}

function word_row(item) {
    var row = document.createElement('div');
    row.className = 'word-row';
    row.dataset.id = item[1];
    // Union results carry [word, id, dict]; the badge names the dictionary and
    // the row remembers it so picking does not have to switch first.
    if (item[2] !== undefined) {
        row.dataset.dict = item[2];
        var tag = document.createElement('span');
        tag.className = 'word-dict';
        tag.textContent = dict_name(item[2]) || ('#' + item[2]);
        row.appendChild(tag);
    }
    row.appendChild(highlight(item[0]));
    return row;
}

function append_rows(items) {
    var frag = document.createDocumentFragment();
    items.forEach(function (item) {
        frag.appendChild(word_row(item));
    });
    els.list.appendChild(frag);
    state.items = state.items.concat(items);
}

// Dictionaries the union could not read; shown in the status bar so a silent
// hole in the merged list is not mistaken for "no hits".
function note_failed(failed) {
    state.unionFailed = failed && failed.length ? failed : [];
    if (state.union) update_status();
}

function load_at(offset, done) {
    if (state.loading || !rpc) { if (done) done(false); return; }
    state.loading = true;
    var gen = state.gen;
    state.loadGen = gen;
    var query = state.query;
    var desc = state.desc;
    var regex = state.regex;
    rpc_list(function (result, err) {
        if (gen !== state.gen) { // stale reply after a new search/jump
            // Only release the flag when no newer request owns it, otherwise
            // this late reply would unlock the list under the new search.
            if (state.loadGen === gen) state.loading = false;
            if (done) done(false);
            return;
        }
        state.loading = false;
        append_rows((result && result.items) || []);
        state.hasMore = !!(result && result.has_more);
        if (state.union && offset === 0) note_failed(result && result.failed);
        if (done) done(true);
        // Short page and no scrollbar: the scroll event can never fire.
        if (state.hasMore && els.list.scrollHeight <= els.list.clientHeight + 8) {
            load_more();
        }
        flush_pending();
    }, 'suggest_words', query, offset, desc, regex);
}

function load_more(done) {
    if (!state.hasMore || state.loading) { if (done) done(false); return; }
    load_at(state.base + state.items.length, done);
}

function prepend_rows(items) {
    var frag = document.createDocumentFragment();
    items.forEach(function (item) {
        frag.appendChild(word_row(item));
    });
    els.list.insertBefore(frag, els.list.firstChild);
    state.items = items.concat(state.items);
}

// Pull one page ending at the current base, so the list can grow upwards.
function load_prev(done) {
    if (state.loading || !rpc || state.base <= 0) { if (done) done(false, 0); return; }
    state.loading = true;
    var gen = state.gen;
    var start = state.base;
    var offset = Math.max(0, start - 20);
    var want = start - offset;
    var query = state.query;
    var desc = state.desc;
    var regex = state.regex;
    var old_height = els.list.scrollHeight;
    rpc_list(function (result) {
        if (gen !== state.gen) { if (done) done(false, 0); return; }
        state.loading = false;
        var items = ((result && result.items) || []).slice(0, want);
        if (!items.length) { if (done) done(false, 0); return; }
        prepend_rows(items);
        state.base = offset;
        state.selected = state.selected < 0 ? -1 : state.selected + items.length;
        var rows = els.list.children;
        for (var i = 0; i < rows.length; i++) {
            rows[i].classList.toggle('active', i === state.selected);
        }
        els.list.scrollTop += els.list.scrollHeight - old_height;
        if (done) done(true, items.length);
        flush_pending();
    }, 'suggest_words', query, offset, desc, regex);
}

function search(query) {
    state.query = query;
    state.base = 0;
    clear_list();
    request_count();
    load_at(0);
}

// The page scan stops after one page, so the total is a separate request. A
// generation counter drops replies for a query the user already replaced.
var countGen = 0;

function clear_hits() {
    countGen++;
    state.hits = null;
    state.hitError = '';
}

function request_count() {
    var gen = ++countGen;
    var q = state.query;
    state.hits = null;
    state.hitError = '';
    update_status();
    if (!q || !rpc) return;
    rpc_list(function (result, err) {
        if (gen !== countGen) return;
        if (err) {
            state.hitError = err;
        } else {
            state.hits = result && typeof result.hits === 'number' ? result.hits : 0;
        }
        update_status();
    }, 'count_words', q, state.regex);
}

function jump(offset) {
    els.query.value = '';
    state.query = '';
    clear_list();
    clear_hits();
    update_status();
    var gen = state.gen;
    rpc_list(function (result) {
        if (gen !== state.gen) return;
        state.base = (result && result.offset) || 0;
        els.list.scrollTop = 0;
        load_at(state.base);
    }, 'jump', offset, state.desc);
}

// ------------------------------------------------------------------ actions

function navigate(k_id, remember) {
    if (k_id === null || k_id === undefined) return;
    if (remember !== false) record_history(k_id);
    state.k_id = parseInt(k_id, 10);
    var url = mount('/api/d/' + state.dict + '/item/' + k_id);
    // Ignore the hot-reload cache-buster: re-picking the same entry should not
    // reload the iframe a second time.
    var current = (els.entry.getAttribute('src') || '').split('?')[0];
    if (current !== url) {
        els.entry.setAttribute('src', url);
    }
    mark_current(k_id, state.dict);
}

function mark_current(k_id, dictId) {
    var rows = els.list.children;
    var want = String(k_id);
    for (var i = 0; i < rows.length; i++) {
        if (rows[i].dataset.id !== want) continue;
        // Union rows must match the dictionary too, or the same id from another
        // dictionary would light up.
        if (rows[i].dataset.dict !== undefined &&
            parseInt(rows[i].dataset.dict, 10) !== dictId) continue;
        set_active(i);
        return;
    }
}

// Union rows can belong to any dictionary: adopt it for the entry pane and the
// title, but leave the merged list in place.
function adopt_dict(id) {
    if (!state.dicts.length || id === state.dict) return;
    state.dict = id;
    // The sidebar source must follow the newly adopted dictionary: otherwise
    // a later search lists the old dictionary's words while the status bar
    // names this one. A merged list stays merged.
    if (!state.union) state.listDict = id;
    try { localStorage.setItem('preview.dict', current_dict().name); } catch (e) { }
    render_dict_button();
    update_status();
}

function pick(k_id, dictId) {
    if (dictId !== undefined && dictId !== null) {
        var owner = parseInt(dictId, 10);
        if (!isNaN(owner)) adopt_dict(owner);
    }
    navigate(k_id, true);
    if (rpc) rpc(function () { }, 'redirect', parseInt(k_id, 10));
    els.query.focus();
}

function record_history(k_id) {
    var entry = { d: state.dict, k: parseInt(k_id, 10) };
    var top = nav.items[nav.pos];
    if (top && top.d === entry.d && top.k === entry.k) return;
    nav.items = nav.items.slice(0, nav.pos + 1);
    nav.items.push(entry);
    nav.pos = nav.items.length - 1;
}

function go_history(delta) {
    var pos = nav.pos + delta;
    if (pos < 0 || pos >= nav.items.length) return;
    nav.pos = pos;
    var entry = nav.items[pos];
    if (entry.d !== state.dict) {
        if (state.union) adopt_dict(entry.d); else switch_dict(entry.d, true);
    }
    navigate(entry.k, false);
}

function random_entry() {
    if (!rpc) return;
    rpc(function (result) {
        if (!result) return;
        els.query.value = result.word;
        search(result.word);
        navigate(result.k_id, true);
    }, 'random');
}

function set_active(index) {
    var rows = els.list.children;
    if (!rows.length) {
        state.selected = -1;
        return;
    }
    if (index < 0) index = 0;
    if (index > rows.length - 1) index = rows.length - 1;
    for (var i = 0; i < rows.length; i++) {
        rows[i].classList.toggle('active', i === index);
    }
    state.selected = index;
    rows[index].scrollIntoView({ block: 'nearest' });
}

function page_step() {
    var rows = els.list.children;
    var row = rows.length ? rows[0].offsetHeight : 21;
    return Math.max(5, Math.floor(els.list.clientHeight / (row || 21)));
}

function jump_to_offset(offset, select_last) {
    clear_list();
    state.base = Math.max(0, offset);
    els.list.scrollTop = 0;
    load_at(state.base, function (ok) {
        if (!ok || !els.list.children.length) return;
        move_select(select_last ? els.list.children.length - 1 : 0);
    });
}

function flush_pending() {
    if (state.loading || !state.pendingMove) return;
    var delta = state.pendingMove;
    state.pendingMove = 0;
    move_active(delta);
}

// Move the highlight; in browse mode the newly selected entry opens at once.
function move_select(index) {
    var before = state.selected;
    set_active(index);
    if (state.browse && state.selected !== before) pick_active();
}

function move_active(delta) {
    var rows = els.list.children;
    if (!rows.length) return;
    // Key repeat can outrun the network; queue the surplus instead of dropping it.
    if (state.loading) {
        state.pendingMove += delta;
        return;
    }
    // Plain navigation keeps the historical "first press steps past the top"
    // behaviour; browsing starts on the first row so one Down opens a hit.
    var from = state.selected < 0 ? (state.browse ? -1 : 0) : state.selected;
    var next = from + delta;
    if (next < 0) {
        // PgUp above the first loaded row: pull the page before it.
        if (state.base > 0) {
            load_prev(function (ok, added) {
                move_select(ok ? Math.max(0, from + added + delta) : 0);
            });
        } else {
            move_select(0);
        }
        return;
    }
    if (next > rows.length - 1) {
        // PgDn/End past the loaded rows: pull one more page, then keep moving.
        if (!state.hasMore) {
            move_select(rows.length - 1);
            return;
        }
        var overflow = next - (rows.length - 1);
        var at = rows.length;
        load_more(function (ok) {
            if (!ok) return;
            var grown = els.list.children.length;
            if (grown > at) move_select(Math.min(grown - 1, at - 1 + overflow));
        });
        return;
    }
    move_select(next);
    // Keep a page of history above the selection so PgUp never hits a wall.
    if (state.base > 0 && next <= 3) load_prev();
}

function pick_active() {
    var rows = els.list.children;
    if (!rows.length) return;
    var index = state.selected < 0 ? 0 : state.selected;
    pick(rows[index].dataset.id, rows[index].dataset.dict);
}

function dict_name(id) {
    for (var i = 0; i < state.dicts.length; i++) {
        if (state.dicts[i].id === id) return state.dicts[i].name;
    }
    return '';
}

function set_union(on) {
    on = !!on;
    if (on && state.dicts.length < 2) return;   // nothing to merge
    if (on === state.union) return;
    state.union = on;
    state.listDict = on ? -1 : state.dict;
    state.unionFailed = [];
    try { localStorage.setItem('preview.union', on ? '1' : '0'); } catch (e) { }
    if (on) {
        els.initials.textContent = '';
    }
    update_status();
    if (on) {
        search(els.query.value.trim());
        return;
    }
    // Leaving union: the sidebar was showing the merge, so re-read the entry's
    // dictionary (honouring the query) instead of leaving rows behind that the
    // status bar no longer describes.
    load_initials();
    search(els.query.value.trim());
}

function toggle_union() {
    set_union(!state.union);
}

function set_browse(on) {
    state.browse = !!on;
    try { localStorage.setItem('preview.browse', state.browse ? '1' : '0'); } catch (e) { }
    update_status();
}

function toggle_browse() {
    set_browse(!state.browse);
}

function render_regex_button() {
    els.regexBtn.classList.toggle('active', state.regex);
    els.regexBtn.title = state.regex
        ? '正则搜索：已开启，点击关闭（词头按正则表达式匹配）'
        : '正则搜索：点击开启（词头按正则表达式匹配）';
}

function set_regex(on) {
    state.regex = !!on;
    try { localStorage.setItem('preview.regex', state.regex ? '1' : '0'); } catch (e) { }
    render_regex_button();
    search(els.query.value.trim());
}

function toggle_regex() {
    set_regex(!state.regex);
}

// Export what the left column is currently listing: the active dictionary, or
// every dictionary when union search is on. The server answers with an
// attachment, so navigating to the URL does not leave the page.
function export_hits() {
    if (!state.dicts.length) return;
    var source = state.union ? 'union' : String(state.listDict);
    window.location.href = mount('/api/export?dict=' + encodeURIComponent(source) +
        '&q=' + encodeURIComponent(state.query) +
        '&regex=' + (state.regex ? '1' : '0') +
        '&desc=' + (state.desc ? '1' : '0'));
}

function set_order(desc) {
    state.desc = desc;
    try { localStorage.setItem('preview.desc', desc ? '1' : '0'); } catch (e) { }
    els.sortBtn.textContent = desc ? '↓' : '↑';
    els.sortBtn.title = desc ? '当前倒序，点击切正序' : '当前正序，点击切倒序';
    search(els.query.value.trim());
}

// ------------------------------------------------------------------ ai panel

// Independent chat column on the right. The sidebar keeps its own search and
// list; nothing here reads or writes state.query. The server is stateless, so
// the client owns history: at most AI_HISTORY messages are sent and kept.
var AI_HISTORY = 8;

// Client-owned chat log: many sessions plus the last inputs, one key.
var AILOG_KEY = 'prev.chat.log.v1';
var AI_SESSIONS_MAX = 30;
var AI_MESSAGES_MAX = 40;
var AI_INPUTS_MAX = 100;
var aiSaveTimer = null;
// ↑/↓ recall: index into log.inputs, -1 while the unsent draft is edited.
var aiRecall = -1;
var aiDraft = null;
var AI_WIDTH_DEFAULT = 380;
var AI_WIDTH_MIN = 320;
var AI_WIDTH_MAX = 560;

// Nodes of the assistant message currently receiving stream events.
var aiRefs = null;

var AI_TOOL_LABEL = {
    list_dictionaries: '词典列表',
    search_words: '搜索词头',
    search_entries: '筛选词条',
    get_entry: '读取词条',
    lookup_word: '查词'
};

function ai_running() {
    var s = state.ai.status;
    return s === 'thinking' || s === 'tools' || s === 'streaming';
}

function ai_paint_state() {
    var text = '';
    if (state.ai.status === 'thinking') text = '正在思考…';
    else if (state.ai.status === 'tools') text = '正在查词典…';
    else if (state.ai.status === 'streaming') text = '正在回答…（Esc 停止）';
    else if (state.ai.status === 'stopped') text = '已停止';
    else if (state.ai.status === 'error') text = '出错了';
    els.aiState.textContent = text;
    els.aiState.hidden = !text;
    els.aiStop.hidden = !ai_running();
}

function ai_set_status(status) {
    state.ai.status = status;
    ai_paint_state();
}

// Abort first, then bump seq: late callbacks from the old stream compare
// against the new value and drop out.
function ai_abort() {
    if (state.ai.ctrl) {
        try { state.ai.ctrl.abort(); } catch (e) { }
        state.ai.ctrl = null;
    }
    state.ai.seq++;
    return state.ai.seq;
}

function ai_stop() {
    if (!ai_running()) return;
    ai_abort();
    ai_set_status('stopped');
    if (aiRefs) ai_note(aiRefs.msg, '已停止', '');
    ai_save();
    ai_scroll(false);
}

function ai_scroll(force) {
    var log = els.aiLog;
    var near = log.scrollHeight - log.scrollTop - log.clientHeight < 40;
    if (force || near) log.scrollTop = log.scrollHeight;
}

function ai_note(parent, text, cls) {
    var row = document.createElement('div');
    row.className = cls ? 'ai-hint ' + cls : 'ai-hint';
    row.textContent = text;     // model text is never HTML
    parent.appendChild(row);
    return row;
}

function ai_remove_empty() {
    var box = document.getElementById('ai-empty');
    if (box && box.parentNode) box.parentNode.removeChild(box);
}

function ai_suggestion(text) {
    var btn = document.createElement('button');
    btn.type = 'button';
    btn.className = 'ai-sug';
    btn.textContent = text;
    btn.addEventListener('click', function () {
        els.aiInput.value = text;
        els.aiInput.focus();
        ai_autosize();
    });
    return btn;
}

function ai_render_empty() {
    ai_remove_empty();
    var box = document.createElement('div');
    box.id = 'ai-empty';
    var lead = document.createElement('div');
    lead.textContent = '问词义、用法，或让 AI 查当前词典。';
    box.appendChild(lead);
    var sugs = document.createElement('div');
    sugs.className = 'ai-sugs';
    ['Dutch oven 是什么意思？',
        '这个词在词典里怎么解释？',
        '给我两个近义词和例句。'].forEach(function (text) {
            sugs.appendChild(ai_suggestion(text));
        });
    box.appendChild(sugs);
    els.aiLog.appendChild(box);
}

// Append a message object. For the assistant the child nodes are kept in
// aiRefs so later events grow the same bubble instead of adding new rows.
function ai_append_message(msg) {
    ai_remove_empty();
    var el = document.createElement('div');
    el.className = 'ai-msg ' + msg.role;
    if (msg.role === 'user') {
        el.textContent = msg.text;
        els.aiLog.appendChild(el);
        ai_scroll(true);
        return el;
    }
    var tools = document.createElement('div');
    tools.className = 'ai-tools';
    var text = document.createElement('div');
    text.className = 'ai-text';
    var cites = document.createElement('div');
    cites.className = 'ai-cites';
    el.appendChild(tools);
    el.appendChild(text);
    el.appendChild(cites);
    els.aiLog.appendChild(el);
    var node = document.createTextNode('');
    text.appendChild(node);
    aiRefs = { msg: el, toolsEl: tools, textEl: text, citesEl: cites, textNode: node };
    ai_scroll(true);
    return el;
}

function ai_tool_text(payload) {
    var label = AI_TOOL_LABEL[payload.name] || payload.name || '工具';
    if (payload.summary) return label + ' · ' + payload.summary;
    var args = payload.args && typeof payload.args === 'object' ? payload.args : {};
    var bits = [];
    if (args.query !== undefined) bits.push(String(args.query));
    if (args.word !== undefined) bits.push(String(args.word));
    if (args.k_id !== undefined) bits.push('#' + args.k_id);
    return label + (bits.length ? ' · ' + bits.join(' · ') : '');
}

function ai_append_tool(payload) {
    if (!aiRefs) return;
    var row = document.createElement('div');
    row.className = payload.status === 'error' ? 'ai-tool err' : 'ai-tool';
    row.dataset.name = payload.name || '';
    row.dataset.status = payload.status || 'ok';
    var text = ai_tool_text(payload);
    row.textContent = text;
    row.title = text;
    aiRefs.toolsEl.appendChild(row);
    var m = state.ai.messages[state.ai.messages.length - 1];
    if (m && m.role === 'assistant') {
        m.tools.push({ name: payload.name || '', status: payload.status || 'ok', text: text });
    }
    ai_save();
    ai_scroll(false);
}

function ai_cite_seen(cites, c) {
    for (var i = 0; i < cites.length; i++) {
        if (cites[i].dict === c.dict && cites[i].k_id === c.k_id) return true;
    }
    return false;
}

function ai_append_citation(payload) {
    if (!aiRefs) return;
    if (typeof payload.dict !== 'number' || typeof payload.k_id !== 'number') return;
    var c = {
        dict: payload.dict,
        k_id: payload.k_id,
        word: typeof payload.word === 'string' ? payload.word : '',
        name: typeof payload.name === 'string' ? payload.name : ''
    };
    var m = state.ai.messages[state.ai.messages.length - 1];
    if (m && m.role === 'assistant') {
        if (ai_cite_seen(m.citations, c)) return;
        m.citations.push(c);
    }
    if (!ai_cite_seen(state.ai.citations, c)) state.ai.citations.push(c);
    aiRefs.citesEl.appendChild(ai_cite_chip(c));
    ai_save();
    ai_scroll(false);
}

function ai_http_message(status) {
    if (status === 503) return 'AI 未配置：需设置 PREV_AI_URL 与 PREV_AI_MODEL';
    if (status === 400) return '请求内容不合法';
    if (status === 502) return 'provider 连不上，稍后重试';
    if (status === 429) return '并发已满，稍后再试';
    return '请求失败（HTTP ' + status + '）';
}

function ai_open(focus) {
    state.ai.open = true;
    document.body.classList.add('ai-open');
    els.aiBtn.setAttribute('aria-expanded', 'true');
    if (!els.aiLog.children.length) ai_render_empty();
    if (focus !== false) els.aiInput.focus();
}

function ai_close() {
    state.ai.open = false;
    document.body.classList.remove('ai-open');
    els.aiBtn.setAttribute('aria-expanded', 'false');
    // The overlay lives inside the panel; hide it so reopening starts on the log.
    els.aiHistory.hidden = true;
    els.query.focus();
}

function ai_toggle() {
    if (state.ai.open) ai_close(); else ai_open(true);
}

function ai_reset() {
    ai_abort();
    state.ai.messages = [];
    state.ai.citations = [];
    aiRefs = null;
    els.aiLog.textContent = '';
    els.aiInput.value = '';
    aiRecall = -1;
    aiDraft = null;
    ai_autosize();
    ai_set_status('idle');
    ai_render_empty();
}

// A new chat only detaches the panel from the stored session: the log keeps
// every past conversation and is the only thing the history list reads.
function ai_new_chat() {
    ai_abort();
    ai_save_now();      // flush the tail of the conversation being left
    ai_reset();
    var log = ailog_load();
    log.active = '';
    ailog_save(log);
    ai_open(true);
}

// ---------------------------------------------------------------- chat log

// One message as the log stores it: role, text, tool rows and citations. DOM
// nodes, AbortControllers and other live state never go in.
function ai_plain_message(m) {
    if (m && m.role === 'user') {
        return { role: 'user', text: typeof m.text === 'string' ? m.text : '' };
    }
    var tools = m && Array.isArray(m.tools) ? m.tools : [];
    var cites = m && Array.isArray(m.citations) ? m.citations : [];
    return {
        role: 'assistant',
        text: m && typeof m.text === 'string' ? m.text : '',
        tools: tools.map(function (t) {
            return { name: t.name || '', status: t.status || 'ok', text: t.text || '' };
        }),
        citations: cites.map(function (c) {
            return { dict: c.dict, k_id: c.k_id, word: c.word || '', name: c.name || '' };
        })
    };
}

function ai_log_messages() {
    return state.ai.messages.slice(-AI_MESSAGES_MAX).map(ai_plain_message);
}

// Read fresh every time: nothing caches the log, so another tab's write is
// never silently overwritten by a stale copy.
function ailog_load() {
    var log = { v: 1, active: '', sessions: [], inputs: [] };
    try {
        var raw = localStorage.getItem(AILOG_KEY);
        if (!raw) return log;
        var obj = JSON.parse(raw);
        if (!obj || typeof obj !== 'object') return log;
        if (Array.isArray(obj.sessions)) {
            log.sessions = obj.sessions.filter(function (s) {
                return s && typeof s.id === 'string' && Array.isArray(s.messages);
            }).map(function (s) {
                return {
                    id: s.id,
                    at: typeof s.at === 'number' ? s.at : 0,
                    messages: s.messages.filter(function (m) {
                        return m && (m.role === 'user' || m.role === 'assistant');
                    }).slice(-AI_MESSAGES_MAX)
                };
            });
        }
        if (typeof obj.active === 'string') log.active = obj.active;
        if (Array.isArray(obj.inputs)) {
            log.inputs = obj.inputs.filter(function (t) {
                return typeof t === 'string' && t;
            });
        }
    } catch (e) {
        return { v: 1, active: '', sessions: [], inputs: [] };
    }
    return log;
}

function ailog_save(log) {
    try { localStorage.setItem(AILOG_KEY, JSON.stringify(log)); } catch (e) { }
}

// The session the panel is attached to, created on demand. Read-only callers
// go through ailog_load so nothing is written behind their back.
function ailog_session() {
    var log = ailog_load();
    var s = null;
    for (var i = 0; i < log.sessions.length; i++) {
        if (log.sessions[i].id === log.active) { s = log.sessions[i]; break; }
    }
    if (s) return s;
    s = { id: 'c-' + Date.now(), at: Date.now(), messages: [] };
    log.sessions.push(s);
    log.active = s.id;
    ailog_save(log);
    return s;
}

// Mirror the panel into the active session. `at` moves on every write so the
// most recent conversation is the one restored on reload.
function ailog_commit() {
    var log = ailog_load();
    var s = null;
    var i;
    for (i = 0; i < log.sessions.length; i++) {
        if (log.sessions[i].id === log.active) { s = log.sessions[i]; break; }
    }
    var msgs = ai_log_messages();
    // An empty panel has nothing to flush. Committing anyway would bump `at`
    // (the beforeunload flush does exactly that) and make a session the panel
    // never showed look brand new.
    if (!msgs.length) return;
    if (!s) {
        s = { id: 'c-' + Date.now(), at: Date.now(), messages: [] };
        log.sessions.push(s);
    }
    log.active = s.id;
    s.messages = msgs.slice(-AI_MESSAGES_MAX);
    s.at = Date.now();

    var last = '';
    for (i = msgs.length - 1; i >= 0; i--) {
        if (msgs[i].role === 'user') { last = msgs[i].text; break; }
    }
    if (last && last.trim() && log.inputs[log.inputs.length - 1] !== last) {
        log.inputs.push(last);
    }
    if (log.inputs.length > AI_INPUTS_MAX) log.inputs = log.inputs.slice(-AI_INPUTS_MAX);
    if (log.sessions.length > AI_SESSIONS_MAX) {
        log.sessions.sort(function (a, b) { return a.at - b.at; });
        log.sessions = log.sessions.slice(-AI_SESSIONS_MAX);
    }
    ailog_save(log);
}

function ailog_title(session) {
    var msgs = session && Array.isArray(session.messages) ? session.messages : [];
    for (var i = 0; i < msgs.length; i++) {
        var m = msgs[i];
        if (m && m.role === 'user' && typeof m.text === 'string' && m.text.trim()) {
            return m.text.replace(/\s+/g, ' ').trim().slice(0, 40);
        }
    }
    return '（空对话）';
}

function ai_save_now() {
    clearTimeout(aiSaveTimer);
    ailog_commit();
}

// Streaming writes one delta at a time; coalesce localStorage writes.
function ai_save() {
    clearTimeout(aiSaveTimer);
    aiSaveTimer = setTimeout(ailog_commit, 300);
}

function ai_cite_chip(c) {
    var chip = document.createElement('button');
    chip.type = 'button';
    chip.className = 'ai-cite';
    chip.dataset.dict = c.dict;
    chip.dataset.kId = c.k_id;
    chip.dataset.word = c.word || '';
    chip.textContent = c.word || ('#' + c.k_id);
    chip.title = (c.name ? c.name + ' · ' : '') + chip.textContent;
    chip.addEventListener('click', function () {
        pick(c.k_id, c.dict);   // opens the entry in the middle pane
        els.aiInput.focus();
    });
    return chip;
}

function ai_restore_message(m) {
    if (!m || (m.role !== 'user' && m.role !== 'assistant')) return;
    ai_remove_empty();
    var el = document.createElement('div');
    el.className = 'ai-msg ' + m.role;
    if (m.role === 'user') {
        el.textContent = typeof m.text === 'string' ? m.text : '';
        els.aiLog.appendChild(el);
        return;
    }
    var tools = document.createElement('div');
    tools.className = 'ai-tools';
    var text = document.createElement('div');
    text.className = 'ai-text';
    text.textContent = typeof m.text === 'string' ? m.text : '';
    var cites = document.createElement('div');
    cites.className = 'ai-cites';
    var toolList = Array.isArray(m.tools) ? m.tools : [];
    var citeList = Array.isArray(m.citations) ? m.citations : [];
    toolList.forEach(function (t) {
        if (!t || typeof t.text !== 'string') return;
        var row = document.createElement('div');
        row.className = t.status === 'error' ? 'ai-tool err' : 'ai-tool';
        row.dataset.name = t.name || '';
        row.dataset.status = t.status || 'ok';
        row.textContent = t.text;
        row.title = t.text;
        tools.appendChild(row);
    });
    citeList.forEach(function (c) {
        if (!c || typeof c.dict !== 'number' || typeof c.k_id !== 'number') return;
        var copy = { dict: c.dict, k_id: c.k_id, word: c.word || '', name: c.name || '' };
        cites.appendChild(ai_cite_chip(copy));
        if (!ai_cite_seen(state.ai.citations, copy)) state.ai.citations.push(copy);
    });
    el.appendChild(tools);
    el.appendChild(text);
    el.appendChild(cites);
    els.aiLog.appendChild(el);
}

// Reopen the most recently used session; an empty log renders the empty state.
function ai_restore() {
    ai_abort();
    state.ai.messages = [];
    state.ai.citations = [];
    aiRefs = null;
    els.aiLog.textContent = '';
    aiRecall = -1;
    aiDraft = null;
    var log = ailog_load();
    var s = null;
    for (var i = 0; i < log.sessions.length; i++) {
        if (!s || log.sessions[i].at > s.at) s = log.sessions[i];
    }
    if (s) {
        log.active = s.id;
        s.messages.slice(-AI_MESSAGES_MAX).forEach(function (m) {
            var copy = ai_plain_message(m);
            ai_restore_message(copy);
            state.ai.messages.push(copy);
        });
        ailog_save(log);
    }
    if (!state.ai.messages.length) ai_render_empty();
    ai_set_status('idle');
    ai_scroll(true);
}

function ai_autosize() {
    els.aiInput.style.height = 'auto';
    els.aiInput.style.height =
        Math.min(140, Math.max(54, els.aiInput.scrollHeight + 2)) + 'px';
}

// ------------------------------------------------------------ chat history

function ai_history_date(at) {
    var d = new Date(at || 0);
    function pad(n) { return n < 10 ? '0' + n : String(n); }
    return pad(d.getMonth() + 1) + '-' + pad(d.getDate()) + ' ' +
        pad(d.getHours()) + ':' + pad(d.getMinutes());
}

function ai_history_open() {
    els.aiHistory.hidden = false;
    ai_history_render();
    els.aiHistoryClose.focus();
}

function ai_history_close() {
    els.aiHistory.hidden = true;
    els.aiInput.focus();
}

// Rebuilt from the log on every open: it is the only source of truth, so a
// delete or a new turn never leaves a stale row behind.
function ai_history_render() {
    var log = ailog_load();
    var list = els.aiHistoryList;
    list.textContent = '';
    var rows = log.sessions.slice().sort(function (a, b) { return b.at - a.at; });
    if (!rows.length) {
        var empty = document.createElement('div');
        empty.className = 'ai-hist-empty';
        empty.textContent = '还没有对话记录';
        list.appendChild(empty);
        return;
    }
    rows.forEach(function (s) {
        var row = document.createElement('div');
        row.className = 'ai-hist-row';
        if (s.id === log.active) row.setAttribute('aria-current', 'true');
        var open = document.createElement('button');
        open.type = 'button';
        open.className = 'ai-hist-open';
        var title = document.createElement('span');
        title.className = 'ai-hist-title';
        title.textContent = ailog_title(s);
        var meta = document.createElement('span');
        meta.className = 'ai-hist-meta';
        meta.textContent = ai_history_date(s.at) + ' · ' + s.messages.length + ' 条';
        open.appendChild(title);
        open.appendChild(meta);
        open.addEventListener('click', function () { ai_history_pick(s.id); });
        var del = document.createElement('button');
        del.type = 'button';
        del.className = 'ai-hist-del';
        del.textContent = '×';
        del.title = '删除这条对话';
        del.setAttribute('aria-label', '删除这条对话');
        del.addEventListener('click', function (e) {
            e.stopPropagation();
            ai_history_remove(s.id);
        });
        row.appendChild(open);
        row.appendChild(del);
        list.appendChild(row);
    });
}

function ai_history_pick(id) {
    clearTimeout(aiSaveTimer);
    ailog_commit();     // keep the tail of the conversation being left
    var log = ailog_load();
    var s = null;
    for (var i = 0; i < log.sessions.length; i++) {
        if (log.sessions[i].id === id) { s = log.sessions[i]; break; }
    }
    if (!s) {
        ai_history_render();
        return;
    }
    ai_abort();
    state.ai.messages = [];
    state.ai.citations = [];
    aiRefs = null;
    els.aiLog.textContent = '';
    els.aiInput.value = '';
    aiRecall = -1;
    aiDraft = null;
    ai_autosize();
    s.messages.slice(-AI_MESSAGES_MAX).forEach(function (m) {
        var copy = ai_plain_message(m);
        ai_restore_message(copy);
        state.ai.messages.push(copy);
    });
    log.active = s.id;
    ailog_save(log);
    if (!state.ai.messages.length) ai_render_empty();
    ai_set_status('idle');
    ai_history_close();
    ai_scroll(true);
}

function ai_history_remove(id) {
    clearTimeout(aiSaveTimer);   // a queued delta write must not resurrect it
    ailog_commit();              // but the running conversation keeps its tail
    var log = ailog_load();
    var active = log.active;
    log.sessions = log.sessions.filter(function (s) { return s.id !== id; });
    if (active === id) log.active = '';
    ailog_save(log);
    if (active === id) ai_reset();
    ai_history_render();
}

function ai_history_clear() {
    if (!confirm('清空全部对话历史和输入记录？')) return;
    clearTimeout(aiSaveTimer);
    ailog_save({ v: 1, active: '', sessions: [], inputs: [] });
    ai_reset();
    ai_history_render();
}

// ------------------------------------------------------------ input recall

function ai_caret_end() {
    var n = els.aiInput.value.length;
    try { els.aiInput.setSelectionRange(n, n); } catch (e) { }
}

// ↑/↓ walk the stored inputs. aiRecall -1 means the draft is being edited;
// the draft comes back once the caret walks past the newest entry.
function ai_recall_move(delta) {
    var inputs = ailog_load().inputs;
    if (!inputs.length) return false;
    if (aiRecall < 0) {
        if (delta > 0) return false;
        aiDraft = els.aiInput.value;
        aiRecall = inputs.length - 1;
    } else {
        aiRecall += delta;
        if (aiRecall >= inputs.length) {
            els.aiInput.value = aiDraft == null ? '' : aiDraft;
            aiRecall = -1;
            aiDraft = null;
            ai_caret_end();
            ai_autosize();
            return true;
        }
        if (aiRecall < 0) aiRecall = 0;
    }
    els.aiInput.value = inputs[aiRecall];
    ai_caret_end();
    ai_autosize();
    return true;
}

// Drain every complete event block from the buffer and keep the partial tail.
function ai_feed(buf, seq) {
    for (; ;) {
        var at = buf.search(/\r?\n\r?\n/);
        if (at < 0) return buf;
        var block = buf.slice(0, at);
        var gap = buf.slice(at).match(/^\r?\n\r?\n/);
        buf = buf.slice(at + (gap ? gap[0].length : 2));
        ai_block(block, seq);
    }
}

function ai_block(block, seq) {
    if (seq !== state.ai.seq) return;
    var event = 'message';
    var data = [];
    block.split(/\r?\n/).forEach(function (line) {
        if (!line || line.charAt(0) === ':') return;   // comment / keep-alive
        var colon = line.indexOf(':');
        var field = colon < 0 ? line : line.slice(0, colon);
        var value = colon < 0 ? '' : line.slice(colon + 1);
        if (value.charAt(0) === ' ') value = value.slice(1);
        if (field === 'event') event = value;
        else if (field === 'data') data.push(value);
    });
    if (!data.length) return;
    var payload;
    // A half-written data line is junk, not a reason to drop the stream.
    try { payload = JSON.parse(data.join('\n')); } catch (e) { return; }
    if (!payload || typeof payload !== 'object') return;

    if (event === 'status') {
        // Advisory only: the client never relies on its order.
        if (payload.phase === 'thinking') ai_set_status('thinking');
        else if (payload.phase === 'tools' || payload.phase === 'tool') ai_set_status('tools');
        return;
    }
    if (event === 'tool') {
        ai_append_tool(payload);
        if (state.ai.status === 'thinking') ai_set_status('tools');
        return;
    }
    if (event === 'delta') {
        if (typeof payload.text !== 'string' || !payload.text || !aiRefs) return;
        aiRefs.textNode.appendData(payload.text);
        var m = state.ai.messages[state.ai.messages.length - 1];
        if (m && m.role === 'assistant') m.text += payload.text;
        if (state.ai.status !== 'streaming') ai_set_status('streaming');
        ai_save();
        ai_scroll(false);
        return;
    }
    if (event === 'citation') {
        ai_append_citation(payload);
        return;
    }
    if (event === 'done') {
        ai_finish(seq);
        return;
    }
    if (event === 'error') {
        // Keep the text and citations that already arrived.
        ai_fail(seq, payload.message ? '回答中断：' + payload.message : '回答中断');
    }
}

function ai_finish(seq) {
    if (seq !== state.ai.seq) return;
    state.ai.ctrl = null;
    if (ai_running()) ai_set_status('done');
    if (aiRefs && !aiRefs.textNode.data && !aiRefs.toolsEl.children.length) {
        ai_note(aiRefs.msg, '没有返回内容', '');
    }
    ai_save();
    ai_scroll(false);
}

function ai_fail(seq, message) {
    if (seq !== state.ai.seq) return;
    state.ai.ctrl = null;
    ai_set_status('error');
    if (aiRefs) ai_note(aiRefs.msg, message, 'err');
    ai_save();
    ai_scroll(false);
}

function ai_stream(resp, seq) {
    if (!resp.body || !resp.body.getReader) {
        // No streaming body: the whole reply is still a valid event stream.
        return resp.text().then(function (text) {
            if (seq !== state.ai.seq) return;
            var rest = ai_feed(text, seq);
            if (rest.trim()) ai_block(rest, seq);
            ai_finish(seq);
        });
    }
    var reader = resp.body.getReader();
    var decoder = new TextDecoder('utf-8');
    var buf = '';
    function pump() {
        return reader.read().then(function (chunk) {
            if (seq !== state.ai.seq) {
                try { reader.cancel(); } catch (e) { }
                return;
            }
            if (chunk.done) {
                buf += decoder.decode();
                buf = ai_feed(buf, seq);
                if (buf.trim()) ai_block(buf, seq);
                ai_finish(seq);
                return;
            }
            buf += decoder.decode(chunk.value, { stream: true });
            buf = ai_feed(buf, seq);
            return pump();
        });
    }
    return pump();
}

// Messages as the frozen contract wants them: user/assistant only, plain
// content, newest AI_HISTORY entries, no empty assistant placeholder.
function ai_payload() {
    var msgs = state.ai.messages;
    var out = [];
    var start = Math.max(0, msgs.length - AI_HISTORY);
    for (var i = start; i < msgs.length; i++) {
        var m = msgs[i];
        if (m.role !== 'user' && m.role !== 'assistant') continue;
        var text = (m.text || '').trim();
        // Past tool rows ride along as a short trace, otherwise the next turn
        // cannot see which words were already tried and repeats them.
        if (m.role === 'assistant' && Array.isArray(m.tools) && m.tools.length) {
            var trace = m.tools.map(function (t) { return (t.text || '').trim(); })
                .filter(Boolean).join('；');
            if (trace) text = (text ? text + '\n\n' : '') + '（本轮检索：' + trace + '）';
        }
        if (!text) continue;
        out.push({ role: m.role, content: text });
    }
    return out;
}

function ai_send() {
    if (ai_running()) return;
    var text = els.aiInput.value.trim();
    if (!text) return;
    var seq = ai_abort();
    var ctrl = new AbortController();
    state.ai.ctrl = ctrl;
    els.aiInput.value = '';
    aiRecall = -1;
    aiDraft = null;
    ai_autosize();

    var user = { role: 'user', text: text };
    state.ai.messages.push(user);
    ai_append_message(user);

    // Keep the log and the ↑ history current before the reply streams.
    ailog_session();
    ailog_commit();

    // Built before the empty assistant placeholder exists, so the payload ends
    // on the user turn the contract requires.
    var payload = { messages: ai_payload() };
    if (state.k_id !== null) payload.active = { dict: state.dict, k_id: state.k_id };

    var reply = { role: 'assistant', text: '', tools: [], citations: [] };
    state.ai.messages.push(reply);
    if (state.ai.messages.length > AI_HISTORY) {
        state.ai.messages = state.ai.messages.slice(-AI_HISTORY);
    }
    ai_append_message(reply);
    ai_save();
    ai_set_status('thinking');

    fetch(mount('/api/ai/chat'), {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(payload),
        signal: ctrl.signal
    }).then(function (resp) {
        if (seq !== state.ai.seq) return;
        if (!resp.ok) {
            ai_fail(seq, ai_http_message(resp.status));
            return;
        }
        return ai_stream(resp, seq);
    }).catch(function (err) {
        if (seq !== state.ai.seq) return;
        if (err && err.name === 'AbortError') return;
        ai_fail(seq, '连接失败：' + ((err && err.message) || '网络错误'));
    });
}

function set_ai_width(px, persist) {
    var width = Math.min(AI_WIDTH_MAX, Math.max(AI_WIDTH_MIN, Math.round(px)));
    document.documentElement.style.setProperty('--ai-width', width + 'px');
    if (persist) {
        try { localStorage.setItem('preview.aiWidth', String(width)); } catch (e) { }
    }
    return width;
}

function bind_ai_split() {
    var dragging = false;
    els.aiSplit.addEventListener('pointerdown', function (e) {
        if (window.innerWidth < 1000) return;   // the drawer has a fixed width
        dragging = true;
        els.aiSplit.classList.add('dragging');
        els.aiSplit.setPointerCapture(e.pointerId);
        els.entry.style.pointerEvents = 'none';
        e.preventDefault();
    });
    els.aiSplit.addEventListener('pointermove', function (e) {
        if (!dragging) return;
        set_ai_width(window.innerWidth - e.clientX, false);
    });
    function stop() {
        if (!dragging) return;
        dragging = false;
        els.aiSplit.classList.remove('dragging');
        els.entry.style.pointerEvents = '';
        set_ai_width(els.aiPanel.getBoundingClientRect().width, true);
    }
    els.aiSplit.addEventListener('pointerup', stop);
    els.aiSplit.addEventListener('pointercancel', stop);
    els.aiSplit.addEventListener('dblclick', function () {
        set_ai_width(AI_WIDTH_DEFAULT, true);
    });
}

function bind_ai_panel() {
    els.aiBtn.addEventListener('click', ai_toggle);
    els.aiClose.addEventListener('click', ai_close);
    els.aiScrim.addEventListener('click', ai_close);
    els.aiNew.addEventListener('click', ai_new_chat);
    els.aiSend.addEventListener('click', ai_send);
    els.aiStop.addEventListener('click', ai_stop);
    els.aiHistoryBtn.addEventListener('click', ai_history_open);
    els.aiHistoryClose.addEventListener('click', ai_history_close);
    els.aiHistoryClear.addEventListener('click', ai_history_clear);
    els.aiInput.addEventListener('input', function () {
        // Typing takes over from the recalled entry; the draft is gone.
        aiRecall = -1;
        aiDraft = null;
        ai_autosize();
    });
    els.aiInput.addEventListener('keydown', function (e) {
        if (e.key === 'Enter' && !e.shiftKey) {
            if (e.isComposing) return;   // IME candidate pick, not a send
            e.preventDefault();
            ai_send();
        } else if (e.key === 'Escape') {
            // Stop first: one Esc must not also collapse the panel.
            e.preventDefault();
            e.stopPropagation();
            if (!els.aiHistory.hidden) ai_history_close();
            else if (ai_running()) ai_stop();
            else ai_close();
        } else if (!e.isComposing && !e.shiftKey && !e.altKey && !e.ctrlKey &&
            !e.metaKey && (e.key === 'ArrowUp' || e.key === 'ArrowDown')) {
            // ↑ only with the caret at the very start, ↓ only at the very end,
            // so both arrows still move inside a long draft.
            var from = els.aiInput.selectionStart;
            var to = els.aiInput.selectionEnd;
            if (e.key === 'ArrowUp') {
                // Recalling again stays available even though the caret sits at
                // the end of the recalled line (editing it leaves recall mode).
                if (from === to && (aiRecall >= 0 || from === 0) && ai_recall_move(-1)) {
                    e.preventDefault();
                }
            } else if (from === els.aiInput.value.length && to === from &&
                ai_recall_move(1)) {
                e.preventDefault();
            }
        }
    });
}

// ------------------------------------------------------------------ initials

// The server returns exactly as many anchors as asked, evenly spaced with the
// first at entry 0 and the last at the final entry. Ask for as many as fit the
// sidebar so the strip never scrolls sideways.
var ANCHOR_MIN_PX = 20;

function anchor_fit() {
    var slot = els.initials.parentElement
        ? els.initials.parentElement.clientWidth - 12
        : 0;
    var width = slot > 0 ? slot : 200;
    return Math.max(2, Math.floor((width + 2) / ANCHOR_MIN_PX));
}

function load_initials() {
    state.anchors = [];
    state.anchor_count = 0;
    if (state.union) {
        // Anchors jump inside one dictionary; the merged list has no such order.
        els.initials.textContent = '';
        return;
    }
    render_initials();
}

function render_initials() {
    if (!rpc) return;
    var want = anchor_fit();
    if (state.anchor_count === want) {
        paint_initials();
        return;
    }
    var dict = state.dict;
    state.anchor_want = want;
    rpc(function (rows) {
        // A newer request or a dictionary switch wins; a late reply from the
        // previous dictionary must not repaint the strip.
        if (state.anchor_want !== want || state.dict !== dict) return;
        state.anchors = rows || [];
        state.anchor_count = want;
        paint_initials();
    }, 'initials', want);
}

function paint_initials() {
    els.initials.textContent = '';
    (state.anchors || []).forEach(function (row) {
        var btn = document.createElement('button');
        btn.type = 'button';
        btn.className = 'initial';
        btn.textContent = row[0];
        btn.title = '跳到第 ' + (row[1] + 1) + ' 条（' + row[0] + '）';
        btn.dataset.offset = row[1];
        btn.addEventListener('click', function (e) {
            jump(parseInt(e.currentTarget.dataset.offset, 10));
            els.query.focus();
        });
        els.initials.appendChild(btn);
    });
}

// ------------------------------------------------------------------ layout

function set_width(px, persist) {
    var width = Math.min(MAX_WIDTH, Math.max(MIN_WIDTH, Math.round(px)));
    document.documentElement.style.setProperty('--sidebar-width', width + 'px');
    if (persist) {
        try { localStorage.setItem('preview.sidebarWidth', String(width)); } catch (e) { }
    }
    return width;
}

function bind_splitter() {
    var dragging = false;
    els.splitter.addEventListener('pointerdown', function (e) {
        dragging = true;
        els.splitter.classList.add('dragging');
        els.splitter.setPointerCapture(e.pointerId);
        els.entry.style.pointerEvents = 'none';
        e.preventDefault();
    });
    els.splitter.addEventListener('pointermove', function (e) {
        if (!dragging) return;
        set_width(e.clientX, false);
    });
    function stop() {
        if (!dragging) return;
        dragging = false;
        els.splitter.classList.remove('dragging');
        els.entry.style.pointerEvents = '';
        var width = document.getElementById('sidebar').getBoundingClientRect().width;
        set_width(width, true);
        render_initials();
    }
    els.splitter.addEventListener('pointerup', stop);
    els.splitter.addEventListener('pointercancel', stop);
    els.splitter.addEventListener('dblclick', function () {
        set_width(DEFAULT_WIDTH, true);
    });
}

// ------------------------------------------------------------------ init

function bind_events() {
    var timer = null;
    els.query.addEventListener('input', function () {
        clearTimeout(timer);
        timer = setTimeout(function () {
            search(els.query.value.trim());
        }, 90);
    });

    els.query.addEventListener('keydown', function (e) {
        if (e.key === 'ArrowDown') {
            move_active(1);
            e.preventDefault();
        } else if (e.key === 'ArrowUp') {
            move_active(-1);
            e.preventDefault();
        } else if (e.key === 'Enter') {
            pick_active();
            e.preventDefault();
        } else if (e.key === 'Escape') {
            els.query.value = '';
            search('');
            e.preventDefault();
        } else if (e.key === 'PageDown') {
            move_active(page_step());
            e.preventDefault();
        } else if (e.key === 'PageUp') {
            move_active(-page_step());
            e.preventDefault();
        } else if ((e.key === 'Home' || e.key === 'End') && !els.query.value) {
            if (state.union) {
                // The merged list has no first/last entry to jump to.
                e.preventDefault();
                return;
            }
            if (e.key === 'Home') {
                jump_to_offset(0, false);
            } else {
                jump_to_offset(Math.max(0, state.total - 20), true);
            }
            e.preventDefault();
        }
    });

    document.addEventListener('keydown', function (e) {
        if (!els.dictPop.hidden) {
            if (e.key === 'Escape') {
                e.preventDefault();
                close_dict_pop();
                els.query.focus();
                return;
            }
            // If the browser's own default action (or anything else) took the
            // caret out of the filter, keep arrows/Enter working on the picker.
            if (document.activeElement !== els.dictFilter) {
                if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
                    e.preventDefault();
                    dict_pop_move(e.key === 'ArrowDown' ? 1 : -1);
                    return;
                }
                if (e.key === 'Enter') {
                    e.preventDefault();
                    dict_pop_choose();
                    return;
                }
            }
        }
        // Esc closes the history layer first, anywhere the caret is.
        if (e.key === 'Escape' && els.dictPop.hidden && els.aiHistory &&
            !els.aiHistory.hidden) {
            e.preventDefault();
            ai_history_close();
            return;
        }
        // Esc stops a running answer wherever the caret is; a second Esc with
        // the panel focused collapses it (the drawer on narrow screens).
        if (e.key === 'Escape' && els.dictPop.hidden && ai_running()) {
            e.preventDefault();
            ai_stop();
            return;
        }
        if (e.key === 'Escape' && els.dictPop.hidden && state.ai.open) {
            var caret = document.activeElement;
            if (!is_text_field(caret) || els.aiPanel.contains(caret)) {
                e.preventDefault();
                ai_close();
                return;
            }
        }
        // Some browsers/extensions refuse programmatic focus; typing while
        // no text field has the caret must still search, like a dictionary.
        if (els.dictPop.hidden && e.key.length === 1 && e.key !== ' ' &&
            !e.ctrlKey && !e.altKey && !e.metaKey && !e.isComposing &&
            !is_text_field(document.activeElement)) {
            e.preventDefault();
            els.query.value += e.key;
            els.query.dispatchEvent(new Event('input', { bubbles: true }));
            els.query.focus();
            return;
        }
        if (e.key === 'F5') {
            e.preventDefault();
            random_entry();
        } else if (e.ctrlKey && !e.altKey && !e.shiftKey && (e.key === 'l' || e.key === 'L')) {
            e.preventDefault();
            els.query.focus();
            els.query.select();
        } else if (e.altKey && !e.ctrlKey && !e.shiftKey && (e.key === 'r' || e.key === 'R')) {
            e.preventDefault();
            set_order(!state.desc);
        } else if (e.altKey && !e.ctrlKey && !e.shiftKey && (e.key === 'v' || e.key === 'V')) {
            e.preventDefault();
            toggle_browse();
        } else if (e.altKey && !e.ctrlKey && !e.shiftKey && (e.key === 'm' || e.key === 'M')) {
            e.preventDefault();
            toggle_union();
        } else if (e.altKey && e.shiftKey && !e.ctrlKey && (e.key === 'a' || e.key === 'A')) {
            e.preventDefault();
            ai_new_chat();   // start a fresh conversation
        } else if (e.altKey && !e.ctrlKey && !e.shiftKey && (e.key === 'a' || e.key === 'A')) {
            e.preventDefault();
            ai_open(true);   // open the panel and put the caret in the textarea
        } else if (e.altKey && !e.ctrlKey && !e.shiftKey && (e.key === 'e' || e.key === 'E')) {
            // Alt+E opens the browser's edit menu on Windows; keep it for export.
            e.preventDefault();
            export_hits();
        } else if (e.altKey && e.key === 'ArrowLeft') {
            e.preventDefault();
            go_history(-1);
        } else if (e.altKey && e.key === 'ArrowRight') {
            e.preventDefault();
            go_history(1);
        } else if (e.ctrlKey && !e.altKey && !e.shiftKey && (e.key === 'p' || e.key === 'P')) {
            e.preventDefault();
            toggle_dict_pop();
        } else if (e.altKey && !e.ctrlKey && e.key >= '1' && e.key <= '9') {
            var want = parseInt(e.key, 10) - 1;
            if (state.dicts[want]) {
                e.preventDefault();
                switch_dict(state.dicts[want].id);
            }
        }
    });

    els.list.addEventListener('click', function (e) {
        var row = e.target.closest('.word-row');
        if (!row) return;
        if (!row.dataset.id) return;
        pick(row.dataset.id, row.dataset.dict);
    });

    els.list.addEventListener('scroll', function () {
        if (els.list.scrollTop + els.list.clientHeight >= els.list.scrollHeight - 48) {
            load_more();
        } else if (els.list.scrollTop <= 4) {
            load_prev();
        }
    });

    window.addEventListener('resize', function () {
        if (state.hasMore && els.list.scrollHeight <= els.list.clientHeight + 8) {
            load_more();
        }
        render_initials();
    });

    els.sortBtn.addEventListener('click', function () {
        set_order(!state.desc);
    });

    els.regexBtn.addEventListener('click', function () {
        toggle_regex();
    });

    // Keep the caret in the search box when the window regains focus.
    window.addEventListener('focus', function () {
        if (!document.activeElement || document.activeElement === document.body) {
            els.query.focus();
        }
    });
}

// ------------------------------------------------------------- dictionaries

function is_text_field(el) {
    if (!el || !el.tagName) return false;
    return el.tagName === 'INPUT' || el.tagName === 'TEXTAREA' || el.isContentEditable === true;
}

function current_dict() {
    for (var i = 0; i < state.dicts.length; i++) {
        if (state.dicts[i].id === state.dict) return state.dicts[i];
    }
    return null;
}

function saved_dict_id() {
    var name = null;
    try { name = localStorage.getItem('preview.dict'); } catch (e) { }
    if (name) {
        for (var i = 0; i < state.dicts.length; i++) {
            if (state.dicts[i].name === name) return state.dicts[i].id;
        }
    }
    return state.dicts.length ? state.dicts[0].id : 0;
}

function update_status() {
    var d = current_dict();
    if (!d) return;
    state.total = d.count;
    var text = d.count + ' 词条 · ' + d.name;
    if (state.query) {
        if (state.hitError) {
            text += state.regex ? ' · 正则表达式有误' : ' · 查词失败';
        } else if (state.hits !== null) {
            text += ' · 命中' + state.hits + '条';
        }
    }
    if (state.dicts.length > 1) {
        text += ' (' + (state.dict + 1) + '/' + state.dicts.length + ')';
    }
    if (state.union) {
        text += ' · 联合查词';
        if (state.unionFailed.length) {
            text += '（' + state.unionFailed.length + ' 部不可用：' + state.unionFailed.join('、') + '）';
        }
    }
    if (state.browse) text += ' · 浏览模式';
    els.status.textContent = text;
    els.status.title = state.hitError || '';
}

function render_dict_button() {
    var d = current_dict();
    els.dictBtn.textContent = (d ? d.name : '…') + ' \u25be';
    els.dictBtn.title = d && d.path ? d.path + '  (Ctrl+P)' : '切换词典 (Ctrl+P)';
    els.dictBtn.disabled = state.dicts.length < 2;
}

function switch_dict(id, keepEntry) {
    if (!state.dicts.length) return;
    if (id === state.dict) {
        // Asking for the dictionary the entry already shows still means "stop
        // merging": Alt+1 twice and Ctrl+P re-picking both land here.
        if (state.union) set_union(false);
        return;
    }
    if (!current_dict()) return;
    var known = false;
    for (var i = 0; i < state.dicts.length; i++) {
        if (state.dicts[i].id === id) known = true;
    }
    if (!known) return;
    // An explicit switch leaves union mode; the merged list is not a
    // dictionary's own sidebar, so it is never snapshotted.
    if (state.union) {
        state.union = false;
        state.listDict = id;
        try { localStorage.setItem('preview.union', '0'); } catch (e) { }
    } else {
        dictStates[state.dict] = {
            query: state.query,
            base: state.base,
            selected: state.selected,
            k_id: state.k_id,
            scroll: els.list.scrollTop
        };
    }
    state.dict = id;
    // The list source must follow, or the sidebar keeps serving the previous
    // dictionary (a search then fills with words the status bar does not name).
    if (!state.union) state.listDict = id;
    try { localStorage.setItem('preview.dict', current_dict().name); } catch (e) { }
    render_dict_button();
    update_status();
    load_initials();
    var s = dictStates[id] || { query: '', base: 0, selected: -1, k_id: null, scroll: 0 };
    state.query = s.query;
    els.query.value = s.query;
    clear_list();
    state.base = s.base;
    request_count();
    els.status.textContent = '正在读取索引…';
    load_at(s.base, function (ok) {
        update_status();
        if (!ok) return;
        if (s.selected >= 0) set_active(s.selected);
        if (s.scroll) els.list.scrollTop = s.scroll;
    });
    if (!keepEntry) {
        if (s.k_id) {
            navigate(s.k_id, false);
        } else {
            els.entry.setAttribute('src', 'about:blank');
            state.k_id = null;
        }
    }
}

function toggle_dict_pop() {
    if (!els.dictPop.hidden) {
        close_dict_pop();
        return;
    }
    open_dict_pop();
}

function open_dict_pop() {
    // Ctrl+P can arrive before /api/parser has answered; try again once.
    if (!state.dicts.length) {
        setTimeout(open_dict_pop, 150);
        return;
    }
    if (state.dicts.length < 2) return;
    dictPopSel = 0;
    els.dictFilter.value = '';
    render_dict_rows('');
    var rows = els.dictList.children;
    for (var i = 0; i < rows.length; i++) {
        if (parseInt(rows[i].dataset.id, 10) === state.dict) dictPopSel = i;
    }
    paint_dict_sel();
    els.dictPop.hidden = false;
    els.dictPop.style.top = (els.dictRow.offsetTop + els.dictRow.offsetHeight) + 'px';
    els.dictFilter.focus();
    // Some browsers finish their own default action after this handler and
    // steal focus back; retry a few times instead of once.
    var tries = 0;
    (function focus_filter() {
        if (els.dictPop.hidden || document.activeElement === els.dictFilter) return;
        try { els.dictFilter.focus(); } catch (e) { }
        if (++tries < 4) setTimeout(focus_filter, 80);
    })();
}

function close_dict_pop() {
    // Move the caret out before hiding the subtree: hiding the focused filter
    // first drops focus to <body> in some browsers, and a later query.focus()
    // does not always take.
    if (els.dictPop.contains(document.activeElement)) els.query.focus();
    els.dictPop.hidden = true;
}

function render_dict_rows(filter) {
    var f = (filter || '').toLowerCase();
    els.dictList.textContent = '';
    var shown = 0;
    state.dicts.forEach(function (d) {
        if (f && d.name.toLowerCase().indexOf(f) < 0 &&
            (d.path || '').toLowerCase().indexOf(f) < 0) {
            return;
        }
        var row = document.createElement('div');
        row.className = d.id === state.dict ? 'dict-row active' : 'dict-row';
        row.dataset.id = d.id;
        var name = document.createElement('span');
        name.className = 'name';
        name.textContent = d.name;
        var count = document.createElement('span');
        count.className = 'count';
        count.textContent = d.count;
        row.appendChild(name);
        row.appendChild(count);
        row.addEventListener('click', function () {
            close_dict_pop();
            switch_dict(d.id);
            focus_query_after_switch();
        });
        els.dictList.appendChild(row);
        shown++;
    });
    if (dictPopSel > shown - 1) dictPopSel = Math.max(0, shown - 1);
    if (dictPopSel < 0) dictPopSel = 0;
    paint_dict_sel();
}

function paint_dict_sel() {
    var rows = els.dictList.children;
    for (var i = 0; i < rows.length; i++) {
        rows[i].classList.toggle('sel', i === dictPopSel);
    }
    if (rows[dictPopSel]) rows[dictPopSel].scrollIntoView({ block: 'nearest' });
}

function dict_pop_move(delta) {
    var n = els.dictList.children.length;
    if (!n) return;
    dictPopSel = Math.min(n - 1, Math.max(0, dictPopSel + delta));
    paint_dict_sel();
}

function focus_query_after_switch() {
    els.query.focus();
    // Some environments move focus to <body> (or into the entry frame) a tick
    // after the popup closes; reassert only when the caret fell off the shell.
    function reassert() {
        var a = document.activeElement;
        if (!a || a === document.body || a === els.entry || els.dictPop.contains(a)) {
            els.query.focus();
        }
    }
    setTimeout(reassert, 0);
    setTimeout(reassert, 60);
}

function dict_pop_choose() {
    var row = els.dictList.children[dictPopSel];
    if (!row) return;
    close_dict_pop();
    switch_dict(parseInt(row.dataset.id, 10));
    focus_query_after_switch();
}

function bind_dict_picker() {
    els.dictBtn.addEventListener('click', function () {
        toggle_dict_pop();
    });
    els.dictFilter.addEventListener('input', function () {
        dictPopSel = 0;
        render_dict_rows(els.dictFilter.value.trim());
    });
    els.dictFilter.addEventListener('keydown', function (e) {
        if (e.key === 'ArrowDown') {
            e.preventDefault();
            dict_pop_move(1);
        } else if (e.key === 'ArrowUp') {
            e.preventDefault();
            dict_pop_move(-1);
        } else if (e.key === 'Enter') {
            e.preventDefault();
            dict_pop_choose();
        } else if (e.key === 'Escape') {
            e.preventDefault();
            close_dict_pop();
            els.query.focus();
        }
    });
}

function load_status() {
    fetch(mount('/api/parser'))
        .then(function (r) { return r.json(); })
        .then(function (data) {
            state.dicts = data.dicts || [];
            if (!state.dicts.length) return;
            var saved = saved_dict_id();
            if (saved !== state.dict) {
                if (state.union) {
                    // Keep the merged list; only the entry dictionary moves.
                    state.dict = saved;
                    render_dict_button();
                    update_status();
                } else {
                    switch_dict(saved);
                }
            } else {
                update_status();
                render_dict_button();
            }
        })
        .catch(function () { });
}

window.addEventListener('DOMContentLoaded', function () {
    els.query = document.getElementById('query');
    els.list = document.getElementById('word-list');
    els.status = document.getElementById('status');
    els.initials = document.getElementById('initials');
    els.entry = document.getElementById('entry');
    els.splitter = document.getElementById('splitter');
    els.sortBtn = document.getElementById('sort-btn');
    els.regexBtn = document.getElementById('regex-btn');
    els.dictRow = document.getElementById('dict-row');
    els.dictBtn = document.getElementById('dict-btn');
    els.dictPop = document.getElementById('dict-pop');
    els.dictFilter = document.getElementById('dict-filter');
    els.dictList = document.getElementById('dict-list');
    els.aiPanel = document.getElementById('ai-panel');
    els.aiBtn = document.getElementById('ai-btn');
    els.aiLog = document.getElementById('ai-log');
    els.aiState = document.getElementById('ai-state');
    els.aiInput = document.getElementById('ai-input');
    els.aiSend = document.getElementById('ai-send');
    els.aiStop = document.getElementById('ai-stop');
    els.aiNew = document.getElementById('ai-new');
    els.aiClose = document.getElementById('ai-close');
    els.aiHistoryBtn = document.getElementById('ai-history-btn');
    els.aiHistory = document.getElementById('ai-history');
    els.aiHistoryList = document.getElementById('ai-history-list');
    els.aiHistoryClose = document.getElementById('ai-history-close');
    els.aiHistoryClear = document.getElementById('ai-history-clear');
    els.aiSplit = document.getElementById('ai-split');
    els.aiScrim = document.getElementById('ai-scrim');

    var savedWidth = parseInt(localStorage.getItem('preview.sidebarWidth'), 10);
    set_width(savedWidth > 0 ? savedWidth : DEFAULT_WIDTH, false);
    var savedAiWidth = parseInt(localStorage.getItem('preview.aiWidth'), 10);
    set_ai_width(savedAiWidth > 0 ? savedAiWidth : AI_WIDTH_DEFAULT, false);

    state.desc = localStorage.getItem('preview.desc') === '1';
    state.regex = localStorage.getItem('preview.regex') === '1';
    state.browse = localStorage.getItem('preview.browse') === '1';
    state.union = localStorage.getItem('preview.union') === '1';
    state.listDict = state.union ? -1 : state.dict;
    state.loadGen = -1;
    els.sortBtn.textContent = state.desc ? '↓' : '↑';
    els.sortBtn.title = state.desc ? '当前倒序，点击切正序' : '当前正序，点击切倒序';
    render_regex_button();

    bind_events();
    bind_splitter();
    bind_ai_split();
    bind_ai_panel();
    bind_dict_picker();
    bind_ws();
    load_status();
    // The chat panel is a permanent third column: open from the start, but do
    // not steal the initial focus from the search box.
    ai_restore();
    ai_open(false);
    window.addEventListener('beforeunload', ai_save_now);
    // GoldenDict-style: the whole headword list is browsable before typing.
    search('');
    // Surfingkeys (and similar tools) blur editable elements that were not
    // focused by a real gesture unless this flag is set.
    els.query.enableAutoFocus = true;
    els.dictFilter.enableAutoFocus = true;
    els.query.focus();
    setTimeout(function () { els.query.focus(); }, 0);
    // One real gesture is enough to let the caret into the search box even
    // when the browser refuses page-load focus. Never steal a caret that is
    // already in a text field (the chat textarea is one too).
    (function arm() {
        function once() {
            document.removeEventListener('pointerdown', once, true);
            document.removeEventListener('keydown', once, true);
            if (els.dictPop.hidden && !is_text_field(document.activeElement)) {
                els.query.focus();
            }
        }
        document.addEventListener('pointerdown', once, true);
        document.addEventListener('keydown', once, true);
    })();
});
