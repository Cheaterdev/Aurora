/* Aurora page script. No framework: plain DOM, fetch against the JSON API,
   re-fetched HTML fragments for the board and the activity list, and one
   EventSource for live updates. Everything is event-delegated on `document`,
   so swapping a fragment needs no re-wiring. */
(function () {
  'use strict';

  var body = document.body;
  var page = body.dataset.page;
  var project = body.dataset.project || '';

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

  function goSignIn() {
    location.href = '/sign-in?next=' + encodeURIComponent(location.pathname + location.search);
  }

  function api(method, path, payload) {
    var options = { method: method, credentials: 'same-origin', headers: { 'X-Requested-With': 'aurora' } };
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

  // ---- the card side panel ----

  // A card opened from the board is shown in a dialog filled with the content
  // of its own page. `panelCard` names that card while the dialog is open.
  var panelCard = null;
  var panelLoad = 0;

  // The card the issue actions are about: the page's own, or the panel's.
  function cardNumber() {
    if (page === 'issue') { return body.dataset.issueNumber; }
    return panelCard ? panelCard.number : null;
  }

  function cardShown() { return cardNumber() !== null; }

  // After a change that redraws the whole card.
  function reloadCard() {
    if (page !== 'issue' && $('#card-panel')) {
      if (panelCard) { loadPanel(panelCard); }
      return;
    }
    location.reload();
  }

  function stopPanelOutput() {
    var output = $('#card-panel-body #issue-output');
    if (output && output.outputState) { outputStop(output.outputState); }
  }

  // Puts the card of a whole card page into the panel; false when the text is
  // not such a page (signed out, gone, a server error).
  function showCard(card, html) {
    var holder = $('#card-panel-body');
    var doc = new DOMParser().parseFromString(html, 'text/html');
    var article = doc.querySelector('article.issue');
    if (!article || doc.body.dataset.issueNumber !== card.number) { return false; }
    var scroll = card.loaded ? holder.scrollTop : 0;
    var focused = holder.contains(document.activeElement) ? document.activeElement.id : '';
    stopPanelOutput();
    var fresh = document.importNode(article, true);
    holder.textContent = '';
    holder.appendChild(fresh);
    card.id = doc.body.dataset.issueId;
    card.loaded = true;
    colorize(fresh);
    localizeTimes(fresh);
    $$('[data-field]', fresh).forEach(remember);
    holder.scrollTop = scroll;
    // The redraw may have taken the focused control with it.
    var target = (focused && document.getElementById(focused)) ||
      (!$('#card-panel').contains(document.activeElement) && holder);
    if (target) { target.focus({ preventScroll: true }); }
    syncIssueOutput();
    return true;
  }

  function loadPanel(card) {
    var ticket = ++panelLoad;
    card.loading = true;
    card.missed = false;
    return fetchFragment(card.href).then(function (html) {
      if (ticket !== panelLoad || panelCard !== card) { return; }
      card.loading = false;
      if (!html || !showCard(card, html)) {
        // The full page says what is wrong.
        location.href = card.href;
        return;
      }
      // Something changed while the page was on its way.
      if (card.missed) { refreshRuns(); refreshActivity(); scheduleCommentsRefresh(); }
    });
  }

  function openPanel(number, href) {
    var panel = $('#card-panel');
    panelCard = { number: number, href: href, id: null, loaded: false, loading: false, missed: false };
    commentsWanted = false;
    $('#card-panel-body').textContent = 'Loading…';
    $('#card-panel-full').href = href;
    panel.setAttribute('aria-label', 'Card ' + project + '-' + number);
    // A modal dialog covers the rest of the page, messages included.
    panel.appendChild($('#toasts'));
    panel.showModal();
    $('[data-action="close-panel"]', panel).focus();
    loadPanel(panelCard);
  }

  function openNewCard(number) {
    var panel = $('#card-panel');
    // The person may have opened a card or the search while the board loaded.
    if (!panel || typeof panel.showModal !== 'function' || panelCard || commandOpen()) { return; }
    openPanel(String(number), '/p/' + encodeURIComponent(project) + '/' + number);
  }

  // Typed text that closing would throw away. A field with `data-field` saves
  // itself, so it is not one.
  function panelDraft() {
    return $$('#card-panel-body textarea:not([data-field])').some(function (area) {
      var form = area.closest('form');
      return !(form && form.hidden) && area.value !== area.defaultValue;
    });
  }

  function closePanel() {
    var panel = $('#card-panel');
    if (!panel || !panel.open) { return; }
    // A field saves when it loses the focus.
    if (document.activeElement && panel.contains(document.activeElement)) { document.activeElement.blur(); }
    if (panelDraft() && !window.confirm('Close the card and discard what you typed?')) { return; }
    panel.close();
    // The `close` event only comes with a later frame: do not wait for it.
    panelClosed();
  }

  function panelClosed() {
    if (!panelCard) { return; }
    var number = panelCard.number;
    stopPanelOutput();
    panelCard = null;
    commentsWanted = false;
    // The card stays while the panel slides out, unless it is opened again.
    setTimeout(function () { if (!panelCard) { $('#card-panel-body').textContent = ''; } }, LEAVE_MS);
    body.appendChild($('#toasts'));
    // By number: a live update may have replaced the card that was clicked.
    var link = $('#board .card[data-number="' + number + '"] .card-link');
    if (link) { link.focus(); }
    refreshBoard(false);
  }

  function startPanel() {
    var panel = $('#card-panel');
    if (!panel || typeof panel.showModal !== 'function') { return; }
    var pressedOutside = false;
    document.addEventListener('click', function (event) {
      if (event.defaultPrevented || event.button !== 0 || event.ctrlKey || event.metaKey ||
          event.shiftKey || event.altKey) { return; }
      var link = event.target.closest && event.target.closest('#board .card-link');
      if (!link) { return; }
      event.preventDefault();
      openPanel(link.closest('.card').dataset.number, link.getAttribute('href'));
    });
    panel.addEventListener('pointerdown', function (event) { pressedOutside = event.target === panel; });
    // The dialog itself is hit only outside its content, on the dimmed page.
    panel.addEventListener('click', function (event) {
      if (event.target === panel && pressedOutside) { closePanel(); }
    });
    panel.addEventListener('cancel', function (event) {
      event.preventDefault();
      closePanel();
    });
    // For a closing the script did not ask for. A late event of an earlier one
    // finds the panel open again and must leave it alone.
    panel.addEventListener('close', function () { if (!panel.open) { panelClosed(); } });
    // Forms that post to the server would leave the board: send them from here
    // and show the card page the answer leads to.
    document.addEventListener('submit', function (event) {
      var form = event.target;
      if (event.defaultPrevented || !panelCard || !panel.contains(form) || form.method !== 'post') { return; }
      event.preventDefault();
      var card = panelCard;
      fetch(form.action, { method: 'POST', credentials: 'same-origin', body: new URLSearchParams(new FormData(form)) })
        .then(function (res) { return res.ok ? res.text() : Promise.reject(res.status); })
        .then(function (html) {
          if (panelCard === card && !showCard(card, html)) { loadPanel(card); }
        })
        .catch(function () {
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

  function refreshBoard(force) {
    var board = $('#board');
    if (!board) { return Promise.resolve(); }
    if (!force && (dragging || typingInBoard())) { refreshWanted = true; return Promise.resolve(); }
    refreshWanted = false;
    return fetchFragment('/p/' + encodeURIComponent(project) + '/board').then(function (html) {
      var current = $('#board');
      if (!html || !current) { return; }
      var fresh = parseFragment(html);
      if (!fresh) { return; }
      var left = current.scrollLeft;
      var active = document.activeElement;
      var focused = active && current.contains(active) && active.classList.contains('card-link')
        ? active.closest('.card').dataset.number : null;
      var tops = {};
      $$('.cards', current).forEach(function (list) { tops[list.dataset.columnId] = list.scrollTop; });
      var places = cardPlaces();
      current.replaceWith(fresh);
      fresh.scrollLeft = left;
      $$('.cards', fresh).forEach(function (list) { list.scrollTop = tops[list.dataset.columnId] || 0; });
      var link = focused && $('.card[data-number="' + focused + '"] .card-link', fresh);
      if (link) { link.focus({ preventScroll: true }); }
      colorize(fresh);
      tickElapsed();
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
    $$('#board .card').forEach(function (card) { places[card.dataset.number] = card.getBoundingClientRect(); });
    return places;
  }

  function settleCards() {
    $$('#board .flying').forEach(function (card) { card.classList.remove('flying'); });
    $$('#board .unclipped').forEach(function (list) { list.classList.remove('unclipped'); });
  }

  function slideCards(places) {
    if (window.matchMedia('(prefers-reduced-motion: reduce)').matches) { return; }
    var cards = $$('#board .card');
    // A slide still going would be measured as the card's place.
    cards.forEach(function (card) { if (card.slide) { card.slide.cancel(); card.slide = null; } });
    clearTimeout(moveTimer);
    settleCards();
    var moved = [];
    cards.forEach(function (card) {
      var was = places[card.dataset.number];
      if (!was || !card.animate) { return; }
      var is = card.getBoundingClientRect();
      var x = was.left - is.left;
      var y = was.top - is.top;
      // A pixel or so is the hover lift, not a move.
      if (Math.abs(x) < 2 && Math.abs(y) < 2) { return; }
      var list = card.parentNode;
      moved.push({ card: card, list: list, x: x, y: y, open: list.scrollHeight <= list.clientHeight });
    });
    moved.forEach(function (move) {
      // A list that does not scroll lets a card from another column be seen
      // on its way in.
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
    $$('#board .column').forEach(function (column) {
      var count = $('.count', column);
      if (count) { count.textContent = String($$('.card', column).length); }
    });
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
    var select = $('.move-select', card);
    if (select) { select.value = String(payload.column_id); }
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

  // The Move button a touch screen gets: it shows or hides the card's list.
  function toggleMove(button) {
    var card = button.closest('.card');
    var open = card.classList.toggle('moving');
    button.setAttribute('aria-expanded', String(open));
    var select = $('.move-select', card);
    // A list that keeps the focus stays in sight.
    if (open) { select.focus(); } else { select.blur(); }
  }

  // "Move to" select on every card: the way to move without dragging.
  document.addEventListener('change', function (event) {
    var select = event.target.closest && event.target.closest('.move-select');
    if (!select) { return; }
    var path = '/projects/' + encodeURIComponent(project) + '/issues/' + select.dataset.number + '/move';
    select.disabled = true;
    api('POST', path, { column_id: Number(select.value) })
      .catch(function (err) { toast(err.message, 'error'); })
      .then(function () { return refreshBoard(true); });
  });

  // ---- buttons and forms ----

  function showAddForm(button) {
    var form = $('.add-form', button.parentNode);
    if (!form) { return; }
    button.hidden = true;
    form.hidden = false;
    $('input[name="title"]', form).focus();
  }

  function hideAddForm(form) {
    form.hidden = true;
    var button = $('.add-btn', form.parentNode);
    if (button) { button.hidden = false; button.focus(); }
    message($('.field-msg', form), '');
  }

  document.addEventListener('click', function (event) {
    var button = event.target.closest && event.target.closest('[data-action]');
    if (!button) { return; }
    var action = button.dataset.action;
    if (action === 'show-add') {
      showAddForm(button);
    } else if (action === 'hide-add') {
      hideAddForm(button.closest('form'));
    } else if (action === 'show-move') {
      toggleMove(button);
    } else if (action === 'close-panel') {
      closePanel();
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
    } else if (action === 'save-area-map') {
      saveAreaMap(button);
    } else if (action === 'override-hold') {
      overrideHold(button);
    } else if (action === 'show-reply' || action === 'show-edit') {
      showCommentForm(button, action === 'show-reply' ? '.reply-form' : '.comment-edit');
    } else if (action === 'hide-comment-form') {
      hideCommentForm(button.closest('form'));
    } else if (action === 'delete-comment') {
      deleteComment(button);
    } else if (action === 'delete-initiative') {
      deleteInitiative(button);
    } else if (action === 'copy-key') {
      copyKey(button);
    } else if (action === 'copy-text') {
      copyText(button);
    } else if (action === 'enable-agent' || action === 'disable-agent') {
      agentAction(button, function () {
        return api('POST', agentPath() + '/' + (action === 'enable-agent' ? 'enable' : 'disable'));
      }, function () { location.reload(); });
    } else if (action === 'delete-agent') {
      if (!window.confirm('Delete this agent? Its user and keys stay; the registry entry goes.')) { return; }
      agentAction(button, function () { return api('DELETE', agentPath()); },
        function () { location.href = '/agents'; });
    } else if (action === 'new-key') {
      agentAction(button, function () {
        return api('POST', '/keys', { name: 'agent key', user_id: Number(button.dataset.userId) });
      }, function (made) {
        button.disabled = false;
        showKey(made.key);
      });
    } else if (action === 'revoke-key') {
      agentAction(button, function () { return api('DELETE', '/keys/' + button.dataset.keyId); },
        function () { location.reload(); });
    } else if (action === 'edit-document') {
      editDocument(true);
    } else if (action === 'cancel-edit') {
      editDocument(false);
    } else if (action === 'preview-document') {
      previewDocument(button);
    } else if (action === 'archive-document' || action === 'unarchive-document') {
      archiveDocument(button, action === 'archive-document' ? 'archive' : 'unarchive');
    } else if (action === 'remove-doc-link') {
      removeDocumentLink(button);
    } else if (action === 'restore-revision') {
      restoreRevision(button);
    } else if (action === 'edit-template') {
      editTemplate(button);
    } else if (action === 'delete-template') {
      if (!window.confirm('Delete this override? The agent falls back to the next template.')) { return; }
      agentAction(button, function () {
        return api('DELETE', agentPath() + '/templates/' + button.dataset.templateId);
      }, function () { location.reload(); });
    } else if (action === 'clear-template-form') {
      clearTemplateForm(button.closest('form'));
    } else if (action === 'insert-variable') {
      insertVariable(button.dataset.text);
    } else if (action === 'preview-prompt') {
      previewPrompt(button);
    } else if (action === 'reload-page') {
      location.reload();
    } else if (action === 'preview-run') {
      previewRun(button);
    } else if (action === 'cancel-run') {
      cancelRun(button);
    } else if (action === 'more-output') {
      var panel = button.closest('.run-output');
      if (panel && panel.outputState) { button.hidden = true; outputFetch(panel.outputState); }
    } else if (action === 'jump-output') {
      var output = button.closest('.run-output');
      if (output && output.outputState) {
        outputRole(output, 'follow').checked = true;
        outputToEnd(output.outputState);
        outputBox(output.outputState).focus({ preventScroll: true });
        button.hidden = true;
      }
    }
  });

  document.addEventListener('keydown', function (event) {
    if (event.key !== 'Escape') { return; }
    var form = event.target.closest && event.target.closest('.add-form');
    if (form) { hideAddForm(form); return; }
    var commentForm = event.target.closest && event.target.closest('.reply-form, .comment-edit');
    // Escape closes the reply or edit form first, not the panel around it.
    if (commentForm) { event.preventDefault(); hideCommentForm(commentForm); return; }
    if (event.target.closest && event.target.closest('#card-edit')) { event.preventDefault(); editCard(false); }
  });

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
    list.setAttribute('aria-label', 'People and agents to mention');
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
    var text = person.name + ', ' + (person.kind === 'agent' ? 'agent' : 'person');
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
      kind.textContent = item.kind === 'agent' ? 'agent' : 'person';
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

  function commandPages() {
    var list = $('#command-pages');
    if (list.firstChild) { return; }
    $$('.rail nav a').forEach(function (link) {
      var name = $('.rail-name', link).cloneNode(true);
      $$('.chip', name).forEach(function (chip) { chip.remove(); });
      var place = link.closest('.project-nav') && link.getAttribute('href') !== '/?list=1' ? project : '';
      list.appendChild(commandItem(link.getAttribute('href'),
        [['command-name', name.textContent.trim()], ['meta', place]]));
    });
    // Outside a project the sidebar has no way to the list of projects.
    if (!$('.rail .project-nav')) {
      list.appendChild(commandItem('/?list=1', [['command-name', 'All projects'], ['meta', '']]));
    }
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
      // The card panel is left to itself: leaving it could lose typed text.
      if (panelCard) { return; }
      event.preventDefault();
      if (commandOpen()) { closeCommand(); } else { openCommand(); }
    });
    // `/` opens it too, unless the person is typing somewhere.
    document.addEventListener('keydown', function (event) {
      if (event.key !== '/' || event.ctrlKey || event.metaKey || event.altKey) { return; }
      var target = event.target;
      if (target && (/^(INPUT|TEXTAREA|SELECT)$/.test(target.tagName) || target.isContentEditable)) { return; }
      if (!button || panelCard || commandOpen()) { return; }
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
    var buttons = $$('button', form);
    buttons.forEach(function (b) { b.disabled = true; });
    var out = $('.field-msg', form);
    message(out, '');
    return work().then(function () {
      buttons.forEach(function (b) { b.disabled = false; });
    }, function (err) {
      buttons.forEach(function (b) { b.disabled = false; });
      message(out, err.message, 'error');
    });
  }

  // ---- agents ----

  function agentPayload(form, creating) {
    var e = form.elements;
    var payload = {
      description: e.description.value.trim(),
      command: e.command.value.trim(),
      args: e.args.value.split(/\r?\n/).filter(function (line) { return line !== ''; }),
      instructions: e.instructions.value,
      role: e.role.value,
      max_concurrent: Number(e.max_concurrent.value),
      timeout_seconds: Number(e.timeout_seconds.value),
      on_assign: e.on_assign.checked,
      on_mention: e.on_mention.checked,
      projects: $$('input[name="project"]:checked', form).map(function (box) { return box.value; })
    };
    var seconds = e.max_run_seconds.value.trim();
    if (seconds !== '') { payload.max_run_seconds = Number(seconds); } else if (!creating) { payload.max_run_seconds = null; }
    var dollars = e.max_cost_usd.value.trim();
    if (dollars !== '') { payload.max_cost_micros = Math.round(Number(dollars) * 1e6); } else if (!creating) { payload.max_cost_micros = null; }
    ['model', 'work_dir'].forEach(function (name) {
      var text = e[name].value.trim();
      if (text !== '') { payload[name] = text; } else if (!creating) { payload[name] = null; }
    });
    return payload;
  }

  // ---- agents: the Claude Code settings ----

  var AGENT_FORMS = 'form[data-form="new-agent"], form[data-form="edit-agent"]';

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
    var block = $('[data-claude]', form);
    var session = e.claude_session.checked;
    return {
      command: e.command.value.trim(),
      model: e.model.value.trim() || null,
      edit_files: e.claude_edit.checked,
      aurora_tools: e.claude_aurora.checked,
      strict_mcp: e.claude_strict.checked,
      run_commands: e.claude_run.checked,
      patterns: lines(e.claude_patterns.value, true),
      folders: lines(e.claude_folders.value, true),
      // Ticking "keep one session" adds the working copy; one that was there stays.
      add_workdir: session || (block.dataset.workdir === 'true' && session === form.claudeSession),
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
    $('[data-claude]', form).hidden = !claude;
    $('[data-plain]', form).hidden = claude;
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
    var block = $('[data-claude]', form);
    form.claudeSession = form.elements.claude_session.checked;
    form.claudeInitial = block.dataset.stored ? claudeSnapshot(form) : null;
    form.claudeLine = $('#a-line', form).textContent;
  }

  function startAgentForm() {
    $$(AGENT_FORMS).forEach(function (form) {
      rememberClaude(form);
      ['input', 'change'].forEach(function (type) {
        form.addEventListener(type, function () { refreshClaude(form); });
      });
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
    navigator.clipboard.writeText(document.getElementById(button.dataset.copy).textContent)
      .then(function () { button.textContent = 'Copied'; }, failed);
  }

  function agentPath() { return '/agents/' + $('[data-agent-id]').dataset.agentId; }

  function agentAction(button, run, done) {
    button.disabled = true;
    run().then(done, function (err) {
      button.disabled = false;
      message($('#page-msg'), err.message, 'error');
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
    form.elements.body.focus();
    lastPromptField = form.elements.body;
  }

  function clearTemplateForm(form) {
    form.elements.body.value = '';
    form.elements.issue_type_id.value = '';
    message($('.field-msg', form), '');
  }

  function insertVariable(text) {
    var field = lastPromptField && document.contains(lastPromptField) ? lastPromptField : $('#t-body');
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
      message(out, 'Choose a project and an issue number.', 'error');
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
      message(out, 'Choose a project and an issue number.', 'error');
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

  function refreshRun() {
    return fetchFragment('/p/' + encodeURIComponent(project) + '/runs/' + body.dataset.runId + '/live').then(function (html) {
      var current = $('#run-live');
      if (!html || !current) { return; }
      var fresh = parseFragment(html);
      if (!fresh) { return; }
      current.replaceWith(fresh);
      localizeTimes(fresh);
    });
  }

  function refreshRuns() {
    var number = cardNumber();
    if (number === null) { return Promise.resolve(); }
    return fetchFragment('/p/' + encodeURIComponent(project) + '/' + number + '/runs').then(function (html) {
      var current = $('#runs');
      if (!html || !current || cardNumber() !== number) { return; }
      var fresh = parseFragment(html);
      if (!fresh) { return; }
      current.replaceWith(fresh);
      localizeTimes(fresh);
      syncIssueOutput();
    });
  }

  // No confirmation: the button is disabled at once and says what is going on.
  // The answer comes when the process tree is gone (at most a few seconds).
  function cancelRun(button) {
    if (button.disabled) { return; }
    var label = button.textContent;
    button.disabled = true;
    button.textContent = 'Canceling…';
    api('POST', '/runs/' + button.dataset.runId + '/cancel').then(function () {
      if (page === 'run') { refreshRun(); } else if (cardShown()) { refreshRuns(); } else if (page === 'agent') { location.reload(); }
    }, function (err) {
      button.disabled = false;
      button.textContent = label;
      // The run may have ended on its own meanwhile: show what is true now.
      if (err.status === 409) {
        if (page === 'run') { refreshRun(); } else if (cardShown()) { refreshRuns(); } else if (page === 'agent') { location.reload(); }
      }
      toast(err.message, 'error');
    });
  }

  // ---- output: the transcript of a run ----
  // Polling, no sockets: GET /runs/{id}/transcript?after=<next> every second
  // while the run is active (every 3 s once nothing new has come for a while),
  // until the answer says `done`. The answer holds the raw frames (`entries`)
  // and the same lines read as a session (`items`). Every piece of text goes in
  // with textContent; the one exception is the agent's markdown, which the
  // server renders with its safe renderer. The server-rendered tail inside the
  // panel is what shows without script; it is replaced here.

  var PAGE_BYTES = 262144;
  var MAX_RENDERED_CHARS = 1500000;
  var MAX_ITEMS = 1000;
  var LONG_CHARS = 4000;

  function outputRole(panel, name) { return $('[data-role="' + name + '"]', panel); }

  function atBottom(view) { return view.scrollTop + view.clientHeight >= view.scrollHeight - 8; }

  // The view the reader sees: the session or the raw output.
  function outputBox(st) {
    var raw = outputRole(st.panel, 'raw');
    return outputRole(st.panel, raw && raw.checked ? 'view' : 'session');
  }

  function outputToEnd(st) {
    var box = outputBox(st);
    box.scrollTop = box.scrollHeight;
  }

  function outputJump(st) {
    var follow = outputRole(st.panel, 'follow');
    var jump = outputRole(st.panel, 'jump');
    if (jump) { jump.hidden = !st.active || st.done || !follow || follow.checked; }
  }

  function make(tag, className, text) {
    var el = document.createElement(tag);
    if (className) { el.className = className; }
    if (text !== undefined) { el.textContent = text; }
    return el;
  }

  var SHOWN_LINES = 40;
  var SVG_NS = 'http://www.w3.org/2000/svg';
  var foldCount = 0;

  // Icons of the tool kinds: one stroke path each, drawn in currentColor.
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
    hook: 'M6 4v8a4 4 0 008 0V9M14 9l-2 2M14 9l2 2'
  };

  function icon(name) {
    var svg = document.createElementNS(SVG_NS, 'svg');
    svg.setAttribute('viewBox', '0 0 20 20');
    svg.setAttribute('class', 'session-icon');
    svg.setAttribute('aria-hidden', 'true');
    svg.setAttribute('focusable', 'false');
    var path = document.createElementNS(SVG_NS, 'path');
    path.setAttribute('d', ICONS[name] || ICONS.tool);
    svg.appendChild(path);
    return svg;
  }

  // The first lines of a text, or null when all of it fits.
  function clipLines(text, most) {
    var lines = text.split('\n');
    if (text.length <= LONG_CHARS && lines.length <= most) { return null; }
    var cut = lines.slice(0, most).join('\n');
    return cut.length > LONG_CHARS ? cut.slice(0, LONG_CHARS) : cut;
  }

  // A long text is cut, with a button that shows all of it.
  function longText(text, className, most) {
    var holder = document.createDocumentFragment();
    var cut = clipLines(text, most || SHOWN_LINES);
    var pre = make('pre', className || 'session-text', cut === null ? text : cut);
    holder.appendChild(pre);
    if (cut !== null) {
      var all = make('button', 'btn session-more', 'Show all (' + text.split('\n').length + ' lines)');
      all.type = 'button';
      all.setAttribute('data-variant', 'outline');
      all.onclick = function () {
        pre.textContent = text;
        pre.tabIndex = -1;
        pre.focus({ preventScroll: true });
        all.remove();
      };
      holder.appendChild(all);
    }
    return holder;
  }

  // A fold is a button that shows or hides its body; closed unless asked.
  function fold(className, open) {
    foldCount += 1;
    var root = make('div', 'session-fold ' + (className || ''));
    var button = make('button', 'btn session-fold-head');
    var body = make('div', 'session-fold-body');
    button.type = 'button';
    button.setAttribute('data-variant', 'ghost');
    body.id = 'session-fold-' + foldCount;
    button.setAttribute('aria-controls', body.id);
    var set = function (value) {
      button.setAttribute('aria-expanded', value ? 'true' : 'false');
      body.hidden = !value;
    };
    button.onclick = function () { set(body.hidden); };
    set(!!open);
    root.appendChild(button);
    root.appendChild(body);
    return { root: root, button: button, body: body, set: set };
  }

  function foldHead(f, glyph, label, detail) {
    f.button.textContent = '';
    f.button.appendChild(make('span', 'session-chevron'));
    if (glyph) { f.button.appendChild(icon(glyph)); }
    f.button.appendChild(make('span', 'session-label', label));
    if (detail) { f.button.appendChild(make('span', 'session-detail', detail)); }
  }

  function textFold(label, text, className, glyph) {
    var f = fold(className);
    foldHead(f, glyph, label);
    if (text) { f.body.appendChild(longText(text)); }
    return f.root;
  }

  function copyText(text) {
    if (navigator.clipboard && navigator.clipboard.writeText) { return navigator.clipboard.writeText(text); }
    return Promise.reject(new Error('no clipboard'));
  }

  // Each code block of the agent's text gets a copy button.
  function codeBlocks(body) {
    $$('pre', body).forEach(function (pre) {
      var wrap = make('div', 'session-code');
      var button = make('button', 'btn session-copy', 'Copy');
      button.type = 'button';
      button.setAttribute('data-variant', 'outline');
      button.setAttribute('data-size', 'sm');
      button.onclick = function () {
        copyText(pre.textContent).then(function () {
          button.textContent = 'Copied';
        }, function () {
          button.textContent = 'Not copied';
        }).then(function () {
          setTimeout(function () { button.textContent = 'Copy'; }, 1500);
        });
      };
      pre.parentNode.insertBefore(wrap, pre);
      wrap.appendChild(pre);
      wrap.appendChild(button);
    });
  }

  function listItem(kind) { return make('li', 'session-item session-' + kind); }

  // A message with the agent's text; markup from the server's markdown
  // renderer only, parsed inert.
  function agentItem(item) {
    var el = listItem('agent');
    if (typeof item.html !== 'string') {
      el.appendChild(longText(String(item.text)));
      return el;
    }
    var body = make('div', 'markdown');
    var parsed = new DOMParser().parseFromString(item.html, 'text/html');
    while (parsed.body.firstChild) { body.appendChild(document.adoptNode(parsed.body.firstChild)); }
    codeBlocks(body);
    el.appendChild(body);
    if (body.textContent.length > LONG_CHARS) {
      body.classList.add('session-clamped');
      var all = make('button', 'btn session-more', 'Show all');
      all.type = 'button';
      all.setAttribute('data-variant', 'outline');
      all.onclick = function () { body.classList.remove('session-clamped'); all.remove(); };
      el.appendChild(all);
    }
    return el;
  }

  function promptItem(item) {
    var el = listItem('prompt');
    el.appendChild(make('p', 'session-who', 'You'));
    el.appendChild(longText(item.text, 'session-text session-prose', 8));
    return el;
  }

  function thinkingItem(item) {
    var el = listItem('thinking');
    var f = fold('session-quiet');
    foldHead(f, 'thinking', 'Thinking');
    f.body.appendChild(longText(item.text || '(empty)', 'session-text session-prose'));
    el.appendChild(f.root);
    return el;
  }

  function line(kind, text, strong) {
    var el = listItem(kind);
    el.classList.add('session-line');
    if (strong) { el.appendChild(make('strong', '', strong)); }
    el.appendChild(document.createTextNode(text));
    return el;
  }

  // An edit as a small diff: removed lines, then added lines.
  function diffView(oldText, newText) {
    var pre = make('pre', 'session-diff');
    [[oldText, '-', 'session-del'], [newText, '+', 'session-add']].forEach(function (part) {
      if (!part[0]) { return; }
      part[0].split('\n').forEach(function (text) {
        pre.appendChild(make('span', part[2], part[1] + ' ' + text + '\n'));
      });
    });
    return pre;
  }

  function toolBody(item) {
    var body = document.createDocumentFragment();
    var label = function (text) { body.appendChild(make('p', 'session-sub', text)); };
    if (item.class === 'shell' && item.body) {
      label('Command');
      body.appendChild(longText(item.body, 'session-text session-command'));
    } else if (item.class === 'edit' && (item.old || item.new)) {
      label(item.target || 'Edit');
      body.appendChild(diffView(item.old, item.new));
    } else if (item.class === 'write' && item.body !== undefined) {
      label(item.target || 'File');
      body.appendChild(longText(item.body));
    } else if (item.fields && item.fields.length) {
      label('Input');
      body.appendChild(longText(pairs(item.fields)));
    }
    return body;
  }

  // Fields as lines of "Key: value"; the server never sends JSON text.
  function pairs(fields) {
    return fields.map(function (f) { return f.key + ': ' + f.value; }).join('\n');
  }

  function tableText(table) {
    var rows = [table.columns.join(' | ')].concat(table.rows.map(function (r) { return r.join(' | '); }));
    if (table.more) { rows.push('… ' + table.more + ' more'); }
    return rows.join('\n');
  }

  function toolItem(st, item) {
    var el = listItem('tool');
    var f = fold('session-card session-pending');
    foldHead(f, item.class || 'tool', item.name || 'Tool', item.target);
    f.body.appendChild(toolBody(item));
    el.appendChild(f.root);
    if (item.id) { st.tools.set(item.id, { el: el, fold: f }); }
    return el;
  }

  function resultBody(item) {
    var parts = [];
    if (item.summary) { parts.push(item.summary); }
    if (item.text) { parts.push(item.text); }
    if (item.fields && item.fields.length) { parts.push(pairs(item.fields)); }
    if (item.table) { parts.push(tableText(item.table)); }
    return parts.length ? longText(parts.join('\n\n'), 'session-text session-output')
      : make('p', 'session-empty', '(empty)');
  }

  // The result goes inside its call; an error is marked and opened.
  function attachResult(call, item) {
    var f = call.fold;
    f.root.classList.remove('session-pending');
    f.body.appendChild(make('p', 'session-sub', item.error ? 'Error' : 'Result'));
    f.body.appendChild(resultBody(item));
    if (item.error) {
      f.root.classList.add('session-error');
      f.set(true);
    }
  }

  function resultItem(item) {
    // A result whose call is no longer here stands on its own.
    var el = listItem('result');
    var f = fold('session-card' + (item.error ? ' session-error' : ''), item.error);
    foldHead(f, 'tool', item.error ? 'Error' : 'Result');
    f.body.appendChild(resultBody(item));
    el.appendChild(f.root);
    return el;
  }

  var TODO_WORDS = { completed: 'Done: ', in_progress: 'In progress: ', pending: 'To do: ' };

  // The task list is one element that is rewritten as the agent updates it.
  function todoFill(el, todos) {
    el.textContent = '';
    var done = todos.filter(function (t) { return t.status === 'completed'; }).length;
    var head = make('p', 'session-who', 'Tasks');
    head.appendChild(make('span', 'session-detail', done + ' of ' + todos.length + ' done'));
    el.appendChild(head);
    var list = make('ul', 'session-todo-list');
    todos.forEach(function (todo) {
      var row = make('li', 'session-todo session-todo-' + todo.status);
      row.appendChild(make('span', 'session-box'));
      row.appendChild(make('span', 'session-sr', TODO_WORDS[todo.status] || ''));
      row.appendChild(document.createTextNode(todo.text));
      list.appendChild(row);
    });
    el.appendChild(list);
  }

  function startItem(item) {
    var el = listItem('start');
    var parts = ['Session started'];
    if (item.model) { parts.push(item.model); }
    if (item.cwd) { parts.push(item.cwd); }
    el.appendChild(make('span', 'session-start-text', parts.join(' · ')));
    return el;
  }

  // Hooks that follow each other read as one group, one line when closed.
  function hookSummary(group) {
    var events = [];
    var running = 0;
    var failed = 0;
    group.hooks.forEach(function (row) {
      if (events.indexOf(row.event) < 0) { events.push(row.event); }
      if (!row.finished) { running += 1; }
      if (!row.ok) { failed += 1; }
    });
    var name = events.join(', ');
    var what = group.hooks.length === 1 ? 'Hook ' + name : group.hooks.length + ' hooks (' + name + ')';
    var state = running ? 'running' : (failed ? 'finished, ' + failed + ' failed' : 'finished');
    foldHead(group.fold, 'hook', what + ' ' + state);
    group.fold.root.classList.toggle('session-error', failed > 0 && !running);
    group.fold.root.classList.toggle('session-pending', running > 0);
  }

  function hookRow(row) {
    row.el.textContent = '';
    row.el.appendChild(make('p', 'session-sub', row.name + (row.finished ? '' : ' (running)')));
    if (row.output) { row.el.appendChild(longText(row.output)); }
  }

  function hookItem(st, item) {
    var box = outputRole(st.panel, 'session');
    var group = st.hookGroup;
    var tail = lastItem(st, box);
    if (!group || !tail || tail !== group.el) {
      var fresh = listItem('hooks');
      var f = fold('session-card session-quiet');
      fresh.appendChild(f.root);
      group = { el: fresh, fold: f, hooks: [], byId: new Map() };
      st.hookGroup = group;
      place(st, box, fresh);
    }
    var row = item.id ? group.byId.get(item.id) : null;
    if (!row) {
      row = { el: make('div', 'session-hook'), event: item.event, name: item.name || item.event };
      group.hooks.push(row);
      group.fold.body.appendChild(row.el);
      if (item.id) { group.byId.set(item.id, row); }
    }
    row.finished = item.finished;
    row.ok = item.ok;
    row.output = item.output;
    hookRow(row);
    hookSummary(group);
  }

  function finalItem(item) {
    var el = listItem('final');
    el.classList.add(item.ok ? 'session-ok' : 'session-error');
    el.appendChild(make('p', 'session-who', 'Finished: ' + item.outcome));
    var facts = make('dl', 'session-facts');
    item.facts.forEach(function (fact) {
      var pair = make('div');
      pair.appendChild(make('dt', '', fact[0]));
      pair.appendChild(make('dd', '', fact[1]));
      facts.appendChild(pair);
    });
    el.appendChild(facts);
    if (item.text) { el.appendChild(textFold('Final answer', item.text, 'session-quiet')); }
    return el;
  }

  function plainItem(item) {
    var el = listItem('plain');
    var text = item.stream === 'x' ? '— ' + item.text + ' —' : item.text;
    el.classList.add('session-stream-' + item.stream);
    el.appendChild(longText(text));
    return el;
  }

  // Nothing here is a whole line of JSON: an unknown kind is its type and text.
  function sessionItem(st, item) {
    switch (item.kind) {
      case 'agent': return agentItem(item);
      case 'prompt': return promptItem(item);
      case 'thinking': return thinkingItem(item);
      case 'tool': return toolItem(st, item);
      case 'result': return resultItem(item);
      case 'final': return finalItem(item);
      case 'start': return startItem(item);
      case 'denial': return line('denial', ' ' + item.tool + ' ' + item.target, 'Permission denied:');
      case 'limit':
        var limit = listItem('limit');
        limit.appendChild(make('p', 'session-who', 'Usage limit'));
        limit.appendChild(longText(item.text));
        return limit;
      case 'status':
      case 'other':
        return line('status', item.text ? ': ' + item.text : '', item.label);
      case 'record':
        var rec = listItem('plain');
        rec.appendChild(longText([item.fields && pairs(item.fields), item.table && tableText(item.table)]
          .filter(Boolean).join('\n\n')));
        return rec;
      case 'note': return null;
      default: return plainItem(item);
    }
  }

  function lastItem(st, box) {
    var last = box.lastElementChild;
    return last && last === st.working ? last.previousElementSibling : last;
  }

  // New items go before the "working" line, which stays the last.
  function place(st, box, el) { box.insertBefore(el, st.working || null); }

  function sessionWorking(st, on) {
    var box = outputRole(st.panel, 'session');
    if (on && !st.working) {
      st.working = make('li', 'session-working');
      st.working.appendChild(make('span', 'work-dot'));
      st.working.appendChild(make('span', 'session-label', 'Working'));
      box.appendChild(st.working);
    } else if (!on && st.working) {
      st.working.remove();
      st.working = null;
    }
  }

  // The run is over: calls still waiting for a result are not running.
  function sessionFinish(st) {
    sessionWorking(st, false);
    $$('.session-pending', outputRole(st.panel, 'session')).forEach(function (el) {
      el.classList.remove('session-pending');
    });
  }

  function sessionOne(st, box, item) {
    // The prompt comes with every answer that starts at the beginning.
    if (item.kind === 'prompt' && item.text && st.prompted === item.text) { return; }
    if (item.kind === 'prompt') { st.prompted = item.text; }
    if (item.kind === 'todos') {
      if (item.id) { st.skip.add(item.id); }
      if (!st.todo || !st.todo.isConnected) {
        st.todo = listItem('todos');
        place(st, box, st.todo);
      }
      todoFill(st.todo, item.todos);
      return;
    }
    if (item.kind === 'hook') { hookItem(st, item); return; }
    if (item.kind === 'result') {
      if (st.skip.has(item.id)) { return; }
      var call = st.tools.get(item.id);
      if (call && call.el.isConnected) {
        attachResult(call, item);
        st.tools.delete(item.id);
        return;
      }
    }
    var last = lastItem(st, box);
    // Lines of plain output read as one block.
    if (item.kind === 'plain' && item.stream !== 'x' && last &&
        last.classList.contains('session-stream-' + item.stream) &&
        !$('button', last) && last.textContent.length + item.text.length < LONG_CHARS) {
      $('pre', last).appendChild(document.createTextNode('\n' + item.text));
      return;
    }
    var el = sessionItem(st, item);
    if (el) { place(st, box, el); }
  }

  function sessionAppend(st, items) {
    var box = outputRole(st.panel, 'session');
    var follow = outputRole(st.panel, 'follow');
    var stick = st.active && !!(follow && follow.checked);
    items.forEach(function (item) { sessionOne(st, box, item); });
    sessionWorking(st, st.active && !st.done);
    while (box.children.length > MAX_ITEMS) {
      var height = box.scrollHeight;
      box.removeChild(box.firstElementChild);
      // A reader who scrolled up stays at the same place.
      if (!stick) { box.scrollTop -= height - box.scrollHeight; }
      st.trimmed = true;
    }
    if (st.done) { sessionFinish(st); }
    if (stick) { box.scrollTop = box.scrollHeight; }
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
    outputRole(st.panel, 'session').hidden = !hasText || box === view;
    if (label) { label.hidden = !hasText; }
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
      outputJump(st);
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
        outputRole(st.panel, 'session').textContent = '';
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
    if (panel.outputState) { outputStop(panel.outputState); }
    var view = outputRole(panel, 'view');
    var st = {
      panel: panel, runId: runId, active: active, next: 0, chars: 0, idle: 0, started: false,
      loading: false, stopped: false, done: false, trimmed: false, lastNewline: true, timer: null,
      tools: new Map(), skip: new Set(), hookGroup: null, working: null, todo: null, prompted: null
    };
    var session = outputRole(panel, 'session');
    var raw = outputRole(panel, 'raw');
    session.textContent = '';
    session.hidden = true;
    outputRole(panel, 'jump').hidden = true;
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
    [view, session].forEach(function (box) {
      box.onscroll = function () {
        // A hidden box reports a position that means nothing.
        if (follow && !box.hidden) { follow.checked = atBottom(box); outputJump(st); }
      };
    });
    if (follow) {
      follow.onchange = function () {
        if (follow.checked) { outputToEnd(st); }
        outputJump(st);
      };
    }
    raw.onchange = function () {
      var stick = st.active && follow && follow.checked;
      outputShow(st, true);
      if (stick) { outputToEnd(st); }
    };
    outputState(st, 'Loading…');
    outputFetch(st);
  }

  function initOutput() {
    var panel = $('#run-output');
    if (!panel || !panel.dataset.runId) { return; }
    startOutput(panel, Number(panel.dataset.runId), panel.dataset.active === 'true');
  }

  // The issue page follows the newest active run of the issue.
  function syncIssueOutput() {
    var panel = $('#issue-output');
    var runs = $('#runs');
    if (!panel || !runs || !runs.dataset.liveRun) { return; }
    var wanted = Number(runs.dataset.liveRun);
    if (panel.outputState && panel.outputState.runId === wanted) { return; }
    startOutput(panel, wanted, true);
  }

  var formHandlers = {
    'start-run': function (form) {
      var area = form.elements.message;
      var payload = { issue: form.elements.project.value + '-' + Number(form.elements.number.value) };
      if (area.value.trim() !== '' && area.value !== area.dataset.rendered) { payload.message = area.value; }
      return api('POST', agentPath() + '/runs', payload).then(function (made) {
        location.href = '/p/' + encodeURIComponent(made.project) + '/runs/' + made.id;
      });
    },
    'save-template': function (form) {
      var payload = { project: form.elements.project.value, body: form.elements.body.value };
      if (form.elements.issue_type_id.value) { payload.issue_type_id = Number(form.elements.issue_type_id.value); }
      return api('PUT', agentPath() + '/templates', payload).then(function () { location.reload(); });
    },
    'new-agent': function (form) {
      var payload = agentPayload(form, true);
      payload.name = form.elements.name.value.trim();
      payload.create_key = form.elements.create_key.checked;
      var session = isClaude(payload.command) && form.elements.claude_session.checked;
      var out = $('.field-msg', form);
      return agentArgs(form, payload).then(function () {
        return api('POST', '/agents', payload);
      }).then(function (made) {
        var agent = made.key ? made.agent : made;
        // The agent exists now: a failure here must not hide it or its key.
        var kept = session ? saveSession('/agents/' + agent.id, true).then(function () { return ''; },
          function (err) { return ' Keeping a session could not be set: ' + err.message; })
          : Promise.resolve('');
        return kept.then(function (problem) {
          if (!made.key && !problem) { location.href = '/agents/' + agent.id; return; }
          form.reset();
          refreshClaude(form);
          if (made.key) { showKey(made.key); }
          out.textContent = 'Created.' + problem + ' The agent is ';
          var link = document.createElement('a');
          link.href = '/agents/' + agent.id;
          link.textContent = agent.name;
          out.appendChild(link);
        });
      });
    },
    'edit-agent': function (form) {
      var payload = agentPayload(form, false);
      var claude = isClaude(payload.command);
      var session = form.elements.claude_session;
      var out = $('.field-msg', form);
      return agentArgs(form, payload).then(function () {
        return api('PATCH', agentPath(), payload);
      }).then(function () {
        if (claude && !session.disabled && session.checked !== form.claudeSession) {
          return saveSession(agentPath(), session.checked);
        }
      }).then(function () {
        var block = $('[data-claude]', form);
        if (claude && payload.args) {
          form.elements.args.value = payload.args.join('\n');
          block.dataset.workdir = String(claudeWanted(form).add_workdir);
        }
        if (claude) { block.dataset.stored = 'true'; } else { delete block.dataset.stored; }
        var shown = payload.args ? composeArgs(claudeWanted(form)) : Promise.resolve(null);
        return shown.then(function (made) {
          if (claude && made) { $('#a-line', form).textContent = made.command_line; }
          rememberClaude(form);
          message(out, 'Saved', 'saved');
        });
      });
    },
    'add-issue': function (form) {
      var payload = { title: form.elements.title.value.trim(), column_id: Number(form.dataset.columnId) };
      if (form.elements.type_id) { payload.type_id = Number(form.elements.type_id.value); }
      return api('POST', '/projects/' + encodeURIComponent(project) + '/issues', payload).then(function (made) {
        form.reset();
        hideAddForm(form);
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
    'new-type': function (form) {
      return api('POST', '/projects/' + encodeURIComponent(project) + '/issue-types',
        { name: form.elements.name.value.trim() }).then(function () { location.reload(); });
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
    'add-reply': function (form) {
      return postComment(form, { parent: Number(form.dataset.parentId) });
    },
    'edit-comment': function (form) {
      return api('PATCH', '/projects/' + encodeURIComponent(project) + '/comments/' + form.dataset.commentId,
        { body: form.elements.body.value }).then(function () { return refreshComments(true); });
    },
    'new-initiative': function (form) {
      var payload = { name: form.elements.name.value.trim() };
      if (form.elements.target_date.value) { payload.target_date = form.elements.target_date.value; }
      return api('POST', '/projects/' + encodeURIComponent(project) + '/initiatives', payload).then(function (made) {
        location.href = '/p/' + encodeURIComponent(project) + '/initiatives/' + made.id;
      });
    },
    'new-document': function (form) {
      var payload = { title: form.elements.title.value.trim() };
      if (form.elements.parent.value) { payload.parent = Number(form.elements.parent.value); }
      return api('POST', '/projects/' + encodeURIComponent(project) + '/documents', payload).then(function (made) {
        location.href = documentsPath() + '/' + made.id;
      });
    },
    'save-document': function (form) {
      var doc = $('#doc');
      var payload = {
        title: form.elements.title.value.trim(),
        body: form.elements.body.value,
        base_revision: Number(doc.dataset.revision)
      };
      return api('PATCH', documentApi(body.dataset.documentId), payload).then(function () {
        location.reload();
      }, function (err) {
        if (err.status === 409) {
          var reload = $('#doc-reload');
          if (reload) { reload.hidden = false; }
          throw new Error('Someone else changed this document since you opened it. Your text is still here; copy it, then reload to see the latest version.');
        }
        throw err;
      });
    },
    'add-doc-link': function (form) {
      var payload = {};
      payload[form.elements.kind.value] = Number(form.elements.target.value);
      return api('POST', documentApi(body.dataset.documentId) + '/links', payload).then(function () {
        location.reload();
      });
    },
    'new-label': function (form) {
      return api('POST', '/projects/' + encodeURIComponent(project) + '/labels',
        { name: form.elements.name.value.trim(), color: form.elements.color.value }).then(function () { location.reload(); });
    },
    'pin-notes': function (form) {
      return api('PUT', '/projects/' + encodeURIComponent(project) + '/notes',
        { document_id: Number(form.elements.document.value) }).then(function () { location.reload(); });
    },
    'unpin-notes': function () {
      return api('DELETE', '/projects/' + encodeURIComponent(project) + '/notes').then(function () { location.reload(); });
    },
    'repo-settings': function (form) {
      var path = form.elements.repo_path.value.trim();
      var branch = form.elements.base_branch.value.trim();
      return api('PATCH', '/projects/' + encodeURIComponent(project), {
        repo_path: path === '' ? null : path,
        base_branch: branch === '' ? null : branch
      }).then(function (saved) {
        // The server keeps the repository's top-level folder.
        form.elements.repo_path.value = saved.repo_path || '';
        form.elements.base_branch.value = saved.base_branch || '';
        message($('.field-msg', form), 'Saved', 'saved');
      });
    }
  };

  document.addEventListener('submit', function (event) {
    var form = event.target.closest && event.target.closest('form[data-form]');
    if (!form || !formHandlers[form.dataset.form]) { return; }
    event.preventDefault();
    withBusy(form, function () { return formHandlers[form.dataset.form](form); });
  });

  document.addEventListener('input', function (event) {
    if (event.target.id === 'project-key') { event.target.value = event.target.value.toUpperCase(); }
  });

  // ---- issue page ----

  function issuePath() {
    return '/projects/' + encodeURIComponent(project) + '/issues/' + cardNumber();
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
    }
  }

  function initiativePath() {
    return '/projects/' + encodeURIComponent(project) + '/initiatives/' + body.dataset.initiativeId;
  }

  function request(holder) {
    var field = holder.dataset.field;
    var value = holder.value;
    if (page === 'initiative') {
      var patch = {};
      patch[field] = field === 'target_date' && value === '' ? null : value;
      return api('PATCH', initiativePath(), patch);
    }
    if (field === 'column') {
      return api('POST', issuePath() + '/move', { column_id: Number(value) });
    }
    var payload = {};
    if (field === 'title' || field === 'description') {
      payload[field] = value;
    } else if (field === 'type_id') {
      payload.type_id = Number(value);
    } else if (field === 'priority') {
      payload.priority = value === '' ? null : value;
    } else if (field === 'assignee_id' || field === 'parent' || field === 'initiative') {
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
    var target = on ? $('#f-title') : $('[data-action="edit-card"]', read);
    if (target) { target.focus(); }
  }

  function refreshCardText() {
    var number = cardNumber();
    if (number === null) { return; }
    fetchFragment('/p/' + encodeURIComponent(project) + '/' + number).then(function (html) {
      var current = $('#card-text');
      if (!html || !current || cardNumber() !== number) { return; }
      var fresh = new DOMParser().parseFromString(html, 'text/html').querySelector('#card-text');
      if (fresh) { current.replaceWith(document.importNode(fresh, true)); }
    });
  }

  function saveField(holder) {
    if (!holder || currentValue(holder) === holder.dataset.saved) { return; }
    var out = fieldMessage(holder);
    message(out, 'Saving…');
    request(holder).then(function () {
      remember(holder);
      var title = $('#initiative-title');
      if (page === 'initiative' && holder.dataset.field === 'name' && title) { title.textContent = holder.value.trim(); }
      message(out, 'Saved', 'saved');
      if (holder.closest('#card-edit')) { refreshCardText(); }
      setTimeout(function () { if (out && out.classList.contains('saved')) { message(out, ''); } }, 2500);
    }, function (err) {
      revert(holder);
      message(out, err.message, 'error');
      // The panel or the form may have been closed while the field was being saved.
      if (!document.contains(holder) || holder.closest('[hidden], dialog:not([open])')) { toast(err.message, 'error'); }
    });
  }

  document.addEventListener('change', function (event) {
    if (page !== 'initiative' && !cardShown()) { return; }
    var holder = event.target.closest && event.target.closest('[data-field]');
    if (holder) { saveField(holder); }
  });

  function issueAction(button, action) {
    button.disabled = true;
    api('POST', issuePath() + '/' + action).then(reloadCard, function (err) {
      button.disabled = false;
      message($('#page-msg'), err.message, 'error');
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

  // One name per line, "@name = path, path"; the server checks and normalises.
  function saveAreaMap(button) {
    var box = $('#f-area-map');
    if (!box) { return; }
    var areas = [];
    var lines = box.value.split('\n').map(function (line) { return line.trim(); })
      .filter(function (line) { return line !== ''; });
    for (var i = 0; i < lines.length; i++) {
      var at = lines[i].indexOf('=');
      if (at < 1) {
        message($('#area-map-msg'), 'Line ' + (i + 1) + ' needs a name, an equals sign and paths.', 'error');
        return;
      }
      areas.push({
        name: lines[i].slice(0, at).trim(),
        prefixes: lines[i].slice(at + 1).split(',').map(function (p) { return p.trim(); })
          .filter(function (p) { return p !== ''; })
      });
    }
    button.disabled = true;
    message($('#area-map-msg'), '');
    api('PUT', '/projects/' + encodeURIComponent(project) + '/areas', { areas: areas })
      .then(function () { location.reload(); }, function (err) {
        button.disabled = false;
        message($('#area-map-msg'), err.message, 'error');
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
    });
  }

  function scheduleCommentsRefresh() {
    clearTimeout(commentsTimer);
    commentsTimer = setTimeout(function () { refreshComments(false); }, 150);
  }

  document.addEventListener('focusout', function () {
    if (commentsWanted) { setTimeout(function () { if (commentsWanted) { refreshComments(false); } }, 50); }
  });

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
    if (!window.confirm('Delete this comment?')) { return; }
    var item = button.closest('.comment');
    button.disabled = true;
    api('DELETE', '/projects/' + encodeURIComponent(project) + '/comments/' + item.dataset.commentId)
      .then(function () { return refreshComments(true); }, function (err) {
        button.disabled = false;
        message($('#page-msg'), err.message, 'error');
      });
  }

  // ---- initiatives ----

  var initiativeTimer = null;

  function initiativesPath() { return '/p/' + encodeURIComponent(project) + '/initiatives'; }

  function deleteInitiative(button) {
    if (!window.confirm('Delete this initiative? Its issues stay, but leave the initiative.')) { return; }
    button.disabled = true;
    api('DELETE', initiativePath()).then(function () { location.href = initiativesPath(); }, function (err) {
      button.disabled = false;
      message($('#page-msg'), err.message, 'error');
    });
  }

  // The list or the progress section is swapped; the fields being edited are left alone.
  function refreshInitiative() {
    var onList = page === 'initiatives';
    var url = onList ? initiativesPath() + '/list' : initiativesPath() + '/' + body.dataset.initiativeId + '/progress';
    return fetchFragment(url).then(function (html) {
      var current = $(onList ? '#initiative-list' : '#initiative-progress');
      if (!html || !current) { return; }
      var fresh = parseFragment(html);
      if (fresh) { current.replaceWith(fresh); }
    });
  }

  function scheduleInitiativeRefresh() {
    clearTimeout(initiativeTimer);
    initiativeTimer = setTimeout(refreshInitiative, 150);
  }

  // ---- documents ----

  var documentTimer = null;

  function documentsPath() { return '/p/' + encodeURIComponent(project) + '/documents'; }

  function documentApi(id) { return '/projects/' + encodeURIComponent(project) + '/documents/' + id; }

  function editing() {
    var editor = $('#doc-editor');
    return !!(editor && !editor.hidden);
  }

  function editDocument(on) {
    var editor = $('#doc-editor');
    var view = $('#doc-body');
    if (!editor || !view) { return; }
    editor.hidden = !on;
    view.hidden = on;
    var preview = $('#doc-preview');
    if (preview) { preview.hidden = true; preview.textContent = ''; }
    if (on) {
      $('#doc-edit-body').focus();
    } else {
      editor.reset();
      message($('.field-msg', editor), '');
      if (documentWanted) { refreshDocument(); }
    }
  }

  function previewDocument(button) {
    var preview = $('#doc-preview');
    var area = $('#doc-edit-body');
    var out = $('.field-msg', button.closest('form'));
    if (!preview || !area) { return; }
    button.disabled = true;
    message(out, '');
    api('POST', '/projects/' + encodeURIComponent(project) + '/documents/preview', { body: area.value })
      .then(function (made) {
        // The server's renderer is the only producer of this markup; see markdown.rs.
        preview.innerHTML = made.html;
        preview.hidden = false;
        button.disabled = false;
      }, function (err) {
        button.disabled = false;
        message(out, err.message, 'error');
      });
  }

  function archiveDocument(button, action) {
    button.disabled = true;
    api('POST', documentApi(body.dataset.documentId) + '/' + action).then(function () { location.reload(); },
      function (err) {
        button.disabled = false;
        message($('#page-msg'), err.message, 'error');
      });
  }

  function removeDocumentLink(button) {
    var id = button.dataset.documentId || body.dataset.documentId;
    button.disabled = true;
    api('DELETE', documentApi(id) + '/links/' + button.dataset.linkId).then(
      function () { if (cardShown()) { reloadCard(); } else { location.reload(); } },
      function (err) {
        button.disabled = false;
        message($('#page-msg') || $('#links-msg'), err.message, 'error');
      });
  }

  function restoreRevision(button) {
    if (!window.confirm('Restore revision ' + button.dataset.revision + '? It becomes a new revision; nothing is lost.')) { return; }
    button.disabled = true;
    api('POST', documentApi(body.dataset.documentId) + '/restore',
      { revision: Number(button.dataset.revision), base_revision: Number(button.dataset.baseRevision) })
      .then(function () { location.href = documentsPath() + '/' + body.dataset.documentId; }, function (err) {
        button.disabled = false;
        message($('#page-msg'), err.status === 409
          ? 'The document changed since this page was opened. Reload and try again.' : err.message, 'error');
      });
  }

  var documentWanted = false;

  // The tree or the document is swapped; a document being edited is left alone.
  function refreshDocument() {
    var onList = page === 'documents';
    if (!onList && editing()) { documentWanted = true; return Promise.resolve(); }
    documentWanted = false;
    var url = onList ? documentsPath() + '/list' : documentsPath() + '/' + body.dataset.documentId + '/content';
    return fetchFragment(url).then(function (html) {
      var current = $(onList ? '#doc-tree' : '#doc');
      if (!html || !current) { return; }
      if (!onList && editing()) { documentWanted = true; return; }
      var fresh = parseFragment(html);
      if (!fresh) { return; }
      current.replaceWith(fresh);
      localizeTimes(fresh);
    });
  }

  function scheduleDocumentRefresh() {
    clearTimeout(documentTimer);
    documentTimer = setTimeout(refreshDocument, 150);
  }

  // ---- dashboard ----

  var dashboardTimer = null;

  function refreshDashboard() {
    return fetchFragment('/dashboard/live').then(function (html) {
      var current = $('#dashboard');
      if (!current || html === null) { return; }
      var fresh = parseFragment(html);
      if (!fresh) { return; }
      // Tiles and charts ease in when the page opens, not at every update.
      fresh.classList.add('refreshed');
      current.replaceWith(fresh);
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
      current.replaceWith(fresh);
      if (held) {
        var again = $$('a[href]', fresh).filter(function (a) { return a.getAttribute('href') === held; })[0];
        if (again) { again.focus({ preventScroll: true }); }
      }
      tickElapsed();
    });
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
    }
    if (page !== 'dashboard') { return; }
    // The stream tells about runs; the hour and day buckets and today's cost
    // also move with the clock, so the page re-reads now and then regardless.
    setInterval(function () { if (!document.hidden) { refreshDashboard(); } }, 30000);
    document.addEventListener('visibilitychange', function () { if (!document.hidden) { refreshDashboard(); } });
  }

  // ---- live updates ----

  var lastEvent = Number(body.dataset.lastEvent || 0);
  var source = null;

  // What an event changes on the card shown, on its page or in the panel.
  function onCardEvent(data) {
    // A panel still loading may get a page older than this event: look again.
    if (panelCard && panelCard.loading) { panelCard.missed = true; return; }
    var id = page === 'issue' ? body.dataset.issueId : panelCard.id;
    if (data.entity_kind === 'run') {
      refreshRuns();
    } else if (data.entity_kind === 'issue' && String(data.entity_id) === id) {
      refreshActivity();
      if (typeof data.kind === 'string' && data.kind.indexOf('comment.') === 0) { scheduleCommentsRefresh(); }
    }
  }

  function onEvent(event) {
    var data;
    try { data = JSON.parse(event.data); } catch (err) { return; }
    if (typeof data.id === 'number') { lastEvent = Math.max(lastEvent, data.id); }
    if (page === 'dashboard') {
      if (data.entity_kind === 'run') { scheduleDashboardRefresh(); }
    } else if (page === 'runs') {
      if (data.entity_kind === 'run') { scheduleRunListRefresh(); }
    } else if (page === 'board') {
      scheduleBoardRefresh();
      if (panelCard) { onCardEvent(data); }
    } else if (page === 'run') {
      if (data.entity_kind === 'run' && String(data.entity_id) === body.dataset.runId) { refreshRun(); }
    } else if (page === 'issue') {
      onCardEvent(data);
    } else if (page === 'initiatives') {
      if (data.entity_kind === 'initiative' || data.entity_kind === 'issue') { scheduleInitiativeRefresh(); }
    } else if (page === 'initiative') {
      if (data.entity_kind === 'initiative' && String(data.entity_id) === body.dataset.initiativeId) {
        if (data.kind === 'initiative.deleted') { location.href = initiativesPath(); return; }
        scheduleInitiativeRefresh();
      } else if (data.entity_kind === 'issue' || data.entity_kind === 'workflow') {
        // A workflow event can raise or take down a card's waiting marker.
        scheduleInitiativeRefresh();
      }
    } else if (page === 'documents') {
      if (data.entity_kind === 'document') { scheduleDocumentRefresh(); }
    } else if (page === 'document') {
      if (data.entity_kind === 'document' && String(data.entity_id) === body.dataset.documentId) {
        scheduleDocumentRefresh();
      }
    }
  }

  function connect() {
    var live = page === 'board' || page === 'issue' || page === 'run' || page === 'initiatives' || page === 'initiative' ||
      page === 'documents' || page === 'document' || page === 'dashboard' || page === 'runs';
    if (!window.EventSource || !live || (!project && page !== 'dashboard' && page !== 'runs')) { return; }
    var url = '/events/stream?after=' + lastEvent;
    if (project) { url += '&project=' + encodeURIComponent(project); }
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

  window.addEventListener('pagehide', function () { if (source) { source.close(); source = null; } });

  // ---- agent contexts: the instructions preview ----

  function startContextPreview() {
    var box = $('#ctx-instructions');
    var preview = $('#ctx-preview');
    if (page !== 'contexts' || !box || !preview) { return; }
    var count = $('#ctx-counter [data-count]');
    var name = $('#ctx-name');
    var timer = null;
    var latest = 0;
    function refresh() {
      var ticket = ++latest;
      var form = new URLSearchParams();
      form.set('name', name ? name.value : '');
      form.set('instructions', box.value);
      fetch(box.dataset.previewUrl, {
        method: 'POST',
        credentials: 'same-origin',
        headers: { 'X-Requested-With': 'aurora' },
        body: form
      }).then(function (res) { return res.ok ? res.text() : null; }).then(function (text) {
        if (text !== null && ticket === latest) { preview.textContent = text; }
      }, function () {});
    }
    function changed() {
      if (count) { count.textContent = String(Array.from(box.value).length); }
      clearTimeout(timer);
      timer = setTimeout(refresh, 250);
    }
    box.addEventListener('input', changed);
    if (name) { name.addEventListener('input', changed); }
  }

  // ---- server-rendered forms ----

  // These forms post and reload without the script. With it, a second submit
  // while the first is on its way does nothing and the button says so. A
  // button that carries a name (it is part of what is sent) is only marked,
  // because a disabled button would not be sent.
  document.addEventListener('submit', function (event) {
    var form = event.target;
    if (!form.hasAttribute || !form.hasAttribute('data-busy')) { return; }
    if (form.dataset.sending) { event.preventDefault(); return; }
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

  // ---- appearance: after a save ----

  var SAVED_MS = 1400;

  // The save reloads the page; its button says so for a moment.
  function showSaved() {
    var button = $('form[data-appearance] button[type="submit"]');
    if (!button || !$('.flash.saved')) { return; }
    button.textContent = 'Saved';
    setTimeout(function () { button.textContent = 'Save'; }, SAVED_MS);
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

  // ---- dependency graph ----

  // The drawing is server-made SVG at its natural size; zooming only changes
  // the width and height it is shown at. Without the script it just scrolls.
  function startGraph() {
    var view = $('[data-graph-view]');
    var svg = view && $('svg.depgraph', view);
    var scroll = view && $('.graph-scroll', view);
    if (!svg || !scroll) { return; }
    var natural = { w: Number(svg.dataset.width) || 1, h: Number(svg.dataset.height) || 1 };
    var scale = 1;

    function apply(next, anchorX, anchorY) {
      var before = scale;
      scale = Math.max(0.2, Math.min(3, next));
      svg.setAttribute('width', String(Math.round(natural.w * scale)));
      svg.setAttribute('height', String(Math.round(natural.h * scale)));
      if (anchorX !== undefined) {
        scroll.scrollLeft = (scroll.scrollLeft + anchorX) * (scale / before) - anchorX;
        scroll.scrollTop = (scroll.scrollTop + anchorY) * (scale / before) - anchorY;
      }
    }

    function fit() { apply(Math.min(1, scroll.clientWidth / natural.w)); scroll.scrollLeft = 0; }

    view.addEventListener('click', function (event) {
      var button = event.target.closest ? event.target.closest('[data-graph-zoom]') : null;
      if (!button) { return; }
      var how = button.dataset.graphZoom;
      var middle = [scroll.clientWidth / 2, scroll.clientHeight / 2];
      if (how === 'in') { apply(scale * 1.25, middle[0], middle[1]); }
      else if (how === 'out') { apply(scale / 1.25, middle[0], middle[1]); }
      else if (how === 'fit') { fit(); }
      else { apply(1); }
    });

    scroll.addEventListener('wheel', function (event) {
      if (!event.ctrlKey) { return; }
      event.preventDefault();
      var box = scroll.getBoundingClientRect();
      apply(scale * (event.deltaY < 0 ? 1.1 : 1 / 1.1), event.clientX - box.left, event.clientY - box.top);
    }, { passive: false });

    scroll.addEventListener('keydown', function (event) {
      if (event.target !== scroll) { return; }
      if (event.key === '+' || event.key === '=') { apply(scale * 1.25); event.preventDefault(); }
      else if (event.key === '-') { apply(scale / 1.25); event.preventDefault(); }
      else if (event.key === '0') { apply(1); event.preventDefault(); }
    });

    // A narrow screen starts with the whole width in view.
    if (scroll.clientWidth && natural.w > scroll.clientWidth && scroll.clientWidth < 700) { fit(); }
  }

  // ---- workflow canvas ----

  // The server draws the cards and arrows; here they are placed, routed, panned
  // and zoomed. The view box and moved positions outlive the redraw that
  // follows every change of the draft.
  var CARD_W = 200;
  var CARD_H = 72;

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
    var view = null;
    var moves = 0;
    var drag = null;
    var dropped = false;
    function svg() { return $('.wf-canvas svg', form); }
    function cards() { return $$('.wf-canvas .wf-item', form); }
    function at(card) { return [Number(card.dataset.x), Number(card.dataset.y)]; }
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
      // Labels keep off the cards and off each other.
      var taken = cards().map(function (card) {
        var p = at(card);
        return { x: p[0], y: p[1], w: CARD_W, h: CARD_H };
      });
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
        label = placeLabel(size, curve ? curveSpots(curve, size) : [label], taken);
        text.setAttribute('x', label[0]);
        text.setAttribute('y', label[1]);
        $$('tspan[dy]', text).forEach(function (line) { line.setAttribute('x', label[0]); });
        lead(link, label, size, trail);
      });
    }

    function show() {
      var drawing = svg();
      if (drawing && view) { drawing.setAttribute('viewBox', [view.x, view.y, view.w, view.h].join(' ')); }
    }
    function fit() {
      var drawing = svg();
      if (!drawing || !drawing.clientWidth) { return; }
      var box = drawing.getBBox();
      var wide = box.width + 48;
      var tall = box.height + 48;
      var narrow = drawing.clientWidth < 600;
      drawing.style.height = '';
      var scale;
      if (narrow) {
        // Text stays readable and the page scrolls over the whole height; what
        // does not fit sideways is reached by panning.
        scale = Math.max(1, Math.min(wide / drawing.clientWidth, 1 / 0.75));
        drawing.style.height = Math.max(240, Math.ceil(tall / scale)) + 'px';
      } else {
        // Never closer than the natural size.
        scale = Math.max(1, wide / drawing.clientWidth, tall / drawing.clientHeight);
      }
      var w = drawing.clientWidth * scale;
      var h = drawing.clientHeight * scale;
      view = { x: box.x + box.width / 2 - w / 2, y: box.y + box.height / 2 - h / 2, w: w, h: h };
      show();
    }
    function point(event) {
      var p = svg().createSVGPoint();
      p.x = event.clientX;
      p.y = event.clientY;
      return p.matrixTransform(svg().getScreenCTM().inverse());
    }
    function zoom(factor, anchor) {
      if (!view) { return; }
      var w = Math.max(300, Math.min(20000, view.w / factor));
      var by = w / view.w;
      var p = anchor || { x: view.x + view.w / 2, y: view.y + view.h / 2 };
      view = { x: p.x - (p.x - view.x) * by, y: p.y - (p.y - view.y) * by, w: w, h: view.h * by };
      show();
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
          var p = at(card);
          return card !== mine && overlaps({ x: x, y: y, w: CARD_W, h: CARD_H }, { x: p[0], y: p[1], w: CARD_W, h: CARD_H });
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
      fit();
      moved();
    }

    function ready() {
      var drawing = svg();
      if (!drawing) { return; }
      drawing.parentNode.classList.add('live');
      drawing.removeAttribute('width');
      drawing.removeAttribute('height');
      route();
      if (view) { show(); } else { fit(); }
    }

    form.addEventListener('pointerdown', function (event) {
      dropped = false;
      var drawing = svg();
      if (event.button !== 0 || !drawing || !drawing.contains(event.target)) { return; }
      if (event.target.closest('[data-handle], a[data-link]')) { return; }
      var card = event.target.closest('.wf-item');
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
        view.x = drag.from[0] - dx * drag.scale;
        view.y = drag.from[1] - dy * drag.scale;
        show();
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
      var button = event.target.closest('[data-wf-do]');
      if (!button) { return; }
      var how = button.dataset.wfDo;
      if (how === 'in') { zoom(1.25); } else if (how === 'out') { zoom(0.8); } else if (how === 'fit') { fit(); } else if (how === 'arrange') { arrange(); }
    });
    form.addEventListener('wheel', function (event) {
      if (!event.ctrlKey || !event.target.closest('.wf-canvas svg')) { return; }
      event.preventDefault();
      zoom(event.deltaY < 0 ? 1.1 : 1 / 1.1, point(event));
    }, { passive: false });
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
      } else if (step && view) {
        view.x += step[0] * view.w / 10;
        view.y += step[1] * view.h / 10;
        show();
      } else if (event.key === '+' || event.key === '=') {
        zoom(1.25);
      } else if (event.key === '-') {
        zoom(0.8);
      } else if (event.key === '0') {
        fit();
      } else {
        return;
      }
      event.preventDefault();
    });

    ready();
    return {
      moves: function () { return moves; },
      onMoved: function (call) { moved = call; },
      place: place,
      point: point,
      centre: function () {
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
    function title(item) { return $('summary', item).textContent; }

    // ---- selection: the fields of the selected node or link are the side panel

    // The title and id of the selected group; null shows the workflow's own.
    var selected = null;
    // While linking: the node the link starts at ('' is any project event).
    var linking = null;
    function parts() { return $$('#wf-draft details.wf-group'); }
    function chosen() {
      return selected && parts().filter(function (g) { return title(g) === selected.title; })[0];
    }
    function itemOf(group) { return $('.wf-canvas a[href="#' + group.id + '"]', form); }
    function paint() {
      var group = chosen();
      if (!group) { selected = null; }
      parts().forEach(function (g) {
        g.hidden = g !== (group || parts()[0]);
        if (g === group) { g.open = true; }
      });
      $$('.wf-canvas a', form).forEach(function (a) {
        var on = !!group && a.getAttribute('href') === '#' + group.id;
        a.classList.toggle('wf-selected', on);
        if (on) { a.setAttribute('aria-current', 'true'); } else { a.removeAttribute('aria-current'); }
      });
      var node = !!group && group.id.indexOf('wf-node-') === 0;
      var link = !!group && group.id.indexOf('wf-link-') === 0;
      $('[data-wf-do="link"]', form).disabled = !node;
      $('[data-wf-do="delete"]', form).disabled = !(node || link);
      $('[data-wf-do="undo"]', form).disabled = pos <= 0;
      $('[data-wf-do="redo"]', form).disabled = pos >= past.length - 1;
      $('.wf-linking', form).textContent = linking === null ? '' :
        'Linking from ' + (linking || 'any project event') + ': choose the node it leads to. Escape cancels.';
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
      var hint = $('#wf-messages p.hint');
      if (hint && hint.textContent.indexOf('not saved') < 0 && hint.textContent.indexOf('is valid') >= 0) {
        hint.textContent += ' It is not saved yet.';
      }
    }

    function show(html, op, movesSent, restoring) {
      var doc = new DOMParser().parseFromString(html, 'text/html');
      var next = doc.getElementById('wf-draft');
      var now = $('#wf-draft');
      if (!next || !now) { return; }
      var refusal = $('.flash.error', doc);
      if (refusal) {
        // Nothing was taken over; keep what is typed and say why.
        $('#wf-messages').textContent = refusal.textContent;
        return;
      }
      var open = $$('details[open]', now);
      var focused = document.activeElement && now.contains(document.activeElement) ? document.activeElement.id : '';
      var onCanvas = !!document.activeElement.closest('.wf-canvas, .wf-view');
      var fresh = document.importNode(next, true);
      var groups = $$('details', fresh);
      // By title, as moving and deleting renumber; by id after a renaming.
      open.forEach(function (was) {
        var item = groups.filter(function (g) { return title(g) === title(was); })[0] ||
          (op === 'check' && groups.filter(function (g) { return g.id === was.id; })[0]);
        if (item) { item.open = true; }
      });
      var kept = canvas.moves() === movesSent ? null : $('input[name="layout"]', now).value;
      // A renaming keeps the id and changes the title.
      var was = selected && op === 'check' && !restoring ? selected.id : '';
      now.replaceWith(fresh);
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
      // What a new node or link will be is not part of the draft yet.
      if (!event.target.closest('[data-wf-tools]')) { send('check'); }
    });
    form.addEventListener('input', function () { latest++; });
    form.addEventListener('submit', function (event) {
      var op = event.submitter && event.submitter.value;
      if (!op || op === 'save') { return; }
      event.preventDefault();
      if (op.indexOf('delete-') === 0) {
        var what = title(event.submitter.closest('details'));
        var also = op.indexOf('delete-node') === 0 ? ' and its links' : '';
        if (!window.confirm('Delete ' + what + also + '? Undo brings it back until you leave the page.')) { return; }
        selected = null;
      }
      send(op);
    });
    form.addEventListener('keydown', function (event) {
      if (event.key !== 'Enter' || !event.target.matches('[data-wf-tools] input')) { return; }
      event.preventDefault();
      $('button', event.target.closest('fieldset')).click();
    });

    // Dragging from a node's handle to another node draws a link.
    var dragged = '';
    function nodeAt(event) {
      // By place: a touch keeps its first target until it is lifted.
      var under = document.elementFromPoint(event.clientX, event.clientY);
      var link = under && under.closest('.wf-canvas a[data-node]');
      return link ? link.getAttribute('data-node') : '';
    }
    form.addEventListener('dragstart', function (event) {
      if (event.target.closest && event.target.closest('.wf-canvas')) { event.preventDefault(); }
    });
    form.addEventListener('pointerdown', function (event) {
      pressed = true;
      var handle = event.button === 0 && event.target.closest && event.target.closest('[data-handle]');
      dragged = handle ? handle.getAttribute('data-handle') : '';
    });
    function release(event) {
      var from = dragged;
      var to = event.type === 'pointerup' ? nodeAt(event) : '';
      dragged = '';
      if (!pressed) { return; }
      pressed = false;
      if (from && to && from !== to) {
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
        select(links[links.length - 1]);
        focusItem(chosen());
      });
    }
    function addNode(agent, centre) {
      var had = $$('.wf-canvas a[data-node]', form).map(function (a) { return a.getAttribute('data-node'); });
      send('add-node', { 'new.agent': agent, 'new.node': '' }, function () {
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
      var add = event.target.closest('[data-wf-add]');
      if (add) { addNode(add.getAttribute('data-wf-add'), canvas.centre()); return; }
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
      if (linking !== null && node !== null) { addLink(linking, node); return; }
      selectItem(link);
      var narrow = form.clientWidth < 700;
      // From the keyboard the fields take the focus; Escape gives it back.
      if (event.detail === 0 && chosen()) { $('summary', chosen()).focus(); }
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
    // The same keys on the title of the selected fields, where Enter on a card
    // leaves the focus.
    form.addEventListener('keydown', function (event) {
      var group = chosen();
      if (!group || !event.target.matches('summary') || event.target.parentNode !== group) { return; }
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
    record();
    paint();
  }

  // ---- start ----

  // The stylesheet puts away what only the script can bring back.
  document.documentElement.classList.add('js');
  startAppearance();
  showSaved();
  startGraph();
  startWorkflowEditor();
  startContextPreview();
  colorize(document);
  localizeTimes(document);
  $$('[data-field]').forEach(remember);
  initOutput();
  syncIssueOutput();
  startDashboard();
  startPanel();
  startMentions();
  startCommandSearch();
  startAgentForm();
  connect();
}());
