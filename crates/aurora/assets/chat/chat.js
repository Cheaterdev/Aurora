/*
 * The run chat: the items of a session (see docs/api.md, "GET
 * /api/v1/runs/{id}/transcript") drawn as a conversation, after the chat of
 * shadcn/ui (https://github.com/shadcn-ui/ui, apps/v4/registry/bases/base/ui:
 * message.tsx, bubble.tsx, trace.tsx, code-block.tsx, collapsible.tsx, and the
 * way apps/v4/examples/base/chat-demo.tsx and trace-tool-calls.tsx put them
 * together).
 *
 * MIT License, Copyright (c) 2023 shadcn. The licence text is in LICENSE.md
 * next to this file and applies to this file.
 *
 * The slots, variants and the order of the parts are shadcn's (`data-slot`
 * "message", "bubble", "trace", "trace-line", "trace-collapsible-trigger",
 * "code-block" and so on); the markup is built here, with `textContent`, never
 * from text of the agent. The one exception is the agent's own markdown, which
 * the server has already rendered with its safe renderer and which is parsed
 * inert. No item holds JSON text: structured data arrives as fields and tables
 * and is drawn as a list of keys and values or a table.
 *
 * The scroll behaviour is in message-scroller.js; the look is in chat.css.
 */
(function (global) {
  'use strict';

  var SVG_NS = 'http://www.w3.org/2000/svg';
  var LONG_CHARS = 4000;
  var SHOWN_LINES = 40;
  var MAX_ITEMS = 1000;
  var ANNOUNCE_EVERY_MS = 5000;

  // ---- small helpers ----

  function make(tag, className, text) {
    var el = document.createElement(tag);
    if (className) { el.className = className; }
    if (text !== undefined) { el.textContent = text; }
    return el;
  }

  function slot(el, name, extra) {
    el.setAttribute('data-slot', name);
    if (extra) { Object.keys(extra).forEach(function (key) { if (extra[key] !== undefined) { el.setAttribute('data-' + key, extra[key]); } }); }
    return el;
  }

  var ICONS = {
    shell: 'M4 6l4 4-4 4M10 15h6',
    read: 'M5 3h7l4 4v10H5zM12 3v4h4M8 11h5M8 14h5',
    edit: 'M4 16l1-4 8-8 3 3-8 8zM12 5l3 3',
    write: 'M5 3h7l4 4v10H5zM12 3v4h4M10 9v6M7 12h6',
    search: 'M9 3a6 6 0 100 12 6 6 0 000-12zM14 14l4 4',
    web: 'M10 2a8 8 0 100 16 8 8 0 000-16zM2 10h16M10 2c3 3 3 13 0 16M10 2c-3 3-3 13 0 16',
    agent: 'M10 3l2 5 5 2-5 2-2 5-2-5-5-2 5-2z',
    mcp: 'M7 3v5M13 3v5M5 8h10v3a5 5 0 01-10 0zM10 16v2',
    tool: 'M13 3a4 4 0 00-3 6l-7 7 1 1 7-7a4 4 0 006-3l-3 2-2-2z',
    thinking: 'M10 3a5 5 0 00-3 9v2h6v-2a5 5 0 00-3-9zM8 17h4',
    hook: 'M6 4v8a4 4 0 008 0V9M14 9l-2 2M14 9l2 2',
    chevron: 'M7 4l6 6-6 6',
    copy: 'M7 7h9v10H7zM4 13V3h9',
    check: 'M4 10l4 4 8-8',
    down: 'M10 4v12M5 11l5 5 5-5',
    plan: 'M7 5h10M7 10h10M7 15h10M3 5h1M3 10h1M3 15h1',
    flag: 'M5 17V3M5 4h10l-2 3 2 3H5',
    alert: 'M10 3l8 14H2zM10 8v4M10 14.5v.5',
    note: 'M4 4h12v9H9l-4 3v-3H4z',
    done: 'M10 2a8 8 0 100 16 8 8 0 000-16zM6 10l3 3 5-6'
  };

  function icon(name) {
    var svg = document.createElementNS(SVG_NS, 'svg');
    svg.setAttribute('viewBox', '0 0 20 20');
    svg.setAttribute('aria-hidden', 'true');
    svg.setAttribute('focusable', 'false');
    var path = document.createElementNS(SVG_NS, 'path');
    path.setAttribute('d', ICONS[name] || ICONS.tool);
    svg.appendChild(path);
    return svg;
  }

  function traceIcon(name) {
    var el = slot(make('span', 'trace-icon'), 'trace-icon');
    el.setAttribute('aria-hidden', 'true');
    el.appendChild(icon(name));
    return el;
  }

  function srOnly(text) { return make('span', 'sr-only', text); }

  function clipLines(text, most) {
    var lines = text.split('\n');
    if (text.length <= LONG_CHARS && lines.length <= most) { return null; }
    var cut = lines.slice(0, most).join('\n');
    return cut.length > LONG_CHARS ? cut.slice(0, LONG_CHARS) : cut;
  }

  function copyText(text) {
    if (navigator.clipboard && navigator.clipboard.writeText) { return navigator.clipboard.writeText(text); }
    return Promise.reject(new Error('no clipboard'));
  }

  // The word a call's sentence starts with, as it reads while running and when
  // it failed ("Ran cargo test" / "Running cargo test" / "Failed to run cargo test").
  var VERBS = {
    Ran: ['Running', 'run'], Read: ['Reading', 'read'], Edited: ['Editing', 'edit'], Wrote: ['Writing', 'write'],
    Searched: ['Searching', 'search'], Fetched: ['Fetching', 'fetch'], Listed: ['Listing', 'list'],
    Found: ['Finding', 'find'], Moved: ['Moving', 'move'], Created: ['Creating', 'create'],
    Commented: ['Commenting', 'comment'], Looked: ['Looking', 'look'], Updated: ['Updating', 'update'],
    Deleted: ['Deleting', 'delete'], Closed: ['Closing', 'close'], Assigned: ['Assigning', 'assign'],
    Labeled: ['Labeling', 'label'], Linked: ['Linking', 'link']
  };

  function sentence(summary, status) {
    var space = summary.indexOf(' ');
    var first = space < 0 ? summary : summary.slice(0, space);
    var rest = space < 0 ? '' : summary.slice(space);
    var verb = VERBS[first];
    if (status === 'running') { return verb ? verb[0] + rest : summary; }
    if (status === 'error') { return verb ? 'Failed to ' + verb[1] + rest : 'Failed: ' + summary; }
    return summary;
  }

  // ---- code block ----

  /*
   * CodeBlock: an optional header (title, copy button) and a scrollable,
   * wrapping `pre`. Text over the limit is cut and a button shows the rest.
   * Returns { root, code, setText(text), add(text, className) }.
   */
  function codeBlock(opts) {
    opts = opts || {};
    var root = slot(make('div', 'code-block'), 'code-block', { variant: opts.variant || 'default', size: opts.size || 'sm' });
    var text = '';
    var pre = slot(make('pre', 'code-block-content'), 'code-block-content', { wrap: 'true' });
    pre.tabIndex = 0;
    var code = slot(make('code', 'code-block-code'), 'code-block-code');
    pre.appendChild(code);
    if (opts.title || opts.copy) {
      var head = slot(make('div', 'code-block-header'), 'code-block-header');
      var title = slot(make('div', 'code-block-title'), 'code-block-title');
      if (opts.glyph) { title.appendChild(icon(opts.glyph)); }
      title.appendChild(document.createTextNode(opts.title || ''));
      head.appendChild(title);
      if (opts.copy !== false) {
        var actions = slot(make('div', 'code-block-actions'), 'code-block-actions');
        actions.appendChild(copyButton(function () { return opts.copyValue ? opts.copyValue() : (pre.dataset.full || pre.textContent); }));
        head.appendChild(actions);
      }
      root.appendChild(head);
    }
    root.appendChild(pre);
    var more = null;

    function reveal() {
      code.textContent = '';
      renderParts(code, pre.dataset.full);
      if (more) { more.remove(); more = null; }
    }

    function renderParts(target, whole) {
      target.appendChild(document.createTextNode(whole));
    }

    function drawLine(className, value) {
      var line = slot(make('span', 'code-block-line'), 'code-block-line', { variant: className || 'default' });
      var inner = slot(make('span', 'code-block-line-content'), 'code-block-line-content');
      inner.textContent = value === '' ? '\n' : value;
      line.appendChild(inner);
      return line;
    }

    return {
      root: root,
      code: code,
      pre: pre,
      // Plain text, cut when long.
      setText: function (value) {
        text = String(value);
        pre.dataset.full = text;
        var cut = clipLines(text, SHOWN_LINES);
        code.textContent = cut === null ? text : cut;
        if (cut !== null && !more) {
          var footer = slot(make('div', 'code-block-footer'), 'code-block-footer');
          more = make('button', 'btn', 'Show all (' + text.split('\n').length + ' lines)');
          more.type = 'button';
          more.setAttribute('data-variant', 'ghost');
          more.setAttribute('data-size', 'sm');
          more.onclick = function () { reveal(); footer.remove(); pre.focus({ preventScroll: true }); };
          footer.appendChild(more);
          root.appendChild(footer);
        }
      },
      // A span after what is there (a command, then its output).
      add: function (value, className) {
        var span = make('span', className, value);
        code.appendChild(span);
        pre.dataset.full = (pre.dataset.full || '') + value;
        return span;
      },
      // One line per line of text, each marked as added, removed or plain.
      lines: function (value, variant) {
        String(value).split('\n').forEach(function (line) { code.appendChild(drawLine(variant, line)); });
      }
    };
  }

  function copyButton(getValue) {
    var holder = document.createDocumentFragment();
    var button = slot(make('button', 'btn'), 'code-block-copy-button');
    button.type = 'button';
    button.setAttribute('data-variant', 'ghost');
    button.setAttribute('data-size', 'icon-xs');
    button.setAttribute('aria-label', 'Copy');
    button.appendChild(icon('copy'));
    var live = make('span', 'sr-only');
    live.setAttribute('aria-live', 'polite');
    var timer = null;
    function say(done, ok) {
      button.setAttribute('aria-label', done ? (ok ? 'Copied' : 'Not copied') : 'Copy');
      if (done) { button.setAttribute('data-copied', ''); } else { button.removeAttribute('data-copied'); }
      button.textContent = '';
      button.appendChild(icon(done && ok ? 'check' : 'copy'));
      live.textContent = done ? (ok ? 'Copied' : 'Not copied') : '';
    }
    button.onclick = function () {
      copyText(getValue()).then(function () { return true; }, function () { return false; }).then(function (ok) {
        say(true, ok);
        clearTimeout(timer);
        timer = setTimeout(function () { say(false); }, 2000);
      });
    };
    holder.appendChild(button);
    holder.appendChild(live);
    return holder;
  }

  // "+12 −3", each side only when it is not zero.
  function diffstat(added, removed) {
    var el = make('span', 'diffstat');
    if (added) { el.appendChild(make('ins', '', '+' + added)); }
    if (removed) { el.appendChild(make('del', '', '−' + removed)); }
    if (!added && !removed) { el.appendChild(make('span', '', '0')); }
    el.setAttribute('aria-label', added + ' lines added, ' + removed + ' removed');
    return el;
  }

  var CONTEXT_LINES = 3;

  // An edit as a diff: the lines both sides share at the head and tail are
  // context, of which only the nearest few are shown.
  function drawDiff(block, before, after) {
    var a = before === '' ? [] : before.split('\n');
    var b = after === '' ? [] : after.split('\n');
    var head = 0;
    while (head < a.length && head < b.length && a[head] === b[head]) { head += 1; }
    var tail = 0;
    while (tail < a.length - head && tail < b.length - head && a[a.length - 1 - tail] === b[b.length - 1 - tail]) { tail += 1; }
    var shown = Math.min(head, CONTEXT_LINES);
    if (head > shown) { block.lines('⋯', 'skipped'); }
    a.slice(head - shown, head).forEach(function (l) { block.lines(l, 'default'); });
    a.slice(head, a.length - tail).forEach(function (l) { block.lines(l, 'removed'); });
    b.slice(head, b.length - tail).forEach(function (l) { block.lines(l, 'added'); });
    var after3 = Math.min(tail, CONTEXT_LINES);
    a.slice(a.length - tail, a.length - tail + after3).forEach(function (l) { block.lines(l, 'default'); });
    if (tail > after3) { block.lines('⋯', 'skipped'); }
  }

  function fieldValue(fields, key) {
    var found = (fields || []).filter(function (f) { return f.key === key; })[0];
    return found ? String(found.value) : '';
  }

  // An issue the agent read: its identifier and title, the description, and
  // every field below a fold.
  function taskCard(data) {
    var card = make('div', 'task-card');
    var head = make('p', 'task-card-title');
    var ident = fieldValue(data.fields, 'Identifier');
    if (ident) { head.appendChild(make('span', 'task-card-ident', ident)); }
    head.appendChild(document.createTextNode(fieldValue(data.fields, 'Title')));
    card.appendChild(head);
    if (data.text) { card.appendChild(make('p', 'task-card-meta', data.text)); }
    var description = fieldValue(data.fields, 'Description');
    if (description) { card.appendChild(prose(description, 8)); }
    var more = make('details', 'task-card-more');
    more.appendChild(make('summary', '', 'All fields'));
    more.appendChild(keyValues(data.fields));
    card.appendChild(more);
    return card;
  }

  // Each code block of the agent's markdown becomes a CodeBlock with a header
  // (the language) and a copy button; the `pre` is moved, not copied.
  function wrapMarkdownCode(body) {
    Array.prototype.slice.call(body.querySelectorAll('pre')).forEach(function (pre) {
      var codeEl = pre.querySelector('code');
      var match = codeEl && /(?:^|\s)language-([A-Za-z0-9_+#.-]+)/.exec(codeEl.className);
      var root = slot(make('div', 'code-block'), 'code-block', { variant: 'default', size: 'sm' });
      var head = slot(make('div', 'code-block-header'), 'code-block-header');
      head.appendChild(slot(make('div', 'code-block-title', match ? match[1] : 'text'), 'code-block-title'));
      var actions = slot(make('div', 'code-block-actions'), 'code-block-actions');
      actions.appendChild(copyButton(function () { return pre.textContent; }));
      head.appendChild(actions);
      root.appendChild(head);
      slot(pre, 'code-block-content', { wrap: 'true' });
      pre.classList.add('code-block-content');
      pre.tabIndex = 0;
      pre.parentNode.insertBefore(root, pre);
      root.appendChild(pre);
    });
  }

  // ---- keys and values, tables ----

  function keyValues(fields) {
    var list = make('dl', 'kv');
    fields.forEach(function (field) {
      var row = make('div', 'kv-row');
      row.appendChild(make('dt', '', field.key));
      var dd = make('dd');
      var value = String(field.value);
      var cut = clipLines(value, 3);
      if (cut === null && value.length <= 240) {
        dd.textContent = value;
      } else {
        var shown = cut === null ? value.slice(0, 240) : (cut.length > 240 ? cut.slice(0, 240) : cut);
        dd.textContent = shown + '…';
        var all = make('button', 'btn', 'Show all');
        all.type = 'button';
        all.setAttribute('data-variant', 'link');
        all.setAttribute('data-size', 'sm');
        all.onclick = function () { dd.textContent = value; all.remove(); };
        dd.appendChild(document.createTextNode(' '));
        dd.appendChild(all);
      }
      row.appendChild(dd);
      list.appendChild(row);
    });
    return list;
  }

  function tableView(table) {
    var wrap = make('div', 'data-table');
    wrap.tabIndex = 0;
    wrap.setAttribute('role', 'region');
    wrap.setAttribute('aria-label', 'Table');
    var el = make('table');
    var head = make('tr');
    table.columns.forEach(function (name) {
      var th = make('th', '', name);
      th.scope = 'col';
      head.appendChild(th);
    });
    el.appendChild(make('thead')).appendChild(head);
    var body = make('tbody');
    table.rows.forEach(function (row) {
      var tr = make('tr');
      row.forEach(function (cell) { tr.appendChild(make('td', '', cell)); });
      body.appendChild(tr);
    });
    el.appendChild(body);
    wrap.appendChild(el);
    if (table.more) { wrap.appendChild(make('p', 'data-more', '… ' + table.more + ' more')); }
    return wrap;
  }

  function prose(text, most) {
    var holder = make('div', 'prose');
    var cut = clipLines(text, most || SHOWN_LINES);
    var body = make('div', 'prose-text', cut === null ? text : cut);
    holder.appendChild(body);
    if (cut !== null) {
      var all = make('button', 'btn', 'Show all (' + text.split('\n').length + ' lines)');
      all.type = 'button';
      all.setAttribute('data-variant', 'ghost');
      all.setAttribute('data-size', 'sm');
      all.onclick = function () { body.textContent = text; all.remove(); };
      holder.appendChild(all);
    }
    return holder;
  }

  // ---- trace: lines with a collapsible detail ----

  var foldCount = 0;

  /*
   * A Trace line. With `detail` it is a TraceCollapsible: a trigger button (the
   * line and a chevron) and a content block that is closed unless `open`.
   * Returns { root, line, title, description, detail, setStatus(s), setOpen(b), touched }.
   */
  function traceLine(opts) {
    var line = slot(make('span', 'trace-line'), 'trace-line');
    var title = slot(make('span', 'trace-title'), 'trace-title', {});
    var part = { line: line, title: title, description: null, detail: null, touched: false };
    if (opts.glyph) { line.appendChild(traceIcon(opts.glyph)); }
    line.appendChild(title);
    part.setStatus = function (status) {
      if (status) { line.setAttribute('data-status', status); } else { line.removeAttribute('data-status'); }
    };
    part.setTitle = function (text) { title.textContent = text; };
    part.setDescription = function (text) {
      if (!text) {
        if (part.description) { part.description.remove(); part.description = null; }
        return;
      }
      if (!part.description) {
        part.description = slot(make('span', 'trace-description'), 'trace-description');
        line.appendChild(part.description);
      }
      part.description.textContent = text;
    };
    part.setTitle(opts.title || '');
    part.setStatus(opts.status);
    part.setDescription(opts.description);
    if (opts.tooltip) { line.title = opts.tooltip; }
    if (!opts.collapsible) {
      part.root = line;
      return part;
    }
    foldCount += 1;
    var root = slot(make('div', 'trace-collapsible'), 'trace-collapsible');
    var button = slot(make('button', 'trace-collapsible-trigger'), 'trace-collapsible-trigger');
    button.type = 'button';
    var content = slot(make('div', 'trace-collapsible-content'), 'trace-collapsible-content');
    var inner = slot(make('div', 'trace-collapsible-content-inner'), 'trace-collapsible-content-inner');
    content.id = 'trace-detail-' + foldCount;
    button.setAttribute('aria-controls', content.id);
    button.appendChild(line);
    button.appendChild(traceIcon('chevron'));
    content.appendChild(inner);
    root.appendChild(button);
    root.appendChild(content);
    part.setOpen = function (value) {
      button.setAttribute('aria-expanded', value ? 'true' : 'false');
      content.hidden = !value;
    };
    // The reader's own choice is kept: nothing opens or closes it afterwards.
    button.addEventListener('click', function () {
      part.touched = true;
      part.setOpen(content.hidden);
    });
    part.setOpen(!!opts.open);
    part.root = root;
    part.detail = inner;
    part.button = button;
    if (opts.tooltip) { button.title = opts.tooltip; }
    return part;
  }

  // ---- the chat ----

  /*
   * panel: the output section; its `[data-role]` parts are chat, viewport,
   * session (the list), jump (the button), live (the announcement). `active`
   * says the run is going, so the view follows its live edge.
   */
  function create(panel, active) {
    function role(name) { return panel.querySelector('[data-role="' + name + '"]'); }
    var els = { chat: role('chat'), viewport: role('viewport'), content: role('session'), jump: role('jump'), live: role('live') };
    els.content.textContent = '';
    var st = {
      active: active,
      done: false,
      tools: new Map(),
      skip: new Set(),
      prompted: null,
      trace: null,
      hooks: null,
      notes: null,
      todo: null,
      // The agent's turn has begun: its first item carries the avatar.
      turn: false,
      failed: [],
      lastSaid: null,
      working: null,
      count: 0,
      lastAnnounce: 0,
      news: { agent: 0, steps: 0 },
      onFollow: null
    };
    var scroller = global.MessageScroller.create({
      root: els.chat,
      viewport: els.viewport,
      content: els.content,
      autoScroll: active,
      defaultScrollPosition: active ? 'end' : 'start',
      onScrollable: function () { if (st.onFollow) { st.onFollow(); } }
    });
    scroller.bindButton(els.jump, 'end');

    function item(kind, anchor) {
      st.count += 1;
      var li = slot(make('li', 'chat-item chat-' + kind), 'message-scroller-item');
      li.dataset.kind = kind;
      return { li: li, id: 'item-' + st.count, anchor: !!anchor };
    }

    function put(entry) {
      scroller.append(entry.li, { messageId: entry.id, scrollAnchor: entry.anchor });
      // The working line stays last.
      if (st.working) { els.content.insertBefore(st.working, els.content.querySelector('[data-message-scroller-spacer]')); }
    }

    // Anything that is not a step ends the current trace.
    function plainItem(kind, anchor) {
      st.trace = null;
      st.hooks = null;
      st.notes = null;
      return item(kind, anchor);
    }

    function message(entry, align, variant) {
      var msg = slot(make('div', 'message'), 'message', { align: align });
      var contentEl = slot(make('div', 'message-content'), 'message-content');
      var bubble = slot(make('div', 'bubble'), 'bubble', { variant: variant, align: align });
      var bubbleContent = slot(make('div', 'bubble-content'), 'bubble-content');
      bubble.appendChild(bubbleContent);
      contentEl.appendChild(bubble);
      msg.appendChild(contentEl);
      entry.li.appendChild(msg);
      return bubbleContent;
    }

    // The first item of the agent's turn says who speaks: its avatar and name.
    function turnStart(entry) {
      if (st.turn) { return; }
      st.turn = true;
      entry.li.setAttribute('data-turn-start', '');
      var who = make('div', 'chat-who');
      var avatar = make('span', 'chat-avatar');
      avatar.setAttribute('aria-hidden', 'true');
      avatar.appendChild(icon('agent'));
      who.appendChild(avatar);
      who.appendChild(make('span', 'chat-who-name', panel.dataset.agent || 'Agent'));
      entry.li.insertBefore(who, entry.li.firstChild);
    }

    function addPrompt(data) {
      if (data.text && st.prompted === data.text) { return; }
      st.prompted = data.text;
      st.turn = false;
      var entry = plainItem('prompt', true);
      var body = message(entry, 'end', 'muted');
      body.appendChild(srOnly('You: '));
      body.appendChild(prose(data.text, 8));
      put(entry);
    }

    // Markup the server rendered and escaped, parsed inert.
    function addMarkup(target, html) {
      var parsed = new DOMParser().parseFromString(html, 'text/html');
      while (parsed.body.firstChild) { target.appendChild(document.adoptNode(parsed.body.firstChild)); }
    }

    function addAgent(data) {
      var entry = plainItem('agent', false);
      var body = message(entry, 'start', 'ghost');
      turnStart(entry);
      body.appendChild(srOnly('Agent: '));
      st.news.agent += 1;
      if (typeof data.html !== 'string') {
        st.lastSaid = String(data.text);
        body.appendChild(prose(String(data.text)));
        put(entry);
        return;
      }
      var md = make('div', 'markdown');
      addMarkup(md, data.html);
      wrapMarkdownCode(md);
      body.appendChild(md);
      // The badges of hidden marks are not part of what was said.
      var badges = md.querySelector('.answer-marks');
      st.lastSaid = badges ? md.textContent.replace(badges.textContent, '') : md.textContent;
      if (md.textContent.length > LONG_CHARS) {
        md.classList.add('clamped');
        var all = make('button', 'btn', 'Show all');
        all.type = 'button';
        all.setAttribute('data-variant', 'outline');
        all.setAttribute('data-size', 'sm');
        all.onclick = function () { md.classList.remove('clamped'); all.remove(); };
        body.appendChild(all);
      }
      put(entry);
    }

    // A step goes into the Trace at the end of the list, or opens one. A trace
    // of system lines only is hidden with them until a step of the agent joins.
    function trace() {
      if (st.trace && st.trace.li.isConnected && st.trace.li === lastItem()) { return st.trace; }
      var entry = item('trace', false);
      entry.li.setAttribute('data-system', '');
      var el = slot(make('div', 'trace'), 'trace');
      var wrap = slot(make('div', 'message'), 'message', { align: 'start' });
      var holder = slot(make('div', 'message-content'), 'message-content');
      holder.appendChild(el);
      wrap.appendChild(holder);
      entry.li.appendChild(wrap);
      entry.trace = el;
      st.hooks = null;
      st.notes = null;
      st.trace = entry;
      put(entry);
      return entry;
    }

    function lastItem() {
      var last = els.content.lastElementChild;
      while (last && (last === st.working || last.hasAttribute('data-message-scroller-spacer'))) { last = last.previousElementSibling; }
      return last;
    }

    function step(part) {
      var entry = trace();
      entry.trace.appendChild(part.root);
      entry.li.removeAttribute('data-system');
      turnStart(entry);
      st.news.steps += 1;
    }

    // ---- tools ----

    function toolTitle(data, status) { return sentence(data.summary || data.display || data.name, status); }

    function toolDetail(call, data) {
      var d = call.part.detail;
      if (data.class === 'shell') {
        call.terminal = codeBlock({ title: 'Terminal', glyph: 'shell', copy: true });
        call.terminal.add('$ ' + (data.body || data.target || ''), 'cmd');
        d.appendChild(call.terminal.root);
        call.hasDetail = true;
        return;
      }
      if (data.class === 'edit' && (data.old || data.new)) {
        var diff = codeBlock({ title: data.target || 'Edit', glyph: 'edit', copy: false });
        drawDiff(diff, data.old || '', data.new || '');
        d.appendChild(diff.root);
        call.hasDetail = true;
        return;
      }
      if (data.class === 'write' && data.body !== undefined && data.body !== null) {
        var written = codeBlock({ title: data.target || 'File', glyph: 'write', copy: true,
          copyValue: function () { return data.body; } });
        // A short file reads as the lines it adds; a long one is cut, as text.
        if (clipLines(data.body, SHOWN_LINES) === null) { written.lines(String(data.body).replace(/\n$/, ''), 'added'); } else { written.setText(data.body); }
        d.appendChild(written.root);
        call.hasDetail = true;
        return;
      }
      if (data.class === 'mcp' && /__add_comment$/.test(data.name || '') && data.fields) {
        var said = data.fields.filter(function (f) { return /^(body|text|comment)$/i.test(f.key); })[0];
        if (said) {
          var quote = make('blockquote', 'said-quote');
          quote.appendChild(prose(String(said.value), 12));
          d.appendChild(quote);
          var rest = data.fields.filter(function (f) { return f !== said; });
          if (rest.length) { d.appendChild(keyValues(rest)); }
          call.hasDetail = true;
          return;
        }
      }
      if (data.class === 'agent' && data.body) {
        d.appendChild(make('p', 'detail-label', 'Task'));
        d.appendChild(prose(data.body));
        call.hasDetail = true;
      }
      if (data.fields && data.fields.length) {
        d.appendChild(keyValues(data.fields));
        call.hasDetail = true;
      }
    }

    function addTool(data) {
      if (data.class === 'agent') { return addSubagent(data); }
      var tooltip = data.name && data.name !== data.summary ? data.name : '';
      var part = traceLine({
        glyph: data.class || 'tool',
        title: toolTitle(data, st.active ? 'running' : ''),
        status: st.active ? 'running' : '',
        description: data.class === 'mcp' ? data.display : '',
        tooltip: tooltip,
        collapsible: true
      });
      if (typeof data.added === 'number' || typeof data.removed === 'number') {
        part.line.insertBefore(diffstat(data.added || 0, data.removed || 0), part.description);
      }
      var call = { part: part, data: data, hasDetail: false, subagent: false };
      // The name beside the sentence gives way on a narrow screen.
      if (part.description && data.class === 'mcp') { part.description.setAttribute('data-kind', 'name'); }
      toolDetail(call, data);
      step(part);
      if (data.id) { st.tools.set(data.id, call); }
    }

    // Subagent: its own block (it holds a task and what came back).
    function addSubagent(data) {
      var entry = plainItem('subagent', false);
      var card = slot(make('div', 'subagent'), 'subagent', { status: st.active ? 'running' : 'done' });
      var part = traceLine({
        glyph: 'agent',
        title: toolTitle(data, st.active ? 'running' : ''),
        status: st.active ? 'running' : '',
        description: 'Sub-agent',
        tooltip: data.name,
        collapsible: true
      });
      card.appendChild(part.root);
      entry.li.appendChild(card);
      var call = { part: part, data: data, card: card, hasDetail: false, subagent: true };
      toolDetail(call, data);
      put(entry);
      st.news.steps += 1;
      if (data.id) { st.tools.set(data.id, call); }
    }

    function resultBlocks(call, data) {
      var d = call.part.detail;
      var shown = false;
      if (!data.error && /(^|__)get_issue$/.test(call.data.name || '') && fieldValue(data.fields, 'Title')) {
        d.appendChild(taskCard(data));
        return;
      }
      if (data.summary && call.data.class !== 'search') {
        d.appendChild(make('p', 'detail-label', data.summary));
        shown = true;
      }
      if (data.fields && data.fields.length) { d.appendChild(keyValues(data.fields)); shown = true; }
      if (data.table) { d.appendChild(tableView(data.table)); shown = true; }
      if (data.text) {
        var cls = call.data.class;
        if (call.terminal) {
          call.terminal.add('\n\n', '');
          call.terminal.add(data.text.replace(/^\n+/, ''), data.error ? 'err' : 'out');
          if (data.error) { call.terminal.root.setAttribute('data-variant', 'destructive'); }
        } else if (cls === 'agent') {
          d.appendChild(make('p', 'detail-label', data.error ? 'Error' : 'Result'));
          d.appendChild(prose(data.text));
        } else {
          var block = codeBlock({ title: data.error ? 'Error' : (cls === 'read' ? 'Contents' : 'Output'), copy: true,
            variant: data.error ? 'destructive' : 'default' });
          block.setText(data.text);
          d.appendChild(block.root);
        }
        shown = true;
      }
      if (!shown) { d.appendChild(make('p', 'detail-label', data.error ? 'The call failed with no message.' : '(no output)')); }
    }

    function attachResult(call, data) {
      var part = call.part;
      var failed = !!data.error;
      part.setStatus(failed ? 'error' : '');
      part.setTitle(toolTitle(call.data, failed ? 'error' : ''));
      if (call.data.class === 'search' && data.summary) { part.setDescription(data.summary); }
      if (call.card) { call.card.setAttribute('data-status', failed ? 'error' : 'done'); }
      resultBlocks(call, data);
      // Errors are marked and open, unless the reader has chosen.
      if (failed && !part.touched) { part.setOpen(true); }
      if (failed) { st.failed.push(call); }
    }

    function addResult(data) {
      if (st.skip.has(data.id)) { return; }
      var call = st.tools.get(data.id);
      if (call && call.part.root.isConnected) {
        attachResult(call, data);
        st.tools.delete(data.id);
        return;
      }
      // A result whose call is not here stands on its own.
      var part = traceLine({ glyph: 'tool', title: data.error ? 'Failed: result of a call' : 'Result of a call',
        status: data.error ? 'error' : '', collapsible: true, open: !!data.error });
      resultBlocks({ part: part, data: { class: '' } }, data);
      step(part);
    }

    // ---- other kinds ----

    function addThinking(data) {
      var part = traceLine({ glyph: 'thinking', title: 'Thought', collapsible: true });
      part.detail.appendChild(prose(data.text || '(empty)'));
      step(part);
    }

    // Hooks that follow each other are one line.
    function addHook(data) {
      var group = st.hooks;
      if (!group || group.entry !== st.trace || group.part.root !== group.entry.trace.lastElementChild) {
        var part = traceLine({ glyph: 'hook', title: '', collapsible: true });
        part.root.setAttribute('data-system', '');
        var entry = trace();
        entry.trace.appendChild(part.root);
        group = { part: part, entry: entry, rows: [], byId: new Map() };
        st.hooks = group;
      }
      var row = data.id ? group.byId.get(data.id) : null;
      if (!row) {
        row = { el: make('div', 'hook-row'), event: data.event };
        group.rows.push(row);
        group.part.detail.appendChild(row.el);
        if (data.id) { group.byId.set(data.id, row); }
      }
      row.name = data.name || data.event;
      row.finished = data.finished;
      row.ok = data.ok;
      row.el.textContent = '';
      row.el.appendChild(make('p', 'detail-label', row.name + (row.finished ? '' : ' (running)')));
      if (data.output) { row.el.appendChild(prose(data.output)); }
      var events = [];
      var running = 0;
      var failed = 0;
      group.rows.forEach(function (r) {
        if (events.indexOf(r.event) < 0) { events.push(r.event); }
        if (!r.finished) { running += 1; }
        if (!r.ok && r.finished) { failed += 1; }
      });
      var name = events.join(', ');
      var what = group.rows.length === 1 ? 'Hook ' + name : group.rows.length + ' hooks (' + name + ')';
      group.part.setTitle(what + ' ' + (running ? 'running' : (failed ? 'finished, ' + failed + ' failed' : 'finished')));
      group.part.setStatus(running ? 'running' : (failed ? 'error' : ''));
    }

    // System lines, other kinds of line and bookkeeping: one quiet line, grouped.
    function addNote(data) {
      var group = st.notes;
      if (!group || group.entry !== st.trace || group.part.root !== group.entry.trace.lastElementChild) {
        var part = traceLine({ glyph: 'note', title: '', collapsible: true });
        part.root.setAttribute('data-system', '');
        var entry = trace();
        entry.trace.appendChild(part.root);
        group = { part: part, entry: entry, n: 0, first: '' };
        st.notes = group;
      }
      group.n += 1;
      var text = data.text ? data.label + ': ' + data.text : data.label;
      if (group.n === 1) { group.first = text; }
      group.part.detail.appendChild(make('p', 'note-row', text));
      group.part.setTitle(group.n === 1 ? group.first : 'System, ' + group.n + ' notes');
    }

    function addRecord(data) {
      var part = traceLine({ glyph: 'note', title: 'Data', collapsible: true });
      part.root.setAttribute('data-system', '');
      if (data.fields && data.fields.length) { part.detail.appendChild(keyValues(data.fields)); }
      if (data.table) { part.detail.appendChild(tableView(data.table)); }
      trace().trace.appendChild(part.root);
    }

    var TODO_WORDS = { completed: 'Done: ', in_progress: 'In progress: ', pending: 'To do: ' };

    // Plan: the agent's task list is one block, rewritten as it updates it.
    function addTodos(data) {
      if (data.id) { st.skip.add(data.id); }
      if (!st.todo || !st.todo.isConnected) {
        var entry = plainItem('plan', false);
        st.todo = entry.li;
        put(entry);
      }
      var el = st.todo;
      el.textContent = '';
      var done = data.todos.filter(function (t) { return t.status === 'completed'; }).length;
      var card = slot(make('section', 'plan'), 'plan');
      var head = make('header', 'plan-header');
      head.appendChild(icon('plan'));
      head.appendChild(make('h3', 'plan-title', 'Plan'));
      head.appendChild(make('span', 'plan-progress', done + ' of ' + data.todos.length + ' done'));
      card.appendChild(head);
      var list = make('ul', 'plan-list');
      data.todos.forEach(function (todo) {
        var row = make('li', 'plan-task');
        row.setAttribute('data-status', todo.status);
        row.appendChild(make('span', 'plan-box'));
        row.appendChild(srOnly(TODO_WORDS[todo.status] || ''));
        row.appendChild(document.createTextNode(todo.text));
        list.appendChild(row);
      });
      card.appendChild(list);
      el.appendChild(card);
    }

    // Checkpoint: where the session began.
    function addStart(data) {
      var entry = plainItem('checkpoint', false);
      entry.li.setAttribute('data-system', '');
      var cp = slot(make('div', 'checkpoint'), 'checkpoint');
      var parts = ['Session started'];
      if (data.model) { parts.push(data.model); }
      if (data.cwd) { parts.push(data.cwd); }
      cp.appendChild(icon('flag'));
      cp.appendChild(make('span', 'checkpoint-text', parts.join(' · ')));
      entry.li.appendChild(cp);
      put(entry);
    }

    // Confirmation: an action that was refused.
    function addDenial(data) {
      // The refused call is already a failed step: it is marked there, not
      // twice. The stream may also repeat a refusal in its final summary, and
      // may send it before the call's result.
      var calls = st.failed.concat(Array.from(st.tools.values()));
      var matches = calls.filter(function (c) {
        return c.data.name === data.tool && (!data.target || !c.data.target || c.data.target === data.target);
      });
      var fresh = matches.filter(function (c) { return !c.denied; });
      if (!fresh.length && matches.length) { return; }
      var call = fresh[0];
      if (call && call.part.root.isConnected) {
        call.denied = true;
        var badge = make('span', 'badge', 'Not allowed');
        badge.setAttribute('data-variant', 'destructive');
        call.part.line.appendChild(badge);
        call.part.setStatus('error');
        if (call.part.detail) { call.part.detail.insertBefore(make('p', 'detail-label', 'The run’s permissions did not allow this call.'), call.part.detail.firstChild); }
        return;
      }
      var entry = plainItem('confirmation', false);
      var box = slot(make('div', 'confirmation'), 'confirmation', { state: 'denied' });
      box.setAttribute('role', 'group');
      box.setAttribute('aria-label', 'Refused action');
      box.appendChild(icon('alert'));
      var text = make('p', 'confirmation-text');
      text.appendChild(make('strong', '', 'Refused: '));
      text.appendChild(document.createTextNode(data.tool + (data.target ? ' ' + data.target : '')));
      box.appendChild(text);
      entry.li.appendChild(box);
      put(entry);
      st.news.steps += 1;
    }

    function addLimit(data) {
      var entry = plainItem('confirmation', false);
      var box = slot(make('div', 'confirmation'), 'confirmation', { state: 'limit' });
      box.setAttribute('role', 'group');
      box.setAttribute('aria-label', 'Usage limit');
      box.appendChild(icon('alert'));
      var text = make('p', 'confirmation-text');
      text.appendChild(make('strong', '', 'Usage limit: '));
      text.appendChild(document.createTextNode(data.text));
      box.appendChild(text);
      entry.li.appendChild(box);
      put(entry);
    }

    // Context: how the run ended and what it used.
    function addFinal(data) {
      var entry = plainItem('context', false);
      var box = slot(make('section', 'context'), 'context', { state: data.ok ? 'ok' : 'error' });
      var head = make('header', 'context-header');
      head.appendChild(icon(data.ok ? 'done' : 'alert'));
      head.appendChild(make('h3', 'context-title', 'Finished: ' + data.outcome));
      if (data.facts && data.facts.length) {
        var facts = data.facts.map(function (fact) { return fact[0] + ' ' + fact[1]; }).join(' · ');
        head.appendChild(make('span', 'context-facts', facts));
      }
      box.appendChild(head);
      // The last thing the agent said is usually the final answer: not twice.
      var bare = function (s) { return String(s).replace(/[^\p{L}\p{N}]+/gu, ''); };
      var same = st.lastSaid !== null && bare(data.text) === bare(st.lastSaid);
      if (data.text && !same) {
        var part = traceLine({ glyph: 'note', title: 'Final answer', collapsible: true });
        part.detail.appendChild(prose(data.text));
        var tr = slot(make('div', 'trace'), 'trace');
        tr.appendChild(part.root);
        box.appendChild(tr);
      }
      if (data.marks && !same) {
        addMarkup(box, data.marks);
      }
      entry.li.appendChild(box);
      put(entry);
    }

    // Output that is not JSON: standard output as the agent's words, standard
    // error in the error colour, a note of Aurora's as a centred line.
    function addPlain(data) {
      var last = lastItem();
      var kind = 'plain-' + data.stream;
      if (data.stream !== 'x' && last && last.dataset.kind === kind && !last.querySelector('button') &&
          last.textContent.length + data.text.length < LONG_CHARS) {
        last.querySelector('.prose-text').appendChild(document.createTextNode('\n' + data.text));
        return;
      }
      var entry = plainItem(kind, false);
      if (data.stream === 'x') {
        var cp = slot(make('div', 'checkpoint'), 'checkpoint');
        cp.appendChild(make('span', 'checkpoint-text', data.text));
        entry.li.appendChild(cp);
      } else {
        var body = message(entry, 'start', data.stream === 'e' ? 'destructive' : 'ghost');
        body.appendChild(prose(data.text));
        if (data.stream === 'e') { body.insertBefore(srOnly('Error output: '), body.firstChild); }
      }
      put(entry);
    }

    function one(data) {
      switch (data.kind) {
        case 'prompt': addPrompt(data); break;
        case 'agent': addAgent(data); break;
        case 'thinking': addThinking(data); break;
        case 'tool': addTool(data); break;
        case 'todos': addTodos(data); break;
        case 'result': addResult(data); break;
        case 'record': addRecord(data); break;
        case 'hook': addHook(data); break;
        case 'start': addStart(data); break;
        case 'final': addFinal(data); break;
        case 'denial': addDenial(data); break;
        case 'limit': addLimit(data); break;
        case 'status':
        case 'other': addNote(data); break;
        case 'note': break;
        default: addPlain(data);
      }
    }

    function working(on) {
      if (on && !st.working) {
        var li = make('li', 'chat-working');
        li.setAttribute('data-message-scroller-transient', '');
        li.appendChild(make('span', 'work-dot'));
        li.appendChild(make('span', '', 'Working'));
        st.working = li;
        els.content.insertBefore(li, els.content.querySelector('[data-message-scroller-spacer]'));
      } else if (!on && st.working) {
        st.working.remove();
        st.working = null;
      }
    }

    // A polite, short sentence for the live edge, at most once in a while.
    function announce(force) {
      var news = st.news;
      if (!els.live || (!news.agent && !news.steps && !force)) { return; }
      var now = Date.now();
      // Held back, not lost: the counts go out with the next sentence.
      if (!force && (now - st.lastAnnounce < ANNOUNCE_EVERY_MS || !scroller.isFollowing())) { return; }
      st.news = { agent: 0, steps: 0 };
      st.lastAnnounce = now;
      var parts = [];
      if (news.agent) { parts.push('The agent replied.'); }
      if (news.steps) { parts.push(news.steps === 1 ? '1 new step.' : news.steps + ' new steps.'); }
      els.live.textContent = force || parts.join(' ');
    }

    function trim() {
      while (els.content.children.length > MAX_ITEMS) {
        var first = els.content.firstElementChild;
        if (!first || first.hasAttribute('data-message-scroller-spacer')) { break; }
        scroller.remove(first);
        st.trimmed = true;
      }
    }

    return {
      scroller: scroller,
      state: st,
      els: els,
      // Items from the server, in order; nothing is rebuilt, so what the
      // reader opened stays open.
      append: function (items) {
        items.forEach(one);
        working(st.active && !st.done);
        trim();
        announce(false);
      },
      // The run is over: calls still waiting for a result are not running.
      finish: function (summary) {
        st.done = true;
        working(false);
        Array.prototype.forEach.call(els.content.querySelectorAll('[data-status="running"]'), function (el) {
          el.removeAttribute('data-status');
        });
        if (summary) { announce(summary); }
      },
      // Follow on or off, as the checkbox says.
      follow: function (on) {
        if (on) { scroller.scrollToEnd({ behavior: 'auto' }); } else { scroller.release(); }
      },
      setFollowListener: function (fn) { st.onFollow = fn; },
      destroy: function () { scroller.destroy(); }
    };
  }

  global.AuroraChat = { create: create, sentence: sentence };
}(window));
