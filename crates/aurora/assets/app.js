/* Aurora page script. No framework: plain DOM, fetch against the JSON API,
   re-fetched HTML fragments for the board and the activity list, and one
   EventSource for live updates. Everything is event-delegated on `document`,
   so swapping a fragment needs no re-wiring. */
(function () {
  'use strict';

  var body = document.body;
  var page = body.dataset.page;
  // The project of the page, and the one the actions are about: that of the
  // open window while there is one.
  var pageProject = body.dataset.project || '';
  var project = pageProject;

  function $(selector, root) { return (root || document).querySelector(selector); }
  function $$(selector, root) { return Array.prototype.slice.call((root || document).querySelectorAll(selector)); }

  // ---- small helpers ----

  // Longer than any exit in the stylesheet.
  var LEAVE_MS = 350;

  function toast(message, kind) {
    var holder = $('#toasts');
    if (!holder) { return; }
    var item = document.createElement('div');
    item.className = 'toast' + (kind === 'error' ? ' error' : '');
    item.textContent = message;
    holder.appendChild(item);
    setTimeout(function () {
      item.classList.add('leaving');
      // Not `transitionend`: with reduced motion there is none.
      setTimeout(function () { item.remove(); }, LEAVE_MS);
    }, kind === 'error' ? 8000 : 4000);
  }

  // Aurora's own question in place of the browser's. Resolves true only when
  // agreed; Escape, Cancel and the backdrop all say no.
  var questions = 0;
  function ask(question, yes) {
    var make = function (tag, parent, text) {
      var element = document.createElement(tag);
      if (text) { element.textContent = text; }
      parent.appendChild(element);
      return element;
    };
    // The question is the title; what follows it explains.
    var cut = question.indexOf('?') + 1 || question.length;
    var dialog = make('dialog', document.body);
    dialog.className = 'dialog';
    var box = make('div', dialog);
    var header = make('header', box);
    var id = 'ask-' + (++questions);
    make('h2', header, question.slice(0, cut)).id = id;
    dialog.setAttribute('aria-labelledby', id);
    var rest = question.slice(cut).trim();
    if (rest) {
      make('p', header, rest).id = id + '-about';
      dialog.setAttribute('aria-describedby', id + '-about');
    }
    var footer = make('footer', box);
    var no = make('button', footer, 'Cancel');
    no.type = 'button';
    no.className = 'btn';
    no.dataset.variant = 'outline';
    no.autofocus = true;
    var agree = make('button', footer, yes);
    agree.type = 'button';
    agree.className = 'btn';
    agree.dataset.variant = 'destructive';
    no.addEventListener('click', function () { dialog.close(); });
    agree.addEventListener('click', function () { dialog.close('yes'); });
    dialog.showModal();
    return new Promise(function (resolve) {
      dialog.addEventListener('close', function () {
        dialog.remove();
        resolve(dialog.returnValue === 'yes');
      });
    });
  }

  function goSignIn() {
    location.href = '/sign-in?next=' + encodeURIComponent(location.pathname + location.search);
  }

  function api(method, path, payload, requestId) {
    var options = { method: method, credentials: 'same-origin', headers: { 'X-Requested-With': 'aurora' } };
    if (requestId) { options.headers['Idempotency-Key'] = requestId; }
    if (payload !== undefined) {
      options.headers['Content-Type'] = 'application/json';
      options.body = JSON.stringify(payload);
    }
    return fetch('/api/v1' + path, options).then(function (res) {
      return res.text().then(function (text) {
        var data = null;
        if (text) { try { data = JSON.parse(text); } catch (err) { data = null; } }
        if (res.status === 401) { goSignIn(); throw new Error('You are signed out.'); }
        if (!res.ok) {
          var failure = new Error((data && data.error) || 'The request failed (' + res.status + ').');
          failure.status = res.status;
          throw failure;
        }
        return data;
      });
    }, function () {
      throw new Error('Could not reach the server.');
    });
  }

  function message(element, text, kind) {
    if (!element) { return; }
    element.textContent = text || '';
    element.classList.toggle('error', kind === 'error');
    element.classList.toggle('saved', kind === 'saved');
  }

  function fieldMessage(element) {
    var field = element.closest('.field');
    return field ? $('.field-msg', field) : null;
  }

  function colorize(root) {
    $$('[data-color]', root).forEach(function (el) {
      if (/^#[0-9a-fA-F]{6}$/.test(el.dataset.color)) {
        el.style.setProperty('--label-color', el.dataset.color);
      }
    });
  }

  function localizeTimes(root) {
    $$('time[data-ts]', root).forEach(function (el) {
      var date = new Date(Number(el.dataset.ts));
      if (!isNaN(date.getTime())) { el.title = date.toLocaleString(); }
    });
  }

  function fetchFragment(path) {
    return fetch(path, { credentials: 'same-origin', headers: { 'X-Requested-With': 'aurora' } }).then(function (res) {
      if (res.status === 401) { goSignIn(); return null; }
      if (!res.ok) { return null; }
      return res.text();
    }, function () { return null; });
  }

  function parseFragment(html) {
    var template = document.createElement('template');
    template.innerHTML = html;
    return template.content.firstElementChild;
  }

  // ---- things opened over the page ----

  // A card, a document or a team opens in a window over whatever page the
  // person is on, and closing it leaves them there. There is one window at a
  // time: a link from one to another puts the other in its place, with the way
  // back on top of its list. The address keeps what is open after the `#`.

  // What is open: { kind: 'card', 'doc' or 'team', href, dialog }.
  var thing = null;
  // What the person came through, as { href, part, name }.
  var trail = [];
  // What had the focus before the first window, and the page's own `#`.
  var opener = null;
  var homeHash = '';
  var thingTicket = 0;
  // What waits for the answer about typed text.
  var leaveNext = null;
  // The page behind shows something that has changed and does not follow.
  var behindStale = false;
  var NOT_OPENED = 'This could not be opened. It may be gone, or the server cannot be reached.';

  // What an address leads to when that is a window; null for a page.
  function thingAt(address) {
    var url = new URL(address, location.href);
    if (url.origin !== location.origin) { return null; }
    var path = url.pathname;
    var found = /^\/p\/(\w+)\/(\d+)(?:\/(changes|artifacts))?$/.exec(path);
    if (found) {
      return {
        kind: 'card', project: found[1], number: found[2], part: found[3] || 'task',
        address: found[3] ? path + url.search + url.hash : '', anchor: found[3] ? '' : url.hash.slice(1)
      };
    }
    found = /^\/p\/(\w+)\/runs\/(\d+)$/.exec(path);
    if (found) { return { kind: 'run', project: found[1], address: path }; }
    found = /^(\/p\/\w+\/documents\/\d+)(\/history(\/\d+)?)?$/.exec(path);
    if (found) {
      return { kind: 'doc', href: found[1], part: found[2] ? 'history' : 'text', address: found[3] ? path : '' };
    }
    found = url.hash && /^\/p\/(\w+)$/.exec(path);
    var card = found && /^#card-(\d+)\/([\w-]+)$/.exec(url.hash);
    if (card) { return { kind: 'card', project: found[1], number: card[1], part: card[2] }; }
    if (/^\/agents\/\d+$/.test(path)) { return { kind: 'team', href: path }; }
    var team = path === '/settings/teams' && url.searchParams.get('team');
    if (team) { return { kind: 'team', href: path + '?team=' + team, part: url.searchParams.get('section') || '' }; }
    return null;
  }

  // The window the page's own `#` names.
  function thingNamed(hash) {
    var found = /^#card-(?:([A-Z0-9]+)-)?(\d+)\/([\w-]+)$/.exec(hash);
    if (found && (found[1] || pageProject)) {
      return { kind: 'card', project: found[1] || pageProject, number: found[2], part: found[3] };
    }
    found = /^#doc-([A-Z0-9]+)-(\d+)\/([\w-]*)$/.exec(hash);
    if (found) { return { kind: 'doc', href: '/p/' + found[1] + '/documents/' + found[2], part: found[3] }; }
    found = /^#team-window-(\d+)\/([\w-]*)$/.exec(hash);
    return found ? { kind: 'team', href: '/settings/teams?team=' + found[1], part: found[2] } : null;
  }

  function cardHref(key, number) { return '/p/' + key + '/' + number; }

  function thingIs(at) {
    return !!thing && thing.href === (at.kind === 'card' ? cardHref(at.project, at.number) : at.href);
  }

  // `how.back`: the way back was taken. `how.beside`: one of the same list.
  // Neither adds to what the person came through.
  function openThing(at, how) {
    if (at.kind === 'run') { openRun(at, how); return; }
    if (thingIs(at)) { showInThing(at); return; }
    leaveThing(function () { showThing(at, how || {}); });
  }

  // Only the run itself says which card it belongs to.
  function openRun(at, how) {
    var ticket = ++thingTicket;
    fetchFragment(at.address).then(function (html) {
      if (ticket !== thingTicket) { return; }
      var part = html && partOf(html);
      if (!part || !part.dataset.issueNumber) { toast(NOT_OPENED, 'error'); return; }
      openThing({ kind: 'card', project: at.project, number: part.dataset.issueNumber, part: 'runs', address: at.address }, how);
    });
  }

  function showThing(at, how) {
    var ticket = ++thingTicket;
    if (at.kind === 'card') { openPanel(at, how); return; }
    fetchFragment(at.href).then(function (html) {
      if (ticket !== thingTicket) { return; }
      var holder = holderOf(html);
      if (!holder) { toast(NOT_OPENED, 'error'); return; }
      placeThing(holder, at, how);
    });
  }

  // Another part of what is already open.
  function showInThing(at) {
    var dialog = thing.dialog;
    if (thing.kind === 'card') {
      if (at.anchor && showInCard(at.anchor)) { return; }
      if (!at.address) { showPart(dialog, at.part); return; }
      afterDraft(cardSection(at.part), function () { openCardPart(at.part, at.address); });
    } else if (at.address) {
      openRevision(at.address);
    } else {
      if (at.part === 'history') { showList($('[data-section="history"]', dialog)); }
      showPart(dialog, at.part || '');
    }
  }

  // The holder of a window out of what the server sent.
  function holderOf(html) {
    var holder = html && new DOMParser().parseFromString(html, 'text/html').querySelector('[data-thing]');
    return holder ? document.importNode(holder, true) : null;
  }

  // Notes what is opened and where from; the window before it goes.
  function enterThing(next, how) {
    var before = thing;
    if (!before) {
      trail = [];
      opener = document.activeElement;
      homeHash = /^#[\w-]+\/[\w-]*$/.test(location.hash) ? '' : location.hash;
      behindStale = false;
    } else if (!how.back && !how.beside && before.href !== next.href) {
      trail.push({ href: before.href, part: shownPart(before.dialog), name: $('.window-about strong', before.dialog).textContent });
    }
    thing = next;
    project = next.project || pageProject;
    connectWindow(next.project || '');
    // A modal dialog covers the rest of the page, messages included.
    next.dialog.appendChild($('#toasts'));
    if (!next.dialog.open) { next.dialog.showModal(); }
    if (!before || before.dialog === next.dialog) { return; }
    if (before.kind === 'card') { dropCard(); } else { before.dialog.close(); before.holder.remove(); }
  }

  // Puts a document or a team on the screen.
  function placeThing(holder, at, how) {
    var fresh = $('dialog.window', holder);
    var next = {
      kind: fresh.id === 'doc-window' ? 'doc' : 'team', href: holder.dataset.thing,
      project: holder.dataset.projectKey, holder: holder, dialog: fresh
    };
    if (thing && thing.dialog.id === fresh.id) {
      // The next document takes the place of this one; the window stays.
      next.holder = thing.holder;
      next.dialog = thing.dialog;
      enterThing(next, how);
      redrawThing(holder);
    } else {
      $$('[data-thing]').forEach(function (old) { if (old !== holder && !(thing && thing.holder === old)) { old.remove(); } });
      if (!holder.isConnected) { body.appendChild(holder); }
      enterThing(next, how);
      dressThing(holder);
    }
    if (at.part || !shownPart(next.dialog)) { showPart(next.dialog, at.part || ''); }
    else { showPart(next.dialog); next.dialog.setAttribute('data-picked', ''); }
    showTrail();
    if (at.address && next.kind === 'doc') { openRevision(at.address); }
    $('.window-body', next.dialog).focus({ preventScroll: true });
  }

  function dressThing(root) {
    colorize(root);
    localizeTimes(root);
    startAgentForm();
    keepRefused(thing.dialog);
  }

  // Fresh content for the open window, which itself stays.
  function redrawThing(holder) {
    var dialog = thing.dialog;
    var fresh = $('dialog.window', holder);
    var beside = dialog.parentElement;
    ['aria-label', 'data-address'].forEach(function (name) {
      if (fresh.hasAttribute(name)) { dialog.setAttribute(name, fresh.getAttribute(name)); }
    });
    dialog.removeAttribute('data-dirty');
    dialog.removeAttribute('data-editing');
    var others = Array.from(fresh.parentElement.children).filter(function (other) { return other !== fresh; });
    dialog.replaceChildren.apply(dialog, Array.from(fresh.childNodes).concat($('#toasts')));
    Array.from(beside.children).forEach(function (other) { if (other !== dialog) { other.remove(); } });
    others.forEach(function (other) { beside.appendChild(other); });
    dressThing(beside);
  }

  // Draws the open document or team again where the person is in it. `part`
  // shows that section instead.
  function refreshThing(part) {
    var open = thing;
    if (!open || open.kind === 'card') { return Promise.resolve(); }
    return fetchFragment(open.href).then(function (html) {
      if (thing !== open) { return; }
      var holder = holderOf(html);
      if (!holder) { toast('This could not be loaded again.', 'error'); return; }
      redrawKept(holder, part);
    });
  }

  function redrawKept(holder, part) {
    var dialog = thing.dialog;
    var name = part || shownPart(dialog);
    var picked = dialog.hasAttribute('data-picked');
    var top = part ? 0 : $('.window-body', dialog).scrollTop;
    var focused = dialog.contains(document.activeElement) ? document.activeElement.id : '';
    var one = !part && $('[data-section="history"][data-loaded] > [data-part]', dialog);
    redrawThing(holder);
    var section = one && $('[data-section="history"]', dialog);
    if (section) {
      section.setAttribute('data-loaded', '');
      showLoaded(section, one);
    }
    showPart(dialog, name);
    dialog.toggleAttribute('data-picked', picked);
    showTrail();
    $('.window-body', dialog).scrollTop = top;
    var target = (focused && document.getElementById(focused)) || $('.window-body', dialog);
    target.focus({ preventScroll: true });
  }

  // The way back, on top of the list.
  function showTrail() {
    var nav = $('.window-nav', thing.dialog);
    var old = $('.window-from', nav);
    if (old) { old.remove(); }
    if (!trail.length) { return; }
    var back = document.createElement('button');
    back.type = 'button';
    back.className = 'window-from';
    back.dataset.action = 'window-from';
    var name = document.createElement('span');
    name.textContent = '← ' + trail[trail.length - 1].name;
    back.appendChild(name);
    nav.insertBefore(back, nav.firstChild);
  }

  function goBack() {
    leaveThing(function () {
      var last = trail.pop();
      var at = thingAt(last.href);
      at.part = last.part;
      showThing(at, { back: true });
    });
  }

  // Runs `then` at once, or after the person said that typed text may go.
  function leaveThing(then) {
    if (!thing) { then(); return; }
    var dialog = thing.dialog;
    // A field saves when it loses the focus.
    if (document.activeElement && dialog.contains(document.activeElement)) { document.activeElement.blur(); }
    if (thing.kind === 'card') {
      afterDraft(dialog, then);
    } else if (dialog.hasAttribute('data-dirty')) {
      leaveNext = then;
      document.getElementById(dialog.id + '-leave').showModal();
    } else {
      then();
    }
  }

  function closeThing() {
    leaveThing(function () {
      if (!thing) { return; }
      var dialog = thing.dialog;
      dialog.close();
      // The `close` event only comes with a later frame: do not wait for it.
      if (thing && thing.dialog === dialog) { thingClosed(); }
    });
  }

  // The window is gone: the page is as it was.
  function thingClosed() {
    var closed = thing;
    thing = null;
    trail = [];
    leaveNext = null;
    thingTicket += 1;
    project = pageProject;
    connectWindow('');
    body.appendChild($('#toasts'));
    if (closed.kind === 'card') {
      dropCard();
    } else {
      // It stays while it fades, unless something else is opened.
      setTimeout(function () { if (!thing || thing.holder !== closed.holder) { closed.holder.remove(); } }, LEAVE_MS);
    }
    keepAddress(homeHash);
    if (/^#chain-/.test(homeHash)) { window.dispatchEvent(new HashChangeEvent('hashchange')); }
    if (behindStale) { location.reload(); return; }
    // By number: a live update may have replaced the card that was clicked.
    var number = closed.kind === 'card' && closed.project === pageProject && closed.href.split('/').pop();
    var link = (opener && opener !== body && opener.isConnected && opener) ||
      (number && ($('#board .card[data-number="' + number + '"] .card-link') || $('#board a[data-card="' + number + '"]')));
    if (link) { link.focus({ preventScroll: true }); }
    refreshBoard(false);
  }

  // The plain address of what is shown, for somebody else.
  function copyThingLink() {
    var address = thing.href;
    var part = shownPart(thing.dialog);
    if (thing.kind === 'card') {
      if (part === 'changes' || part === 'artifacts') { address += '/' + part; }
      if (part === 'runs' && shownRun()) { address = '/p/' + project + '/runs/' + shownRun(); }
    } else if (part === 'history') {
      address += '/history';
    }
    if (!navigator.clipboard) { toast(location.origin + address); return; }
    navigator.clipboard.writeText(location.origin + address)
      .then(function () { toast('Link copied.'); }, function () { toast(location.origin + address); });
  }

  function plainClick(event) {
    return !event.defaultPrevented && event.button === 0 && !event.ctrlKey && !event.metaKey &&
      !event.shiftKey && !event.altKey;
  }

  // The link a plain click would follow in this tab. Links in a drawing have
  // no usable `target` and `href` of their own, so the attributes are read.
  function linkOf(event) {
    var link = plainClick(event) && event.target.closest && event.target.closest('a[href]');
    return link && !link.hasAttribute('target') && !link.hasAttribute('download') &&
      !link.hasAttribute('data-leave') ? link : null;
  }

  function startThings() {
    startPanel();
    document.addEventListener('click', function (event) {
      var link = linkOf(event);
      var at = link && thingAt(link.getAttribute('href'));
      if (!at) { return; }
      event.preventDefault();
      if (link.dataset.part) { at.part = link.dataset.part; }
      if (commandOpen()) { closeCommand(); }
      openThing(at, { beside: !!link.closest('.doc-window .window-nav') });
    });
    document.addEventListener('click', function (event) {
      var button = event.target.closest && event.target.closest('.window [data-action]');
      var action = button && button.dataset.action;
      if (action === 'window-from') { goBack(); }
      else if (action === 'copy-window-link') { copyThingLink(); }
      else if (action === 'doc-revisions') { showList(button.closest('[data-section]')); }
    });
    document.addEventListener('submit', sendTeamForm);
    // An address of a thing was opened itself: the page behind is the one drawn.
    var served = $('[data-thing]');
    var at = thingAt(location.href) || (served && { part: '' }) || null;
    var panel = $('#card-panel');
    if (panel && panel.hasAttribute('data-served')) {
      history.replaceState(history.state, '', '/p/' + pageProject);
      serveCard(at && at.kind === 'card' ? (at.address && at.address.split('#')[1]) || at.anchor : '');
      return;
    }
    if (served) {
      var named = thingNamed(location.hash);
      if (named && named.href === served.dataset.thing && named.part) { at.part = named.part; }
      var doc = $('#doc-window', served);
      history.replaceState(history.state, '', doc ? documentsPath() : '/settings/teams');
      // The server has drawn the revision the address names.
      placeThing(served, { part: at.part }, {});
      return;
    }
    at = thingNamed(location.hash);
    if (at) { openThing(at); }
  }

  // ---- the card window ----

  // The card whose window is open; the server draws what is in the window.
  var panelCard = null;
  var panelLoad = 0;
  // The empty window.
  var panelBlank = null;

  // The card the actions are about.
  function cardNumber() { return panelCard ? panelCard.number : null; }

  function cardShown() { return panelCard !== null; }

  // After a change that redraws the whole card.
  function reloadCard() { if (panelCard) { loadPanel(panelCard); } }

  function stopOutputIn(root) {
    var output = root && $('#run-output', root);
    if (output && output.outputState) { outputStop(output.outputState); }
  }

  // Puts a card into the window; false when the text is no such card (signed
  // out, gone, a server error). A part fetched on its own that the person is
  // looking at stays as it is.
  function showCard(card, html) {
    var panel = $('#card-panel');
    var old = $('.window-box', panel);
    var fresh = new DOMParser().parseFromString(html, 'text/html').querySelector('.window-box[data-issue-number]');
    if (!fresh || fresh.dataset.issueNumber !== card.number) { return false; }
    fresh = document.importNode(fresh, true);
    var first = !card.loaded;
    var name = first ? card.part : shownPart(panel);
    var scroll = first ? 0 : $('.window-body', old).scrollTop;
    var focused = old.contains(document.activeElement) ? document.activeElement.id : '';
    var section = $('[data-section="' + name + '"]', fresh);
    var kept = section && $('[data-section="' + name + '"][data-loaded] > [data-part]', old);
    if (kept) {
      section.setAttribute('data-loaded', '');
      showLoaded(section, kept);
    }
    old.replaceWith(fresh);
    cardDrawn(card, fresh);
    var picked = panel.hasAttribute('data-picked');
    if (first && section && card.address) { openCardPart(name, card.address); }
    else { showPart(panel, section ? name : 'task'); }
    panel.toggleAttribute('data-picked', picked);
    showTrail();
    $('.window-body', panel).scrollTop = scroll;
    if (first && card.anchor) { showInCard(card.anchor); }
    // The redraw may have taken the focused control with it.
    var target = (focused && document.getElementById(focused)) ||
      (!panel.contains(document.activeElement) && $('.window-body', panel));
    if (target) { target.focus({ preventScroll: true }); }
    return true;
  }

  function cardDrawn(card, box) {
    card.id = box.dataset.issueId;
    card.loaded = true;
    $('#card-panel').setAttribute('aria-label', 'Card ' + box.dataset.title);
    colorize(box);
    localizeTimes(box);
    $$('[data-field]', box).forEach(remember);
  }

  function loadPanel(card) {
    var ticket = ++panelLoad;
    card.loading = true;
    card.missed = false;
    return fetchFragment(card.href).then(function (html) {
      if (ticket !== panelLoad || panelCard !== card) { return; }
      card.loading = false;
      if (!html || !showCard(card, html)) {
        if (card.loaded) { toast('The card could not be loaded again.', 'error'); return; }
        if (trail.length) { goBack(); } else { closeThing(); }
        toast(NOT_OPENED, 'error');
        return;
      }
      // Something changed while the page was on its way.
      if (card.missed) { refreshRuns(); refreshActivity(); scheduleCommentsRefresh(); }
    });
  }

  function newPanelCard(at) {
    return {
      number: String(at.number), project: at.project, href: cardHref(at.project, at.number), part: at.part || 'task',
      address: at.address || '', anchor: at.anchor || '', id: null, loaded: false, loading: false, missed: false
    };
  }

  // `at` as `thingAt` gives it.
  function openPanel(at, how) {
    var panel = $('#card-panel');
    var card = newPanelCard(at);
    stopOutputIn(panel);
    enterThing({ kind: 'card', href: card.href, project: card.project, dialog: panel }, how || {});
    panelCard = card;
    commentsWanted = false;
    $('.window-box', panel).replaceWith(panelBlank.cloneNode(true));
    panel.dataset.address = 'card-' + card.project + '-' + card.number;
    // On a phone a card opens on what it says, not on the list.
    panel.setAttribute('data-picked', '');
    $('.window-body', panel).focus();
    loadPanel(card);
  }

  // The card the server has drawn into the window already.
  function serveCard(anchor) {
    var panel = $('#card-panel');
    var box = $('.window-box', panel);
    var card = newPanelCard({ project: box.dataset.projectKey, number: box.dataset.issueNumber });
    panel.removeAttribute('data-served');
    panel.removeAttribute('open');
    enterThing({ kind: 'card', href: card.href, project: card.project, dialog: panel }, {});
    panelCard = card;
    panel.dataset.address = 'card-' + card.project + '-' + card.number;
    cardDrawn(card, box);
    var part = $('[data-section]:not([hidden]) > [data-part]', box);
    if (part) { dressPart(part); }
    showPart(panel);
    panel.setAttribute('data-picked', '');
    $('.window-body', panel).focus({ preventScroll: true });
    if (anchor) { showInCard(anchor); }
  }

  function openNewCard(number) {
    // The person may have opened something while the board loaded.
    if (thing || commandOpen()) { return; }
    openPanel({ project: project, number: number });
  }

  // Typed text that closing would throw away. A field with `data-field` saves
  // itself, so it is not one.
  function panelDraft(root) {
    return $$('textarea:not([data-field])', root).some(function (area) {
      var form = area.closest('form');
      return !(form && form.hidden) && area.value !== area.defaultValue;
    });
  }

  // Does it at once, or after the person said that typed text may go.
  function afterDraft(root, then) {
    if (!panelDraft(root)) { then(); return; }
    leaveNext = then;
    $('#card-panel-leave').showModal();
  }

  function dropCard() {
    var panel = $('#card-panel');
    stopOutputIn(panel);
    panelCard = null;
    commentsWanted = false;
    if (panel.open) { panel.close(); }
    // The card stays while the window fades, unless one is opened again.
    setTimeout(function () {
      if (!panelCard) { $('.window-box', panel).replaceWith(panelBlank.cloneNode(true)); }
    }, LEAVE_MS);
  }

  function cardSection(name) { return $('[data-section="' + name + '"]', $('#card-panel')); }

  // Loads something of the card into its section and shows that section.
  function openCardPart(name, href) {
    var card = panelCard;
    var section = cardSection(name);
    var hash = href.indexOf('#') < 0 ? '' : href.slice(href.indexOf('#') + 1);
    section.setAttribute('data-loaded', '');
    showPart($('#card-panel'), name);
    return loadPart(section, href).then(function (fresh) {
      if (!fresh || panelCard !== card) { return; }
      var target = hash && document.getElementById(hash);
      if (target && fresh.contains(target)) { showInCard(hash); }
    });
  }

  // Scrolls to what lies below the fold; what is near the top stays there.
  function showLow(target) {
    if (target.getBoundingClientRect().top > window.innerHeight * 0.6) { target.scrollIntoView({ block: 'center' }); }
  }

  // Back from one of a list, a run or a revision, to the list.
  function showList(section) {
    var list = $(':scope > [data-list]', section);
    if (!list) { return; }
    stopOutputIn(section);
    list.hidden = false;
    $(':scope > [data-part]', section).hidden = true;
    section.removeAttribute('data-loaded');
  }

  function showInCard(id) {
    var target = document.getElementById(id);
    var section = target && target.closest('#card-panel [data-section]');
    if (!section) { return false; }
    if (section.hidden) { showPart($('#card-panel'), section.dataset.section); }
    for (var at = target.closest('details'); at; at = at.parentElement.closest('details')) { at.open = true; }
    showLow(target);
    return true;
  }

  // What a form of the card answers: a part of the card or all of it.
  function showAnswer(card, section, html) {
    if (panelCard !== card) { return true; }
    var part = section && partOf(html, section.dataset.section);
    if (!part) { return showCard(card, html); }
    var holder = $('#card-panel .window-body');
    var top = holder.scrollTop;
    placePart(section, part);
    holder.scrollTop = top;
    var problem = $('[role="alert"]:not(:empty), .alert[data-variant="destructive"]', part);
    if (problem) { problem.scrollIntoView({ block: 'nearest' }); }
    return true;
  }

  // The person's approval of the plan the button was shown with. A plan that
  // changed since is refused: show it again, as it is now.
  function approvePlan(button) {
    var card = panelCard;
    var path = '/projects/' + encodeURIComponent(project) + '/issues/' + card.number + '/approve';
    var again = function () {
      if (panelCard !== card) { return; }
      return loadPanel(card).then(refreshChats);
    };
    button.disabled = true;
    var body = { plan: button.dataset.shown, resume: button.hasAttribute('data-resume') };
    api('POST', path, body).then(function () {
      toast('The plan is approved.', 'success');
      refreshBoard(false);
      return again();
    }).catch(function (error) {
      button.disabled = false;
      toast(error.message, 'error');
      return again();
    });
  }

  // Shows the card and its chats again, so what is in the way is looked at anew.
  function recheckStart(card) {
    if (panelCard !== card) { return Promise.resolve(); }
    return loadPanel(card).then(refreshChats);
  }

  // A setting of the project that stands in the way of a plan, changed here.
  function fixStart(button, setting, body) {
    var card = panelCard;
    button.disabled = true;
    api('PUT', '/projects/' + encodeURIComponent(project) + setting, body).then(function () {
      return recheckStart(card);
    }).catch(function (error) {
      button.disabled = false;
      toast(error.message, 'error');
    });
  }

  function startPanel() {
    var panel = $('#card-panel');
    if (!panel || typeof panel.showModal !== 'function') { return; }
    panelBlank = $('#card-panel-blank').content.firstElementChild;
    panel.addEventListener('click', function (event) {
      if (event.defaultPrevented || event.button !== 0 || event.ctrlKey || event.metaKey ||
          event.shiftKey || event.altKey) { return; }
      var link = event.target.closest('a[href]');
      if (link && link.getAttribute('href').charAt(0) === '#' && showInCard(link.getAttribute('href').slice(1))) {
        event.preventDefault();
        return;
      }
      // The section already shown, pressed again: back to its beginning.
      var line = event.target.closest('.window-nav [data-show]');
      var section = line && line.hasAttribute('aria-current') && cardSection(line.dataset.show);
      if (section && section.hasAttribute('data-loaded')) {
        if (section.dataset.src) { afterDraft(section, function () { loadPart(section, section.dataset.src); }); }
        else { showList(section); }
      }
      var button = event.target.closest('[data-action]');
      var action = button && button.dataset.action;
      if (action === 'card-runs') {
        showList(cardSection('runs'));
      } else if (action === 'approve-plan') {
        approvePlan(button);
      } else if (action === 'allow-integration') {
        fixStart(button, '/integration', { allowed: true });
      } else if (action === 'allow-outside-cycle') {
        fixStart(button, '/cycle-requirement', { required: false });
      } else if (action === 'raise-limit') {
        fixStart(button, '/coordinator', { daily_limit: Number(button.dataset.limit) });
      } else if (action === 'recheck-start') {
        recheckStart(panelCard);
      } else if (action === 'card-leave') {
        $('#card-panel-leave').close();
        var next = leaveNext;
        leaveNext = null;
        if (next) { next(); }
      } else if (action === 'pick-labels') {
        button.setAttribute('aria-expanded', String(button.closest('fieldset').toggleAttribute('data-all')));
      }
    });
    panel.addEventListener('change', function (event) {
      var pair = event.target.closest('.change-pair');
      if (pair) { pair.requestSubmit(); }
    });
    // Forms that go to the server would leave the page: send them from here
    // and show what the answer holds, a refusal included.
    document.addEventListener('submit', function (event) {
      var form = event.target;
      if (event.defaultPrevented || !panelCard || !panel.contains(form)) { return; }
      event.preventDefault();
      var card = panelCard;
      var section = form.closest('[data-section]');
      // A field may be called `action` or `method`.
      var address = form.getAttribute('action') || (section && section.dataset.src);
      var values = new URLSearchParams(new FormData(form, event.submitter));
      if (form.getAttribute('method') !== 'post') {
        openCardPart(section.dataset.section, address.split(/[?#]/)[0] + '?' + values);
        return;
      }
      fetch(address, {
        method: 'POST', credentials: 'same-origin', headers: { 'X-Requested-With': 'aurora' }, body: values
      }).then(function (res) { return res.status === 401 ? goSignIn() : res.text(); }).then(function (html) {
        if (html && !showAnswer(card, section, html)) { throw new Error('no answer to show'); }
      }).catch(function () {
        toast('That could not be saved.', 'error');
        if (panelCard === card) { loadPanel(card); }
      });
    });
  }

  // ---- board: refresh ----

  var dragging = null;
  var refreshTimer = null;
  var refreshWanted = false;

  function typingInBoard() {
    var active = document.activeElement;
    var board = $('#board');
    return !!(board && active && board.contains(active) && /^(INPUT|SELECT|TEXTAREA)$/.test(active.tagName));
  }

  function syncBoardOptions(columns, picker) {
    var selection = picker.value;
    if (columns.length !== picker.options.length || columns.some(function (column, i) {
      return column.dataset.columnId !== picker.options[i].value;
    })) {
      picker.replaceChildren.apply(picker, columns.map(function (column) {
        return new Option('', column.dataset.columnId);
      }));
      if (columns.some(function (column) { return column.dataset.columnId === selection; })) {
        picker.value = selection;
      }
    }
    columns.forEach(function (column, i) {
      var title = $('h2', column).textContent;
      var count = $('.count', column);
      var label = count ? title + ' (' + count.textContent + ')' : title;
      if (picker.options[i].text !== label) { picker.options[i].text = label; }
    });
  }

  function layoutBoard(root) {
    var picker = $('#board-status');
    if (!root || !picker) { return; }
    var page = root.closest('.board-page');
    var board = $('.board', root);
    // The list of ideas alone, without columns.
    if (!board) {
      picker.parentElement.hidden = true;
      page.style.removeProperty('--board-content-width');
      return;
    }
    var columns = $$('.column', board);
    syncBoardOptions(columns, picker);
    var host = page.parentElement;
    var hostStyle = getComputedStyle(host);
    var available = host.clientWidth - parseFloat(hostStyle.paddingLeft) - parseFloat(hostStyle.paddingRight);
    var style = getComputedStyle(board);
    var padding = parseFloat(style.paddingLeft) + parseFloat(style.paddingRight);
    var columnWidth = parseFloat(style.getPropertyValue('--board-column-width'));
    var gap = parseFloat(style.columnGap);
    var fits = Math.floor((available - padding + gap) / (columnWidth + gap));
    var compact = columns.length > 1 && fits <= 1;
    var shown = compact ? 1 : Math.max(1, columns.length);
    var boardWidth = padding + shown * columnWidth + (shown - 1) * gap;
    // Never narrower than the list alone is.
    if ($('.ideas', root)) { boardWidth = Math.max(boardWidth, 1100); }
    page.style.setProperty('--board-content-width', Math.min(available, boardWidth) + 'px');
    if (compact && !board.classList.contains('board-single-status')) {
      var focused = document.activeElement.closest('#board .column');
      if (focused) { picker.value = focused.dataset.columnId; }
    }
    picker.parentElement.hidden = !compact;
    board.classList.toggle('board-single-status', compact);
    columns.forEach(function (column) {
      column.hidden = compact && column.dataset.columnId !== picker.value;
    });
  }

  function startBoardLayout() {
    var page = $('.board-page');
    var picker = $('#board-status');
    if (!page || !picker) { return; }
    picker.addEventListener('change', function () { layoutBoard($('#board')); });
    var width;
    new ResizeObserver(function (entries) {
      if (width === entries[0].contentRect.width) { return; }
      width = entries[0].contentRect.width;
      layoutBoard($('#board'));
    }).observe(page.parentElement);
    layoutBoard($('#board'));
  }

  function refreshBoard(force) {
    var board = $('#board');
    if (!board) { return Promise.resolve(); }
    if (!force && (dragging || typingInBoard())) { refreshWanted = true; return Promise.resolve(); }
    refreshWanted = false;
    return fetchFragment('/p/' + encodeURIComponent(pageProject) + '/board').then(function (html) {
      var current = $('#board');
      if (!html || !current) { return; }
      var fresh = parseFragment(html);
      if (!fresh) { return; }
      var active = document.activeElement;
      var held = active && current.contains(active) ? active : null;
      var focused = held && held.classList.contains('card-link') ? held.closest('.card').dataset.number : null;
      var again = held && held.dataset.card ? 'a[data-card="' + held.dataset.card + '"][data-part="' + held.dataset.part + '"]' :
        held && held.hasAttribute('aria-controls') ? '[aria-controls="' + held.getAttribute('aria-controls') + '"]' : null;
      var tops = {};
      $$('.cards', current).forEach(function (list) { tops[list.dataset.columnId] = list.scrollTop; });
      var places = cardPlaces();
      var left = $('.board', current) ? $('.board', current).scrollLeft : 0;
      current.replaceWith(fresh);
      layoutBoard(fresh);
      if ($('.board', fresh)) { $('.board', fresh).scrollLeft = left; }
      var choice = $('.board-choice');
      if (choice) { choice.hidden = !fresh.hasAttribute('data-ideas'); }
      var summary = $('#board-summary');
      if (summary) { summary.textContent = fresh.dataset.summary; }
      $$('.cards', fresh).forEach(function (list) { list.scrollTop = tops[list.dataset.columnId] || 0; });
      var link = focused && $('.card[data-number="' + focused + '"] .card-link', fresh);
      if (link && !link.closest('.column').hidden) { link.focus({ preventScroll: true }); }
      colorize(fresh);
      localizeTimes(fresh);
      tickElapsed();
      applyBoardFilter();
      // Once the folds are open again.
      if (again && $(again, fresh)) { $(again, fresh).focus({ preventScroll: true }); }
      slideCards(places);
    });
  }

  // ---- board: movement ----

  // A card that changed its place slides there from where it was: note the
  // places, change the board, then call `slideCards` with what was noted.
  var MOVE_MS = 260;
  var moveTimer = null;

  function cardPlaces() {
    var places = {};
    $$('#board .column:not([hidden]) .card:not([hidden])').forEach(function (card) {
      // An older card that is not drawn has no place.
      if (card.offsetParent) { places[card.dataset.number] = card.getBoundingClientRect(); }
    });
    return places;
  }

  function settleCards() {
    $$('#board .flying').forEach(function (card) { card.classList.remove('flying'); });
    $$('#board .unclipped').forEach(function (list) { list.classList.remove('unclipped'); });
  }

  function slideCards(places) {
    if (window.matchMedia('(prefers-reduced-motion: reduce)').matches) { return; }
    var cards = $$('#board .column:not([hidden]) .card:not([hidden])');
    // A slide still going would be measured as the card's place.
    cards.forEach(function (card) { if (card.slide) { card.slide.cancel(); card.slide = null; } });
    clearTimeout(moveTimer);
    settleCards();
    var moved = [];
    cards.forEach(function (card) {
      var was = places[card.dataset.number];
      if (!was || !card.offsetParent || !card.animate) { return; }
      var is = card.getBoundingClientRect();
      var x = was.left - is.left;
      var y = was.top - is.top;
      // A pixel or so is the hover lift, not a move.
      if (Math.abs(x) < 2 && Math.abs(y) < 2) { return; }
      var list = card.parentNode;
      moved.push({ card: card, list: list, x: x, y: y, open: list.scrollHeight <= list.clientHeight });
    });
    moved.forEach(function (move) {
      if (move.open) { move.list.classList.add('unclipped'); }
      move.card.classList.add('flying');
      move.card.slide = move.card.animate(
        { transform: ['translate(' + move.x + 'px, ' + move.y + 'px)', 'none'] },
        { duration: MOVE_MS, easing: 'cubic-bezier(0.2, 0.8, 0.2, 1)' }
      );
    });
    if (moved.length) { moveTimer = setTimeout(settleCards, MOVE_MS); }
  }

  function scheduleBoardRefresh() {
    clearTimeout(refreshTimer);
    refreshTimer = setTimeout(function () { refreshBoard(false); }, 150);
  }

  document.addEventListener('focusout', function () {
    if (refreshWanted) { setTimeout(function () { if (refreshWanted) { refreshBoard(false); } }, 50); }
  });

  function updateCounts() {
    var columns = $$('#board .column');
    columns.forEach(function (column) {
      var count = $('.count', column);
      if (count) { count.textContent = String($$('.card:not([hidden])', column).length); }
    });
    var picker = $('#board-status');
    if (picker) { syncBoardOptions(columns, picker); }
  }

  // ---- board: drag and drop ----

  function cardAfter(list, y) {
    var cards = $$('.card:not(.dragging)', list);
    for (var i = 0; i < cards.length; i += 1) {
      var box = cards[i].getBoundingClientRect();
      // Where the card is going, not where its slide has it: otherwise the
      // dragged card would jump back and forth.
      var shift = new DOMMatrixReadOnly(getComputedStyle(cards[i]).transform).m42;
      if (y < box.top - shift + box.height / 2) { return cards[i]; }
    }
    return null;
  }

  function clearDropTargets() {
    $$('#board .column.drop-target').forEach(function (el) { el.classList.remove('drop-target'); });
  }

  function moveBody(card) {
    var column = card.closest('.column');
    var payload = { column_id: Number(column.dataset.columnId) };
    var next = card.nextElementSibling;
    if (next && next.classList.contains('card')) { payload.before = Number(next.dataset.number); }
    return payload;
  }

  function commitMove(card, origin) {
    var list = card.parentNode;
    if (list === origin.parent && card.nextElementSibling === origin.next) { return; }
    var payload = moveBody(card);
    card.dataset.columnId = String(payload.column_id);
    updateCounts();
    api('POST', '/projects/' + encodeURIComponent(project) + '/issues/' + card.dataset.number + '/move', payload)
      .then(function (moved) {
        // The removal gate left the card where it was.
        if (moved && moved.removal && moved.column_id !== payload.column_id) {
          toast('Removal requested: the card stays until a person decides.');
          return refreshBoard(true);
        }
      })
      .catch(function (err) {
        toast(err.message, 'error');
        return refreshBoard(true);
      });
  }

  document.addEventListener('dragstart', function (event) {
    var card = event.target.closest && event.target.closest('#board .card');
    if (!card) { return; }
    dragging = { card: card, parent: card.parentNode, next: card.nextElementSibling, dropped: false };
    card.classList.add('dragging');
    event.dataTransfer.effectAllowed = 'move';
    // Firefox starts no drag without data.
    event.dataTransfer.setData('text/plain', card.dataset.number);
  });

  document.addEventListener('dragover', function (event) {
    if (!dragging) { return; }
    var column = event.target.closest && event.target.closest('#board .column');
    if (!column) { return; }
    event.preventDefault();
    event.dataTransfer.dropEffect = 'move';
    clearDropTargets();
    column.classList.add('drop-target');
    var list = $('.cards', column);
    var after = cardAfter(list, event.clientY);
    if (dragging.card.nextElementSibling !== after || dragging.card.parentNode !== list) {
      var places = cardPlaces();
      list.insertBefore(dragging.card, after);
      slideCards(places);
    }
  });

  document.addEventListener('drop', function (event) {
    if (!dragging) { return; }
    var column = event.target.closest && event.target.closest('#board .column');
    if (!column) { return; }
    event.preventDefault();
    dragging.dropped = true;
    commitMove(dragging.card, dragging);
  });

  document.addEventListener('dragend', function () {
    if (!dragging) { return; }
    var done = dragging;
    dragging = null;
    done.card.classList.remove('dragging');
    clearDropTargets();
    if (!done.dropped) {
      // Dropped outside any column: put the card back where it was.
      var places = cardPlaces();
      done.parent.insertBefore(done.card, done.next);
      updateCounts();
      slideCards(places);
    }
    if (refreshWanted) { scheduleBoardRefresh(); }
  });

  // ---- buttons and forms ----

  // ---- board: new issue, filter, settings ----

  // A picker is the library's dropdown with radio items: the chosen item's
  // icon and words show on its button, its value goes in the hidden input.
  function setPicker(picker, value) {
    var items = $$('[role="menuitemradio"]', picker);
    var chosen = items.filter(function (item) { return item.dataset.value === value; })[0] || items[0];
    if (!chosen) { return; }
    items.forEach(function (item) { item.setAttribute('aria-checked', String(item === chosen)); });
    $('input[type="hidden"]', picker).value = chosen.dataset.value;
    $('.chosen', picker).innerHTML = chosen.innerHTML;
  }

  // After the library has ticked the item and closed the menu.
  document.addEventListener('click', function (event) {
    var item = event.target.closest && event.target.closest('.picker [role="menuitemradio"]');
    if (!item) { return; }
    var picker = item.closest('.picker');
    setPicker(picker, item.dataset.value);
    // A card field saves on change, which setting a hidden input does not send.
    var held = $('input[type="hidden"][data-field]', picker);
    if (held) { held.dispatchEvent(new Event('change', { bubbles: true })); }
    var form = item.closest('form[data-autosubmit]');
    if (form) { form.requestSubmit(); }
  });

  // ---- team picker search ----

  function findTeams(picker) {
    var words = $('.team-find', picker).value.trim().toLowerCase();
    var found = 0;
    $$('[role="menuitemradio"]', picker).forEach(function (item) {
      var shown = !words || (item.dataset.find || '').toLowerCase().indexOf(words) !== -1;
      item.hidden = !shown;
      item.classList.remove('active');
      // The library skips disabled items when the arrows move.
      if (shown) { item.removeAttribute('aria-disabled'); } else { item.setAttribute('aria-disabled', 'true'); }
      found += shown ? 1 : 0;
    });
    $$('[role="group"]', picker).forEach(function (group) {
      group.hidden = !$('[role="menuitemradio"]:not([hidden])', group);
    });
    $('.team-none', picker).hidden = found > 0;
    if (picker.refresh) { picker.refresh(); }
  }

  document.addEventListener('input', function (event) {
    if (event.target.classList.contains('team-find')) { findTeams(event.target.closest('.picker')); }
  });

  // The library takes typed letters for its own type-ahead; in the search box
  // they are text, so only the keys that move through the list reach it.
  document.addEventListener('keydown', function (event) {
    var box = event.target;
    if (!box.classList || !box.classList.contains('team-find')) { return; }
    if (event.key === 'Enter') {
      event.preventDefault();
      event.stopPropagation();
      var picker = box.closest('.picker');
      var item = $('[role="menuitemradio"].active:not([hidden])', picker) ||
        $('[role="menuitemradio"]:not([hidden])', picker);
      if (item) { item.click(); }
      return;
    }
    if (['Escape', 'ArrowDown', 'ArrowUp', 'Tab'].indexOf(event.key) === -1) { event.stopPropagation(); }
  }, true);

  // Sent by the library as a menu opens.
  document.addEventListener('basecoat:popover', function (event) {
    var picker = event.detail && event.detail.source;
    if (!picker || !picker.classList.contains('team-picker')) { return; }
    var box = $('.team-find', picker);
    box.value = '';
    // After the library has shown the list and focused it.
    setTimeout(function () {
      findTeams(picker);
      box.focus({ preventScroll: true });
    }, 60);
  });

  // Status starts at the column whose "+" was pressed.
  function openNewIssue(columnId) {
    var dialog = $('#new-issue');
    if (!dialog) { return; }
    var form = $('form', dialog);
    var again = form.elements.again.checked;
    form.reset();
    form.elements.again.checked = again;
    // A hidden input keeps what was set in it through a reset.
    $$('.picker', form).forEach(function (picker) { setPicker(picker, picker.dataset.default); });
    setPicker($('#ni-column'), String(columnId));
    $$('#ni-labels-menu [aria-checked]').forEach(function (item) { item.setAttribute('aria-checked', 'false'); });
    showChosenLabels();
    message($('.field-msg', form), '');
    dialog.showModal();
    form.elements.title.focus();
  }

  function showChosenLabels() {
    var chosen = $('#ni-labels-trigger .chosen');
    if (!chosen) { return; }
    var names = $$('#ni-labels-menu [aria-checked="true"]').map(function (item) { return item.textContent.trim(); });
    chosen.textContent = names.length ? names.join(', ') : 'None';
    chosen.classList.toggle('none', !names.length);
  }

  // ---- board: folds ----

  // What the reader opened or closed, by id: a live update draws the board anew.
  var folds = {};

  function setFold(part, open) {
    if (part.tagName === 'DETAILS') { part.open = open; return; }
    var button = $('[data-action="fold"][aria-controls="' + part.id + '"]');
    part.hidden = !open;
    if (button) { button.setAttribute('aria-expanded', String(open)); }
  }

  // While the filter is on, a part with a hit is open and the others are shut.
  function applyFolds(board, filtering) {
    $$('details[id]', board).concat($$('[data-action="fold"]', board).map(function (button) {
      return document.getElementById(button.getAttribute('aria-controls'));
    })).forEach(function (part) {
      if (!part) { return; }
      var hit = filtering && !!$('[data-hit]', part);
      if (part.tagName === 'DETAILS') { part.hidden = filtering && !hit; }
      setFold(part, filtering ? hit : !!folds[part.id]);
    });
    $$('[data-long]', board).forEach(function (part) {
      part.toggleAttribute('data-all', filtering || !!folds[longName(part)]);
    });
  }

  function longName(part) {
    var named = part.id ? part : part.closest('[id]');
    return 'all-' + (part.dataset.columnId || named.id);
  }

  document.addEventListener('click', function (event) {
    var summary = event.target.closest && event.target.closest('#board details[id] > summary');
    if (summary) { folds[summary.parentElement.id] = !summary.parentElement.open; }
    var button = event.target.closest && event.target.closest('#board [data-action]');
    if (!button) { return; }
    if (button.dataset.action === 'fold') {
      var part = document.getElementById(button.getAttribute('aria-controls'));
      folds[part.id] = part.hidden;
      setFold(part, part.hidden);
    } else if (button.dataset.action === 'show-older') {
      var long = button.closest('[data-long]');
      folds[longName(long)] = true;
      long.setAttribute('data-all', '');
    }
  });

  // Within a group any tick matches; every group with a tick must match.
  function applyBoardFilter() {
    var board = $('#board');
    var input = $('#board-filter');
    if (!board || !input) { return; }
    var words = input.value.trim().toLowerCase();
    var ticked = $$('#board-filter-menu [aria-checked="true"]');
    var rules = {};
    ticked.forEach(function (item) {
      (rules[item.dataset.rule] = rules[item.dataset.rule] || []).push(item.dataset.value);
    });
    var field = { label: 'labels', team: 'team', cycle: 'cycle' };
    var filtering = !!(words || ticked.length);
    function matches(card) {
      var shown = !words || (card.dataset.text || '').indexOf(words) !== -1;
      Object.keys(rules).forEach(function (rule) {
        var have = (card.dataset[field[rule]] || '').split(' ').filter(Boolean);
        shown = shown && rules[rule].some(function (value) {
          // "My teams" holds several ids.
          return value === '' ? have.length === 0 : value.split(' ').some(function (one) { return have.indexOf(one) !== -1; });
        });
      });
      return shown;
    }
    function mark(el, hit, shown) {
      el.toggleAttribute('data-hit', filtering && hit);
      el.hidden = filtering && !shown;
    }
    // An idea is found by its own words, then with all its tasks, or by a task.
    $$('.idea, .card', board).forEach(function (holder) {
      var own = matches(holder);
      var found = 0;
      $$('.idea-task', holder).forEach(function (task) {
        var hit = matches(task);
        found += hit ? 1 : 0;
        mark(task, hit, hit || own);
      });
      holder.hidden = filtering && !own && !found;
    });
    $$('.idea-done, .idea-loose .idea-task', board).forEach(function (line) {
      var hit = matches(line);
      mark(line, hit, hit);
    });
    board.toggleAttribute('data-filtering', filtering);
    applyFolds(board, filtering);
    updateCounts();
    var count = $('#board-filter-trigger .filter-count');
    if (count) { count.textContent = String(ticked.length); count.hidden = !ticked.length; }
  }

  function clearBoardFilter() {
    $$('#board-filter-menu [aria-checked="true"]').forEach(function (item) { item.setAttribute('aria-checked', 'false'); });
    var input = $('#board-filter');
    if (input) { input.value = ''; }
    applyBoardFilter();
  }

  // A tickable menu line flips and the menu stays open, so several can be
  // picked. Taken while capturing, before the library closes the menu.
  document.addEventListener('click', function (event) {
    var item = event.target.closest && event.target.closest('#board-filter-menu [role="menuitemcheckbox"], #ni-labels-menu [role="menuitemcheckbox"], .rules-menu [role="menuitemcheckbox"]');
    if (!item) { return; }
    event.stopPropagation();
    item.setAttribute('aria-checked', String(item.getAttribute('aria-checked') !== 'true'));
    if (item.closest('#ni-labels-menu')) {
      showChosenLabels();
    } else if (item.closest('.rules-menu')) {
      applyListFilter();
    } else {
      applyBoardFilter();
    }
  }, true);

  document.addEventListener('input', function (event) {
    if (event.target.id === 'board-filter') { applyBoardFilter(); }
  });

  // A click on the backdrop of the library's dialog lands on the dialog itself.
  document.addEventListener('click', function (event) {
    var target = event.target;
    if (target.tagName === 'DIALOG' && target.classList.contains('dialog')) { target.close(); }
  });

  document.addEventListener('click', function (event) {
    var button = event.target.closest && event.target.closest('[data-action]');
    if (!button) { return; }
    var action = button.dataset.action;
    if (action === 'new-issue') {
      openNewIssue(button.dataset.columnId);
    } else if (action === 'clear-board-filter') {
      clearBoardFilter();
    } else if (action === 'new-project') {
      openNewProject();
    } else if (action === 'close-dialog') {
      button.closest('dialog').close();
    } else if (action === 'open-dialog' && $('#' + button.dataset.dialog + '[data-sections]')) {
      openWindow($('#' + button.dataset.dialog), button.dataset.at);
    } else if (action === 'open-dialog') {
      openDialog(button);
    } else if (action === 'inbox-words') {
      var reply = document.getElementById(button.getAttribute('aria-controls'));
      reply.hidden = !reply.hidden;
      button.setAttribute('aria-expanded', String(!reply.hidden));
      if (!reply.hidden) { $('.input', reply).focus(); }
    } else if (action === 'show-all-rows') {
      document.getElementById(button.dataset.list).removeAttribute('data-collapsed');
      button.remove();
    } else if (action === 'clear-list-filter') {
      clearListFilter();
    } else if (action === 'cycle-state') {
      setCycleState(button);
    } else if (action === 'coordinator-state') {
      setCoordinatorState(button);
    } else if (action === 'pin-notes-row') {
      documentRowAction(button, 'PUT', '/notes', { document_id: Number(button.dataset.documentId) },
        'Pinned for the agents.');
    } else if (action === 'unpin-notes-row') {
      documentRowAction(button, 'DELETE', '/notes', undefined, 'Unpinned.');
    } else if (action === 'archive-document-row') {
      documentRowAction(button, 'POST', '/documents/' + button.dataset.documentId + '/archive', undefined,
        'Archived ' + button.dataset.title + '. Restore it from its window.');
    } else if (action === 'project-view') {
      setProjectView(button.dataset.view, true);
    } else if (action === 'clear-project-filter') {
      var filter = $('#project-filter');
      filter.value = '';
      filterProjects();
      filter.focus();
    } else if (action === 'copy-key') {
      copyKey(button.dataset.key);
    } else if (action === 'close-command') {
      closeCommand();
    } else if (action === 'sign-out') {
      api('POST', '/auth/sign-out').then(function () { location.href = '/sign-in'; },
        function (err) { toast(err.message, 'error'); });
    } else if (action === 'archive' || action === 'unarchive') {
      issueAction(button, action);
    } else if (action === 'save-description') {
      saveField($('#f-description'));
    } else if (action === 'edit-card') {
      editCard(true);
    } else if (action === 'close-card-edit') {
      editCard(false);
    } else if (action === 'remove-link') {
      removeLink(button);
    } else if (action === 'save-areas') {
      saveAreas(button);
    } else if (action === 'override-hold') {
      overrideHold(button);
    } else if (action === 'show-reply' || action === 'show-edit') {
      showCommentForm(button, action === 'show-reply' ? '.reply-form' : '.comment-edit');
    } else if (action === 'hide-comment-form') {
      hideCommentForm(button.closest('form'));
    } else if (action === 'delete-comment') {
      deleteComment(button);
    } else if (action === 'copy-key') {
      copyKey(button);
    } else if (action === 'copy-text') {
      copyText(button);
    } else if (action === 'connect-mcp-client') {
      connectMcpClient(button);
    } else if (action === 'disconnect-mcp-client') {
      disconnectMcpClient(button);
    } else if (action === 'open-mcp-client') {
      mcpSetup('open', { client: button.dataset.client })
        .catch(function (err) { toast(err.message, 'error'); });
    } else if (action === 'copy-mcp-line') {
      copyMcpLine(button);
    } else if (action === 'open-vscode-mcp') {
      openVsCodeMcp(button);
    } else if (action === 'delete-agent') {
      ask('Delete this team? Its user and keys stay; the registry entry goes.', 'Delete').then(function (ok) {
        if (!ok) { return; }
        agentAction(button, function () { return api('DELETE', agentPath()); },
          function () { teamGone(); });
      });
    } else if (action === 'new-key') {
      agentAction(button, function () {
        return api('POST', '/keys', { name: 'agent key', user_id: Number(button.dataset.userId) });
      }, function (made) {
        button.disabled = false;
        showKey(made.key);
      });
    } else if (action === 'revoke-key') {
      agentAction(button, function () { return api('DELETE', '/keys/' + button.dataset.keyId); },
        function () { teamChanged(); });
    } else if (action === 'edit-document') {
      editDocument(true);
    } else if (action === 'cancel-edit') {
      showDocumentEditor(false);
    } else if (action === 'reload-document') {
      // The alert beside the button says that the text typed here goes.
      refreshThing();
    } else if (action === 'archive-document' || action === 'unarchive-document') {
      archiveDocument(button, action === 'archive-document' ? 'archive' : 'unarchive');
    } else if (action === 'remove-doc-link') {
      removeDocumentLink(button);
    } else if (action === 'restore-revision') {
      restoreRevision(button);
    } else if (action === 'edit-template') {
      editTemplate(button);
    } else if (action === 'add-template') {
      var templates = $('#team-templates');
      clearTemplateForm($('form[data-form="save-template"]', templates));
      templates.showModal();
    } else if (action === 'delete-template') {
      ask('Delete this override? The agent falls back to the next template.', 'Delete').then(function (ok) {
        if (!ok) { return; }
        agentAction(button, function () {
          return api('DELETE', agentPath() + '/templates/' + button.dataset.templateId);
        }, function () { teamChanged(); });
      });
    } else if (action === 'clear-template-form') {
      clearTemplateForm(button.closest('form'));
    } else if (action === 'insert-variable') {
      insertVariable(button.dataset.text, button.closest('dialog'));
    } else if (action === 'preview-prompt') {
      previewPrompt(button);
    } else if (action === 'preview-run') {
      previewRun(button);
    } else if (action === 'cancel-run') {
      cancelRun(button);
    } else if (action === 'start-run-now') {
      startRunNow(button);
    } else if (action === 'more-output') {
      var panel = button.closest('.run-output');
      if (panel && panel.outputState) { button.hidden = true; outputFetch(panel.outputState); }
    }
  });

  document.addEventListener('keydown', function (event) {
    if (event.key !== 'Escape') { return; }
    var commentForm = event.target.closest && event.target.closest('.reply-form, .comment-edit');
    // Escape closes the reply or edit form first, not the panel around it.
    if (commentForm) { event.preventDefault(); hideCommentForm(commentForm); return; }
    if (event.target.closest && event.target.closest('#card-edit')) { event.preventDefault(); editCard(false); }
  });

  // An open menu of the library closes itself on Escape; the panel around it
  // stays. Looked at while capturing, before the menu has closed.
  document.addEventListener('keydown', function (event) {
    if (event.key !== 'Escape') { return; }
    var menu = event.target.closest && event.target.closest('.dropdown-menu');
    if (menu && menu.querySelector(':scope > [aria-expanded="true"]')) { event.preventDefault(); }
  }, true);

  // ---- mention suggestions ----

  // Offered only in fields marked `data-mention`, whose text ends up in a
  // comment. The list sits after the textarea, so inside the panel's dialog.
  var MENTION_CHAR = /[\p{Alphabetic}\p{N}._-]/u;
  // What the server refuses before an `@`: an address or a name goes on there.
  var MENTION_BLOCKER = /[\p{Alphabetic}\p{N}._+@-]$/u;
  var mention = null;
  var mentionTimer = null;
  var mentionTicket = 0;
  var mentionDismissed = null;

  // The `@word` that ends at the caret, or null.
  function mentionToken(area) {
    var end = area.selectionStart;
    if (end !== area.selectionEnd) { return null; }
    var before = area.value.slice(0, end);
    var at = before.lastIndexOf('@');
    if (at === -1 || MENTION_BLOCKER.test(before.slice(0, at))) { return null; }
    var query = before.slice(at + 1);
    if (query.length > 100 || !Array.from(query).every(function (c) { return MENTION_CHAR.test(c); })) {
      return null;
    }
    return { at: at, end: end, query: query };
  }

  function mentionBox(area) {
    var box = area.parentNode.querySelector('.mention-box');
    if (box) { return box; }
    box = document.createElement('div');
    box.className = 'mention-box';
    var list = document.createElement('ul');
    list.id = area.id + '-mentions';
    list.className = 'mention-list';
    list.setAttribute('role', 'listbox');
    list.setAttribute('aria-label', 'People, teams and agents to mention');
    list.hidden = true;
    var status = document.createElement('p');
    status.className = 'sr-only';
    status.setAttribute('role', 'status');
    box.appendChild(list);
    box.appendChild(status);
    area.parentNode.insertBefore(box, area.nextSibling);
    area.setAttribute('aria-autocomplete', 'list');
    area.setAttribute('aria-controls', list.id);
    return box;
  }

  function closeMentions() {
    clearTimeout(mentionTimer);
    mentionTicket += 1;
    if (!mention) { return; }
    mention.list.hidden = true;
    mention.list.textContent = '';
    mention.status.textContent = '';
    mention.area.removeAttribute('aria-activedescendant');
    mention = null;
  }

  function mentionKind(kind) {
    return kind === 'agent' || kind === 'team' ? kind : 'person';
  }

  function selectMention(index, announce) {
    var options = mention.list.children;
    mention.index = (index + options.length) % options.length;
    Array.prototype.forEach.call(options, function (option, i) {
      option.setAttribute('aria-selected', String(i === mention.index));
    });
    var chosen = options[mention.index];
    mention.area.setAttribute('aria-activedescendant', chosen.id);
    chosen.scrollIntoView({ block: 'nearest' });
    var person = mention.items[mention.index];
    var text = person.name + ', ' + mentionKind(person.kind);
    mention.status.textContent = announce
      ? options.length + (options.length === 1 ? ' suggestion. ' : ' suggestions. ') + text
      : text;
  }

  function showMentions(items) {
    mention.items = items;
    mention.list.textContent = '';
    if (!items.length) {
      mention.list.hidden = true;
      mention.area.removeAttribute('aria-activedescendant');
      mention.status.textContent = 'No matching names.';
      return;
    }
    items.forEach(function (item, i) {
      var option = document.createElement('li');
      option.id = mention.list.id + '-' + i;
      option.setAttribute('role', 'option');
      var name = document.createElement('span');
      name.className = 'mention-name';
      name.textContent = item.name;
      var kind = document.createElement('span');
      kind.className = 'badge';
      kind.setAttribute('data-variant', 'outline');
      kind.textContent = mentionKind(item.kind);
      option.appendChild(name);
      option.appendChild(kind);
      mention.list.appendChild(option);
    });
    mention.list.hidden = false;
    selectMention(0, true);
  }

  function updateMentions(area) {
    var token = mentionToken(area);
    if (!token) { mentionDismissed = null; closeMentions(); return; }
    if (mentionDismissed && mentionDismissed.area === area && mentionDismissed.at === token.at) { return; }
    if (mention && mention.area !== area) { closeMentions(); }
    if (!mention) {
      var box = mentionBox(area);
      mention = { area: area, list: box.firstChild, status: box.lastChild, items: [], index: 0 };
    }
    mention.token = token;
    // Until the answer comes, nothing that no longer matches may be inserted.
    var wanted = token.query.toLowerCase();
    var still = mention.items.filter(function (item) { return item.name.toLowerCase().indexOf(wanted) !== -1; });
    if (still.length !== mention.items.length) { showMentions(still); }
    clearTimeout(mentionTimer);
    var ticket = ++mentionTicket;
    mentionTimer = setTimeout(function () {
      api('GET', '/projects/' + encodeURIComponent(project) + '/mention-candidates?q=' +
        encodeURIComponent(token.query)).then(function (items) {
        if (ticket === mentionTicket && mention && document.activeElement === area) { showMentions(items); }
      }, function () {
        // Writing goes on without suggestions.
        if (ticket === mentionTicket) { closeMentions(); }
      });
    }, 120);
  }

  function insertMention(index) {
    var area = mention.area;
    var item = mention.items[index];
    var token = mentionToken(area);
    closeMentions();
    if (!item || !token) { return; }
    var spaced = area.value.charAt(token.end) === ' ';
    var text = '@' + item.name + (spaced ? '' : ' ');
    area.focus();
    area.setSelectionRange(token.at, token.end);
    // `insertText` is what keeps the browser's undo working.
    if (!document.execCommand('insertText', false, text)) {
      area.setRangeText(text, token.at, token.end, 'end');
      area.dispatchEvent(new Event('input', { bubbles: true }));
    }
    if (spaced) { area.setSelectionRange(area.selectionStart + 1, area.selectionStart + 1); }
    closeMentions();
  }

  function startMentions() {
    document.addEventListener('focusin', function (event) {
      // The live region has to exist before it is first written to.
      if (event.target.matches && event.target.matches('textarea[data-mention]') && project) {
        mentionBox(event.target);
      }
    });
    document.addEventListener('input', function (event) {
      if (event.isComposing || !project || !event.target.matches('textarea[data-mention]')) { return; }
      updateMentions(event.target);
    });
    document.addEventListener('compositionend', function (event) {
      if (project && event.target.matches('textarea[data-mention]')) { updateMentions(event.target); }
    });
    // Capture: an open list takes its keys before the forms and the panel do.
    document.addEventListener('keydown', function (event) {
      if (!mention || event.target !== mention.area || event.isComposing) { return; }
      var key = event.key;
      if (/^(ArrowLeft|ArrowRight|Home|End|PageUp|PageDown)$/.test(key)) { closeMentions(); return; }
      if (event.ctrlKey || event.metaKey || event.altKey || event.shiftKey || mention.list.hidden) {
        if (key !== 'Escape') { return; }
      }
      if (key === 'ArrowDown' || key === 'ArrowUp') {
        selectMention(mention.index + (key === 'ArrowDown' ? 1 : -1));
      } else if (key === 'Enter' || key === 'Tab') {
        insertMention(mention.index);
      } else if (key === 'Escape' && !mention.list.hidden) {
        mentionDismissed = { area: mention.area, at: mention.token.at };
        closeMentions();
      } else {
        return;
      }
      event.preventDefault();
      event.stopPropagation();
    }, true);
    // Keeps the focus, and with it the caret, in the textarea.
    document.addEventListener('mousedown', function (event) {
      if (event.target.closest('.mention-list')) { event.preventDefault(); }
    });
    document.addEventListener('click', function (event) {
      if (!mention) { return; }
      var option = event.target.closest('.mention-list [role="option"]');
      if (option) {
        insertMention(Array.prototype.indexOf.call(mention.list.children, option));
      } else if (!event.target.closest('.mention-list')) {
        // A click may have moved the caret.
        closeMentions();
      }
    });
    document.addEventListener('focusout', function (event) {
      if (mention && event.target === mention.area) { closeMentions(); }
    });
  }

  // ---- command search ----

  // Pages are the sidebar's own links; cards come from the search API. The
  // results are real links, so Enter, Tab and a middle click work on their own.
  var commandTimer = null;
  var commandTicket = 0;
  var commandWaiting = false;
  var commandEnter = false;
  var commandReturn = null;

  function commandOpen() {
    var dialog = $('#command-search');
    return !!(dialog && dialog.open);
  }

  function commandItem(href, parts) {
    var item = document.createElement('li');
    var link = document.createElement('a');
    link.href = href;
    parts.forEach(function (part) {
      var span = document.createElement('span');
      span.className = part[0];
      span.textContent = part[1];
      link.appendChild(span);
    });
    item.appendChild(link);
    return item;
  }

  function commandLinks() {
    return $$('#command-search .command-results a').filter(function (link) {
      return !link.closest('[hidden]');
    });
  }

  function startProjectNavigation() {
    var main = $('.rail .main-nav[data-nav-user]');
    if (!main) { return; }
    var key = 'aurora.navigation.project.' + main.dataset.navUser;
    var template = $('#remembered-project-links');
    var targets = $$('[data-remember-project]');
    function restore() {
      var last;
      try {
        if (project) { sessionStorage.setItem(key, project); return; }
        last = sessionStorage.getItem(key);
      } catch (_) { return; }
      if (!template || !last || !/^[A-Z][A-Z0-9]{1,9}$/.test(last)) { return; }
      targets.forEach(function (target) {
        if (target.dataset.projectKey === last) { return; }
        var links = template.content.cloneNode(true);
        var mobile = target.dataset.rememberProject === 'menu';
        $$('[data-project-path]', links).forEach(function (link) {
          link.href = '/p/' + encodeURIComponent(last) + link.dataset.projectPath;
          link.className = mobile ? 'btn menu-link' : 'rail-link';
          if (mobile) {
            link.dataset.variant = 'ghost';
            $('.rail-name', link).classList.remove('rail-name');
          }
        });
        target.replaceChildren(links);
        target.dataset.projectKey = last;
        if (!mobile) { target.setAttribute('aria-label', 'Project ' + last); }
        target.hidden = false;
        var list = $('#command-pages');
        if (list) { list.replaceChildren(); }
      });
    }
    restore();
    window.addEventListener('pageshow', function (event) { if (event.persisted) { restore(); } });
  }

  function commandPages() {
    var list = $('#command-pages');
    if (list.firstChild) { return; }
    $$('.rail nav a').forEach(function (link) {
      var name = $('.rail-name', link).cloneNode(true);
      $$('.chip', name).forEach(function (chip) { chip.remove(); });
      var place = link.closest('.project-nav');
      list.appendChild(commandItem(link.getAttribute('href'),
        [['command-name', name.textContent.trim()], ['meta', place ? place.dataset.projectKey : '']]));
    });
    list.appendChild(commandItem('/search', [['command-name', 'Search page'], ['meta', '']]));
  }

  function commandCards(query, ticket) {
    fetch('/api/v1/search?kind=issue&limit=8&q=' + encodeURIComponent(query),
      { credentials: 'same-origin', headers: { 'X-Requested-With': 'aurora' } }).then(function (res) {
      if (res.status === 401) { goSignIn(); }
      return res.ok ? res.json() : Promise.reject(res.status);
    }).then(function (data) {
      if (ticket !== commandTicket) { return; }
      var list = $('#command-cards');
      list.textContent = '';
      data.hits.forEach(function (hit) {
        if (!hit.issue) { return; }
        list.appendChild(commandItem('/p/' + encodeURIComponent(hit.project) + '/' + hit.issue.number,
          [['key', hit.issue.identifier], ['command-name', hit.issue.title]]));
      });
      commandDone(list.children.length, list.children.length ? '' : 'No card found.');
    }).catch(function () {
      // Words the search refuses (only punctuation, say) end up here too.
      if (ticket === commandTicket) { commandDone(0, 'Cards could not be searched.'); }
    });
  }

  function commandDone(count, note) {
    commandWaiting = false;
    $('#command-cards-part').hidden = count === 0;
    $('#command-status').textContent = note || count + (count === 1 ? ' card found.' : ' cards found.');
    if (commandEnter) { commandFollow(); }
  }

  function commandFollow() {
    commandEnter = false;
    var first = commandLinks()[0];
    if (first) { first.click(); }
  }

  function commandChanged() {
    var query = $('#command-q').value.trim();
    var wanted = query.toLowerCase();
    var shown = 0;
    $$('#command-pages li').forEach(function (item) {
      item.hidden = $('.command-name', item).textContent.toLowerCase().indexOf(wanted) === -1;
      if (!item.hidden) { shown += 1; }
    });
    $('#command-pages-part').hidden = shown === 0;
    var all = $('#command-all');
    all.href = '/search?q=' + encodeURIComponent(query);
    all.textContent = 'Search everything for “' + query + '”';
    $('#command-all-part').hidden = query === '';
    // Earlier cards belong to earlier words.
    $('#command-cards').textContent = '';
    $('#command-cards-part').hidden = true;
    $('#command-status').textContent = query === '' ? '' : 'Searching…';
    clearTimeout(commandTimer);
    var ticket = ++commandTicket;
    commandWaiting = query !== '';
    commandEnter = false;
    if (commandWaiting) { commandTimer = setTimeout(function () { commandCards(query, ticket); }, 150); }
  }

  function openCommand() {
    var dialog = $('#command-search');
    if (dialog.open) { return; }
    commandReturn = document.activeElement;
    commandPages();
    $('#command-q').value = '';
    commandChanged();
    dialog.showModal();
    $('#command-q').focus();
  }

  function closeCommand() {
    if (!commandOpen()) { return; }
    $('#command-search').close();
    clearTimeout(commandTimer);
    commandTicket += 1;
    if (commandReturn && document.contains(commandReturn)) { commandReturn.focus(); }
  }

  function startCommandSearch() {
    var dialog = $('#command-search');
    if (!dialog || typeof dialog.showModal !== 'function') { return; }
    var input = $('#command-q');
    var button = $('#search-button');
    if (button) { button.setAttribute('aria-haspopup', 'dialog'); }
    document.addEventListener('keydown', function (event) {
      if (!(event.ctrlKey || event.metaKey) || event.altKey || event.shiftKey ||
          String(event.key).toLowerCase() !== 'k') { return; }
      // An open card, document or team is left to itself: leaving it could
      // lose typed text.
      if (thing) { return; }
      event.preventDefault();
      if (commandOpen()) { closeCommand(); } else { openCommand(); }
    });
    // `/` opens it too, unless the person is typing somewhere.
    document.addEventListener('keydown', function (event) {
      if (event.key !== '/' || event.ctrlKey || event.metaKey || event.altKey) { return; }
      var target = event.target;
      if (target && (/^(INPUT|TEXTAREA|SELECT)$/.test(target.tagName) || target.isContentEditable)) { return; }
      if (!button || thing || commandOpen()) { return; }
      event.preventDefault();
      openCommand();
    });
    if (button) {
      button.addEventListener('click', function (event) {
        // A modified click still opens the search page in a new tab or window.
        if (event.ctrlKey || event.metaKey || event.shiftKey || event.altKey) { return; }
        event.preventDefault();
        openCommand();
      });
    }
    input.addEventListener('input', commandChanged);
    dialog.addEventListener('keydown', function (event) {
      if (event.key === 'Escape') {
        // A search field would use the first Escape to empty itself.
        event.preventDefault();
        closeCommand();
        return;
      }
      if (event.isComposing) { return; }
      var links = commandLinks();
      var at = links.indexOf(document.activeElement);
      if (event.key === 'Enter' && event.target === input) {
        event.preventDefault();
        // A page that matches comes first; otherwise wait for the cards.
        if (commandWaiting && $('#command-pages-part').hidden) { commandEnter = true; } else { commandFollow(); }
      } else if (event.key === 'ArrowDown' && (event.target === input || at !== -1)) {
        event.preventDefault();
        if (links[at + 1]) { links[at + 1].focus(); }
      } else if (event.key === 'ArrowUp' && at !== -1) {
        event.preventDefault();
        (at === 0 ? input : links[at - 1]).focus();
      }
    });
    // A link to a part of this page does not load another one.
    dialog.addEventListener('click', function (event) {
      if (event.target === dialog) { closeCommand(); return; }
      if (event.target.closest('a') && !event.ctrlKey && !event.metaKey && !event.shiftKey) {
        dialog.close();
      }
    });
    dialog.addEventListener('cancel', function (event) {
      event.preventDefault();
      closeCommand();
    });
    // Coming back to a page the browser kept: it is shown without the dialog.
    window.addEventListener('pagehide', closeCommand);
  }

  function withBusy(form, work) {
    // A button and the message may stand outside the form, tied to it by its id.
    var buttons = $$('button', form);
    var out = $('.field-msg', form);
    if (form.id) {
      buttons = buttons.concat($$('button[form="' + form.id + '"]'));
      out = out || $('[data-message-for="' + form.id + '"]');
    }
    buttons.forEach(function (b) { b.disabled = true; });
    message(out, '');
    return work().then(function () {
      buttons.forEach(function (b) { b.disabled = false; });
    }, function (err) {
      buttons.forEach(function (b) { b.disabled = false; });
      message(out, err.message, 'error');
    });
  }

  // ---- agents ----

  function agentPayload(form) {
    var e = form.elements;
    var payload = {
      description: e.description.value.trim(),
      command: e.command.value.trim(),
      args: e.args.value.split(/\r?\n/).filter(function (line) { return line !== ''; }),
      instructions: e.instructions.value,
      role: e.sort.value === 'coordinator' ? 'coordinator' : 'worker',
      creates_tasks: e.creates_tasks.checked,
      manage_contexts: e.manage_contexts.checked,
      manage_automations: e.manage_automations.checked,
      manage_workflows: e.manage_workflows.checked,
      placement: e.placement.value,
      tool: e.tool.value.trim() || null,
      auto_restart: e.auto_restart.checked,
      max_concurrent: Number(e.max_concurrent.value),
      timeout_seconds: Number(e.timeout_seconds.value),
      on_assign: e.on_assign.checked,
      on_mention: e.on_mention.checked
    };
    var seconds = e.max_run_seconds.value.trim();
    payload.max_run_seconds = seconds === '' ? null : Number(seconds);
    var dollars = e.max_cost_usd.value.trim();
    payload.max_cost_micros = dollars === '' ? null : Math.round(Number(dollars) * 1e6);
    ['model', 'work_dir'].forEach(function (name) {
      payload[name] = e[name].value.trim() || null;
    });
    return payload;
  }

  // ---- agents: the Claude Code settings ----

  var AGENT_FORMS = 'form[data-form="edit-agent"]';

  function isClaude(command) {
    var file = command.trim().split(/[\\/]/).pop();
    return file.replace(/(.)\.[^.]*$/, '$1').toLowerCase() === 'claude';
  }

  function lines(text, trim) {
    return text.split(/\r?\n/).map(function (line) { return trim ? line.trim() : line; })
      .filter(function (line) { return line !== ''; });
  }

  function claudeWanted(form) {
    var e = form.elements;
    var session = e.claude_session.checked;
    return {
      command: e.command.value.trim(),
      model: e.model.value.trim() || null,
      edit_files: e.claude_edit.checked,
      aurora_tools: e.claude_aurora.checked,
      strict_mcp: e.claude_strict.checked,
      commit: e.claude_commit.checked,
      run_commands: e.claude_run.checked,
      patterns: lines(e.claude_patterns.value, true),
      folders: lines(e.claude_folders.value, true),
      // Ticking "keep one session" adds the working copy; one that was there stays.
      add_workdir: session || (form.dataset.workdir === 'true' && session === form.claudeSession),
      pass_model: e.claude_model.checked,
      extra: lines(e.extra_args.value, false)
    };
  }

  // What the arguments are built from: equal to the stored state, nothing is rebuilt.
  function claudeSnapshot(form) {
    var wanted = claudeWanted(form);
    if (!wanted.run_commands) { wanted.patterns = []; }
    if (!wanted.pass_model) { wanted.model = null; }
    wanted.session = form.elements.claude_session.checked;
    delete wanted.add_workdir;
    return JSON.stringify(wanted);
  }

  function claudeUnchanged(form) {
    return form.claudeInitial !== null && claudeSnapshot(form) === form.claudeInitial;
  }

  function composeArgs(wanted) {
    return fetch('/agents/claude-args', {
      method: 'POST',
      credentials: 'same-origin',
      headers: { 'X-Requested-With': 'aurora', 'Content-Type': 'application/json' },
      body: JSON.stringify(wanted)
    }).then(function (res) {
      return res.json().then(function (data) {
        if (!res.ok) { throw new Error(data.error || 'The request failed (' + res.status + ').'); }
        return data;
      });
    });
  }

  function refreshClaude(form) {
    var e = form.elements;
    var claude = isClaude(e.command.value);
    $$('[data-claude]', form).forEach(function (part) { part.hidden = !claude; });
    $$('[data-plain]', form).forEach(function (part) { part.hidden = claude; });
    e.claude_patterns.disabled = !e.claude_run.checked;
    $('#a-instructions-warning', form).hidden = e.instructions.value.trim() === '';
    clearTimeout(form.claudeTimer);
    var ticket = form.claudeTicket = (form.claudeTicket || 0) + 1;
    if (!claude) { return; }
    var line = $('#a-line', form);
    var out = $('#a-line-msg', form);
    if (claudeUnchanged(form)) {
      line.textContent = form.claudeLine;
      message(out, '');
      return;
    }
    form.claudeTimer = setTimeout(function () {
      composeArgs(claudeWanted(form)).then(function (made) {
        if (ticket !== form.claudeTicket) { return; }
        line.textContent = made.command_line;
        message(out, '');
      }, function (err) {
        if (ticket !== form.claudeTicket) { return; }
        line.textContent = '';
        message(out, err.message, 'error');
      });
    }, 250);
  }

  function rememberClaude(form) {
    form.claudeSession = form.elements.claude_session.checked;
    form.claudeInitial = form.dataset.stored ? claudeSnapshot(form) : null;
    form.claudeLine = $('#a-line', form).textContent;
  }

  function startAgentForm() {
    $$(AGENT_FORMS).forEach(function (form) {
      rememberClaude(form);
      ['input', 'change'].forEach(function (type) {
        form.addEventListener(type, function () { refreshClaude(form); });
      });
      // Discard: the fields have their old values only after the event.
      form.addEventListener('reset', function () { setTimeout(function () { refreshClaude(form); }); });
      refreshClaude(form);
    });
  }

  // The payload with the arguments of a Claude agent, left out when its
  // settings are untouched so that saving rewrites nothing.
  function agentArgs(form, payload) {
    if (!isClaude(payload.command)) { return Promise.resolve(payload); }
    if (claudeUnchanged(form)) {
      delete payload.args;
      return Promise.resolve(payload);
    }
    return composeArgs(claudeWanted(form)).then(function (made) {
      payload.args = made.args;
      return payload;
    });
  }

  // "Keep one session" is the agent's default context; its rules stay as they are.
  function saveSession(path, on) {
    return api('GET', path + '/context-rules').then(function (rules) {
      return api('PUT', path + '/context-rules', { rules: rules.rules, default_context: on ? 'main' : null });
    });
  }

  // The key goes into the page only here, as text, and is never put in a URL.
  function showKey(secret) {
    var box = $('#key-box');
    if (!box) { return; }
    $('#key-value', box).textContent = secret;
    $('#key-command', box).textContent = 'claude mcp add --transport http aurora ' + location.origin +
      '/mcp --header "Authorization: Bearer ' + secret + '"';
    box.hidden = false;
    box.scrollIntoView({ block: 'center' });
  }

  function copyKey(button) {
    var secret = $('#key-value').textContent;
    if (!navigator.clipboard) { toast('Select the key and copy it by hand.', 'error'); return; }
    navigator.clipboard.writeText(secret).then(function () { button.textContent = 'Copied'; },
      function () { toast('Select the key and copy it by hand.', 'error'); });
  }

  function copyText(button) {
    var failed = function () { toast('Select the text and copy it by hand.', 'error'); };
    if (!navigator.clipboard) { failed(); return; }
    var label = $('[data-copy-label]', button) || button;
    navigator.clipboard.writeText(document.getElementById(button.dataset.copy).textContent)
      .then(function () { label.textContent = 'Copied'; }, failed);
  }

  // Setting up a workflow: a role without an agent holds the button back, and
  // a chosen or dropped file goes into the text box that is sent.
  function startWorkflowSetup() {
    var form = $('.wf-setup');
    if (!form) { return; }
    var picks = $$('.wf-cast select[required]', form);
    if (picks.length) {
      var count = function () {
        var open = picks.filter(function (pick) {
          pick.classList.toggle('need', !pick.value);
          return !pick.value;
        }).length;
        $('.wf-need', form).textContent = open
          ? open + (open === 1 ? ' role needs an agent' : ' roles need an agent') : '';
        $('footer [type="submit"]', form).disabled = open > 0;
      };
      form.addEventListener('change', count);
      // The browser may put earlier choices back after this runs.
      window.addEventListener('pageshow', count);
      count();
    }
    var drop = $('.wf-drop', form);
    if (!drop) { return; }
    var name = $('.wf-drop-name', drop);
    var take = function (file) {
      if (!file) { return; }
      file.text().then(function (words) {
        form.elements.template.value = words;
        name.textContent = file.name;
      }, function () {
        name.textContent = 'The file could not be read.';
      });
    };
    $('input[type="file"]', drop).addEventListener('change', function (event) {
      take(event.target.files[0]);
    });
    ['dragover', 'dragleave', 'drop'].forEach(function (kind) {
      drop.addEventListener(kind, function (event) {
        event.preventDefault();
        drop.classList.toggle('over', kind === 'dragover');
        if (kind === 'drop') { take(event.dataTransfer.files[0]); }
      });
    });
  }

  function startMcpSetup() {
    var page = $('[data-mcp-setup]');
    if (!page) { return; }
    var original = page.dataset.mcpSetup;
    if (page.hasAttribute('data-mcp-browser-origin') && original !== location.origin) {
      var here = function (text) { return text.split(original).join(location.origin); };
      $$('[data-mcp-snippet]', page).forEach(function (snippet) { snippet.textContent = here(snippet.textContent); });
      $$('[data-line]', page).forEach(function (button) { button.dataset.line = here(button.dataset.line); });
    }
    var script = $('[data-mcp-script]', page);
    if (script) { script.addEventListener('submit', waitForClaude); }
    var line = $('#mcp-line', page);
    line.addEventListener('close', function () { $('#mcp-line-text', line).textContent = ''; });
    var dialog = $('#mcp-other', page);
    var form = $('form[data-form="mcp-key"]', dialog);
    var result = $('#mcp-key-result', dialog);
    function clearSecret() {
      $$('[data-mcp-fresh]', result).forEach(function (node) { node.textContent = ''; });
      $$('[data-copy-label]', result).forEach(function (label) { label.textContent = label.dataset.copyLabel; });
      result.hidden = true;
      form.hidden = false;
      delete form.dataset.requestId;
      delete form.dataset.requestBody;
    }
    dialog.addEventListener('close', clearSecret);
    window.addEventListener('pagehide', clearSecret);
    dialog.addEventListener('cancel', function (event) {
      if (form.getAttribute('aria-busy') === 'true') { event.preventDefault(); }
    });
  }

  function createMcpKey(form) {
    var data = { name: form.elements.name.value.trim(), scope: form.elements.scope.value };
    var body = JSON.stringify(data);
    if (form.dataset.requestBody !== body) {
      form.dataset.requestBody = body;
      form.dataset.requestId = Array.from(crypto.getRandomValues(new Uint32Array(4))).join('-');
    }
    var dialog = form.closest('dialog');
    var close = $('[aria-label="Close"]', dialog);
    var result = $('#mcp-key-result', dialog);
    form.setAttribute('aria-busy', 'true');
    close.disabled = true;
    return api('POST', '/keys', data, form.dataset.requestId).then(function (made) {
      if (!made.key) { throw new Error('This key was already made and is shown only once. Revoke it in API keys and make another.'); }
      $$('[data-mcp-fresh]', result).forEach(function (node) {
        node.textContent = node.dataset.mcpFresh.replace('ADDRESS', $('#mcp-endpoint').textContent).replace('KEY', made.key);
      });
      form.hidden = true;
      result.hidden = false;
      $('#mcp-fresh-header', result).focus();
    }).finally(function () {
      form.removeAttribute('aria-busy');
      close.disabled = false;
    });
  }

  function mcpSetup(what, data) {
    return fetch('/mcp-setup/' + what, {
      method: 'POST', credentials: 'same-origin', headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(data)
    }).then(function (response) {
      return response.json().catch(function () { return {}; }).then(function (answer) {
        if (response.ok) { return answer; }
        var failure = new Error(answer.error || 'The setup could not finish. Reload the page and try again.');
        failure.missing = answer.missing;
        throw failure;
      });
    }, function () { throw new Error('Could not reach the server.'); });
  }

  function mcpBusy(on) {
    var card = $('.mcp-main');
    $('[data-mcp-shown]', card).hidden = on;
    $('[data-mcp-busy]', card).hidden = !on;
  }

  // Claude Code reports in its card; the other apps are rows without room
  // for a message.
  function changeMcpClient(button, work, done) {
    var claude = button.dataset.client === 'claude';
    var failed = $('[data-mcp-failed]');
    var buttons = $$('[data-client]');
    buttons.forEach(function (other) { other.disabled = true; });
    failed.hidden = true;
    if (claude) { mcpBusy(true); }
    work().then(done, function (err) {
      buttons.forEach(function (other) { other.disabled = false; });
      if (!claude) { toast(err.message, 'error'); return; }
      mcpBusy(false);
      $('[data-mcp-why]', failed).textContent = err.message;
      $('[data-mcp-missing]', failed).hidden = !err.missing;
      failed.hidden = false;
    });
  }

  function connectMcpClient(button) {
    changeMcpClient(button, function () {
      return mcpSetup('connect', { client: button.dataset.client, scope: button.dataset.scope }).then(function (made) {
        if (!made.answered) { throw new Error('Aurora was added, but Claude Code could not reach it. Try again.'); }
        return made;
      });
    }, function (made) { location.href = '/settings/mcp' + (made.replaced ? '?done=replaced' : ''); });
  }

  function disconnectMcpClient(button) {
    ask('Disconnect ' + (button.dataset.client === 'claude' ? 'Claude Code' : 'Codex') + ' from Aurora?', 'Disconnect').then(function (ok) {
      if (!ok) { return; }
      changeMcpClient(button, function () { return mcpSetup('disconnect', { client: button.dataset.client }); },
        function () { location.href = '/settings/mcp'; });
    });
  }

  // A line or link that asks for a key gets a new one just before it is used.
  function mcpLine(button) {
    var line = button.dataset.line;
    if (line.indexOf('AURORA-NEW-KEY') < 0) { return Promise.resolve(line); }
    return api('POST', '/keys', { name: button.dataset.app + ', by script', scope: 'write' }).then(function (made) {
      return line.replace('AURORA-NEW-KEY', made.key);
    });
  }

  function copyMcpLine(button) {
    var label = $('[data-copy-label]', button);
    button.disabled = true;
    mcpLine(button).then(function (line) {
      var byHand = function () {
        $('#mcp-line-text').textContent = line;
        $('#mcp-line').showModal();
      };
      var copied = navigator.clipboard
        ? navigator.clipboard.writeText(line).then(function () { label.textContent = 'Copied'; }, byHand)
        : byHand();
      if (button.dataset.app === 'Claude Code') { waitForClaude(); }
      return copied;
    }).catch(function (err) { toast(err.message, 'error'); })
      .then(function () { button.disabled = false; });
  }

  function openVsCodeMcp(button) {
    mcpLine(button).then(function (entry) {
      location.href = 'vscode:mcp/install?' + encodeURIComponent(entry);
    }).catch(function (err) { toast(err.message, 'error'); });
  }

  // Claude Code on another machine connects on its own time; the page says so
  // when it has.
  var claudeWait = null;
  function waitForClaude() {
    var known = Number($('.mcp-main').dataset.mcpLatest);
    var left = 200;
    mcpBusy(true);
    clearInterval(claudeWait);
    claudeWait = setInterval(function () {
      left -= 1;
      if (left <= 0) { clearInterval(claudeWait); mcpBusy(false); return; }
      if ($('dialog[open]')) { return; }
      fetch('/mcp-setup/status', { credentials: 'same-origin', headers: { 'X-Requested-With': 'aurora' } })
        .then(function (response) { return response.ok ? response.json() : null; })
        .then(function (found) { if (found && found.latest > known) { location.reload(); } }, function () {});
    }, 3000);
  }

  function agentPath() { return '/agents/' + $('[data-agent-id]').dataset.agentId; }

  function agentAction(button, run, done) {
    button.disabled = true;
    run().then(done, function (err) {
      button.disabled = false;
      message(pageMessage(), err.message, 'error');
    });
  }

  // Where the page or the open window says what went wrong.
  function pageMessage() { return (thing && $('#page-msg', thing.dialog)) || $('#page-msg'); }

  // After a change in the window of a team. The list of the teams behind it is
  // drawn again once the window closes.
  function teamChanged(text) {
    noteTeamsStale();
    if (text) { toast(text); }
    return refreshThing();
  }

  function noteTeamsStale() {
    if ($('.settings-panel[data-tab="teams"]')) { behindStale = true; }
  }

  function teamGone() {
    noteTeamsStale();
    thing.dialog.removeAttribute('data-dirty');
    toast('The team was deleted.');
    closeThing();
  }

  // Forms of a team's window that go to the server would leave the page: the
  // answer holds the window again, a refusal included.
  function sendTeamForm(event) {
    var form = event.target;
    if (event.defaultPrevented || !thing || thing.kind !== 'team' || !thing.holder.contains(form) ||
        form.dataset.form || form.getAttribute('method') !== 'post') { return; }
    event.preventDefault();
    var open = thing;
    fetch(form.getAttribute('action'), {
      method: 'POST', credentials: 'same-origin', headers: { 'X-Requested-With': 'aurora' },
      body: new URLSearchParams(new FormData(form, event.submitter))
    }).then(function (res) {
      if (res.status === 401) { goSignIn(); }
      return res.text().then(function (html) {
        if (thing !== open) { return; }
        var holder = holderOf(html);
        if (!holder && new URL(res.url).searchParams.get('done') === 'deleted') { teamGone(); return; }
        if (!holder) { throw new Error('no answer to show'); }
        noteTeamsStale();
        redrawKept(holder, shownPart(holder));
      });
    }).catch(function () {
      toast('That could not be saved.', 'error');
      freeForm(form);
    });
  }

  // A form that did not go through can be sent again.
  function freeForm(form) {
    delete form.dataset.sending;
    $$('button[type="submit"]', form).forEach(function (button) {
      button.disabled = false;
      button.removeAttribute('aria-disabled');
    });
  }

  // ---- prompt section of the agent page ----

  var lastPromptField = null;

  document.addEventListener('focusin', function (event) {
    if (event.target.matches && event.target.matches('[data-prompt-field]')) { lastPromptField = event.target; }
  });

  // Only the issue types of the chosen project can be picked.
  function filterTypes() {
    var chosen = $('#t-project');
    var types = $('#t-type');
    if (!chosen || !types) { return; }
    $$('option[data-project]', types).forEach(function (option) {
      var match = option.dataset.project === chosen.value;
      option.hidden = !match;
      option.disabled = !match;
    });
    var selected = types.options[types.selectedIndex];
    if (selected && selected.disabled) { types.value = ''; }
  }

  document.addEventListener('change', function (event) {
    if (event.target.id === 't-project') { filterTypes(); }
  });

  function editTemplate(button) {
    var form = $('form[data-form="save-template"]');
    if (!form) { return; }
    form.elements.project.value = button.dataset.project;
    filterTypes();
    form.elements.issue_type_id.value = button.dataset.typeId || '';
    form.elements.body.value = button.dataset.body;
    message($('.field-msg', form), '');
    var dialog = form.closest('dialog');
    if (!dialog.open) { dialog.showModal(); }
    form.elements.body.focus();
    lastPromptField = form.elements.body;
  }

  function clearTemplateForm(form) {
    form.elements.body.value = '';
    form.elements.issue_type_id.value = '';
    message($('.field-msg', form), '');
  }

  // Into the field of the same dialog; the one behind it cannot be seen.
  function insertVariable(text, dialog) {
    var field = lastPromptField && dialog && dialog.contains(lastPromptField) ? lastPromptField
      : dialog && $('[data-prompt-field]', dialog);
    if (!field || !text) { return; }
    var start = field.selectionStart === undefined ? field.value.length : field.selectionStart;
    var end = field.selectionEnd === undefined ? start : field.selectionEnd;
    field.value = field.value.slice(0, start) + text + field.value.slice(end);
    var caret = start + text.length;
    field.focus();
    field.setSelectionRange(caret, caret);
    lastPromptField = field;
  }

  function previewPrompt(button) {
    var out = $('#pv-msg');
    var meta = $('#pv-meta');
    var shown = $('#pv-text');
    var payload = {
      project: $('#pv-project').value,
      number: Number($('#pv-number').value),
      trigger: $('#pv-trigger').value
    };
    var source = button.dataset.source;
    if (!payload.project || !payload.number) {
      message(out, 'Choose a project and a card number.', 'error');
      return;
    }
    if (source !== 'stored') {
      payload.template = $(source).value;
      if (payload.template.trim() === '') {
        message(out, 'That text is empty. "Preview as saved" shows what applies now.', 'error');
        return;
      }
    }
    button.disabled = true;
    message(out, '');
    api('POST', agentPath() + '/prompt-preview', payload).then(function (made) {
      // textContent: the message holds issue and comment text and is never markup.
      shown.textContent = made.text;
      shown.hidden = false;
      meta.textContent = made.chars + ' characters, written from ' + made.template_source.replace('_', ' ') +
        (made.truncated ? '. Parts were shortened to fit the limits.' : '.');
      button.disabled = false;
    }, function (err) {
      shown.hidden = true;
      meta.textContent = '';
      message(out, err.message, 'error');
      button.disabled = false;
    });
  }

  // ---- runs ----

  function previewRun(button) {
    var form = button.closest('form');
    var area = form.elements.message;
    var out = $('.field-msg', form);
    var payload = { project: form.elements.project.value, number: Number(form.elements.number.value) };
    if (!payload.project || !payload.number) {
      message(out, 'Choose a project and a card number.', 'error');
      return;
    }
    button.disabled = true;
    message(out, '');
    api('POST', agentPath() + '/prompt-preview', payload).then(function (made) {
      // The text is put in a textarea value, never parsed as markup.
      area.value = made.text;
      area.dataset.rendered = made.text;
      message(out, made.chars + ' characters, written from ' + made.template_source.replace('_', ' ') + '.', 'saved');
      button.disabled = false;
    }, function (err) {
      message(out, err.message, 'error');
      button.disabled = false;
    });
  }

  // The run open in the card's window.
  function shownRun() {
    var output = $('#card-panel [data-part]:not([hidden]) #run-output');
    return output ? output.dataset.runId : null;
  }

  function refreshRun() {
    var id = shownRun();
    if (id === null) { return Promise.resolve(); }
    return fetchFragment('/p/' + encodeURIComponent(project) + '/runs/' + id + '/live').then(function (html) {
      var current = $('#run-live');
      if (!html || !current || shownRun() !== id) { return; }
      var fresh = parseFragment(html);
      if (!fresh) { return; }
      current.replaceWith(fresh);
      localizeTimes(fresh);
    });
  }

  // The plan, the edits and the usage move without an event while the run
  // goes: the page looks again every few seconds until it ends.
  function pollRun() {
    setInterval(function () {
      var live = $('#run-live');
      if (!document.hidden && live && live.hasAttribute('data-active') && !$('[aria-expanded="true"]', live)) {
        refreshRun();
      }
    }, 4000);
  }

  function refreshRuns() {
    if (!panelCard) { return Promise.resolve(); }
    refreshRun();
    return refreshCardParts(['card-now', 'runs']);
  }

  // After something was done to a run, wherever its button was.
  function runChanged() {
    if (panelCard) { refreshRuns(); } else if (thing && thing.kind === 'team') { refreshThing(); } else if (page === 'runs') { refreshRunList(); } else { location.reload(); }
  }

  // No confirmation: the button is disabled at once and says what is going on.
  // The answer comes when the process tree is gone (at most a few seconds).
  function cancelRun(button) {
    if (button.disabled) { return; }
    var label = button.textContent;
    button.disabled = true;
    button.textContent = 'Canceling…';
    api('POST', '/runs/' + button.dataset.runId + '/cancel').then(function () {
      runChanged();
    }, function (err) {
      button.disabled = false;
      button.textContent = label;
      // The run may have ended on its own meanwhile: show what is true now.
      if (err.status === 409) { runChanged(); }
      toast(err.message, 'error');
    });
  }

  // ---- output: the transcript of a run ----
  // Polling, no sockets: GET /runs/{id}/transcript?after=<next> every second
  // while the run is active (every 3 s once nothing new has come for a while),
  // until the answer says `done`. The answer holds the raw frames (`entries`)
  // and the same lines read as a session (`items`), which assets/chat/chat.js
  // draws as a chat (and message-scroller.js scrolls). Every piece of text goes
  // in with textContent; the one exception is the agent's markdown, which the
  // server renders with its safe renderer. The server-rendered tail inside the
  // panel is what shows without script; it is replaced here.

  var PAGE_BYTES = 262144;
  var MAX_RENDERED_CHARS = 1500000;

  function outputRole(panel, name) { return $('[data-role="' + name + '"]', panel); }

  function atBottom(view) { return view.scrollTop + view.clientHeight >= view.scrollHeight - 8; }

  // The view the reader sees: the chat or the raw output.
  function outputBox(st) {
    var raw = outputRole(st.panel, 'raw');
    return outputRole(st.panel, raw && raw.checked ? 'view' : 'viewport');
  }

  function outputToEnd(st) {
    var raw = outputRole(st.panel, 'raw');
    if (raw && raw.checked) {
      var view = outputRole(st.panel, 'view');
      view.scrollTop = view.scrollHeight;
    } else if (st.chat) {
      st.chat.follow(true);
    }
  }

  // The Follow box tells whether the chat follows its live edge.
  function outputFollowing(st) {
    var follow = outputRole(st.panel, 'follow');
    if (follow && st.chat && !outputRole(st.panel, 'raw').checked) { follow.checked = st.chat.scroller.isFollowing(); }
  }

  function sessionAppend(st, items) {
    st.chat.append(items);
    if (st.done) {
      st.chat.finish(st.active ? 'The run finished.' : '');
      // Nothing is left to follow.
      var label = outputRole(st.panel, 'follow-label');
      if (label) { label.hidden = true; }
    }
    outputFollowing(st);
  }

  function outputState(st, text) {
    var el = outputRole(st.panel, 'state');
    if (el) { el.textContent = text; }
  }

  function outputAppend(st, entries) {
    var view = outputRole(st.panel, 'view');
    var follow = outputRole(st.panel, 'follow');
    var stick = st.active && !!(follow && follow.checked);
    var fragment = document.createDocumentFragment();
    entries.forEach(function (entry) {
      var text = String(entry.d);
      var span = document.createElement('span');
      if (entry.s === 'e') {
        span.className = 't-err';
      } else if (entry.s === 'x') {
        span.className = 't-mark';
        text = (st.lastNewline ? '' : '\n') + '— ' + text + ' —\n';
      }
      span.textContent = text;
      st.lastNewline = text.charAt(text.length - 1) === '\n';
      st.chars += text.length;
      fragment.appendChild(span);
    });
    view.appendChild(fragment);
    while (st.chars > MAX_RENDERED_CHARS && view.firstChild && view.firstChild !== view.lastChild) {
      st.chars -= view.firstChild.textContent.length;
      view.removeChild(view.firstChild);
      st.trimmed = true;
    }
    if (stick) { view.scrollTop = view.scrollHeight; }
  }

  function outputShow(st, hasText) {
    var view = outputRole(st.panel, 'view');
    var empty = outputRole(st.panel, 'empty');
    var box = outputBox(st);
    var label = outputRole(st.panel, 'raw-label');
    view.hidden = !hasText || box !== view;
    outputRole(st.panel, 'chat').hidden = !hasText || box === view;
    if (label) { label.hidden = !hasText; }
    var systemLabel = outputRole(st.panel, 'system-label');
    if (systemLabel) { systemLabel.hidden = !hasText || box === view; }
    if (empty) {
      empty.hidden = hasText;
      empty.textContent = st.active ? 'Nothing yet.' : 'The process printed nothing.';
    }
  }

  function outputStop(st) {
    st.stopped = true;
    clearTimeout(st.timer);
  }

  function outputFetch(st) {
    if (st.stopped || st.loading) { return; }
    st.loading = true;
    api('GET', '/runs/' + st.runId + '/transcript?view=session&after=' + st.next + '&limit=' + PAGE_BYTES).then(function (data) {
      st.loading = false;
      if (st.stopped) { return; }
      var progressed = data.next !== st.next;
      if (!st.started) {
        st.started = true;
        // The stored transcript replaces the server-rendered tail.
        outputRole(st.panel, 'view').textContent = '';
        st.chars = 0;
      }
      st.next = data.next;
      st.done = data.done === true;
      // Shown first: a hidden box cannot be scrolled to its end.
      outputShow(st, st.chars > 0 || data.entries.length > 0);
      if (data.entries.length > 0) { outputAppend(st, data.entries); st.idle = 0; } else { st.idle += 1; }
      sessionAppend(st, data.items || []);
      var note = [];
      if (data.truncated) { note.push('Output was cut at the size limit.'); }
      if (st.trimmed) { note.push('Showing the latest part; download for everything.'); }
      var more = outputRole(st.panel, 'more');
      if (st.done) {
        outputState(st, ['Finished.'].concat(note).join(' '));
        if (more) { more.hidden = true; }
        outputStop(st);
        return;
      }
      if (st.active) {
        outputState(st, ['Live.'].concat(note).join(' '));
        st.timer = setTimeout(function () { outputFetch(st); }, st.idle >= 3 ? 3000 : 1000);
      } else {
        // A finished run: pages are fetched on request.
        var hasMore = progressed && !data.done;
        if (more) { more.hidden = !hasMore; }
        outputState(st, note.join(' '));
        if (!hasMore) { outputStop(st); }
      }
    }, function (err) {
      st.loading = false;
      if (st.stopped) { return; }
      if (err.status === 404) {
        st.started = true;
        outputRole(st.panel, 'view').textContent = '';
        st.chars = 0;
        outputShow(st, false);
        outputRole(st.panel, 'empty').textContent = 'No output was recorded for this run.';
        outputState(st, '');
        outputStop(st);
        return;
      }
      outputState(st, 'Could not load the output (' + err.message + ') — retrying.');
      if (st.active) { st.timer = setTimeout(function () { outputFetch(st); }, 3000); }
    });
  }

  function startOutput(panel, runId, active) {
    if (panel.outputState) {
      outputStop(panel.outputState);
      panel.outputState.chat.destroy();
    }
    var view = outputRole(panel, 'view');
    var st = {
      panel: panel, runId: runId, active: active, next: 0, chars: 0, idle: 0, started: false,
      loading: false, stopped: false, done: false, trimmed: false, lastNewline: true, timer: null,
      chat: window.AuroraChat.create(panel, active)
    };
    var raw = outputRole(panel, 'raw');
    outputRole(panel, 'chat').hidden = true;
    panel.outputState = st;
    panel.dataset.runId = String(runId);
    panel.dataset.active = active ? 'true' : 'false';
    var link = outputRole(panel, 'download');
    if (link) { link.href = '/api/v1/runs/' + runId + '/transcript.txt?download=1'; }
    panel.hidden = false;
    var label = outputRole(panel, 'follow-label');
    var follow = outputRole(panel, 'follow');
    if (label) { label.hidden = !active; }
    if (follow) { follow.checked = true; }
    view.onscroll = function () {
      // A hidden box reports a position that means nothing.
      if (follow && !view.hidden) { follow.checked = atBottom(view); }
    };
    // The chat tells the box whether it follows its live edge; the box tells
    // the chat to follow or to let go.
    st.chat.setFollowListener(function () { outputFollowing(st); });
    if (follow) {
      follow.onchange = function () {
        if (outputRole(panel, 'raw').checked) {
          if (follow.checked) { outputToEnd(st); }
        } else {
          st.chat.follow(follow.checked);
        }
      };
    }
    var system = outputRole(panel, 'system');
    if (system) {
      var chatEl = outputRole(panel, 'chat');
      var showSystem = function () { chatEl.toggleAttribute('data-show-system', system.checked); };
      showSystem();
      system.onchange = showSystem;
    }
    raw.onchange = function () {
      var stick = st.active && follow && follow.checked;
      outputShow(st, true);
      if (stick) { outputToEnd(st); }
    };
    outputState(st, 'Loading…');
    outputFetch(st);
  }

  function initOutput(panel) {
    if (!panel || !panel.dataset.runId) { return; }
    startOutput(panel, Number(panel.dataset.runId), panel.dataset.active === 'true');
  }

  // The forms of the project settings are with their page, below.
  var formHandlers = {
    'mcp-key': createMcpKey,
    'chat-new': function (form) {
      var card = panelCard;
      var path = '/projects/' + encodeURIComponent(project) + '/issues/' + card.number + '/chats';
      return api('POST', path, { agent: Number(form.elements.agent.value) }).then(function (chat) {
        form.closest('dialog').close();
        if (panelCard !== card) { return; }
        return loadPanel(card).then(function () { showPart($('#card-panel'), 'chat-' + chat.id); });
      });
    },
    'new-idea': function (form) {
      var path = '/projects/' + encodeURIComponent(form.elements.project.value) + '/idea-cards';
      var idea = { title: form.elements.title.value, description: form.elements.description.value };
      return api('POST', path, idea).then(function () {
        form.closest('dialog').close();
        if (page === 'board') {
          form.reset();
          return refreshBoard(true);
        }
        return refreshDashboard();
      });
    },
    'chat-say': function (form) {
      var area = form.elements.body;
      var body = area.value.trim();
      if (!body) { return Promise.resolve(); }
      return api('POST', '/chats/' + form.dataset.chat + '/messages', { body: body }).then(function () {
        area.value = '';
        return refreshChats();
      });
    },
    'chat-tool': function (form) {
      var section = form.closest('[data-section]');
      var choice = { choice: form.elements.choice.value };
      return api('POST', '/chats/' + form.dataset.chat + '/tool', choice).then(function () {
        return loadPart(section, section.dataset.src);
      });
    },
    'team-tool': function (form) {
      var card = panelCard;
      var choice = { choice: form.elements.choice.value };
      return api('POST', '/agents/' + form.dataset.agent + '/tool', choice).then(function () {
        return recheckStart(card);
      });
    },
    'chat-rules': function (form) {
      return api('PUT', '/agents/' + form.dataset.agent + '/chat-rules', { rules: form.elements.rules.value })
        .then(function () {
          form.elements.rules.defaultValue = form.elements.rules.value;
          message($('.field-msg', form), 'Saved.', 'saved');
        });
    },
    'card-run': function (form) {
      var card = panelCard;
      return api('POST', '/agents/' + form.elements.agent.value + '/runs', { issue: project + '-' + card.number })
        .then(function (made) {
          form.closest('details').open = false;
          refreshRuns();
          if (panelCard === card) { openCardPart('runs', '/p/' + encodeURIComponent(project) + '/runs/' + made.id); }
        });
    },
    'start-run': function (form) {
      var area = form.elements.message;
      var payload = { issue: form.elements.project.value + '-' + Number(form.elements.number.value) };
      if (area.value.trim() !== '' && area.value !== area.dataset.rendered) { payload.message = area.value; }
      if (form.elements.fresh && form.elements.fresh.checked) { payload.fresh = true; }
      return api('POST', agentPath() + '/runs', payload).then(function (made) {
        openThing(thingAt('/p/' + encodeURIComponent(made.project) + '/runs/' + made.id));
      });
    },
    'save-template': function (form) {
      var payload = { project: form.elements.project.value, body: form.elements.body.value };
      if (form.elements.issue_type_id.value) { payload.issue_type_id = Number(form.elements.issue_type_id.value); }
      return api('PUT', agentPath() + '/templates', payload).then(function () { return teamChanged('Saved'); });
    },
    'edit-agent': function (form) {
      var payload = agentPayload(form);
      var claude = isClaude(payload.command);
      var session = form.elements.claude_session;
      var dialog = form.closest('dialog');
      var team = form.dataset.userId;
      var duty = form.elements.sort.value === 'owner' ? 'owner' : 'role';
      var enabled = form.elements.enabled.checked;
      return agentArgs(form, payload).then(function () {
        return api('PATCH', agentPath(), payload);
      }).then(function () {
        if (form.elements.sort.value !== form.dataset.sort) {
          return api('PATCH', '/teams/' + team, { duty: duty });
        }
      }).then(function () {
        if (enabled !== (form.dataset.enabled === 'true')) {
          return api('POST', agentPath() + (enabled ? '/enable' : '/disable'));
        }
      }).then(function () {
        if (claude && !session.disabled && session.checked !== form.claudeSession) {
          return saveSession(agentPath(), session.checked);
        }
      }).then(function () {
        return teamChanged('Saved');
      }, function (err) {
        // The bar holds the reason, so it stays.
        dialog.setAttribute('data-dirty', '');
        throw err;
      });
    },
    'add-issue': function (form) {
      var el = form.elements;
      var payload = {
        title: el.title.value.trim(),
        column_id: Number(el.column_id.value),
        type_id: Number(el.type_id.value)
      };
      if (el.description.value.trim()) { payload.description = el.description.value; }
      if (el.priority.value) { payload.priority = el.priority.value; }
      if (el.assignee_id.value) { payload.assignee_id = Number(el.assignee_id.value); }
      if (el.parent.value) { payload.parent = Number(el.parent.value); }
      var labels = $$('#ni-labels-menu [aria-checked="true"]').map(function (item) { return Number(item.dataset.value); });
      if (labels.length) { payload.labels = labels; }
      return api('POST', '/projects/' + encodeURIComponent(project) + '/issues', payload).then(function (made) {
        if (page !== 'cycle') { return made; }
        return putInCycle(made.number).then(function () { return made; }, function (err) {
          // Sending the form again would make a second card.
          form.closest('dialog').close();
          message($('#page-msg'), made.identifier + ' was created but is not in this cycle: ' + err.message, 'error');
        });
      }).then(function (made) {
        if (!made) { return; }
        // These pages follow the event stream while the dialog stays open.
        var onCycle = page === 'cycle';
        if (el.again.checked) {
          // The rest stays as it was, for the next issue of the same kind.
          el.title.value = '';
          el.description.value = '';
          message($('.field-msg', form), 'Created ' + made.identifier, 'saved');
          el.title.focus();
          return onCycle ? undefined : refreshBoard(true);
        }
        form.closest('dialog').close();
        if (onCycle) { return showInitiative(); }
        // The board first: closing the panel puts the focus on the card there.
        return refreshBoard(true).then(function () { openNewCard(made.number); });
      });
    },
    'new-project': function (form) {
      var key = form.elements.key.value.trim();
      var name = form.elements.name.value.trim();
      return api('POST', '/projects', { key: key, name: name }).then(function () {
        // A new project has no issue types; start it with two so issues can be added.
        var base = '/projects/' + encodeURIComponent(key) + '/issue-types';
        return api('POST', base, { name: 'Task' }).then(function () {
          return api('POST', base, { name: 'Bug' });
        });
      }).then(function () { location.href = '/p/' + encodeURIComponent(key); });
    },
    'add-link': function (form) {
      var choice = form.elements.kind.value;
      var payload = {
        kind: choice === 'relates' ? 'relates' : 'blocks',
        to: Number(form.elements.to.value)
      };
      if (choice === 'blocked_by') { payload.direction = 'blocked_by'; }
      return api('POST', issuePath() + '/links', payload).then(reloadCard);
    },
    'add-comment': function (form) {
      return postComment(form, {});
    },
    'answer-question': function (form, submitter) {
      if (submitter && submitter.name === 'answer') {
        return replyToQuestion(form, { answer: submitter.value });
      }
      var reply = { answer: form.elements.answer.value.trim() };
      var ticked = $$('input[type="checkbox"]:checked', form).map(function (box) { return box.value; });
      if (ticked.length) { reply.choices = ticked; }
      if (!reply.answer && !ticked.length) {
        return Promise.reject(new Error('Tick an answer or type one.'));
      }
      return replyToQuestion(form, reply);
    },
    'dismiss-question': function (form) {
      return replyToQuestion(form, { dismiss: true });
    },
    'add-reply': function (form) {
      return postComment(form, { parent: Number(form.dataset.parentId) });
    },
    'edit-comment': function (form) {
      return api('PATCH', '/projects/' + encodeURIComponent(project) + '/comments/' + form.dataset.commentId,
        { body: form.elements.body.value }).then(function () { return refreshComments(true); });
    },
    'new-cycle': function (form) {
      var payload = { name: form.elements.name.value.trim() };
      if (form.elements.objective.value.trim()) { payload.objective = form.elements.objective.value; }
      if (form.elements.criteria.value.trim()) { payload.criteria = form.elements.criteria.value; }
      return api('POST', cyclesApi(), payload).then(function (made) {
        location.href = '/p/' + encodeURIComponent(project) + '/cycles/' + made.id;
      });
    },
    'cycle-edit': function (form) {
      var payload = {
        name: form.elements.name.value.trim(),
        objective: form.elements.objective.value,
        criteria: form.elements.criteria.value
      };
      return api('PATCH', cyclesApi() + '/' + $('#cycle-content').dataset.cycleId, payload).then(showInitiative);
    },
    'cycle-add-cards': function (form) {
      return addTicked(form, 'issue', 'Tick at least one card.', putInCycle);
    },
    'new-document': function (form) {
      var payload = { title: form.elements.title.value.trim() };
      if (form.elements.parent.value) { payload.parent = Number(form.elements.parent.value); }
      return api('POST', '/projects/' + encodeURIComponent(project) + '/documents', payload).then(function (made) {
        form.closest('dialog').close();
        openThing(thingAt(documentsPath() + '/' + made.id), { beside: true });
      });
    },
    'save-document': function (form) {
      var doc = $('#doc');
      var payload = {
        title: form.elements.title.value.trim(),
        body: form.elements.body.value,
        base_revision: Number(doc.dataset.revision)
      };
      return api('PATCH', documentApi(doc.dataset.documentId), payload).then(function () {
        toast('Saved');
        return refreshThing();
      }, function (err) {
        if (err.status === 409) {
          // The text stays; the alert says what happened and offers the reload.
          $('#doc-conflict').hidden = false;
          return;
        }
        throw err;
      });
    },
    'add-doc-link': function (form) {
      var chosen = $('input[name="target"]:checked', form);
      var typed = ($('#doc-link-filter') || { value: '' }).value.trim().replace(/^.*-/, '');
      var payload = {};
      if (chosen) {
        var parts = chosen.value.split(':');
        payload[parts[0]] = Number(parts[1]);
      } else if (/^\d+$/.test(typed)) {
        payload.issue = Number(typed);
      } else {
        return Promise.reject(new Error('Choose a card or type its number.'));
      }
      return api('POST', documentApi(documentId()) + '/links', payload).then(function () { return refreshThing(); });
    }
  };

  document.addEventListener('submit', function (event) {
    var form = event.target.closest && event.target.closest('form[data-form]');
    if (!form || !formHandlers[form.dataset.form]) { return; }
    event.preventDefault();
    withBusy(form, function () { return formHandlers[form.dataset.form](form, event.submitter); });
  });

  document.addEventListener('input', function (event) {
    if (event.target.id === 'project-key') { event.target.value = event.target.value.toUpperCase(); }
  });

  // ---- card ----

  function issuePath() {
    return '/projects/' + encodeURIComponent(project) + '/issues/' + cardNumber();
  }

  // One request for each ticked line, in turn. A line that went through is
  // unticked, so sending again after a refusal asks only for the rest.
  function addTicked(form, name, none, send) {
    var boxes = $$('input[name="' + name + '"]:checked', form);
    if (!boxes.length) { return Promise.reject(new Error(none)); }
    return boxes.reduce(function (before, box) {
      return before.then(function () {
        return send(Number(box.value)).then(function () { box.checked = false; box.disabled = true; });
      });
    }, Promise.resolve()).then(showInitiative);
  }

  function nullableNumber(value) { return value === '' ? null : Number(value); }

  function currentValue(holder) {
    if (holder.dataset.field === 'labels') {
      return JSON.stringify($$('input[type="checkbox"]:checked', holder).map(function (c) { return Number(c.value); }));
    }
    return holder.value;
  }

  function remember(holder) { holder.dataset.saved = currentValue(holder); }

  function revert(holder) {
    if (holder.dataset.field === 'labels') {
      var saved = JSON.parse(holder.dataset.saved || '[]');
      $$('input[type="checkbox"]', holder).forEach(function (c) { c.checked = saved.indexOf(Number(c.value)) !== -1; });
    } else {
      holder.value = holder.dataset.saved;
      var picker = holder.closest('.picker');
      if (picker) { setPicker(picker, holder.dataset.saved); }
    }
  }

  function cyclesApi() { return '/projects/' + encodeURIComponent(project) + '/cycles'; }

  // The cycle whose page this is.
  function putInCycle(number) {
    return api('PUT', '/projects/' + encodeURIComponent(project) + '/issues/' + number + '/cycle',
      { cycle_id: Number($('#cycle-content').dataset.cycleId) });
  }

  function setCoordinatorState(button) {
    button.disabled = true;
    message($('#page-msg'), '');
    var state = button.dataset.state;
    api('PUT', '/projects/' + encodeURIComponent(project) + '/coordinator',
      state === 'resume' ? { paused: false } : { state: state })
      .then(function () {
        // The board's button is outside what refreshes by itself.
        if ($('#cycle-content')) { return showInitiative(); }
        location.reload();
      }).catch(function (err) {
        button.disabled = false;
        if ($('#page-msg')) { message($('#page-msg'), err.message); } else { toast(err.message, 'error'); }
      });
  }

  // Closing is final, so it asks first.
  function setCycleState(button) {
    var state = button.dataset.state;
    var sure = state === 'closed'
      ? ask('Close ' + button.dataset.name + '? A closed cycle cannot be opened or changed again.', 'Close cycle')
      : Promise.resolve(true);
    sure.then(function (yes) {
      if (!yes) { return; }
      button.disabled = true;
      message($('#page-msg'), '');
      return api('POST', cyclesApi() + '/' + button.dataset.id + '/state', { state: state }).then(function () {
        return page === 'board' ? refreshBoard(true) : showInitiative();
      }).catch(function (err) {
        button.disabled = false;
        if (page === 'board') { toast(err.message, 'error'); return; }
        message($('#page-msg'), err.message, 'error');
      });
    });
  }

  // A collapsed section that holds what the address points at opens.
  function openTargetSection() {
    var target = location.hash && document.getElementById(location.hash.slice(1));
    if (!target) { return; }
    for (var at = target.closest('details'); at; at = at.parentElement.closest('details')) { at.open = true; }
    target.scrollIntoView();
  }

  function request(holder) {
    var field = holder.dataset.field;
    var value = holder.value;
    if (field === 'column') {
      return api('POST', issuePath() + '/move', { column_id: Number(value) });
    }
    if (field === 'cycle') {
      return api('PUT', issuePath() + '/cycle', { cycle_id: nullableNumber(value) });
    }
    var payload = {};
    if (field === 'title' || field === 'description') {
      payload[field] = value;
    } else if (field === 'type_id') {
      payload.type_id = Number(value);
    } else if (field === 'priority') {
      payload.priority = value === '' ? null : value;
    } else if (field === 'assignee_id' || field === 'parent') {
      payload[field] = nullableNumber(value);
    } else if (field === 'labels') {
      payload.labels = JSON.parse(currentValue(holder));
    }
    return api('PATCH', issuePath(), payload);
  }

  // The reading view and the form take each other's place.
  function editCard(on) {
    var editor = $('#card-edit');
    var read = $('#card-read');
    if (!editor || !read) { return; }
    if (!on) {
      // A field that still has the focus has not saved yet.
      saveField($('#f-title'));
      saveField($('#f-description'));
    }
    editor.hidden = !on;
    read.hidden = on;
    var target = on ? $('#f-title') : $('[data-action="edit-card"]');
    if (target) { target.focus(); }
  }

  // Takes these elements from a fresh copy of the card; the rest of the card,
  // with what is typed there, is left as it is.
  function refreshCardParts(ids) {
    var number = cardNumber();
    if (number === null) { return Promise.resolve(); }
    return fetchFragment('/p/' + encodeURIComponent(project) + '/' + number).then(function (html) {
      if (!html || cardNumber() !== number) { return; }
      var doc = new DOMParser().parseFromString(html, 'text/html');
      ids.forEach(function (id) {
        var current = document.getElementById(id);
        var fresh = doc.getElementById(id);
        if (!current || !fresh) { return; }
        fresh = document.importNode(fresh, true);
        current.replaceChildren.apply(current, Array.prototype.slice.call(fresh.childNodes));
        localizeTimes(current);
      });
      $$('.window-nav [data-count-of]', doc).forEach(function (count) { showCount(count.dataset.countOf, count.textContent); });
    });
  }

  function saveField(holder) {
    if (!holder || currentValue(holder) === holder.dataset.saved) { return; }
    var out = fieldMessage(holder);
    message(out, 'Saving…');
    request(holder).then(function () {
      remember(holder);
      message(out, 'Saved', 'saved');
      if (holder.closest('#card-edit')) { refreshCardParts(['card-title', 'card-text']); }
      setTimeout(function () { if (out && out.classList.contains('saved')) { message(out, ''); } }, 2500);
    }, function (err) {
      revert(holder);
      message(out, err.message, 'error');
      // The panel or the form may have been closed while the field was being saved.
      if (!document.contains(holder) || holder.closest('[hidden], dialog:not([open])')) { toast(err.message, 'error'); }
    });
  }

  document.addEventListener('change', function (event) {
    if (!cardShown()) { return; }
    var holder = event.target.closest && event.target.closest('[data-field]');
    if (holder) { saveField(holder); }
  });

  function issueAction(button, action) {
    button.disabled = true;
    api('POST', issuePath() + '/' + action).then(reloadCard, function (err) {
      button.disabled = false;
      message(pageMessage(), err.message, 'error');
    });
  }

  function removeLink(button) {
    button.disabled = true;
    message($('#links-msg'), '');
    api('DELETE', '/projects/' + encodeURIComponent(project) + '/links/' + button.dataset.linkId)
      .then(reloadCard, function (err) {
        button.disabled = false;
        message($('#links-msg'), err.message, 'error');
      });
  }

  // One area per line; the server normalises them and answers with the list.
  function saveAreas(button) {
    var box = $('#f-areas');
    if (!box) { return; }
    var areas = box.value.split('\n').map(function (line) { return line.trim(); })
      .filter(function (line) { return line !== ''; });
    button.disabled = true;
    message($('#areas-msg'), '');
    api('PUT', issuePath() + '/areas', { areas: areas })
      .then(reloadCard, function (err) {
        button.disabled = false;
        message($('#areas-msg'), err.message, 'error');
      });
  }

  // A restart that waits for the usage limit to reset starts now.
  function startRunNow(button) {
    button.disabled = true;
    api('POST', '/runs/' + button.dataset.runId + '/start-now')
      .then(function () {
        runChanged();
      }, function (err) {
        button.disabled = false;
        toast(err.message, 'error');
      });
  }

  function overrideHold(button) {
    button.disabled = true;
    api('POST', '/runs/' + button.dataset.runId + '/override-hold')
      .then(function () { if (cardShown()) { reloadCard(); } else { location.reload(); } }, function (err) {
        button.disabled = false;
        toast(err.message, 'error');
      });
  }

  function refreshActivity() {
    var number = cardNumber();
    if (number === null) { return Promise.resolve(); }
    return fetchFragment('/p/' + encodeURIComponent(project) + '/' + number + '/activity').then(function (html) {
      var current = $('#activity');
      if (!html || !current || cardNumber() !== number) { return; }
      var fresh = parseFragment(html);
      if (!fresh) { return; }
      current.replaceWith(fresh);
      localizeTimes(fresh);
      syncTabCount(fresh);
    });
  }

  // The list at the left shows how many a refreshed section holds.
  function syncTabCount(section) {
    if (section.dataset.count !== undefined) { showCount(section.id, section.dataset.count); }
  }

  // The list leaves a zero out.
  function showCount(name, value) {
    var count = $('#card-panel [data-count-of="' + name + '"]');
    if (!count) { return; }
    count.textContent = value;
    count.hidden = value === '0';
  }

  // ---- the projects page ----

  function openNewProject() {
    var dialog = $('#new-project');
    if (!dialog) { return; }
    dialog.showModal();
    $('#project-name', dialog).focus();
  }

  // Cards or rows. The choice lives in the address, so a reload or a shared
  // link keeps it; this script stores nothing in the browser.
  function setProjectView(view, keep) {
    var page = $('#projects') || $('#list-page');
    if (!page || (view !== 'cards' && view !== 'list')) { return; }
    page.dataset.view = view;
    $$('[data-action="project-view"]', page).forEach(function (button) {
      var on = button.dataset.view === view;
      button.setAttribute('aria-pressed', String(on));
      button.dataset.variant = on ? 'secondary' : 'outline';
    });
    if (keep) {
      var url = new URL(location.href);
      if (view === 'list') { url.searchParams.set('view', 'list'); } else { url.searchParams.delete('view'); }
      history.replaceState(history.state, '', url);
    }
  }

  function filterProjects() {
    var words = ($('#project-filter') || { value: '' }).value.trim().toLowerCase();
    var any = false;
    $$('#projects [data-filter]').forEach(function (project) {
      var shown = !words || project.dataset.filter.indexOf(words) !== -1;
      project.hidden = !shown;
      any = any || shown;
    });
    // The "New project" card and row step aside while a filter is on.
    $$('#projects .new-card, #projects .new-row').forEach(function (tile) { tile.hidden = !!words; });
    var none = $('#projects-none');
    if (none) { none.hidden = any; }
  }

  function copyKey(key) {
    if (!navigator.clipboard) { toast('Select the key and copy it by hand.', 'error'); return; }
    navigator.clipboard.writeText(key).then(function () { toast('Copied ' + key + '.'); },
      function () { toast('Could not copy the key.', 'error'); });
  }

  // A key from the name: the first letters of its words, or the start of a
  // single word. Typing into the key stops the suggestions.
  function suggestKey(name, keyInput) {
    var words = name.toUpperCase().replace(/[^A-Z0-9 ]/g, ' ').split(/\s+/).filter(Boolean);
    var key = words.length > 1 ? words.map(function (w) { return w[0]; }).join('') : (words[0] || '').slice(0, 3);
    keyInput.value = key.replace(/^[0-9]+/, '').slice(0, 10);
  }

  // The pages allow no inline style, so the bars get their width here.
  function sizeBars(root) {
    $$('.progress[data-value] > span', root).forEach(function (bar) {
      bar.style.width = Math.max(0, Math.min(100, Number(bar.parentNode.dataset.value) || 0)) + '%';
    });
  }

  // ---- list pages: initiatives, documents, ideas, areas, automations, webhooks ----

  // The words of the filter and the ticks of its menu: ticks in one group
  // widen the match, ticks in different groups narrow it.
  function applyListFilter() {
    var list = $('#list-page');
    if (!list) { return; }
    var input = $('.list-filter', list);
    var words = input ? input.value.trim().toLowerCase() : '';
    var ticked = $$('.rules-menu [aria-checked="true"]', list);
    var rules = {};
    ticked.forEach(function (item) {
      (rules[item.dataset.rule] = rules[item.dataset.rule] || []).push(item.dataset.value);
    });
    var any = false;
    var rows = $$('[data-filter]', list);
    rows.forEach(function (row) {
      var shown = (!words || row.dataset.filter.indexOf(words) !== -1) && Object.keys(rules).every(function (rule) {
        return rules[rule].indexOf(row.dataset[rule] || '') !== -1;
      });
      row.hidden = !shown;
      any = any || shown;
    });
    var filtering = !!words || ticked.length > 0;
    // A shortened list opens for good once it is searched.
    var all = $('[data-action="show-all-rows"]', list);
    if (filtering && all) { all.click(); }
    // The dashed "New" card and row step aside while a filter is on.
    $$('.new-card, .new-row', list).forEach(function (tile) { tile.hidden = filtering; });
    // A headed group (a day, a key's holder) goes when none of its rows is left.
    $$('.list-section', list).forEach(function (section) {
      section.hidden = filtering && !$$('[data-filter]', section).some(function (row) { return !row.hidden; });
    });
    var none = $('.list-none', list);
    if (none) { none.hidden = any || !filtering || !rows.length; }
    var count = $('.filter-count', list);
    if (count) { count.textContent = String(ticked.length); count.hidden = !ticked.length; }
  }

  function clearListFilter() {
    var list = $('#list-page');
    if (!list) { return; }
    $$('.rules-menu [aria-checked="true"]', list).forEach(function (item) { item.setAttribute('aria-checked', 'false'); });
    var input = $('.list-filter', list);
    if (input) { input.value = ''; }
    applyListFilter();
    if (input) { input.focus(); }
  }

  // Opens the dialog a button names, emptied, with the values the button
  // carries as data-fill-<field>. One dialog adds and edits where the button
  // names the form's address.
  function openDialog(button) {
    var dialog = document.getElementById(button.dataset.dialog);
    if (!dialog) { return; }
    var form = $('form', dialog);
    if (form) {
      form.reset();
      if (button.dataset.formAction) { form.setAttribute('action', button.dataset.formAction); }
      $$('.picker', form).forEach(function (picker) { setPicker(picker, picker.dataset.default); });
      $$('.field-msg', form).forEach(function (out) { message(out, ''); });
      // The reset emptied the filter.
      $$('.pick-list label', form).forEach(function (line) { line.hidden = false; });
      Object.keys(button.dataset).forEach(function (key) {
        if (key.indexOf('fill') !== 0 || key.length < 5) { return; }
        var field = form.elements[key.charAt(4).toLowerCase() + key.slice(5)];
        if (!field) { return; }
        var picker = field.closest && field.closest('.picker');
        if (picker) { setPicker(picker, button.dataset[key]); } else { field.value = button.dataset[key]; }
      });
      if (form.matches(AGENT_FORMS)) { refreshClaude(form); }
    }
    dialog.showModal();
    var first = $('input:not([type="hidden"]), textarea', dialog);
    if (first) { first.focus(); }
  }

  function startListPage() {
    var list = $('#list-page');
    if (!list) { return; }
    sizeBars(list);
    groupNotesByDay();
    // The server counts days in UTC; after midnight here it may still be on
    // the day before.
    var day = new Date();
    day.setDate(day.getDate() + 1);
    var tomorrow = day.getFullYear() + '-' + String(day.getMonth() + 1).padStart(2, '0') + '-' + String(day.getDate()).padStart(2, '0');
    $$('[data-tomorrow]', list).forEach(function (item) { if (item.value < tomorrow) { item.value = tomorrow; } });
    var kept = new URLSearchParams(location.search).get('view');
    if (kept) { setProjectView(kept, false); }
    // The validation results: all, those that did not pass, or those not finished.
    list.addEventListener('click', function (event) {
      var button = event.target.closest('[data-result-group]');
      if (!button) { return; }
      $('.val-results', list).dataset.show = button.dataset.resultGroup;
      $$('[data-result-group]', list).forEach(function (other) {
        var on = other === button;
        other.setAttribute('aria-pressed', String(on));
        other.dataset.variant = on ? 'secondary' : 'outline';
      });
    });
    // "Older firings" comes back to the log's tab.
    var tab = location.hash && document.getElementById('tab-' + location.hash.slice(1));
    if (tab && tab.getAttribute('role') === 'tab') { tab.click(); }
    // "Add a sub-document" on a document's page comes here with its parent.
    if (list.dataset.parent && $('#new-document')) {
      openDialog({ dataset: { dialog: 'new-document', fillParent: list.dataset.parent } });
    }
  }

  // Notifications and runs come newest first; the days are the reader's own.
  function groupNotesByDay() {
    groupByDay($('#note-list'), '.note-row');
    groupByDay($('#run-rows'), '.run-row');
  }

  function groupByDay(flat, rowSelector) {
    if (!flat) { return; }
    var midnight = new Date();
    midnight.setHours(0, 0, 0, 0);
    var today = midnight.getTime();
    var yesterday = new Date(midnight.getFullYear(), midnight.getMonth(), midnight.getDate() - 1).getTime();
    var groups = {};
    ['Today', 'Yesterday', 'Earlier'].forEach(function (day) {
      var section = document.createElement('section');
      section.className = 'list-section note-day';
      var heading = document.createElement('h2');
      heading.className = 'day-head';
      heading.textContent = day;
      var group = document.createElement('div');
      group.className = 'item-group';
      section.appendChild(heading);
      section.appendChild(group);
      flat.parentNode.insertBefore(section, flat);
      groups[day] = group;
    });
    $$(rowSelector, flat).forEach(function (row) {
      var time = $('time[data-ts]', row);
      var ts = time ? Number(time.dataset.ts) : 0;
      groups[ts >= today ? 'Today' : ts >= yesterday ? 'Yesterday' : 'Earlier'].appendChild(row);
    });
    Object.keys(groups).forEach(function (day) {
      if (!groups[day].children.length) { groups[day].parentNode.remove(); }
    });
    flat.remove();
  }

  function documentRowAction(button, method, path, payload, done) {
    button.disabled = true;
    api(method, '/projects/' + encodeURIComponent(project) + path, payload).then(function () {
      if (done) { toast(done); }
      return refreshDocument();
    }, function (err) {
      button.disabled = false;
      toast(err.message, 'error');
    });
  }

  document.addEventListener('input', function (event) {
    if (event.target.classList && event.target.classList.contains('list-filter')) { applyListFilter(); }
  });

  // A switch of a rule or a webhook sends its own small form.
  document.addEventListener('change', function (event) {
    var input = event.target;
    if (!input.matches || !input.matches('[data-submit-on-change]')) { return; }
    var row = input.closest('[data-on]');
    if (row) { row.dataset.on = String(input.checked); }
    var form = input.closest('form');
    input.disabled = true;
    if (form.requestSubmit) { form.requestSubmit(); } else { form.submit(); }
  });

  // The event toggles and the line of exact kinds become the one field the server reads.
  document.addEventListener('submit', function (event) {
    var form = event.target;
    if (!form.classList || !form.classList.contains('hook-form')) { return; }
    var kinds = $$('[data-family]:checked', form).map(function (box) { return box.dataset.family; });
    var exact = $('[data-exact-kinds]', form);
    if (exact) {
      exact.value.split(/[\s,]+/).forEach(function (kind) { if (kind) { kinds.push(kind); } });
    }
    form.elements.kinds.value = kinds.join('\n');
  }, true);

  function startProjects() {
    var page = $('#projects');
    if (!page) { return; }
    sizeBars(page);
    var kept = new URLSearchParams(location.search).get('view');
    if (kept) { setProjectView(kept, false); }
    var filter = $('#project-filter');
    if (filter) { filter.addEventListener('input', filterProjects); }
    var dialog = $('#new-project');
    if (!dialog) { return; }
    var name = $('#project-name', dialog);
    var key = $('#project-key', dialog);
    name.addEventListener('input', function () { if (!key.dataset.typed) { suggestKey(name.value, key); } });
    key.addEventListener('input', function () {
      key.dataset.typed = '1';
      key.value = key.value.toUpperCase();
    });
  }

  // ---- comments ----

  var commentsTimer = null;
  var commentsWanted = false;

  // A refresh would throw away what is being typed: wait until the writing is done.
  function composing() {
    return $$('#comments textarea').some(function (area) {
      var form = area.closest('form');
      return form && !form.hidden && (area === document.activeElement || area.value !== area.defaultValue);
    });
  }

  function refreshComments(force) {
    if (!$('#comments')) { return Promise.resolve(); }
    if (!force && composing()) { commentsWanted = true; return Promise.resolve(); }
    commentsWanted = false;
    var number = cardNumber();
    if (number === null) { return Promise.resolve(); }
    return fetchFragment('/p/' + encodeURIComponent(project) + '/' + number + '/comments').then(function (html) {
      var current = $('#comments');
      if (!html || !current || cardNumber() !== number) { return; }
      var fresh = parseFragment(html);
      if (!fresh) { return; }
      current.replaceWith(fresh);
      localizeTimes(fresh);
      syncTabCount(fresh);
    });
  }

  function scheduleCommentsRefresh() {
    clearTimeout(commentsTimer);
    commentsTimer = setTimeout(function () {
      refreshComments(false);
      if (!panelCard) { return; }
      // An answer being typed is not swept away.
      var answer = $('#card-question input[name="answer"]');
      var typing = (answer && (answer.value !== '' || answer === document.activeElement))
        || $('#card-question input[type="checkbox"]:checked')
        || $('#card-question input[type="checkbox"]:focus');
      refreshCardParts(typing ? ['card-latest'] : ['card-latest', 'card-question']);
    }, 150);
  }

  document.addEventListener('focusout', function () {
    if (commentsWanted) { setTimeout(function () { if (commentsWanted) { refreshComments(false); } }, 50); }
  });

  function replyToQuestion(form, reply) {
    reply.run = Number(form.dataset.run);
    return api('POST', issuePath() + '/question', reply).then(function () {
      var block = $('#card-question');
      if (block) { block.replaceChildren(); }
      refreshComments(true);
      return refreshCardParts(['card-question', 'card-now', 'card-latest']);
    });
  }

  function postComment(form, extra) {
    var payload = { body: form.elements.body.value };
    if (extra.parent) { payload.parent = extra.parent; }
    return api('POST', issuePath() + '/comments', payload).then(function () {
      form.reset();
      return refreshComments(true);
    });
  }

  function showCommentForm(button, selector) {
    var item = button.closest('.comment');
    var form = item && $(selector, item);
    if (!form) { return; }
    form.hidden = false;
    var area = $('textarea', form);
    if (area) { area.focus(); }
  }

  function hideCommentForm(form) {
    if (!form) { return; }
    var area = $('textarea', form);
    if (area) { area.value = area.defaultValue; }
    form.hidden = true;
    message($('.field-msg', form), '');
    if (commentsWanted) { refreshComments(false); }
  }

  function deleteComment(button) {
    var item = button.closest('.comment');
    ask('Delete this comment?', 'Delete').then(function (ok) {
      if (!ok) { return; }
      button.disabled = true;
      api('DELETE', '/projects/' + encodeURIComponent(project) + '/comments/' + item.dataset.commentId)
        .then(function () { return refreshComments(true); }, function (err) {
          button.disabled = false;
          message(pageMessage(), err.message, 'error');
        });
    });
  }

  // ---- cycle pages ----

  var initiativeTimer = null;

  // Swaps the parts `ids` of a cycle page for fresh ones.
  function swapInitiative(ids, own) {
    return fetchFragment(location.pathname).then(function (html) {
      if (!html) { return; }
      var fresh = new DOMParser().parseFromString(html, 'text/html');
      // A person may have begun something while the page was on its way.
      if (!own && initiativeBusy()) { ids = INITIATIVE_FACTS; }
      document.title = fresh.title;
      ids.forEach(function (id) {
        var current = document.getElementById(id);
        var next = fresh.getElementById(id);
        if (!current || !next) { return; }
        next = document.importNode(next, true);
        $$('details[id][open]', current).forEach(function (open) {
          var same = next.querySelector('#' + open.id);
          if (same) { same.open = true; }
        });
        current.replaceWith(next);
        colorize(next);
        localizeTimes(next);
        $$('[data-field]', next).forEach(remember);
      });
    });
  }

  var INITIATIVE_FACTS = ['cycle-progress'];
  var INITIATIVE_ALL = ['cycle-content'];

  // After the person's own change: what they had open is done with.
  function showInitiative() {
    $$('dialog[open]').forEach(function (dialog) { dialog.close(); });
    if (document.activeElement) { document.activeElement.blur(); }
    return swapInitiative(INITIATIVE_ALL, true);
  }

  // An open dialog or menu, a form on its way, or a field in use.
  function initiativeBusy() {
    var content = $('#cycle-content');
    if (!content) { return false; }
    return !!$('dialog[open], [aria-expanded="true"], form[data-sending]', content) ||
      !!(content.contains(document.activeElement) && document.activeElement.matches('input, textarea, select'));
  }

  // While the person is busy only the read-only facts follow; the rest is
  // tried again until they are done.
  function followInitiative() {
    if (!initiativeBusy()) { return swapInitiative(INITIATIVE_ALL); }
    initiativeTimer = setTimeout(followInitiative, 5000);
    return swapInitiative(INITIATIVE_FACTS);
  }

  function scheduleInitiativeRefresh() {
    clearTimeout(initiativeTimer);
    initiativeTimer = setTimeout(followInitiative, 150);
  }

  // ---- documents ----

  var documentTimer = null;
  var documentListTimer = null;

  // The document in the open window.
  function documentId() { return $('#doc') ? $('#doc').dataset.documentId : null; }

  function documentsPath() { return '/p/' + encodeURIComponent(project) + '/documents'; }

  function documentApi(id) { return '/projects/' + encodeURIComponent(project) + '/documents/' + id; }

  function editing() {
    var editor = $('#doc-editor');
    return !!(editor && !editor.hidden);
  }

  function documentChanged(editor) {
    var title = editor.elements.title;
    var area = editor.elements.body;
    return title.value !== title.defaultValue || area.value !== area.defaultValue;
  }

  function showWriteTab(on) {
    var write = $('#doc-tab-write');
    var preview = $('#doc-tab-preview');
    if (!write || !preview) { return; }
    write.setAttribute('aria-selected', String(on));
    preview.setAttribute('aria-selected', String(!on));
    write.tabIndex = on ? 0 : -1;
    preview.tabIndex = on ? -1 : 0;
    $('#doc-write-panel').hidden = !on;
    $('#doc-preview-panel').hidden = on;
  }

  function editDocument(on) {
    var editor = $('#doc-editor');
    if (!editor || !$('#doc-body')) { return; }
    if (on || !documentChanged(editor)) { showDocumentEditor(on); return; }
    ask('Throw away your changes?', 'Throw away').then(function (ok) {
      if (ok) { showDocumentEditor(false); }
    });
  }

  // One revision of the document takes the place of the list of them.
  function openRevision(address) {
    var section = $('[data-section="history"]', thing.dialog);
    section.setAttribute('data-loaded', '');
    showPart(thing.dialog, 'history');
    loadPart(section, address);
  }

  function showDocumentEditor(on) {
    var editor = $('#doc-editor');
    var view = $('#doc-body');
    var doc = $('#doc');
    if (!editor || !view) { return; }
    editor.hidden = !on;
    view.hidden = on;
    $('.doc-edit-button', doc).hidden = on;
    // The bar at the foot is there from the start, not only once something is typed.
    thing.dialog.toggleAttribute('data-editing', on);
    showWriteTab(true);
    $('#doc-preview').textContent = '';
    if (on) {
      $('#doc-edit-body').focus();
    } else {
      editor.reset();
      thing.dialog.removeAttribute('data-dirty');
      $('#doc-conflict').hidden = true;
      message($('[data-message-for="doc-editor"]'), '');
      if (documentWanted) { refreshDocument(); }
    }
  }

  function previewDocument() {
    var preview = $('#doc-preview');
    var area = $('#doc-edit-body');
    var out = $('[data-message-for="doc-editor"]');
    if (!preview || !area) { return; }
    message(out, '');
    preview.textContent = 'Loading the preview…';
    api('POST', '/projects/' + encodeURIComponent(project) + '/documents/preview', { body: area.value })
      .then(function (made) {
        // The server's renderer is the only producer of this markup; see markdown.rs.
        preview.innerHTML = made.html || '<p>Nothing written yet.</p>';
      }, function (err) {
        preview.textContent = '';
        message(out, err.message, 'error');
      });
  }

  // The toolbar puts Markdown around the selection, or at the start of each
  // selected line for headings, lists and quotes.
  var markdownMarks = {
    bold: ['**', '**', 'bold text'],
    italic: ['_', '_', 'italic text'],
    code: ['`', '`', 'code'],
    link: ['[', '](https://)', 'link text'],
    heading: '## ',
    bullets: '- ',
    numbers: '1. ',
    quote: '> '
  };

  function applyMarkdown(area, mark) {
    var how = markdownMarks[mark];
    if (!how) { return; }
    var start = area.selectionStart;
    var end = area.selectionEnd;
    var text = area.value;
    var chosen = text.slice(start, end);
    var insert;
    var from;
    var to;
    if (typeof how === 'string') {
      var lineStart = text.lastIndexOf('\n', start - 1) + 1;
      var lines = text.slice(lineStart, end).split('\n');
      insert = lines.map(function (line, n) {
        return (mark === 'numbers' ? (n + 1) + '. ' : how) + line;
      }).join('\n');
      start = lineStart;
      from = start + insert.length;
      to = from;
    } else {
      var words = chosen || how[2];
      insert = how[0] + words + how[1];
      from = start + how[0].length;
      to = from + words.length;
    }
    area.focus();
    area.setSelectionRange(start, end);
    // execCommand keeps the browser's undo; the fallback does not.
    if (!document.execCommand || !document.execCommand('insertText', false, insert)) {
      area.value = text.slice(0, start) + insert + text.slice(end);
    }
    area.setSelectionRange(from, to);
  }

  document.addEventListener('click', function (event) {
    var tool = event.target.closest && event.target.closest('#doc-editor [data-md]');
    if (tool) { applyMarkdown($('#doc-edit-body'), tool.dataset.md); return; }
    var tab = event.target.closest && event.target.closest('#doc-tab-write, #doc-tab-preview');
    if (tab) {
      var write = tab.id === 'doc-tab-write';
      showWriteTab(write);
      if (write) { $('#doc-edit-body').focus(); } else { previewDocument(); }
    }
  });

  document.addEventListener('keydown', function (event) {
    var editor = event.target.closest && event.target.closest('#doc-editor');
    if (!editor || editor.hidden) { return; }
    var key = event.key.toLowerCase();
    if ((event.ctrlKey || event.metaKey) && key === 's') {
      event.preventDefault();
      editor.requestSubmit();
    } else if ((event.ctrlKey || event.metaKey) && (key === 'b' || key === 'i') && event.target.id === 'doc-edit-body') {
      event.preventDefault();
      applyMarkdown(event.target, key === 'b' ? 'bold' : 'italic');
    } else if (event.key === 'Escape' && !event.target.closest('[role="menu"]')) {
      event.preventDefault();
      editDocument(false);
    }
  });

  // The filter over a list of lines to pick; a number matches the issue with that number.
  document.addEventListener('input', function (event) {
    if (!event.target.hasAttribute('data-pick-filter')) { return; }
    var words = event.target.value.trim().toLowerCase();
    $$('.pick-list label', event.target.closest('[role="tabpanel"], form')).forEach(function (line) {
      line.hidden = words !== '' && line.dataset.filter.indexOf(words) === -1;
    });
  });

  function moveDocument(parent) {
    api('PATCH', documentApi(documentId()), { parent: parent === '' ? null : Number(parent) })
      .then(function () { toast('Moved.'); return refreshDocument(); }, function (err) {
        toast(err.message, 'error');
        return refreshDocument();
      });
  }

  // After the picker's own handler has shown the choice.
  document.addEventListener('click', function (event) {
    var item = event.target.closest && event.target.closest('#doc-parent [role="menuitemradio"]');
    if (item && item.dataset.value !== $('#doc-parent').dataset.default) { moveDocument(item.dataset.value); }
  });

  document.addEventListener('change', function (event) {
    if (event.target.id !== 'doc-pin') { return; }
    var pin = event.target.checked;
    documentRowAction(event.target, pin ? 'PUT' : 'DELETE', '/notes',
      pin ? { document_id: Number(documentId()) } : undefined,
      pin ? 'Pinned for the agents.' : 'Unpinned.');
  });

  function archiveDocument(button, action) {
    button.disabled = true;
    var dialog = button.closest('dialog');
    api('POST', documentApi(documentId()) + '/' + action).then(function () { return refreshThing(); },
      function (err) {
        button.disabled = false;
        if (dialog.id === 'doc-archive') { message($('.field-msg', dialog), err.message, 'error'); }
        else { toast(err.message, 'error'); }
      });
  }

  function removeDocumentLink(button) {
    var id = button.dataset.documentId || documentId();
    button.disabled = true;
    api('DELETE', documentApi(id) + '/links/' + button.dataset.linkId).then(
      function () { if (cardShown()) { reloadCard(); } else { refreshThing(); } },
      function (err) {
        button.disabled = false;
        message($('[data-message]', button.closest('[data-section]')) || pageMessage(), err.message, 'error');
      });
  }

  function restoreRevision(button) {
    ask('Bring back revision ' + button.dataset.revision + '? It becomes a new revision; nothing is lost.', 'Bring back')
      .then(function (ok) {
        if (!ok) { return; }
        button.disabled = true;
        api('POST', documentApi(documentId()) + '/restore',
          { revision: Number(button.dataset.revision), base_revision: Number(button.dataset.baseRevision) })
          .then(function () { return refreshThing('text'); }, function (err) {
            button.disabled = false;
            message($('[data-message]', button.closest('[data-part], [data-list]')), err.status === 409
              ? 'The document changed meanwhile. Close it, open it again and try once more.' : err.message, 'error');
          });
      });
  }

  var documentWanted = false;

  function documentBusy() { return editing() || !!$('#doc dialog[open], #doc [aria-expanded="true"]'); }

  // The open document is drawn again, but left alone while it is edited.
  function refreshDocument() {
    if (!thing || thing.kind !== 'doc') { return refreshDocumentList(); }
    if (documentBusy()) { documentWanted = true; return Promise.resolve(); }
    documentWanted = false;
    return refreshThing();
  }

  function refreshDocumentList() {
    if (page !== 'documents') { return Promise.resolve(); }
    return fetchFragment('/p/' + encodeURIComponent(pageProject) + '/documents/list').then(function (html) {
      var current = $('#doc-tree');
      if (!html || !current) { return; }
      var fresh = parseFragment(html);
      if (!fresh) { return; }
      current.replaceWith(fresh);
      localizeTimes(fresh);
      applyListFilter();
    });
  }

  // A refresh held back while a dialog was open runs once it closes.
  document.addEventListener('close', function (event) {
    if (documentWanted && event.target.closest && event.target.closest('#doc')) { refreshDocument(); }
  }, true);

  function scheduleDocumentRefresh() {
    clearTimeout(documentListTimer);
    documentListTimer = setTimeout(refreshDocumentList, 150);
  }

  // ---- dashboard ----

  var dashboardTimer = null;
  // The chart's time range; a refresh draws the server's default again.
  var dashboardRange = 'hours';

  function showDashboardRange(holder) {
    var ranges = $('.dash-ranges', holder);
    if (ranges) { ranges.dataset.range = dashboardRange; }
    $$('[data-dash-range]', holder).forEach(function (button) {
      var on = button.dataset.dashRange === dashboardRange;
      button.setAttribute('aria-pressed', String(on));
      button.dataset.variant = on ? 'secondary' : 'outline';
    });
  }

  function refreshDashboard() {
    return fetchFragment('/dashboard/live').then(function (html) {
      var current = $('#dashboard');
      if (!current || html === null) { return; }
      var fresh = parseFragment(html);
      if (!fresh) { return; }
      // Figures and charts ease in when the page opens, not at every update.
      fresh.classList.add('refreshed');
      showDashboardRange(fresh);
      current.replaceWith(fresh);
      var summary = $('#dash-summary');
      if (summary) { summary.textContent = fresh.dataset.summary; }
      localizeTimes(fresh);
      tickElapsed();
    });
  }

  function scheduleDashboardRefresh() {
    clearTimeout(dashboardTimer);
    dashboardTimer = setTimeout(refreshDashboard, 250);
  }

  // ---- the list of runs ----

  var runListTimer = null;
  var runListTicket = 0;

  function refreshRunList() {
    var ticket = ++runListTicket;
    // The address holds the filters and the page, so the part matches them.
    return fetchFragment('/runs/live' + location.search).then(function (html) {
      var current = $('#run-index');
      if (!current || html === null || ticket !== runListTicket) { return; }
      var fresh = parseFragment(html);
      if (!fresh) { return; }
      // A keyboard user stays on the same run when the list is redrawn.
      var held = current.contains(document.activeElement) ? document.activeElement.getAttribute('href') : null;
      // An open ··· menu waits: the next look redraws the list.
      if ($('[aria-expanded="true"]', current)) { return; }
      current.replaceWith(fresh);
      groupByDay($('#run-rows', fresh), '.run-row');
      localizeTimes(fresh);
      applyListFilter();
      if (held) {
        var again = $$('a[href]', fresh).filter(function (a) { return a.getAttribute('href') === held; })[0];
        if (again) { again.focus({ preventScroll: true }); }
      }
      tickElapsed();
    });
  }

  // A run going on changes its plan, lines and last action without an
  // event: the list looks again every few seconds while one is shown.
  function pollRunList() {
    setInterval(function () {
      var index = $('#run-index');
      if (!document.hidden && index && index.hasAttribute('data-live')) { refreshRunList(); }
    }, 4000);
  }

  function scheduleRunListRefresh() {
    clearTimeout(runListTimer);
    runListTimer = setTimeout(refreshRunList, 250);
  }

  // Same wording as the server: `45 s`,`3 min 05 s`, `2 h 03 min`.
  function durationText(ms) {
    var secs = Math.floor((Math.max(ms, 0) + 500) / 1000);
    function two(n) { return (n < 10 ? '0' : '') + n; }
    if (secs < 60) { return secs + ' s'; }
    if (secs < 3600) { return Math.floor(secs / 60) + ' min ' + two(secs % 60) + ' s'; }
    return Math.floor(secs / 3600) + ' h ' + two(Math.floor((secs % 3600) / 60)) + ' min';
  }

  // The clock starts from the server's time, so a wrong clock on this machine
  // does not show: the offset between the two is measured once per refresh.
  function tickElapsed() {
    var holder = $('#dashboard') || $('#board') || $('#run-index');
    if (!holder) { return; }
    if (!holder.dataset.skew) { holder.dataset.skew = String(Number(holder.dataset.now) - Date.now()); }
    var now = Date.now() + Number(holder.dataset.skew);
    $$('.elapsed[data-since]', holder).forEach(function (el) {
      el.textContent = durationText(now - Number(el.dataset.since));
    });
  }

  function startDashboard() {
    if (page !== 'dashboard' && page !== 'board' && page !== 'runs') { return; }
    tickElapsed();
    setInterval(tickElapsed, 1000);
    if (page === 'runs') {
      document.addEventListener('visibilitychange', function () { if (!document.hidden) { refreshRunList(); } });
      pollRunList();
    }
    // Opens the chat with the planner, which lives in the card's window.
    document.addEventListener('click', function (event) {
      var button = event.target.closest('#board [data-action="start-planning"]');
      if (!button) { return; }
      var data = button.dataset;
      var path = '/projects/' + encodeURIComponent(data.project) + '/issues/' + data.number + '/chats';
      button.disabled = true;
      api('POST', path, { agent: Number(data.agent) }).then(function (chat) {
        openPanel({ project: data.project, number: data.number, part: 'chat-' + chat.id });
        refreshBoard(true);
      }).catch(function (error) {
        button.disabled = false;
        toast(error.message, 'error');
      });
    });
    if (page !== 'dashboard') { return; }
    document.addEventListener('click', function (event) {
      var button = event.target.closest('[data-dash-range]');
      if (!button) { return; }
      dashboardRange = button.dataset.dashRange;
      showDashboardRange($('#dashboard'));
    });
    // The stream tells about runs; the hour and day buckets and today's cost
    // also move with the clock, so the page re-reads now and then regardless.
    setInterval(function () { if (!document.hidden) { refreshDashboard(); } }, 30000);
    document.addEventListener('visibilitychange', function () { if (!document.hidden) { refreshDashboard(); } });
  }

  // ---- live updates ----

  var lastEvent = Number(body.dataset.lastEvent || 0);
  var source = null;

  // Redraws what was said in the chats that were opened; what is being typed
  // stays.
  function refreshChats() {
    return Promise.all($$('#card-panel [data-section^="chat-"][data-loaded]').map(function (section) {
      // Not the ticket of `loadPart`: a redraw must not drop a part still loading.
      var ticket = String(Number(section.dataset.redraw || 0) + 1);
      section.dataset.redraw = ticket;
      return fetchFragment(section.dataset.src).then(function (html) {
        if (section.dataset.redraw !== ticket) { return; }
        var fresh = html ? partOf(html) : null;
        var log = $('[data-chat-log]', section);
        var next = fresh && $('[data-chat-log]', fresh);
        if (!log || !next) { return; }
        var view = log.parentElement;
        var atEnd = view.scrollHeight - view.scrollTop - view.clientHeight < 40;
        log.replaceWith(next);
        localizeTimes(next);
        if (atEnd) { view.scrollTop = view.scrollHeight; }
      });
    }));
  }

  document.addEventListener('keydown', function (event) {
    var form = event.target.closest && event.target.closest('form[data-form="chat-say"]');
    if (!form || event.target.tagName !== 'TEXTAREA' || event.key !== 'Enter' ||
        event.shiftKey || event.ctrlKey || event.metaKey || event.altKey || event.isComposing) { return; }
    event.preventDefault();
    form.requestSubmit();
  });

  var planTimer = null;

  // Redraws the tree and what it says about the card in the open window; the
  // rest of the card, and whatever is being typed there, stays.
  function refreshPlan() {
    var card = panelCard;
    if (!card || !$('#card-panel [data-plan="tree"]')) { return; }
    fetchFragment(card.href).then(function (html) {
      if (html === null || panelCard !== card) { return; }
      var fresh = new DOMParser().parseFromString(html, 'text/html').querySelector('.window-box');
      if (!fresh || fresh.dataset.issueNumber !== card.number) { return; }
      ['[data-plan="tree"]', '[data-plan="summary"]', '[data-count-of="tree"]'].forEach(function (part) {
        var old = $('#card-panel ' + part);
        var next = $(part, fresh);
        if (old && next) { old.replaceWith(document.importNode(next, true)); }
      });
    });
  }

  function schedulePlanRefresh() {
    clearTimeout(planTimer);
    planTimer = setTimeout(refreshPlan, 300);
  }

  function onCardEvent(data) {
    // A panel still loading may get a page older than this event: look again.
    if (panelCard && panelCard.loading) { panelCard.missed = true; return; }
    var id = panelCard.id;
    // Any card may be one of the tree's.
    if (data.entity_kind === 'run' || data.entity_kind === 'issue') { schedulePlanRefresh(); }
    // A plan shown with its approve button stays as the plan is.
    if (data.entity_kind === 'run' || (typeof data.kind === 'string' && data.kind.indexOf('chat.') === 0) ||
        (data.entity_kind === 'issue' && $('#card-panel [data-plan-ask]'))) {
      refreshChats();
    }
    if (data.entity_kind === 'run') {
      refreshRuns();
      // The comments say which team is still answering.
      if (/^run\.(created|started|finished|dismissed)$/.test(data.kind)) { scheduleCommentsRefresh(); }
    } else if (data.entity_kind === 'issue' && String(data.entity_id) === id) {
      refreshActivity();
      if (typeof data.kind === 'string' && data.kind.indexOf('comment.') === 0) { scheduleCommentsRefresh(); }
    }
  }

  // What the open window makes of an event.
  function onThingEvent(data) {
    if (!thing || data.project !== thing.project) { return; }
    if (panelCard) {
      onCardEvent(data);
    } else if (data.entity_kind === 'document' && String(data.entity_id) === documentId()) {
      clearTimeout(documentTimer);
      documentTimer = setTimeout(refreshDocument, 150);
    }
  }

  function onPageEvent(data) {
    if (page === 'dashboard') {
      if (data.entity_kind === 'run' || data.entity_kind === 'issue') { scheduleDashboardRefresh(); }
    } else if (page === 'runs') {
      if (data.entity_kind === 'run') { scheduleRunListRefresh(); }
    } else if (page === 'board') {
      scheduleBoardRefresh();
    } else if (page === 'cycles' || page === 'cycle') {
      if (data.entity_kind === 'cycle' || data.entity_kind === 'issue' || data.entity_kind === 'coordinator') { scheduleInitiativeRefresh(); }
    } else if (page === 'documents') {
      if (data.entity_kind === 'document') { scheduleDocumentRefresh(); }
    }
  }

  function eventOf(event) {
    try { return JSON.parse(event.data); } catch (err) { return null; }
  }

  function onEvent(event) {
    var data = eventOf(event);
    if (!data) { return; }
    if (typeof data.id === 'number') { lastEvent = Math.max(lastEvent, data.id); }
    onPageEvent(data);
    onThingEvent(data);
  }

  // These pages follow what happens: those of a project that project, the
  // dashboard and the runs all of them.
  function pageFollows() {
    return page === 'dashboard' || page === 'runs' ||
      (!!pageProject && ['board', 'cycles', 'cycle', 'documents'].indexOf(page) >= 0);
  }

  function connect() {
    if (!window.EventSource || !pageFollows()) { return; }
    var url = '/events/stream?after=' + lastEvent;
    if (pageProject) { url += '&project=' + encodeURIComponent(pageProject); }
    source = new EventSource(url);
    source.onmessage = onEvent;
    source.onerror = function () {
      // The browser retries on its own (resuming with Last-Event-ID) unless the
      // server answered with an error; then start over from the last id seen.
      if (source && source.readyState === EventSource.CLOSED) {
        source = null;
        setTimeout(connect, 3000);
      }
    };
  }

  // The stream of the open window where the page's own does not cover it.
  var thingSource = null;

  function connectWindow(key) {
    if (thingSource) { thingSource.close(); thingSource = null; }
    if (!window.EventSource || !key || (pageFollows() && (!pageProject || pageProject === key))) { return; }
    thingSource = new EventSource('/events/stream?project=' + encodeURIComponent(key));
    thingSource.onmessage = function (event) {
      var data = eventOf(event);
      if (!data) { return; }
      // These pages do not follow by themselves: they are loaded again once
      // the window closes.
      if ((page === 'graph' && data.entity_kind === 'issue') ||
          ((page === 'inbox' || page === 'validation') && /^(issue|run)$/.test(data.entity_kind))) { behindStale = true; }
      onThingEvent(data);
    };
  }

  window.addEventListener('pagehide', function () { if (source) { source.close(); source = null; } connectWindow(''); });

  // ---- server-rendered forms ----

  // These forms post and reload without the script. With it, a second submit
  // while the first is on its way does nothing and the button says so. A
  // button that carries a name (it is part of what is sent) is only marked,
  // because a disabled button would not be sent.
  document.addEventListener('submit', function (event) {
    var form = event.target;
    if (!form.hasAttribute || !form.hasAttribute('data-busy')) { return; }
    if (form.dataset.sending) { event.preventDefault(); return; }
    // Nothing ticked and nothing typed is not sent.
    if (form.hasAttribute('data-tick-or-type')) {
      var empty = !$('input[type="checkbox"]:checked', form) && !form.elements.text.value.trim();
      message($('.field-msg', form), empty ? 'Tick an answer or type one.' : '', 'error');
      if (empty) { event.preventDefault(); return; }
    }
    var submitter = event.submitter;
    var question = submitter && submitter.dataset.confirm;
    // Held back until agreed, then sent again as the same button.
    if (question && !form.dataset.agreed) {
      event.preventDefault();
      ask(question, 'Remove').then(function (ok) {
        if (!ok) { return; }
        form.dataset.agreed = '1';
        form.requestSubmit(submitter);
        delete form.dataset.agreed;
      });
      return;
    }
    form.dataset.sending = '1';
    $$('button[type="submit"]', form).forEach(function (button) {
      button.setAttribute('aria-disabled', 'true');
      if (!button.name) { button.disabled = true; }
    });
    if (event.submitter && form.dataset.busy) { event.submitter.textContent = form.dataset.busy; }
  });

  // Back to a page kept in the browser's cache: the forms are usable again.
  window.addEventListener('pageshow', function (event) {
    if (event.persisted && $('form[data-sending]')) { location.reload(); }
  });

  // ---- windows with sections ----

  // A `.window[data-sections]` holds all its sections; `data-picked` says that
  // one was picked, which on a phone puts away the list. The address keeps the
  // window and the section as `#window/section`, so a reload opens it again.

  function windowOf(element) {
    return element && element.closest ? element.closest('.window[data-sections]') : null;
  }

  function shownPart(dialog) {
    var section = $('[data-section]:not([hidden])', dialog);
    return section ? section.dataset.section : '';
  }

  function keepAddress(hash) {
    history.replaceState(history.state, '', location.pathname + location.search + hash);
  }

  function windowHash(dialog, name) {
    return '#' + (dialog.dataset.address || dialog.id) + '/' + name;
  }

  // Shows a section; without a name the one that is there, not yet as picked.
  function showPart(dialog, name) {
    var section = name && $('[data-section="' + name + '"]', dialog);
    if (section) {
      $$('[data-section]', dialog).forEach(function (other) { other.hidden = other !== section; });
      // One project of a team, and its versions, belong to the line of the projects.
      var under = /^(area|project|versions)-/.test(name) ? 'projects' : name;
      $$('.window-nav [data-show]', dialog).forEach(function (line) {
        if (line.dataset.show === under) { line.setAttribute('aria-current', 'page'); }
        else { line.removeAttribute('aria-current'); }
      });
      dialog.setAttribute('data-picked', '');
      $('.window-body', dialog).scrollTop = 0;
    }
    section = section || $('[data-section]:not([hidden])', dialog);
    if (!section) { return; }
    keepAddress(windowHash(dialog, section.dataset.section));
    if (section.dataset.src && !section.hasAttribute('data-loaded')) { loadPart(section, section.dataset.src); }
  }

  // Fetches the inside of a section. A later request wins over an earlier one.
  function loadPart(section, address) {
    var ticket = String(Number(section.dataset.ticket || 0) + 1);
    section.dataset.ticket = ticket;
    section.setAttribute('data-loaded', '');
    return fetchFragment(address).then(function (html) {
      if (section.dataset.ticket !== ticket || !section.isConnected) { return null; }
      var fresh = html ? partOf(html, section.dataset.section) : null;
      if (!fresh) {
        section.removeAttribute('data-loaded');
        toast('This could not be loaded. Pick it again to retry.', 'error');
        return null;
      }
      placePart(section, fresh);
      return fresh;
    });
  }

  // What the section `name` shows, out of what the server sent: the part alone,
  // or a page with the whole card, where the section has to hold its own.
  function partOf(html, name) {
    var sent = new DOMParser().parseFromString(html, 'text/html');
    var part = sent.querySelector('.window-box[data-issue-number]')
      ? name && sent.querySelector('[data-section="' + name + '"][data-loaded] > [data-part]')
      : sent.querySelector('[data-part]');
    return part ? document.importNode(part, true) : null;
  }

  function placePart(section, fresh) {
    stopOutputIn(section);
    showLoaded(section, fresh);
    dressPart(fresh);
  }

  function dressPart(fresh) {
    colorize(fresh);
    localizeTimes(fresh);
    showDiffTools(fresh);
    initOutput($('#run-output', fresh));
    var chat = $('.chat-viewport', fresh);
    if (chat) { chat.scrollTop = chat.scrollHeight; }
  }

  // Next to a list the part takes its place.
  function showLoaded(section, part) {
    $(':scope > [data-part]', section).replaceWith(part);
    var list = $(':scope > [data-list]', section);
    if (list) { list.hidden = true; }
  }

  function openWindow(dialog, name) {
    if (!dialog.open) { dialog.showModal(); }
    showPart(dialog, name);
    $('.window-body', dialog).focus({ preventScroll: true });
  }

  // A window may hold several kept forms; its one bar sends the one typed in.
  function resetKept(dialog) {
    $$('form[data-keep]', dialog).forEach(function (form) { form.reset(); });
    var said = $('.window-bar .field-msg', dialog);
    if (said) { said.textContent = ''; }
  }

  function unsaved(form) {
    return form.hasAttribute('data-unsaved') || typedFields(form).some(fieldChanged);
  }

  function aimBar(dialog, form) {
    var save = $('.window-bar [type="submit"]', dialog);
    if (save && form.id) { save.setAttribute('form', form.id); }
  }

  // Whether showing `name` would lead to typing in a second form while one is
  // not saved yet.
  function heldBack(dialog, name) {
    var target = $('[data-section="' + name + '"]', dialog);
    var next = target && (target.closest('form[data-keep]') || $('form[data-keep]', target));
    var pending = next && dialog.hasAttribute('data-dirty') &&
        $$('form[data-keep]', dialog).filter(unsaved)[0];
    if (!pending || pending === next) { return false; }
    $('.window-bar .field-msg', dialog).textContent = 'Save or discard these changes first.';
    return true;
  }

  function leaveWindow(dialog) {
    dialog.removeAttribute('data-dirty');
    resetKept(dialog);
    dialog.close();
  }

  function closeWindow(dialog) {
    if (thing && thing.dialog === dialog) {
      closeThing();
    } else if (dialog.hasAttribute('data-dirty')) {
      document.getElementById(dialog.id + '-leave').showModal();
    } else {
      dialog.close();
    }
  }

  document.addEventListener('click', function (event) {
    var dialog = windowOf(event.target);
    if (!dialog) { return; }
    var line = event.target.closest('[data-show]');
    if (line) {
      if (heldBack(dialog, line.dataset.show)) { return; }
      // The list of revisions, pressed again while one of them is shown.
      if (line.dataset.show === 'history' && line.hasAttribute('aria-current')) {
        showList($('[data-section="history"]', dialog));
      }
      showPart(dialog, line.dataset.show);
      return;
    }
    var button = event.target.closest('[data-action]');
    var action = button && button.dataset.action;
    if (action === 'window-list') {
      dialog.removeAttribute('data-picked');
    } else if (action === 'reload-part') {
      var part = button.closest('[data-section]');
      loadPart(part, part.dataset.src);
    } else if (action === 'close-window') {
      closeWindow(dialog);
    } else if (action === 'window-leave') {
      button.closest('dialog').close();
      var next = leaveNext;
      leaveNext = null;
      if (!next) { leaveWindow(dialog); return; }
      dialog.removeAttribute('data-dirty');
      next();
    } else if (action === 'window-discard') {
      resetKept(dialog);
      dialog.removeAttribute('data-dirty');
    }
  });

  function noteWindowTyping(event) {
    var dialog = windowOf(event.target);
    var form = dialog && event.target.closest('form[data-keep]');
    if (!form) { return; }
    aimBar(dialog, form);
    dialog.toggleAttribute('data-dirty', $$('form[data-keep]', dialog).some(unsaved));
  }

  document.addEventListener('input', noteWindowTyping);
  document.addEventListener('change', noteWindowTyping);

  // A field the browser refuses may be in a section that is not shown.
  var refusedPart = false;

  document.addEventListener('invalid', function (event) {
    var dialog = windowOf(event.target);
    var section = dialog && event.target.closest('[data-section]');
    if (!section || refusedPart) { return; }
    refusedPart = true;
    setTimeout(function () { refusedPart = false; });
    if (section.hidden) { showPart(dialog, section.dataset.section); }
  }, true);

  // What is sent is not lost.
  document.addEventListener('submit', function (event) {
    var dialog = windowOf(event.target);
    if (dialog && event.target.hasAttribute('data-keep')) { dialog.removeAttribute('data-dirty'); }
  });

  window.addEventListener('beforeunload', function (event) {
    if ($('.window[data-sections][data-dirty]')) { event.preventDefault(); }
  });

  // A press that began on the page behind closes the window, as Escape does.
  var pressedWindow = null;

  document.addEventListener('pointerdown', function (event) { pressedWindow = event.target; });

  document.addEventListener('click', function (event) {
    if (event.target === pressedWindow && event.target.matches && event.target.matches('.window[data-sections]')) {
      closeWindow(event.target);
    }
  });

  document.addEventListener('cancel', function (event) {
    if (!event.target.matches('.window[data-sections]')) { return; }
    event.preventDefault();
    if (!$('[aria-haspopup][aria-expanded="true"]', event.target)) { closeWindow(event.target); }
  }, true);

  document.addEventListener('close', function (event) {
    var dialog = event.target;
    if (!dialog.matches('.window[data-sections]') || dialog.open) { return; }
    dialog.removeAttribute('data-picked');
    // For a closing the script did not ask for.
    if (thing && thing.dialog === dialog) { thingClosed(); return; }
    if (location.hash.indexOf(windowHash(dialog, '')) === 0) { keepAddress(''); }
  }, true);

  // Text the server refused is still to be saved.
  function keepRefused(dialog) {
    var refused = $('form[data-unsaved]', dialog);
    if (!refused) { return; }
    aimBar(dialog, refused);
    dialog.setAttribute('data-dirty', '');
  }

  // The window the address names, opened as the page loads.
  function startWindows() {
    var named = /^#([\w-]+)\/([\w-]*)$/.exec(location.hash);
    $$('.window[data-sections][data-open-on-load]').forEach(function (dialog) {
      // After a reload the address may name a later section than the server drew.
      openWindow(dialog, named && named[1] === dialog.id && named[2] || shownPart(dialog));
      keepRefused(dialog);
    });
    var dialog = named && document.getElementById(named[1]);
    if (dialog && !dialog.open && dialog.matches('.window[data-sections]')) { openWindow(dialog, named[2]); }
  }

  // ---- project settings ----

  // A page with the list of its sections at the left. A link to another
  // section fetches the list and that section alone and puts them in place;
  // the address follows, so back and forward work.

  var settingsTicket = 0;
  var settingsLeave = null;

  function settingsPage() { return $('#project-settings'); }

  // Whether the address is a section of the project whose settings are shown.
  function settingsAddress(url) {
    var shown = settingsPage();
    var base = shown && '/p/' + shown.dataset.project + '/settings';
    return !!shown && url.origin === location.origin && (url.pathname === base || url.pathname.indexOf(base + '/') === 0);
  }

  function settingsPath(rest) { return '/projects/' + encodeURIComponent(settingsPage().dataset.project) + rest; }

  function settingsDirty(on) {
    var box = $('#project-settings .set-body');
    if (on === undefined) { return !!box && box.hasAttribute('data-dirty'); }
    if (box) { box.toggleAttribute('data-dirty', on); }
  }

  function fieldChanged(field) {
    if (field.type === 'checkbox' || field.type === 'radio') { return field.checked !== field.defaultChecked; }
    if (field.tagName === 'SELECT') {
      return Array.from(field.options).some(function (option) { return option.selected !== option.defaultSelected; });
    }
    return field.type !== 'hidden' && 'defaultValue' in field && field.value !== field.defaultValue;
  }

  function typedFields(form) {
    return form ? Array.from(form.elements).filter(function (field) { return field.tagName !== 'BUTTON'; }) : [];
  }

  // Puts the list and the section the server drew in place. Text typed there
  // stays when the same section is drawn again.
  function showSettings(fresh) {
    var current = settingsPage();
    var same = current.dataset.address === fresh.dataset.address;
    var typed = same && settingsDirty()
      ? typedFields($('form[data-keep]', current)).map(function (field) {
        return fieldChanged(field) ? { value: field.value, checked: field.checked } : null;
      }) : [];
    var active = current.contains(document.activeElement) ? document.activeElement : null;
    var focused = active ? active.id : '';
    var fromNav = Boolean(active && active.closest('.set-nav'));
    current.replaceWith(fresh);
    var about = $('.page-title .meta');
    if (about) { about.textContent = fresh.dataset.about; }
    colorize(fresh);
    localizeTimes(fresh);
    typedFields($('form[data-keep]', fresh)).forEach(function (field, n) {
      if (typed[n]) { field.value = typed[n].value; field.checked = typed[n].checked; }
    });
    settingsDirty(typed.some(Boolean) || Boolean($('[data-unsaved]', fresh)));
    var section = $('.window-body', fresh);
    var target = (focused && document.getElementById(focused)) || (fromNav && $('.set-nav [aria-current]', fresh)) || section;
    // On a phone the list of sections is hidden while a section is shown.
    if (!target.offsetParent) { target = section; }
    target.focus({ preventScroll: true });
    if (!same) { window.scrollTo(window.scrollX, 0); }
    watchDeliveries();
  }

  // A webhook delivery sends no event, so the log is read again while one waits
  // for its result. Only the log is replaced: typed text and focus stay.
  var deliveryTimer = null;

  function watchDeliveries() {
    clearTimeout(deliveryTimer);
    var log = $('#project-settings [data-delivery-log][data-refresh]');
    if (log) { deliveryTimer = setTimeout(refreshDeliveries, Number(log.dataset.refresh)); }
  }

  function refreshDeliveries() {
    var log = $('#project-settings [data-delivery-log]');
    if (!log) { return; }
    var picked = window.getSelection();
    var busy = document.hidden || $('form[data-sending]', log) ||
      (!picked.isCollapsed && log.contains(picked.anchorNode));
    if (busy) { watchDeliveries(); return; }
    var ticket = settingsTicket;
    fetchFragment(settingsPage().dataset.address).then(function (html) {
      var fresh = parseSettings(html);
      var next = fresh && $('[data-delivery-log]', fresh);
      if (next && ticket === settingsTicket && log.isConnected) { replaceDeliveries(log, next); }
      watchDeliveries();
    });
  }

  function replaceDeliveries(log, next) {
    var focused = log.contains(document.activeElement) ? document.activeElement.id : '';
    $$('details[open]', log).forEach(function (open) {
      var same = $('details[data-delivery="' + open.dataset.delivery + '"]', next);
      if (same) { same.open = true; }
    });
    log.replaceWith(next);
    localizeTimes(next);
    if (!focused) { return; }
    var target = document.getElementById(focused) || $('#project-settings .window-body');
    target.focus({ preventScroll: true });
  }

  function parseSettings(html) {
    var fresh = html ? parseFragment(html) : null;
    return fresh && fresh.id === 'project-settings' ? fresh : null;
  }

  // `how` is what happens to the address: 'push', 'replace' or 'keep'.
  function loadSettings(path, how) {
    var ticket = settingsTicket += 1;
    return fetchFragment(path).then(function (html) {
      if (ticket !== settingsTicket) { return; }
      var fresh = parseSettings(html);
      if (!fresh) {
        settingsDirty(false);
        location.href = path;
        return;
      }
      placeSettings(fresh, how);
    });
  }

  function placeSettings(fresh, how) {
    if (how === 'push') {
      history.pushState(null, '', fresh.dataset.address);
    } else if (how === 'replace') {
      history.replaceState(history.state, '', fresh.dataset.address);
    }
    showSettings(fresh);
  }

  function refreshSettings() { return loadSettings(settingsPage().dataset.address, 'replace'); }

  // After a change that went through the API.
  function settingsSaved(text) {
    toast(text || 'Saved');
    return refreshSettings();
  }

  // Runs `go` at once, or after the person agreed to lose what they typed.
  function leaveSettings(go) {
    if (!settingsDirty()) { go(); return; }
    settingsLeave = go;
    $('#settings-leave').showModal();
  }

  function moveColumn(row, step) {
    var list = row.parentElement;
    var next = step < 0 ? row.previousElementSibling : row.nextElementSibling;
    if (!next) { return; }
    list.insertBefore(row, step < 0 ? next : next.nextElementSibling);
    saveColumnOrder(list);
  }

  function saveColumnOrder(list) {
    var ids = $$(':scope > li', list).map(function (row) { return Number(row.dataset.id); });
    // The person may be in another section by the time the order is saved.
    function redraw() { if (list.isConnected) { refreshSettings(); } }
    api('PUT', settingsPath('/columns/order'), { ids: ids }).then(function () {
      toast('Saved');
      redraw();
    }, function (err) {
      toast(err.message, 'error');
      redraw();
    });
  }

  function askSettingsDelete(button) {
    var dialog = $('#settings-ask');
    var form = $('form', dialog);
    $('h2', dialog).textContent = button.dataset.title;
    $('header p', dialog).textContent = button.dataset.text;
    message($('.field-msg', dialog), '');
    form.dataset.path = button.dataset.path;
    form.dataset.next = button.dataset.next || '';
    dialog.showModal();
  }

  function pathLines(area) {
    return area.value.split('\n').map(function (line) { return line.trim(); }).filter(Boolean);
  }

  function orNull(field) { return field.value.trim() === '' ? null : field.value.trim(); }

  // A saved form: what it held is no longer unsaved text.
  function formSaved() {
    settingsDirty(false);
    return settingsSaved();
  }

  Object.assign(formHandlers, {
    'project-general': function (form) {
      var renamed = fieldChanged(form.elements.name);
      return api('PATCH', settingsPath(''), {
        name: form.elements.name.value.trim(),
        rules: form.elements.rules.value
      }).then(function () {
        if (!renamed) { return formSaved(); }
        // The name stands in the list of projects and at the top too.
        settingsDirty(false);
        location.reload();
      });
    },
    'new-column': function (form) {
      return api('POST', settingsPath('/columns'),
        { name: form.elements.name.value.trim(), state_type: form.elements.state_type.value })
        .then(function () { return settingsSaved('Added'); });
    },
    'new-type': function (form) {
      return api('POST', settingsPath('/issue-types'), { name: form.elements.name.value.trim() })
        .then(function () { return settingsSaved('Added'); });
    },
    'new-label': function (form) {
      return api('POST', settingsPath('/labels'),
        { name: form.elements.name.value.trim(), color: form.elements.color.value })
        .then(function () { return settingsSaved('Added'); });
    },
    'settings-rename': function (form) {
      var payload = { name: form.elements.name.value.trim() };
      if (form.hasAttribute('data-colored')) { payload.color = form.elements.color.value; }
      return api('PATCH', settingsPath(form.getAttribute('action')), payload)
        .then(function () { return settingsSaved(); });
    },
    'settings-delete': function (form) {
      return api('DELETE', settingsPath(form.dataset.path)).then(function () {
        if (!form.dataset.next) { return settingsSaved('Deleted'); }
        settingsDirty(false);
        toast('Deleted');
        return loadSettings(form.dataset.next, 'replace');
      });
    },
    'pin-notes': function (form) {
      return api('PUT', settingsPath('/notes'), { document_id: Number(form.elements.document.value) }).then(formSaved);
    },
    'unpin-notes': function () {
      return api('DELETE', settingsPath('/notes')).then(function () { return settingsSaved('Unpinned'); });
    },
    'repo-settings': function (form) {
      return api('PATCH', settingsPath(''), {
        repo_path: orNull(form.elements.repo_path),
        base_branch: orNull(form.elements.base_branch),
        repo_url: orNull(form.elements.repo_url)
      }).then(formSaved);
    },
    'shared-paths': function (form) {
      return api('PUT', settingsPath('/shared-paths'), { paths: pathLines(form.elements.paths) }).then(formSaved);
    }
  });

  // The forms that post to the server: sent from here, the answer is the
  // section again. Runs after the `data-busy` listener, which stops a second one.
  document.addEventListener('submit', function (event) {
    var form = event.target;
    var shown = settingsPage();
    if (event.defaultPrevented || !shown || !shown.contains(form) || form.method !== 'post') { return; }
    event.preventDefault();
    var ticket = settingsTicket += 1;
    fetch(form.action, {
      method: 'POST',
      credentials: 'same-origin',
      headers: { 'X-Requested-With': 'aurora' },
      body: new URLSearchParams(new FormData(form))
    }).then(function (res) {
      if (res.status === 401) { goSignIn(); }
      return res.text();
    }, function () { return ''; }).then(function (html) {
      if (ticket !== settingsTicket) { return; }
      var fresh = parseSettings(html);
      if (!fresh) {
        toast('That could not be saved.', 'error');
        freeForm(form);
        return;
      }
      if (form.hasAttribute('data-keep')) { settingsDirty(false); }
      placeSettings(fresh, 'replace');
      // What was done or refused is told at the top.
      if ($('.flash, .secret-box, .error-summary', fresh)) { window.scrollTo(window.scrollX, 0); }
    });
  });

  document.addEventListener('click', function (event) {
    var link = linkOf(event);
    if (!link || !settingsAddress(new URL(link.getAttribute('href'), location.href))) { return; }
    event.preventDefault();
    leaveSettings(function () {
      settingsDirty(false);
      var address = link.getAttribute('href');
      loadSettings(address, settingsPage().dataset.address === address ? 'replace' : 'push');
    });
  });

  document.addEventListener('click', function (event) {
    var button = event.target.closest && event.target.closest('#project-settings [data-action]');
    if (!button) { return; }
    var action = button.dataset.action;
    if (action === 'discard-settings') {
      settingsDirty(false);
      refreshSettings();
    } else if (action === 'leave-settings') {
      var go = settingsLeave;
      settingsLeave = null;
      $('#settings-leave').close();
      settingsDirty(false);
      if (go) { go(); }
    } else if (action === 'rename-setting') {
      var form = $('#settings-rename form');
      form.toggleAttribute('data-colored', 'fillColor' in button.dataset);
      openDialog(button);
      form.elements.name.select();
    } else if (action === 'ask-settings-delete') {
      askSettingsDelete(button);
    } else if (action === 'move-column') {
      moveColumn(button.closest('li'), Number(button.dataset.step));
    }
  });

  function noteSettingsTyping(event) {
    var form = event.target.closest && event.target.closest('#project-settings form[data-keep]');
    if (form) { settingsDirty(form.hasAttribute('data-unsaved') || typedFields(form).some(fieldChanged)); }
  }

  document.addEventListener('input', noteSettingsTyping);
  document.addEventListener('change', noteSettingsTyping);

  // The switches of a section without a form save at once.
  document.addEventListener('change', function (event) {
    var input = event.target;
    if (!input.matches || !input.matches('#project-settings [data-setting]')) { return; }
    var number = input.type === 'number';
    var payload = {};
    payload[input.name] = number ? Number(input.value) : input.checked;
    if (number && (input.value === '' || !input.checkValidity())) {
      input.value = input.defaultValue;
      return;
    }
    api('PUT', settingsPath(input.dataset.setting), payload).then(function () {
      if (number) { input.defaultValue = input.value; }
      toast('Saved');
    }, function (err) {
      if (number) { input.value = input.defaultValue; } else { input.checked = !input.checked; }
      toast(err.message, 'error');
    });
  });

  // The rows of the columns move by dragging; the menu of a row does the same.
  var draggedRow = null;
  var draggedFrom = '';

  function rowOrder(list) {
    return $$(':scope > li', list).map(function (row) { return row.dataset.id; }).join(' ');
  }

  document.addEventListener('dragstart', function (event) {
    var row = event.target.closest && event.target.closest('#project-settings [data-reorder] > li');
    if (!row) { return; }
    draggedRow = row;
    draggedFrom = rowOrder(row.parentElement);
    row.classList.add('dragging');
    event.dataTransfer.effectAllowed = 'move';
    // Firefox starts no drag without data.
    event.dataTransfer.setData('text/plain', row.dataset.id);
  });

  document.addEventListener('dragover', function (event) {
    if (!draggedRow) { return; }
    var list = draggedRow.parentElement;
    if (!list || !list.contains(event.target)) { return; }
    event.preventDefault();
    var after = $$(':scope > li', list).filter(function (row) {
      var box = row.getBoundingClientRect();
      return row !== draggedRow && event.clientY < box.top + box.height / 2;
    })[0] || null;
    if (draggedRow.nextElementSibling !== after) { list.insertBefore(draggedRow, after); }
  });

  document.addEventListener('drop', function (event) {
    if (draggedRow) { event.preventDefault(); }
  });

  document.addEventListener('dragend', function () {
    if (!draggedRow) { return; }
    var list = draggedRow.parentElement;
    draggedRow.classList.remove('dragging');
    draggedRow = null;
    if (list && rowOrder(list) !== draggedFrom) { saveColumnOrder(list); }
  });

  window.addEventListener('popstate', function () {
    if (!settingsAddress(new URL(location.href))) { return; }
    if (settingsDirty()) {
      // Back is undone until the person agrees to lose the text.
      history.pushState(null, '', settingsPage().dataset.address);
      leaveSettings(function () { history.back(); });
      return;
    }
    loadSettings(location.pathname + location.search, 'keep');
  });

  window.addEventListener('beforeunload', function (event) {
    if (settingsDirty()) { event.preventDefault(); }
  });

  function startProjectSettings() {
    var shown = settingsPage();
    if (!shown) { return; }
    // Without what is only said once, such as `done=saved`.
    history.replaceState(null, '', shown.dataset.address + location.hash);
    settingsDirty(Boolean($('[data-unsaved]', shown)));
    watchDeliveries();
  }

  // ---- appearance: after a save ----

  var SAVED_MS = 1400;

  // The save reloads the page; its button says so for a moment.
  function showSaved() {
    var button = $('form[data-appearance] button[type="submit"]');
    if (!button || !$('.flash.saved')) { return; }
    button.textContent = 'Saved';
    setTimeout(function () { button.textContent = 'Save'; }, SAVED_MS);
  }

  // ---- Aurora sparkles ----


  function startSparkles() {
    var fields = $$('[data-sparkle-field]');
    if (!fields.length) { return; }
    var colours = ['#a5f3d0', '#a5f3fc', '#ddd6fe', '#f5f3ff'];
    function between(min, max, unit) {
      return (min + Math.random() * (max - min)).toFixed(2) + unit;
    }
    fields.forEach(function (field) {
      Array.prototype.forEach.call(field.children, function (dot) {
        dot.style.setProperty('--spark-x', between(10, 85, '%'));
        dot.style.setProperty('--spark-y', between(9, 24, 'px'));
        dot.style.setProperty('--spark-size', between(1.4, 3, 'px'));
        dot.style.setProperty('--spark-colour', colours[Math.floor(Math.random() * colours.length)]);
        dot.style.setProperty('--spark-drift', between(-12, 12, 'px'));
        dot.style.setProperty('--spark-rise', between(-13, -4, 'px'));
        dot.style.setProperty('--spark-period', between(1.8, 4.4, 's'));
        dot.style.setProperty('--spark-phase', between(-4, -0.1, 's'));
      });
    });
    var key = 'aurora.sparkle-motion';
    var enabled = false;
    try { enabled = localStorage.getItem(key) === 'on'; } catch (_) {}
    function apply() {
      document.documentElement.dataset.sparkleMotion = enabled ? 'on' : 'system';
    }
    apply();
    var toggle = $('[data-sparkle-motion-toggle]');
    if (toggle) {
      toggle.defaultChecked = enabled;
      toggle.addEventListener('change', function () {
        enabled = toggle.checked;
        toggle.defaultChecked = enabled;
        apply();
        try { localStorage.setItem(key, enabled ? 'on' : 'system'); } catch (_) {}
      });
    }
  }

  // ---- Northern lights ----

  function startNorthernLights() {
    var root = document.documentElement;
    var motion = window.matchMedia('(prefers-reduced-motion: reduce)');
    var skies = $$('[data-northern-lights]').map(function (canvas) {
      return { canvas: canvas, ctx: canvas.getContext('2d') };
    }).filter(function (sky) { return sky.ctx; });
    if (!skies.length) { return; }

    function ribbon(colours) {
      // Render a vertical ray once and reuse it across every curtain.
      var ray = document.createElement('canvas');
      ray.width = 2;
      ray.height = 96;
      var ctx = ray.getContext('2d');
      if (!ctx) { return ray; }
      var glow = ctx.createLinearGradient(0, 0, 0, ray.height);
      colours.forEach(function (stop) { glow.addColorStop(stop[0], stop[1]); });
      ctx.fillStyle = glow;
      ctx.fillRect(0, 0, ray.width, ray.height);
      return ray;
    }

    var curtains = [
      { edge: .55, depth: .47, phase: 3.8, light: .30, ray: ribbon([
        [0, 'rgba(143,76,255,0)'], [.49, 'rgba(108,100,249,.27)'],
        [.79, 'rgba(51,182,255,.65)'], [.93, 'rgba(107,214,242,.8)'],
        [1, 'rgba(72,210,242,0)']
      ]) },
      { edge: .69, depth: .58, phase: 1.6, light: .69, ray: ribbon([
        [0, 'rgba(161,91,221,0)'], [.34, 'rgba(41,166,155,.16)'],
        [.68, 'rgba(46,196,125,.42)'], [.91, 'rgba(121,249,150,.91)'],
        [1, 'rgba(65,232,156,0)']
      ]) },
      { edge: .79, depth: .38, phase: 5.4, light: .40, ray: ribbon([
        [0, 'rgba(59,147,170,0)'], [.44, 'rgba(27,153,165,.25)'],
        [.82, 'rgba(86,231,200,.72)'], [.92, 'rgba(146,253,195,.88)'],
        [1, 'rgba(71,213,181,0)']
      ]) }
    ];
    var frame = 0;
    var frameMs = 32;
    var sceneTime = 0;

    function paint(time) {
      var t = time / 4500;
      skies.forEach(function (sky) {
        var w = sky.canvas.width;
        var h = sky.canvas.height;
        if (!w || !h) { return; }
        var ctx = sky.ctx;
        ctx.clearRect(0, 0, w, h);
        ctx.globalCompositeOperation = 'lighter';
        curtains.forEach(function (curtain) {
          for (var x = 0; x < w; x += 2) {
            var u = x / w;
            var p = curtain.phase;
            var fold = Math.sin(u * 8 + p + t * .85) * .67 +
              Math.sin(u * 17 - t * .54 + p) * .25 +
              Math.sin(u * 30 + t * .37 + p) * .08;
            var edge = h * (curtain.edge + fold * .13 - (u - .5) * .19);
            var length = h * curtain.depth * (.78 + .23 * Math.sin(u * 12 + p - t));
            var glow = .53 + .34 * Math.sin(u * 12 - t * 1.1 + p) + .12 * Math.sin(u * 27 + t + p);
            var ray = .75 + .16 * Math.sin(x * .49 + t * 1.4 + p) + .09 * Math.sin(x * 1.24 - t);
            var fade = Math.min(1, u * 11 + .2, (1 - u) * 11 + .2);
            ctx.globalAlpha = curtain.light * glow * ray * fade;
            ctx.drawImage(curtain.ray, x, edge - length, 2, length);
          }
        });
        ctx.globalAlpha = 1;
      });
    }

    function visible() {
      return root.dataset.theme === 'aurora' && !document.hidden;
    }

    function moving() {
      return visible() && (!motion.matches || root.dataset.sparkleMotion === 'on');
    }

    function frameTime(now) {
      // Animation callbacks count from the current page. Adding its time
      // origin puts tabs and page loads on the same frame clock.
      return Math.floor((performance.timeOrigin + now) / frameMs) * frameMs;
    }

    function tick(now) {
      frame = 0;
      if (!moving()) { return; }
      var next = frameTime(now);
      if (next !== sceneTime) {
        sceneTime = next;
        paint(sceneTime);
      }
      frame = requestAnimationFrame(tick);
    }

    function refresh() {
      if (frame && !moving()) {
        cancelAnimationFrame(frame);
        frame = 0;
      }
      if (!visible()) { return; }
      skies.forEach(function (sky) {
        var box = sky.canvas.getBoundingClientRect();
        var width = Math.min(Math.round(box.width), 640);
        var height = box.width ? Math.round(box.height * width / box.width) : 0;
        if (sky.canvas.width !== width) { sky.canvas.width = width; }
        if (sky.canvas.height !== height) { sky.canvas.height = height; }
      });
      if (moving()) { sceneTime = frameTime(performance.now()); }
      paint(sceneTime);
      if (!frame && moving()) { frame = requestAnimationFrame(tick); }
    }

    new MutationObserver(refresh).observe(root, {
      attributes: true, attributeFilter: ['data-theme', 'data-sparkle-motion']
    });
    var resize = new ResizeObserver(refresh);
    skies.forEach(function (sky) { resize.observe(sky.canvas); });
    motion.addEventListener('change', refresh);
    document.addEventListener('visibilitychange', refresh);
    refresh();
  }

  // ---- appearance: the preview ----

  // Choosing a theme or accent shows it at once; only Save
  // keeps it. The preview changes what the server would write for the same
  // choice. A theme also arrives as a wave of tiles from where it was chosen.
  var WAVE_MS = 600;
  var WAVE_STEPS = 12;
  var WAVE_GROW = 0.4; // The share of the wave one tile takes to fill.

  // Each step is the new page clipped to one square per tile, growing from the
  // tile's centre once the wave has reached it. Every step has the same path
  // commands, which is what lets the browser move from one to the next.
  function waveSteps(x, y, width, height) {
    var side = Math.max(64, Math.ceil(Math.max(width, height) / 16));
    var tiles = [];
    // One row more than fits: a phone's picture can be taller than the window.
    for (var top = 0; top < height + side; top += side) {
      for (var left = 0; left < width; left += side) {
        var cx = left + side / 2;
        var cy = top + side / 2;
        tiles.push({ x: cx, y: cy, far: Math.hypot(cx - x, cy - y) });
      }
    }
    var farthest = Math.max.apply(null, tiles.map(function (tile) { return tile.far; }));
    var steps = [];
    function path(moment) {
      return "path('" + tiles.map(function (tile) {
        var start = (1 - WAVE_GROW) * tile.far / farthest;
        var grown = Math.max(0, Math.min(1, (moment - start) / WAVE_GROW));
        // A pixel over, so that no seam shows between full tiles.
        var size = grown * (side + 1);
        return 'M' + (tile.x - size / 2).toFixed(1) + ' ' + (tile.y - size / 2).toFixed(1) +
          'h' + size.toFixed(1) + 'v' + size.toFixed(1) + 'h' + (-size).toFixed(1) + 'z';
      }).join('') + "')";
    }
    for (var step = 0; step <= WAVE_STEPS; step++) { steps.push(path(step / WAVE_STEPS)); }
    return steps;
  }

  function startAppearance() {
    var form = $('form[data-appearance]');
    if (!form) { return; }
    var root = document.documentElement;
    var pressed = null;
    var latest = 0;

    function showTheme(input) {
      root.setAttribute('data-theme', input.value);
      // The component library's dark colours hang on this class.
      root.classList.toggle('dark', input.dataset.scheme === 'dark');
      $('meta[name="color-scheme"]').setAttribute('content', input.dataset.scheme);
      var line = $('.topbar .aurora-line');
      if (input.value !== 'aurora') {
        if (line) { line.remove(); }
      } else if (!line) {
        line = document.createElement('div');
        line.className = 'aurora-line';
        line.setAttribute('aria-hidden', 'true');
        $('.topbar').appendChild(line);
      }
    }

    function changeTheme(input, at) {
      if (window.matchMedia('(prefers-reduced-motion: reduce)').matches ||
          !document.startViewTransition ||
          !CSS.supports('clip-path', "path('M0 0h1v1z')")) {
        showTheme(input);
        return;
      }
      var ticket = ++latest;
      var wave = null;
      // The stylesheet drops the browser's own cross-fade under this class.
      root.classList.add('theme-wave');
      var transition = document.startViewTransition(function () { showTheme(input); });
      // A newer choice skips this transition; its theme is still applied.
      transition.ready.then(function () {
        wave = root.animate(
          { clipPath: waveSteps(at.x, at.y, window.innerWidth, window.innerHeight) },
          { duration: WAVE_MS, fill: 'both', pseudoElement: '::view-transition-new(root)' }
        );
      }).catch(function () {});
      function done() {
        if (wave) { wave.cancel(); }
        if (ticket === latest) { root.classList.remove('theme-wave'); }
      }
      transition.finished.then(done, done);
    }

    // A change does not say where the pointer was; a key press has no place.
    form.addEventListener('pointerdown', function (event) {
      pressed = { x: event.clientX, y: event.clientY };
    });
    form.addEventListener('keydown', function () { pressed = null; });
    form.addEventListener('change', function (event) {
      var input = event.target;
      if (input.name === 'accent') { root.setAttribute('data-accent', input.value); }
      if (input.name !== 'theme') { return; }
      var box = input.getBoundingClientRect();
      var at = pressed || { x: box.left + box.width / 2, y: box.top + box.height / 2 };
      pressed = null;
      changeTheme(input, at);
    });
    // Cancel is the form's own reset, so the page goes back to what is stored,
    // with the same wave where the theme changes back.
    form.addEventListener('reset', function () {
      function stored(name) {
        return $$('input[name="' + name + '"]', form).filter(function (input) { return input.defaultChecked; })[0];
      }
      var accent = stored('accent');
      var theme = stored('theme');
      if (accent) { root.setAttribute('data-accent', accent.value); }
      var box = $('button[type="reset"]', form).getBoundingClientRect();
      var at = pressed || { x: box.left + box.width / 2, y: box.top + box.height / 2 };
      pressed = null;
      if (theme && theme.value !== root.dataset.theme) { changeTheme(theme, at); }
    });
  }

  // ---- canvases: the workflow editor and the dependency graph ----

  // The part of an SVG drawing in view: fitted, zoomed and moved through its
  // view box. `options`: `drawing` gives the SVG, which may be replaced;
  // `closest` is the largest scale a fit may use; `readable` opens a drawing
  // that would come out smaller than that scale at it, from its left edge;
  // `grows` lets the drawing take its whole height on a phone; `wheel` zooms
  // without Ctrl; `shown` is told after every change.
  function canvasView(root, options) {
    var view = null;
    // Panned or zoomed by hand: a resize then keeps the view instead of fitting.
    var own = false;

    function show() {
      var drawing = options.drawing();
      if (!drawing || !view) { return; }
      drawing.setAttribute('viewBox', [view.x, view.y, view.w, view.h].join(' '));
      if (options.shown) { options.shown(drawing); }
    }
    function fit(opening) {
      var drawing = options.drawing();
      if (!drawing || !drawing.clientWidth) { return; }
      // The dot grid is endless; only what is drawn on it counts.
      var dots = $('.wf-dots', drawing);
      if (dots) { dots.style.display = 'none'; }
      var box = drawing.getBBox();
      if (dots) { dots.style.display = ''; }
      var wide = box.width + 48;
      var tall = box.height + 48;
      var scale;
      var cut = false;
      drawing.style.height = '';
      if (options.grows && drawing.clientWidth < 600) {
        // Text stays readable and the page scrolls over the whole height; what
        // does not fit sideways is reached by panning.
        scale = Math.max(1, Math.min(wide / drawing.clientWidth, 1 / 0.75));
        drawing.style.height = Math.max(240, Math.ceil(tall / scale)) + 'px';
      } else {
        scale = Math.max(1 / (options.closest || 1), wide / drawing.clientWidth, tall / drawing.clientHeight);
        cut = opening === true && !!options.readable && scale > 1 / options.readable;
        if (cut) { scale = 1 / options.readable; }
      }
      var w = drawing.clientWidth * scale;
      var h = drawing.clientHeight * scale;
      view = {
        x: cut && wide > w ? box.x - 24 : box.x + box.width / 2 - w / 2,
        y: box.y + box.height / 2 - h / 2,
        w: w, h: h
      };
      own = false;
      show();
    }
    function zoom(factor, anchor) {
      if (!view) { return; }
      var w = Math.max(300, Math.min(20000, view.w / factor));
      var by = w / view.w;
      var p = anchor || { x: view.x + view.w / 2, y: view.y + view.h / 2 };
      view = { x: p.x - (p.x - view.x) * by, y: p.y - (p.y - view.y) * by, w: w, h: view.h * by };
      own = true;
      show();
    }
    function move(x, y) {
      view.x = x;
      view.y = y;
      own = true;
      show();
    }
    function point(event) {
      var drawing = options.drawing();
      var p = drawing.createSVGPoint();
      p.x = event.clientX;
      p.y = event.clientY;
      return p.matrixTransform(drawing.getScreenCTM().inverse());
    }
    // The keys of a canvas; whether this was one of them.
    function key(event) {
      var steps = { ArrowLeft: [-1, 0], ArrowRight: [1, 0], ArrowUp: [0, -1], ArrowDown: [0, 1] };
      var step = steps[event.key];
      if (step && view) { move(view.x + step[0] * view.w / 10, view.y + step[1] * view.h / 10); }
      else if (event.key === '+' || event.key === '=') { zoom(1.25); }
      else if (event.key === '-') { zoom(0.8); }
      else if (event.key === '0') { fit(); }
      else { return false; }
      return true;
    }

    root.addEventListener('click', function (event) {
      var button = event.target.closest('[data-wf-do]');
      if (!button) { return; }
      var how = button.dataset.wfDo;
      if (how === 'in') { zoom(1.25); } else if (how === 'out') { zoom(0.8); } else if (how === 'fit') { fit(); }
    });
    root.addEventListener('wheel', function (event) {
      if ((!event.ctrlKey && !options.wheel) || !event.target.closest('.wf-canvas svg')) { return; }
      event.preventDefault();
      zoom(event.deltaY < 0 ? 1.1 : 1 / 1.1, point(event));
    }, { passive: false });

    return {
      now: function () { return view; },
      refit: function () { if (own) { show(); } else { fit(true); } },
      show: show, fit: fit, move: move, point: point, key: key
    };
  }

  // Pointing at a box lights up its chain both ways, clicking it opens the
  // window with its links, and dragging moves the view.
  function startDependencies() {
    var board = $('#dependency-graph');
    var svg = board && $('svg.dg', board);
    if (!svg) { return; }
    var names = $$('.dg-steps > div', board);
    var nodes = Array.prototype.slice.call(svg.querySelectorAll('.dg-node'));
    var edges = Array.prototype.slice.call(svg.querySelectorAll('.dg-edge'));
    var byId = {};
    nodes.forEach(function (node) { byId[node.dataset.id] = node; });
    var moved = false;

    svg.parentNode.classList.add('live');
    svg.removeAttribute('width');
    svg.removeAttribute('height');
    // The names of the steps follow the drawing sideways only, at one text size.
    var canvas = canvasView(board, {
      drawing: function () { return svg; }, closest: 1.1, readable: 0.7, wheel: true,
      shown: function () {
        var to = svg.getScreenCTM();
        var left = svg.getBoundingClientRect().left;
        names.forEach(function (name) {
          var width = Number(name.dataset.w) * to.a;
          name.style.left = (Number(name.dataset.x) * to.a + to.e - left) + 'px';
          name.style.width = width + 'px';
          $('span', name).hidden = width < 130;
        });
      }
    });

    function countSteps() {
      names.forEach(function (name) {
        var n = nodes.filter(function (node) {
          return node.dataset.x === name.dataset.x && !(svg.classList.contains('solo') && !node.classList.contains('keep'));
        }).length;
        $('span', name).textContent = n + (n === 1 ? ' card' : ' cards');
        name.classList.toggle('none', !n);
      });
    }

    function chain(id) {
      var lit = { nodes: {}, edges: [] };
      lit.nodes[id] = true;
      [['to', 'from'], ['from', 'to']].forEach(function (way) {
        var todo = [id];
        var seen = {};
        seen[id] = true;
        while (todo.length) {
          var at = todo.pop();
          edges.forEach(function (edge) {
            if (edge.dataset[way[0]] !== at) { return; }
            if (lit.edges.indexOf(edge) < 0) { lit.edges.push(edge); }
            var next = edge.dataset[way[1]];
            if (!seen[next]) { seen[next] = true; lit.nodes[next] = true; todo.push(next); }
          });
        }
      });
      return lit;
    }

    function marker(edge, hot) {
      var kind = edge.dataset.kind;
      var name = hot ? 'dg-ah-hot' : (kind === 'loop' ? 'dg-ah-loop' : (kind === 'faint' ? 'dg-ah-faint' : 'dg-ah'));
      edge.setAttribute('marker-end', 'url(#' + name + ')');
    }

    function light(id) {
      var lit = chain(id);
      svg.classList.add('lit');
      nodes.forEach(function (node) { node.classList.toggle('hot', !!lit.nodes[node.dataset.id]); });
      edges.forEach(function (edge) {
        var hot = lit.edges.indexOf(edge) >= 0;
        edge.classList.toggle('hot', hot);
        marker(edge, hot);
      });
    }

    function unlight() {
      svg.classList.remove('lit');
      nodes.forEach(function (node) { node.classList.remove('hot'); });
      edges.forEach(function (edge) { edge.classList.remove('hot'); marker(edge, false); });
    }

    // Only the chain of `id` stays; null brings the rest back.
    function setFocus(id) {
      var kept = id ? chain(id) : { nodes: {}, edges: [] };
      nodes.forEach(function (node) { node.classList.toggle('keep', !!kept.nodes[node.dataset.id]); });
      edges.forEach(function (edge) { edge.classList.toggle('keep', kept.edges.indexOf(edge) >= 0); });
      svg.classList.toggle('solo', !!id);
      $('#graph-focus').hidden = !id;
      $('#graph-focus-id').textContent = id || '';
      countSteps();
      canvas.fit(!id);
    }

    function nodeOf(target) { return target && target.closest ? target.closest('.dg-node') : null; }

    svg.addEventListener('mouseover', function (event) {
      var node = nodeOf(event.target);
      if (node && !drag) { light(node.dataset.id); }
    });
    svg.addEventListener('mouseout', function (event) {
      var node = nodeOf(event.target);
      if (node && !node.contains(event.relatedTarget)) { unlight(); }
    });
    svg.addEventListener('focusin', function (event) {
      var node = nodeOf(event.target);
      if (node) { light(node.dataset.id); }
    });
    svg.addEventListener('focusout', function () { unlight(); });

    // The click that ends a drag opens nothing; any other opens the card's window.
    svg.addEventListener('click', function (event) {
      if (nodeOf(event.target) && moved) { event.preventDefault(); }
    });

    // `#chain-ID` shows only the chain of that card. A card's window links here.
    function showNamedChain() {
      var named = /^#chain-([\w-]+)$/.exec(location.hash);
      if (!named) { return; }
      if (byId[named[1]]) { setFocus(named[1]); } else { toast(named[1] + ' is not in the drawing. Clear the filter to see it.', 'error'); }
    }

    window.addEventListener('hashchange', showNamedChain);
    document.addEventListener('click', function (event) {
      var link = linkOf(event);
      var url = link && new URL(link.getAttribute('href'), location.href);
      if (!url || url.pathname !== location.pathname || !/^#chain-/.test(url.hash)) { return; }
      event.preventDefault();
      homeHash = url.hash;
      if (thing) { closeThing(); } else { keepAddress(url.hash); showNamedChain(); }
    });

    $('#graph-focus-clear').addEventListener('click', function () { setFocus(null); keepAddress(''); });

    // Dragging the background or a box moves the view; a drag is not a click.
    var drag = null;
    svg.addEventListener('dragstart', function (event) { event.preventDefault(); });
    svg.addEventListener('pointerdown', function (event) {
      var view = canvas.now();
      if (event.button !== 0 || !view) { return; }
      moved = false;
      drag = { id: event.pointerId, x: event.clientX, y: event.clientY, from: [view.x, view.y], scale: 1 / svg.getScreenCTM().a };
    });
    document.addEventListener('pointermove', function (event) {
      if (!drag || event.pointerId !== drag.id) { return; }
      var dx = event.clientX - drag.x;
      var dy = event.clientY - drag.y;
      if (!moved && Math.hypot(dx, dy) < 5) { return; }
      moved = true;
      svg.classList.add('dragging');
      canvas.move(drag.from[0] - dx * drag.scale, drag.from[1] - dy * drag.scale);
    });
    function stop(event) {
      if (!drag || event.pointerId !== drag.id) { return; }
      drag = null;
      svg.classList.remove('dragging');
      // The click that ends a drag comes first; only then is the next one a click.
      setTimeout(function () { moved = false; }, 0);
    }
    document.addEventListener('pointerup', stop);
    document.addEventListener('pointercancel', stop);
    svg.addEventListener('keydown', function (event) {
      if (event.ctrlKey || event.metaKey || event.altKey) { return; }
      if (canvas.key(event)) { event.preventDefault(); }
    });

    canvas.fit(true);
    showNamedChain();
    if (window.ResizeObserver) { new ResizeObserver(canvas.refit).observe(svg.parentNode); }
  }

  // ---- workflow canvas ----

  // The server draws the cards and arrows; here they are placed, routed, panned
  // and zoomed. The view box and moved positions outlive the redraw that
  // follows every change of the draft.
  var CARD_W = 216;
  var CARD_H = 64;

  function overlaps(a, b) {
    return a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h;
  }

  // Where a link's label goes: the first of `spots` (points along its arrow)
  // whose box covers nothing in `taken`, else the nearest free place above or
  // below the first. The box is added to `taken`.
  function placeLabel(size, spots, taken) {
    function box(p) { return { x: p[0] - size.w / 2, y: p[1] - 12, w: size.w, h: size.h }; }
    function free(p) {
      var here = box(p);
      return !taken.some(function (other) { return overlaps(here, other); });
    }
    var found = spots.filter(free)[0];
    // Ends: only finitely many boxes are in the way.
    for (var step = 1; !found; step++) {
      var shift = step * (size.h + 4);
      found = [[spots[0][0], spots[0][1] + shift], [spots[0][0], spots[0][1] - shift]].filter(free)[0];
    }
    taken.push(box(found));
    return found;
  }

  // Where the line from a card's middle `centre` to `toward` leaves the card.
  function border(centre, toward) {
    var dx = toward[0] - centre[0];
    var dy = toward[1] - centre[1];
    var scale = Math.min(CARD_W / 2 / (Math.abs(dx) || 1e-6), CARD_H / 2 / (Math.abs(dy) || 1e-6));
    return [centre[0] + dx * scale, centre[1] + dy * scale];
  }

  // The arrow between the cards with middles `a` and `b`, bent by `bend` off
  // the line from `low` to `high` (those two in a fixed order).
  function bentCurve(a, b, low, high, bend) {
    var length = Math.hypot(high[0] - low[0], high[1] - low[1]) || 1;
    var normal = [-(high[1] - low[1]) / length, (high[0] - low[0]) / length];
    var control = [0, 1].map(function (i) { return (a[i] + b[i]) / 2 + normal[i] * bend; });
    return {
      start: border(a, control), control: control, end: border(b, control),
      out: [normal[0] * Math.sign(bend), normal[1] * Math.sign(bend)]
    };
  }

  function curvePoint(curve, t) {
    return [0, 1].map(function (i) {
      return (1 - t) * (1 - t) * curve.start[i] + 2 * t * (1 - t) * curve.control[i] + t * t * curve.end[i];
    });
  }

  // Places for the label of a bent arrow, best first, all touching the arrow:
  // a bent one carries it on its outer side, clear of its neighbours.
  function curveSpots(curve, size) {
    var along = [0.5, 0.4, 0.6, 0.3, 0.7, 0.2, 0.8, 0.1, 0.9].map(function (t) { return curvePoint(curve, t); });
    function beside(x, y) {
      return along.map(function (p) {
        // A box reaches from 12 above its point downward.
        return [p[0] + x * (size.w / 2 + 4), p[1] + (y > 0 ? 16 : y < 0 ? 8 - size.h : 0)];
      });
    }
    var out = curve.out;
    if (!out[0] && !out[1]) { return along.concat(beside(1, 0), beside(-1, 0), beside(0, -1), beside(0, 1)); }
    var sideways = Math.abs(out[0]) >= Math.abs(out[1]);
    var x = sideways ? Math.sign(out[0]) : 0;
    var y = sideways ? 0 : Math.sign(out[1]);
    return beside(x, y).concat(along, beside(-x, -y));
  }

  // The point of `trail` (points along an arrow) nearest to the label's box at
  // `label`, and how far it is from the box.
  function nearest(label, size, trail) {
    var best = null;
    trail.forEach(function (p) {
      var dx = Math.max(label[0] - size.w / 2 - p[0], 0, p[0] - label[0] - size.w / 2);
      var dy = Math.max(label[1] - 12 - p[1], 0, p[1] - label[1] + 12 - size.h);
      var gap = Math.hypot(dx, dy);
      if (!best || gap < best.gap) { best = { point: p, gap: gap }; }
    });
    return best;
  }

  function workflowCanvas(form) {
    var moves = 0;
    var drag = null;
    var dropped = false;
    var canvas = canvasView(form, { drawing: svg, grows: true });
    var resized = window.ResizeObserver ? new ResizeObserver(canvas.refit) : null;
    function svg() { return $('.wf-canvas svg', form); }
    function cards() { return $$('.wf-canvas .wf-item', form); }
    function at(card) { return [Number(card.dataset.x), Number(card.dataset.y)]; }
    // What a card covers: the card, and the pill of its triggers above it.
    function box(card, x, y) {
      var p = at(card);
      var top = Number(card.dataset.top) || 0;
      x = x === undefined ? p[0] : x;
      y = y === undefined ? p[1] : y;
      return { x: x, y: y - top, w: CARD_W, h: CARD_H + top };
    }
    function put(card, x, y) {
      var limit = 100000;
      x = Math.max(-limit, Math.min(limit, Math.round(x)));
      y = Math.max(-limit, Math.min(limit, Math.round(y)));
      card.dataset.x = String(x);
      card.dataset.y = String(y);
      card.setAttribute('transform', 'translate(' + x + ' ' + y + ')');
    }

    // A label that found no room at its arrow is joined to it by a line.
    function lead(link, label, size, trail) {
      var line = $('.wf-lead', link);
      var near = nearest(label, size, trail);
      if (near.gap <= 12) {
        if (line) { line.remove(); }
        return;
      }
      if (!line) {
        line = document.createElementNS('http://www.w3.org/2000/svg', 'path');
        line.setAttribute('class', 'wf-lead');
        link.insertBefore(line, $('.wf-edge-text', link));
      }
      var middle = label[1] - 12 + size.h / 2;
      line.setAttribute('d', 'M' + near.point[0] + ' ' + near.point[1] + ' L' + label[0] + ' ' + middle);
    }

    // Links between the same two cards bend apart; a link to its own card loops
    // at the side; one that leads nowhere is a short stub.
    function route() {
      var centres = new Map();
      cards().forEach(function (card) {
        var p = at(card);
        centres.set(card.dataset.item, [p[0] + CARD_W / 2, p[1] + CARD_H / 2]);
      });
      var links = $$('.wf-canvas a[data-link]', form);
      function pair(link) {
        var to = link.getAttribute('data-to');
        return JSON.stringify(to === null ? [link.dataset.from] : [link.dataset.from, to].sort());
      }
      var total = new Map();
      links.forEach(function (link) { total.set(pair(link), (total.get(pair(link)) || 0) + 1); });
      var seen = new Map();
      // Labels keep off the cards, the pills above them and each other.
      var taken = cards().map(box);
      links.forEach(function (link) {
        var key = pair(link);
        var k = seen.get(key) || 0;
        seen.set(key, k + 1);
        var from = link.dataset.from;
        var to = link.getAttribute('data-to');
        var a = centres.get(from);
        var b = to === null ? null : centres.get(to);
        if (!a) { return; }
        var path;
        var label;
        var curve = null;
        var trail;
        var steps = [0, 0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9, 1];
        if (to === null) {
          var x = a[0] - 60 + k * 60;
          var y = a[1] + CARD_H / 2;
          path = 'M' + x + ' ' + y + ' l24 40';
          label = [x + 24, y + 56 + k * 28];
          trail = steps.map(function (t) { return [x + 24 * t, y + 40 * t]; });
        } else if (to === from) {
          var side = a[0] + CARD_W / 2;
          var out = side + 60 + k * 50;
          path = 'M' + side + ' ' + (a[1] - 20) + ' C' + out + ' ' + (a[1] - 60 - k * 20) + ' ' +
            out + ' ' + (a[1] + 60 + k * 20) + ' ' + side + ' ' + (a[1] + 20);
          label = [out + 40, a[1] - 4 + k * 28];
          trail = steps.map(function (t) {
            var u = 1 - t;
            return [
              (u * u * u + t * t * t) * side + 3 * u * t * out,
              u * u * u * (a[1] - 20) + 3 * u * u * t * (a[1] - 60 - k * 20) +
                3 * u * t * t * (a[1] + 60 + k * 20) + t * t * t * (a[1] + 20)
            ];
          });
        } else if (b) {
          var bend = (k - (total.get(key) - 1) / 2) * 110;
          curve = bentCurve(a, b, from < to ? a : b, from < to ? b : a, bend);
          path = 'M' + curve.start.join(' ') + ' Q' + curve.control.join(' ') + ' ' + curve.end.join(' ');
          trail = steps.map(function (t) { return curvePoint(curve, t); });
        } else {
          return;
        }
        $('.wf-edge', link).setAttribute('d', path);
        var text = $('.wf-edge-text', link);
        var measured = text.getBBox();
        // Not shown yet, so not measurable: a generous guess.
        var size = {
          w: (measured.width || 220) + 8,
          h: (measured.height || ($('tspan[dy]', text) ? 30 : 16)) + 2
        };
        size.w += 20;
        label = placeLabel(size, curve ? curveSpots(curve, size) : [label], taken);
        text.setAttribute('x', label[0]);
        text.setAttribute('y', label[1]);
        $$('tspan[dy]', text).forEach(function (line) { line.setAttribute('x', label[0]); });
        var chip = $('.wf-edge-chip', link);
        var hit = $('.wf-edge-hit', link);
        if (hit) { hit.setAttribute('d', path); }
        var drawn = text.getBBox();
        if (chip && drawn.width) {
          chip.setAttribute('x', drawn.x - 9);
          chip.setAttribute('y', drawn.y - 3);
          chip.setAttribute('width', drawn.width + 18);
          chip.setAttribute('height', drawn.height + 6);
          chip.setAttribute('rx', (drawn.height + 6) / 2);
        }
        lead(link, label, size, trail);
      });
    }

    // The cards a link from the card `from` may lead to ('' is any event): steps
    // link to steps and actions to actions, and a chain of actions has no loop.
    function targets(from) {
      var action = from.indexOf('block:') === 0;
      var before = {};
      if (action) {
        var arrows = $$('.wf-canvas a[data-link]', form);
        var open = [from];
        while (open.length) {
          var id = open.pop();
          if (before[id]) { continue; }
          before[id] = true;
          arrows.forEach(function (arrow) {
            if (arrow.getAttribute('data-to') === id) { open.push(arrow.dataset.from); }
          });
        }
      }
      return cards().filter(function (card) {
        var id = card.dataset.item;
        return $('.wf-in', card) && id !== from && !before[id] && (id.indexOf('block:') === 0) === action;
      });
    }
    function unaim() {
      var drawing = svg();
      if (!drawing) { return; }
      drawing.classList.remove('wf-aiming');
      cards().forEach(function (card) { card.classList.remove('wf-can', 'wf-from', 'wf-over'); });
      $$('.wf-aim', drawing).forEach(function (line) { line.remove(); });
    }
    // Marks the cards a link from `from` may lead to and draws it to the
    // pointer, once there is one; answers with the card it would end at, or ''.
    function aim(from, event) {
      var drawing = svg();
      if (!drawing) { return ''; }
      var can = targets(from);
      var may = can;
      var p = event && canvas.point(event);
      var frame = drawing.getBoundingClientRect();
      if (p && (event.clientX < frame.left || event.clientX > frame.right ||
          event.clientY < frame.top || event.clientY > frame.bottom)) { may = []; }
      var over = null;
      var best = Infinity;
      // A card takes the line from a little outside its edge.
      if (p) {
        may.forEach(function (card) {
          var b = box(card);
          var near = 18;
          var away = Math.hypot(p.x - b.x - b.w / 2, p.y - b.y - b.h / 2);
          if (away < best && p.x > b.x - near && p.x < b.x + b.w + near &&
              p.y > b.y - near && p.y < b.y + b.h + near) {
            over = card;
            best = away;
          }
        });
      }
      drawing.classList.add('wf-aiming');
      var start = null;
      cards().forEach(function (card) {
        var own = card.dataset.item === from || (!from && card.classList.contains('wf-start'));
        if (own) { start = card; }
        card.classList.toggle('wf-from', own);
        card.classList.toggle('wf-can', can.indexOf(card) >= 0);
        card.classList.toggle('wf-over', card === over);
      });
      if (p && start) {
        var line = $('.wf-aim', drawing);
        if (!line) {
          line = document.createElementNS('http://www.w3.org/2000/svg', 'path');
          line.setAttribute('class', 'wf-aim');
          drawing.appendChild(line);
        }
        var s = at(start);
        var x = s[0] + CARD_W / 2;
        var y = s[1] + CARD_H;
        var to = over ? [at(over)[0] + CARD_W / 2, at(over)[1]] : [p.x, p.y];
        var pull = Math.max(30, Math.min(120, Math.hypot(to[0] - x, to[1] - y) / 2));
        line.classList.toggle('wf-on', !!over);
        line.setAttribute('d', 'M' + x + ' ' + y + ' C' + x + ' ' + (y + pull) + ' ' +
          to[0] + ' ' + (to[1] - pull) + ' ' + to[0] + ' ' + to[1]);
      }
      return over ? over.dataset.item : '';
    }

    // Told after cards were moved here, without the server.
    var moved = function () {};
    function remember() {
      var input = $('input[name="layout"]', form);
      var layout = {};
      try { layout = JSON.parse(input.value) || {}; } catch (e) { layout = {}; }
      cards().forEach(function (card) { layout[card.dataset.item] = at(card); });
      input.value = JSON.stringify(layout);
      moves++;
      moved();
    }
    // Puts a new card with its middle at `centre`, stepping down off other cards.
    function place(key, centre) {
      var mine = cards().filter(function (card) { return card.dataset.item === key; })[0];
      if (!mine) { return; }
      var x = centre.x - CARD_W / 2;
      var y = centre.y - CARD_H / 2;
      function covered() {
        return cards().some(function (card) {
          return card !== mine && overlaps(box(mine, x, y), box(card));
        });
      }
      while (covered()) { y += CARD_H + 24; }
      put(mine, x, y);
      route();
      remember();
    }
    function arrange() {
      cards().forEach(function (card) {
        var auto = card.dataset.auto.split(' ').map(Number);
        put(card, auto[0], auto[1]);
      });
      // Nothing stored: every card is placed automatically from now on.
      $('input[name="layout"]', form).value = '{}';
      moves++;
      route();
      canvas.fit();
      moved();
    }

    function ready() {
      var drawing = svg();
      if (!drawing) { return; }
      drawing.parentNode.classList.add('live');
      drawing.removeAttribute('width');
      drawing.removeAttribute('height');
      route();
      if (canvas.now()) { canvas.show(); } else { canvas.fit(); }
      if (resized) {
        resized.disconnect();
        resized.observe(drawing.parentNode);
      }
    }

    form.addEventListener('pointerdown', function (event) {
      dropped = false;
      var drawing = svg();
      if (event.button !== 0 || !drawing || !drawing.contains(event.target)) { return; }
      if (event.target.closest('[data-handle], a[data-link]')) { return; }
      var card = event.target.closest('.wf-item');
      var view = canvas.now();
      // No view yet: the canvas was not shown when it was drawn.
      if (!card && !view) { return; }
      drag = {
        card: card, id: event.pointerId, x: event.clientX, y: event.clientY, moved: false,
        from: card ? at(card) : [view.x, view.y], scale: 1 / drawing.getScreenCTM().a
      };
    });
    document.addEventListener('pointermove', function (event) {
      if (!drag || event.pointerId !== drag.id) { return; }
      var dx = event.clientX - drag.x;
      var dy = event.clientY - drag.y;
      if (!drag.moved && Math.hypot(dx, dy) < 5) { return; }
      drag.moved = true;
      if (drag.card) {
        put(drag.card, drag.from[0] + dx * drag.scale, drag.from[1] + dy * drag.scale);
        route();
      } else {
        canvas.move(drag.from[0] - dx * drag.scale, drag.from[1] - dy * drag.scale);
      }
    });
    function stop(event) {
      if (!drag || event.pointerId !== drag.id) { return; }
      dropped = drag.moved;
      if (drag.moved && drag.card && drag.card.isConnected) { remember(); }
      drag = null;
    }
    document.addEventListener('pointerup', stop);
    document.addEventListener('pointercancel', stop);
    // The click that ends a drag must not open the fields.
    form.addEventListener('click', function (event) {
      if (dropped && event.target.closest('.wf-canvas svg')) {
        event.preventDefault();
        event.stopImmediatePropagation();
      }
      dropped = false;
      if (event.target.closest('[data-wf-do="arrange"]')) { arrange(); }
    });
    form.addEventListener('keydown', function (event) {
      if (!event.target.closest('.wf-canvas svg') || event.ctrlKey || event.metaKey || event.altKey) { return; }
      var steps = { ArrowLeft: [-1, 0], ArrowRight: [1, 0], ArrowUp: [0, -1], ArrowDown: [0, 1] };
      var step = steps[event.key];
      var card = event.target.closest('.wf-item');
      if (step && card) {
        var size = event.shiftKey ? 50 : 10;
        var p = at(card);
        put(card, p[0] + step[0] * size, p[1] + step[1] * size);
        route();
        remember();
      } else if (!canvas.key(event)) {
        return;
      }
      event.preventDefault();
    });

    ready();
    return {
      moves: function () { return moves; },
      onMoved: function (call) { moved = call; },
      place: place,
      targets: targets,
      aim: aim,
      unaim: unaim,
      point: canvas.point,
      centre: function () {
        var view = canvas.now();
        return view ? { x: view.x + view.w / 2, y: view.y + view.h / 2 } : { x: CARD_W, y: CARD_H };
      },
      // `kept` is the positions to hold on to when cards were moved while the
      // server was drawing; otherwise its own, which follow renamed nodes, stand.
      redrawn: function (kept) {
        if (kept !== null) {
          var layout = JSON.parse(kept);
          $('input[name="layout"]', form).value = kept;
          cards().forEach(function (card) {
            var p = layout[card.dataset.item] || card.dataset.auto.split(' ').map(Number);
            put(card, p[0], p[1]);
          });
        }
        ready();
      }
    };
  }

  // ---- workflow editor ----

  // Every change is checked at once: the server answers with the page for the
  // draft, and its text, picture, fields and messages replace the ones shown.
  // The buttons that add, move and delete go the same way, so the page stays
  // where it is. Without the script they and the Check button post the form.
  function startWorkflowEditor() {
    var form = $('#wf-editor');
    if (!form) { return; }
    var latest = 0;
    var pressed = false;
    var waiting = null;
    var canvas = workflowCanvas(form);
    function title(item) { return item.dataset.title; }

    // ---- selection: the fields of the selected node or link are the side panel

    // The title and id of the selected panel; null shows none.
    var selected = null;
    // While linking: the node the link starts at ('' is any project event).
    var linking = null;
    function parts() { return $$('#wf-draft .wf-panel'); }
    function chosen() {
      return selected && parts().filter(function (g) { return title(g) === selected.title; })[0];
    }
    // An action block's card, before its pill and the arrow to it.
    function itemOf(group) {
      var href = '[href="#' + group.id + '"]';
      return $('.wf-canvas a[data-node]' + href, form) || $('.wf-canvas a' + href, form);
    }
    function paint() {
      var group = chosen();
      // Moving an item changes its id, which finds it again after a renaming.
      if (group) { selected.id = group.id; } else { selected = null; }
      parts().forEach(function (g) { g.classList.toggle('wf-chosen', g === group); });
      var work = $('.wf-work', form);
      if (work) { work.classList.toggle('wf-has-panel', !!group); }
      $$('.wf-canvas a', form).forEach(function (a) {
        var on = !!group && a.getAttribute('href') === '#' + group.id;
        a.classList.toggle('wf-selected', on);
        if (on) { a.setAttribute('aria-current', 'true'); } else { a.removeAttribute('aria-current'); }
      });
      $('[data-wf-do="undo"]', form).disabled = pos <= 0;
      $('[data-wf-do="redo"]', form).disabled = pos >= past.length - 1;
      $('.wf-linking', form).textContent = linking === null ? '' :
        (linking.indexOf('block:') === 0
          ? 'Linking from action ' + linking.slice(6) + ': choose the action that runs next. Escape cancels.'
          : 'Linking from ' + (linking || 'any project event') + ': choose the step it leads to. Escape cancels.');
      canvas.unaim();
      if (dragged) { canvas.aim(dragged); } else if (linking !== null) { canvas.aim(linking); }
    }
    function select(group) {
      selected = group ? { title: title(group), id: group.id } : null;
      paint();
    }
    function selectItem(link) {
      select(document.getElementById(link.getAttribute('href').slice(1)));
    }
    function focusItem(group) {
      var item = group && itemOf(group);
      var target = item || $('.wf-canvas svg', form);
      if (target) { target.focus({ preventScroll: true }); }
    }

    // ---- undo and redo: the text of the draft and the positions

    var past = [];
    var pos = -1;
    function positions(value) {
      var layout;
      try { layout = JSON.parse(value); } catch (e) { return ''; }
      // The server and the script order the keys differently.
      return JSON.stringify(Object.keys(layout).sort().map(function (key) { return [key, layout[key]]; }));
    }
    function record() {
      var now = { text: $('#wf-text').value, layout: $('input[name="layout"]', form).value };
      var last = past[pos];
      if (last && last.text === now.text && positions(last.layout) === positions(now.layout)) { return; }
      past.splice(pos + 1, past.length, now);
      if (past.length > 100) { past.shift(); }
      pos = past.length - 1;
    }
    function travel(by) {
      var state = past[pos + by];
      if (!state) { return; }
      pos += by;
      // Sent as typed text over the draft shown, so the server reads it whole.
      $('#wf-text').value = state.text;
      $('input[name="layout"]', form).value = state.layout;
      paint();
      send('check', null, null, true);
    }
    function noteUnsaved() {
      var state = $('#wf-head-meta .wf-state');
      if (state) {
        state.textContent = 'unsaved changes';
        state.dataset.unsaved = 'true';
      }
    }

    // The panel or dialog a part of the draft is in, to find it again in a
    // redrawn one: by title, as moving and deleting renumber; by id after a
    // renaming.
    function holder(element) {
      var panel = element.closest('.wf-panel');
      if (panel) { return { title: title(panel), id: panel.id }; }
      var dialog = element.closest('dialog');
      return { title: '', id: dialog ? dialog.id : '' };
    }
    function holderIn(root, held, op) {
      if (held.title) {
        return $$('.wf-panel', root).filter(function (p) { return title(p) === held.title; })[0] ||
          (op === 'check' && $$('.wf-panel', root).filter(function (p) { return p.id === held.id; })[0]) || null;
      }
      return held.id ? $('#' + held.id, root) : null;
    }

    function rowOf(panel, slug) { return panel && $('details[data-row="' + slug + '"]', panel); }
    function openRow(row) {
      if (!row) { return; }
      row.open = true;
      var field = $('select, textarea, input:not([type="hidden"])', row);
      if (field) { field.focus({ preventScroll: true }); }
      row.scrollIntoView({ block: 'nearest' });
    }

    function show(html, op, movesSent, restoring) {
      var doc = new DOMParser().parseFromString(html, 'text/html');
      var next = doc.getElementById('wf-draft');
      var now = $('#wf-draft');
      if (!next || !now) { return; }
      var refusal = $('.flash.error', doc);
      if (refusal) {
        // Nothing was taken over; keep what is typed and say why.
        toast(refusal.textContent.trim(), 'error');
        return;
      }
      var open = $$('details[open]', now).map(function (was) {
        var held = holder(was);
        var at = holderIn(now, held, '');
        return { held: held, row: was.dataset.row, n: at ? $$('details', at).indexOf(was) : -1 };
      });
      var dialogs = $$('dialog[open]', now).map(function (d) {
        return { id: d.id, part: d.hasAttribute('data-picked') && shownPart(d) };
      });
      var focused = document.activeElement && now.contains(document.activeElement) ? document.activeElement.id : '';
      var onCanvas = !!document.activeElement.closest('.wf-canvas, .wf-view');
      var fresh = document.importNode(next, true);
      open.forEach(function (was) {
        var at = holderIn(fresh, was.held, op);
        var item = at && (was.row ? rowOf(at, was.row) : $$('details', at)[was.n]);
        if (item) { item.open = true; }
      });
      var kept = canvas.moves() === movesSent ? null : $('input[name="layout"]', now).value;
      // A renaming keeps the id and changes the title.
      var was = selected && op === 'check' && !restoring ? selected.id : '';
      now.replaceWith(fresh);
      var meta = doc.getElementById('wf-head-meta');
      var shown = document.getElementById('wf-head-meta');
      if (meta && shown) { shown.replaceWith(document.importNode(meta, true)); }
      dialogs.forEach(function (was) {
        var dialog = document.getElementById(was.id);
        if (!dialog || dialog.open) { return; }
        dialog.showModal();
        if (was.part) { showPart(dialog, was.part); }
      });
      canvas.redrawn(kept);
      if (was && !chosen()) {
        var same = document.getElementById(was);
        selected = same ? { title: title(same), id: was } : null;
      }
      if (!restoring) { record(); }
      paint();
      var target = focused && document.getElementById(focused);
      if (target) {
        target.focus({ preventScroll: true });
      } else if (onCanvas) {
        focusItem(chosen());
      }
    }
    // `extra` are fields sent besides the form's, `after` runs once drawn.
    function send(op, extra, after, restoring) {
      var ticket = ++latest;
      var movesSent = canvas.moves();
      var data = new URLSearchParams(new FormData(form));
      data.set('op', op);
      Object.keys(extra || {}).forEach(function (name) { data.set(name, extra[name]); });
      fetch(form.action, { method: 'POST', credentials: 'same-origin', body: data })
        .then(function (res) { return res.ok || res.status === 422 ? res.text() : Promise.reject(res.status); })
        .then(function (html) {
          // Replacing a button while it is held down would lose its click.
          waiting = function () {
            waiting = null;
            // Typed on meanwhile: the next change checks it.
            if (ticket === latest) {
              show(html, op, movesSent, restoring);
              if (after) { after(); }
            }
          };
          if (!pressed) { waiting(); }
        })
        .catch(function () { toast('The definition could not be checked.', 'error'); });
    }
    form.addEventListener('change', function (event) {
      // An opened list can swallow the release of the pointer.
      if (event.target.tagName === 'SELECT') { pressed = false; }
      var adds = event.target.matches('.wf-cond-new') && event.target.value;
      send('check', null, adds && function () {
        openRow($$('.wf-cond-item', chosen() || form).pop());
      });
    });
    form.addEventListener('input', function () { latest++; });
    // Sent from here so that a refused save keeps the page and what can be
    // undone; a save that went through loads the saved workflow.
    function save() {
      var ticket = ++latest;
      var movesSent = canvas.moves();
      var data = new URLSearchParams(new FormData(form));
      data.set('op', 'save');
      fetch(form.action, { method: 'POST', credentials: 'same-origin', body: data })
        .then(function (res) {
          if (res.status === 401) { goSignIn(); return; }
          if (res.ok && res.redirected) { location.assign(res.url); return; }
          return res.text().then(function (html) {
            var doc = new DOMParser().parseFromString(html, 'text/html');
            var refusal = $('.flash.error', doc);
            if (refusal) { toast(refusal.textContent.trim(), 'error'); return; }
            if (!doc.getElementById('wf-draft')) { throw new Error('no answer to show'); }
            // Typed on meanwhile: the next change checks it.
            if (ticket !== latest) { toast('Not saved.', 'error'); return; }
            waiting = function () {
              waiting = null;
              $$('.wf-editor-page .flash.saved').forEach(function (old) { old.remove(); });
              show(html, 'check', movesSent);
              var said = $('.wf-not-saved', form);
              if (said) { said.scrollIntoView({ block: 'nearest' }); }
            };
            if (!pressed) { waiting(); }
          });
        })
        .catch(function () { toast('Not saved: the server did not answer as expected.', 'error'); });
    }
    form.addEventListener('submit', function (event) {
      var op = event.submitter && event.submitter.value;
      if (!op) { return; }
      event.preventDefault();
      if (op === 'save') { save(); return; }
      if (op.indexOf('delete-') === 0) {
        var what = title(event.submitter.closest('.wf-panel'));
        var also = op.indexOf('delete-node') === 0 ? ' and its links' : '';
        ask('Delete ' + what.charAt(0).toLowerCase() + what.slice(1) + also +
          '? Undo brings it back until you leave the page.', 'Delete').then(function (ok) {
          if (!ok) { return; }
          selected = null;
          send(op);
        });
        return;
      }
      send(op);
    });
    // Dragging from a node's handle to another node draws a link.
    var dragged = '';
    form.addEventListener('dragstart', function (event) {
      if (event.target.closest && event.target.closest('.wf-canvas')) { event.preventDefault(); }
    });
    form.addEventListener('pointerdown', function (event) {
      pressed = true;
      var handle = event.button === 0 && event.target.closest && event.target.closest('[data-handle]');
      dragged = handle ? handle.getAttribute('data-handle') : '';
      if (dragged) {
        linking = null;
        paint();
      }
    });
    document.addEventListener('pointermove', function (event) {
      if (dragged) { canvas.aim(dragged, event); } else if (linking !== null) { canvas.aim(linking, event); }
    });
    function release(event) {
      var from = dragged;
      var to = from && event.type === 'pointerup' ? canvas.aim(from, event) : '';
      dragged = '';
      if (from) { paint(); }
      if (!pressed) { return; }
      pressed = false;
      if (from && to) {
        addLink(from, to);
      } else if (waiting) {
        // After the click this release makes.
        setTimeout(waiting, 0);
      }
    }
    document.addEventListener('pointerup', release);
    document.addEventListener('pointercancel', release);

    function addLink(from, to) {
      linking = null;
      send('add-link', { 'new.from': from, 'new.to': to, 'new.on': '' }, function () {
        var links = parts().filter(function (g) { return g.id.indexOf('wf-link-') === 0; });
        // A chain of actions adds no link: the one that now follows is shown.
        var block = $$('.wf-canvas a[data-node]', form).filter(function (a) {
          return to.indexOf('block:') === 0 && a.getAttribute('data-node') === to;
        })[0];
        if (block) { selectItem(block); } else { select(links[links.length - 1]); }
        focusItem(chosen());
      });
    }
    // A trigger starts the picked step, else the first one.
    function addTrigger(on) {
      send('add-trigger:' + on, { 'new.to': selectedNode() || '' }, function () {
        var links = parts().filter(function (g) { return g.id.indexOf('wf-link-') === 0; });
        select(links[links.length - 1]);
        focusItem(chosen());
      });
    }
    function addNode(agent, centre) {
      addCard('add-node', { 'new.agent': agent, 'new.node': '' }, centre);
    }
    // Sends `op`, then places and picks the card it added.
    function addCard(op, extra, centre) {
      var had = $$('.wf-canvas a[data-node]', form).map(function (a) { return a.getAttribute('data-node'); });
      send(op, extra, function () {
        var added = $$('.wf-canvas a[data-node]', form).filter(function (a) {
          return had.indexOf(a.getAttribute('data-node')) < 0;
        })[0];
        if (!added) { return; }
        // Adding and placing are one step to undo.
        pos--;
        canvas.place(added.getAttribute('data-node'), centre);
        selectItem(added);
        focusItem(chosen());
      });
    }
    function startLinking(from) {
      if (!canvas.targets(from).length) {
        toast('There is nothing here it could be linked to.', 'error');
        return;
      }
      linking = from;
      paint();
    }
    function stopLinking() {
      linking = null;
      paint();
    }
    // The delete button of the selected fields asks and sends.
    function remove() {
      var group = chosen();
      var button = group && $('button[value^="delete-"]', group);
      if (button) { button.click(); }
    }
    function selectedNode() {
      var group = chosen();
      var item = group && itemOf(group);
      return item ? item.getAttribute('data-node') : null;
    }

    // A click, or Enter on a focused one, selects; while linking it ends the link.
    form.addEventListener('click', function (event) {
      // The menu items post the form without the script.
      var add = event.target.closest('[data-wf-add]');
      if (add) { event.preventDefault(); addNode(add.getAttribute('data-wf-add'), canvas.centre()); return; }
      var block = event.target.closest('[data-wf-block]');
      if (block) {
        event.preventDefault();
        addCard('add-block:' + block.getAttribute('data-wf-block'), {}, canvas.centre());
        return;
      }
      var trigger = event.target.closest('[data-wf-trigger]');
      if (trigger) { event.preventDefault(); addTrigger(trigger.getAttribute('data-wf-trigger')); return; }
      var showing = event.target.closest('[data-wf-show]');
      if (showing) {
        var open = $('.wf-problems-pop [aria-expanded="true"]', form);
        if (open) { open.click(); }
        select(document.getElementById(showing.getAttribute('data-wf-show')));
        focusItem(chosen());
        return;
      }
      if (event.target.closest('[data-wf-close]')) {
        var closing = chosen();
        select(null);
        focusItem(closing);
        return;
      }
      var opens = event.target.closest('[data-wf-open]');
      if (opens) {
        // After the menu has closed and given the focus back.
        setTimeout(function () { openRow(rowOf(chosen(), opens.dataset.wfOpen)); }, 0);
        return;
      }
      var folds = event.target.closest('[data-wf-fold], [data-wf-uncond]');
      if (folds) {
        var line = folds.closest('details');
        line.open = false;
        if (folds.hasAttribute('data-wf-uncond')) {
          var field = $('select', line);
          field.value = '';
          field.dispatchEvent(new Event('change', { bubbles: true }));
        } else {
          $('summary', line).focus();
        }
        return;
      }
      var button = event.target.closest('[data-wf-do]');
      if (button) {
        var how = button.dataset.wfDo;
        if (how === 'undo') { travel(-1); } else if (how === 'redo') { travel(1); } else if (how === 'delete') {
          remove();
        } else if (how === 'link' && selectedNode() !== null) {
          startLinking(selectedNode());
        }
        return;
      }
      var link = event.target.closest('.wf-canvas a');
      if (!link) { return; }
      event.preventDefault();
      var node = link.getAttribute('data-node');
      if (linking !== null && node !== null) {
        // The other cards take no link from here: keep choosing.
        var may = canvas.targets(linking).some(function (card) { return card.dataset.item === node; });
        if (may) { addLink(linking, node); }
        return;
      }
      selectItem(link);
      var narrow = form.clientWidth < 700;
      // From the keyboard the fields take the focus; Escape gives it back.
      if (event.detail === 0 && chosen()) { $('h2', chosen()).focus(); }
      if (narrow && chosen()) { chosen().scrollIntoView({ block: 'nearest' }); }
    });
    form.addEventListener('dblclick', function (event) {
      if (!event.target.closest('.wf-canvas') || event.target.closest('a, .wf-item')) { return; }
      var drawing = event.target.closest('svg');
      addNode('', drawing ? canvas.point(event) : canvas.centre());
    });
    form.addEventListener('keydown', function (event) {
      var typing = event.target.matches('input, textarea, select');
      var key = event.key.toLowerCase();
      if ((event.ctrlKey || event.metaKey) && !event.altKey && !typing && (key === 'z' || key === 'y')) {
        event.preventDefault();
        travel(key === 'y' || event.shiftKey ? 1 : -1);
        return;
      }
      if (key === 'escape') {
        if (dragged) { dragged = ''; paint(); return; }
        if (linking !== null) { stopLinking(); return; }
        var was = chosen();
        if (was && !typing) { select(null); focusItem(was); }
        return;
      }
      var card = event.target.closest('.wf-canvas .wf-item');
      if (!card || event.ctrlKey || event.metaKey || event.altKey) { return; }
      var item = $('a[data-node]', card);
      if (key === 'l') {
        // The start element has no node link: its links have no source.
        startLinking(item ? item.getAttribute('data-node') : '');
        event.preventDefault();
      }
    });
    // The same keys on the title of the selected panel, where Enter on a card
    // leaves the focus.
    form.addEventListener('keydown', function (event) {
      var group = chosen();
      if (!group || !event.target.matches('.wf-panel h2') || !group.contains(event.target)) { return; }
      if (event.ctrlKey || event.metaKey || event.altKey) { return; }
      var node = selectedNode();
      if (event.key.toLowerCase() === 'l' && node !== null) {
        event.preventDefault();
        // Back on the picture, to go on to the other node.
        focusItem(group);
        startLinking(node);
      } else if (event.key === 'Delete') {
        event.preventDefault();
        focusItem(group);
        remove();
      }
    });
    form.addEventListener('keydown', function (event) {
      if (event.key !== 'Delete' && event.key !== 'Backspace') { return; }
      var link = event.target.closest('.wf-canvas a');
      if (!link) { return; }
      event.preventDefault();
      selectItem(link);
      remove();
    });

    canvas.onMoved(function () {
      record();
      noteUnsaved();
      paint();
    });
    // Back from the tab where an agent or a webhook was added: offer it.
    window.addEventListener('focus', function () {
      if ($('[data-wf-missing]', form)) { send('check'); }
    });
    record();
    paint();
  }

  // ---- a task's Changes tab ----

  // Without script each file folds on its own and the file links jump; the
  // script adds folding every file at once and opens a folded file (or the
  // file of a line) that a link or the address jumps to.
  function showDiffTools(root) {
    $$('.diff-tools', root).forEach(function (tools) { tools.hidden = false; });
  }

  document.addEventListener('click', function (event) {
    var button = event.target.closest('[data-diff]');
    if (!button) { return; }
    var open = button.dataset.diff === 'expand';
    $$('.diff-file').forEach(function (file) { file.open = open; });
  });

  // ---- start ----

  // The stylesheet puts away what only the script can bring back.
  document.documentElement.classList.add('js');
  // On a narrow window the tab of this page may start outside the strip.
  $$('.settings-tabs [aria-current="page"], .settings-tabs [aria-selected="true"]').forEach(function (tab) {
    var strip = tab.parentElement;
    strip.scrollLeft = tab.offsetLeft - strip.offsetLeft - (strip.clientWidth - tab.offsetWidth) / 2;
  });
  startSparkles();
  startNorthernLights();
  startAppearance();
  startMcpSetup();
  showSaved();
  openTargetSection();
  window.addEventListener('hashchange', openTargetSection);
  startDependencies();
  startWorkflowEditor();
  startWorkflowSetup();
  colorize(document);
  localizeTimes(document);
  $$('[data-field]').forEach(remember);
  startProjects();
  startListPage();
  // A form the server refused comes back open, with its message.
  $$('dialog[data-open-on-load]:not([data-sections])').forEach(function (dialog) { dialog.showModal(); });
  startProjectSettings();
  // That of a card is started with its window.
  if (!$('#card-panel #run-output')) { initOutput($('#run-output')); }
  if ($('#card-panel')) { pollRun(); }
  startDashboard();
  startBoardLayout();
  startMentions();
  startProjectNavigation();
  startCommandSearch();
  startAgentForm();
  connect();
  startThings();
  startWindows();
}());
