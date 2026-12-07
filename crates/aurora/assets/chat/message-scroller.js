/*
 * Message scroller: a port to plain JavaScript of the scroll behaviour in
 * shadcn/ui's @shadcn/react "message-scroller"
 * (https://github.com/shadcn-ui/ui, packages/react/src/message-scroller:
 * geometry.ts, use-message-scroller-controller.ts,
 * use-message-scroller-commands.ts, use-message-scroller-refs.ts, stores.ts,
 * components.tsx, types.ts).
 *
 * MIT License, Copyright (c) 2023 shadcn. The licence text is in LICENSE.md
 * next to this file and applies to this file.
 *
 * The rules, states and names are the package's: the modes `following-bottom`,
 * `free-scrolling`, `anchored-to-message` and `settling-jump`; the options
 * `autoScroll`, `defaultScrollPosition`, `scrollEdgeThreshold`,
 * `scrollPreviousItemPeek` and `scrollMargin`; the commands `scrollToEnd`,
 * `scrollToStart` and `scrollToMessage`; the attributes `data-message-id`,
 * `data-scroll-anchor`, `data-scrollable`, `data-autoscrolling`,
 * `data-pending-scroll` and `data-active`. The person's message is the scroll
 * anchor: a new one settles near the top with the previous turn peeking above
 * it, the reply streams in under it, and the view follows the live edge only
 * while the reader is there.
 *
 * Changes from the package: no React (a closure holds the state the refs held),
 * state is published to plain callbacks instead of external stores, rows that
 * are marked `data-message-scroller-transient` (the "working" line) count for
 * the height but not as turns, and the stylesheet is the site's own.
 */
(function (global) {
  'use strict';

  var DEFAULT_SCROLL_EDGE_THRESHOLD = 8;
  var DEFAULT_SCROLL_PREVIOUS_ITEM_PEEK = 64;
  var DEFAULT_SCROLL_MARGIN = 0;
  var SCROLL_POSITION_EPSILON = 0.5;
  var AUTOSCROLLING_CLEAR_DELAY = 180;
  var USER_SCROLL_KEYS = ['ArrowDown', 'ArrowUp', 'End', 'Home', 'PageDown', 'PageUp', ' '];

  function readCssPixel(value) {
    var number = parseFloat(value);
    return isFinite(number) ? number : 0;
  }

  function getBlockPadding(element) {
    var style = global.getComputedStyle(element);
    return {
      end: readCssPixel(style.paddingBlockEnd || style.paddingBottom),
      start: readCssPixel(style.paddingBlockStart || style.paddingTop)
    };
  }

  function getFlexGap(element) {
    if (!element) { return 0; }
    var style = global.getComputedStyle(element);
    return readCssPixel(style.rowGap === 'normal' ? style.gap : style.rowGap);
  }

  function getMaxScrollTop(viewport) {
    return Math.max(0, viewport.scrollHeight - viewport.clientHeight);
  }

  function reducedMotion() {
    return !!(global.matchMedia && global.matchMedia('(prefers-reduced-motion: reduce)').matches);
  }

  /*
   * options: root, viewport, content (required); autoScroll,
   * defaultScrollPosition ('start' | 'end' | 'last-anchor'),
   * scrollEdgeThreshold, scrollPreviousItemPeek, scrollMargin,
   * preserveScrollOnPrepend, onScrollable(state), onVisibility(state).
   */
  function create(options) {
    var root = options.root;
    var viewport = options.viewport;
    var content = options.content;
    var autoScroll = !!options.autoScroll;
    var defaultScrollPosition = options.defaultScrollPosition || 'end';
    var scrollEdgeThreshold = options.scrollEdgeThreshold === undefined ? DEFAULT_SCROLL_EDGE_THRESHOLD : options.scrollEdgeThreshold;
    var scrollPreviousItemPeek = options.scrollPreviousItemPeek === undefined ? DEFAULT_SCROLL_PREVIOUS_ITEM_PEEK : options.scrollPreviousItemPeek;
    var scrollMargin = options.scrollMargin === undefined ? DEFAULT_SCROLL_MARGIN : options.scrollMargin;
    var preserveScrollOnPrepend = options.preserveScrollOnPrepend !== false;

    // The spacer reserves room under an anchored turn so it can sit at the top.
    var spacer = document.createElement(content.tagName === 'OL' || content.tagName === 'UL' ? 'li' : 'div');
    spacer.setAttribute('aria-hidden', 'true');
    spacer.setAttribute('data-message-scroller-spacer', '');
    spacer.hidden = true;
    content.appendChild(spacer);

    var mode = autoScroll ? 'following-bottom' : 'free-scrolling';
    var autoscrolling = false;
    var autoscrollingTimeout = null;
    var defaultScrollPositionApplied = false;
    var itemCount = 0;
    var firstItem = null;
    var lastScrollTop = 0;
    var streamingTurn = null;
    var spacerHeight = 0;
    var spacerGap = getFlexGap(content);
    var pendingScrollToMessage = null;
    var prependRestore = null;
    var handledScrollAnchors = new WeakSet();
    var messageElements = new Map();
    var visibleMessageIds = new Set();
    var stateFrame = null;
    var visibilityFrame = null;
    var pendingFrame = null;
    var observer = null;
    var scrollable = { start: false, end: false };
    var visibilityState = { currentAnchorId: null, visibleMessageIds: [] };
    var scrollableListeners = [];
    var destroyed = false;

    // ---- geometry.ts ----

    function getMessageScrollerItems() {
      return Array.prototype.filter.call(content.children, function (child) {
        return child !== spacer && !child.hasAttribute('data-message-scroller-transient');
      });
    }

    function getContentBottom() {
      var padding = getBlockPadding(content);
      var viewportRect = viewport.getBoundingClientRect();
      var scrollTop = viewport.scrollTop;
      var contentBottom = padding.start + padding.end;
      Array.prototype.forEach.call(content.children, function (item) {
        if (item === spacer) { return; }
        var rect = item.getBoundingClientRect();
        contentBottom = Math.max(contentBottom, rect.bottom - viewportRect.top + scrollTop + padding.end);
      });
      return contentBottom;
    }

    function getMessageScrollerScrollable() {
      var contentBottom = getContentBottom();
      return {
        start: viewport.scrollTop > scrollEdgeThreshold,
        end: contentBottom - viewport.scrollTop - viewport.clientHeight > scrollEdgeThreshold
      };
    }

    function getMessageScrollerVisibilityState() {
      var viewportRect = viewport.getBoundingClientRect();
      // The reading line sits scrollPreviousItemPeek below scrollMargin: anchored
      // turns land there with the previous turn peeking above.
      var lineTop = viewportRect.top + scrollMargin + scrollPreviousItemPeek;
      var trackByLayout = typeof IntersectionObserver === 'undefined';
      var visible = [];
      var currentAnchorId = null;
      getMessageScrollerItems().forEach(function (item) {
        var messageId = item.dataset.messageId;
        if (!messageId) { return; }
        var isAnchor = item.dataset.scrollAnchor === 'true';
        var rect = isAnchor || trackByLayout ? item.getBoundingClientRect() : null;
        var isVisible = trackByLayout && rect
          ? rect.bottom > lineTop && rect.top < viewportRect.bottom
          : visibleMessageIds.has(messageId);
        if (isVisible) { visible.push(messageId); }
        if (isAnchor && rect && rect.top <= lineTop + SCROLL_POSITION_EPSILON) { currentAnchorId = messageId; }
      });
      return { currentAnchorId: currentAnchorId, visibleMessageIds: visible };
    }

    function getNewScrollAnchor(items, previousItemCount) {
      for (var index = previousItemCount; index < items.length; index++) {
        if (items[index].dataset.scrollAnchor === 'true') { return items[index]; }
      }
      return null;
    }

    function getUnanchoredScrollAnchor(items) {
      for (var index = 0; index < items.length; index++) {
        if (items[index].dataset.scrollAnchor === 'true' && !handledScrollAnchors.has(items[index])) { return items[index]; }
      }
      return null;
    }

    function hasMultipleNewScrollAnchors(items, previousItemCount) {
      var count = 0;
      for (var index = previousItemCount; index < items.length; index++) {
        if (items[index].dataset.scrollAnchor === 'true') {
          count += 1;
          if (count > 1) { return true; }
        }
      }
      return false;
    }

    function getLastScrollAnchor(items) {
      for (var index = items.length - 1; index >= 0; index--) {
        if (items[index].dataset.scrollAnchor === 'true') { return items[index]; }
      }
      return null;
    }

    function getFirstVisibleMessageItem() {
      var viewportRect = viewport.getBoundingClientRect();
      var items = getMessageScrollerItems();
      for (var index = 0; index < items.length; index++) {
        if (!items[index].dataset.messageId) { continue; }
        var rect = items[index].getBoundingClientRect();
        if (rect.bottom > viewportRect.top && rect.top < viewportRect.bottom) { return items[index]; }
      }
      return null;
    }

    function getElementTop(element) {
      return element.getBoundingClientRect().top - viewport.getBoundingClientRect().top + viewport.scrollTop;
    }

    function getElementViewportTop(element) {
      return element.getBoundingClientRect().top - viewport.getBoundingClientRect().top;
    }

    function getElementScrollTop(align, element, margin) {
      var elementTop = getElementTop(element);
      var elementHeight = element.getBoundingClientRect().height;
      var padding = getBlockPadding(content);
      if (align === 'center') {
        var insetHeight = Math.max(0, viewport.clientHeight - padding.start - padding.end);
        return elementTop - padding.start - (insetHeight - elementHeight) / 2 - margin;
      }
      if (align === 'end') {
        return elementTop - viewport.clientHeight + elementHeight + padding.end + margin;
      }
      if (align === 'nearest') {
        var elementBottom = elementTop + elementHeight;
        var viewportTop = viewport.scrollTop + padding.start;
        var viewportBottom = viewport.scrollTop + viewport.clientHeight - padding.end;
        if (elementTop >= viewportTop && elementBottom <= viewportBottom) { return viewport.scrollTop; }
        if (elementTop < viewportTop) { return elementTop - padding.start - margin; }
        return elementBottom - viewport.clientHeight + padding.end + margin;
      }
      return elementTop - padding.start - margin;
    }

    function getTailSpacerHeight(scrollTop) {
      return scrollTop + viewport.clientHeight - getContentBottom();
    }

    // ---- stores: published state ----

    function sameScrollable(a, b) { return a.start === b.start && a.end === b.end; }

    function setScrollable(next) {
      if (sameScrollable(scrollable, next)) { return; }
      scrollable = next;
      scrollableListeners.forEach(function (listener) { listener(scrollable); });
      if (options.onScrollable) { options.onScrollable(scrollable); }
    }

    function writeStateAttributes(state) {
      var names = [state.start && 'start', state.end && 'end'].filter(Boolean).join(' ');
      [root, viewport].forEach(function (element) {
        if (!element) { return; }
        if (names) { element.setAttribute('data-scrollable', names); } else { element.removeAttribute('data-scrollable'); }
        element.toggleAttribute('data-autoscrolling', autoscrolling);
      });
    }

    function setPendingScroll(pending) {
      [root, viewport].forEach(function (element) {
        if (!element) { return; }
        if (pending) { element.setAttribute('data-pending-scroll', ''); } else { element.removeAttribute('data-pending-scroll'); }
      });
    }

    function clearPendingDefaultScroll() { setPendingScroll(false); }

    function markDefaultScrollPositionApplied() {
      defaultScrollPositionApplied = true;
      clearPendingDefaultScroll();
    }

    // ---- controller: follow mode and commits ----

    // Owns the one follow-bottom transition: arm at the bottom, release on any
    // scroll away (including a scrollbar drag), suppressed during a programmatic
    // scroll so the auto-scroll animation cannot release itself.
    function reconcileFollowMode(state) {
      var scrollTop = viewport.scrollTop;
      // Growth of the content must not release follow-output; only a scrollbar
      // drag moves scrollTop up.
      var scrolledUp = scrollTop < lastScrollTop - SCROLL_POSITION_EPSILON;
      lastScrollTop = scrollTop;
      if (autoScroll && !state.end && spacerHeight === 0 && mode !== 'settling-jump' && mode !== 'anchored-to-message') {
        mode = 'following-bottom';
      } else if (mode === 'following-bottom' && state.end && scrolledUp && !autoscrolling) {
        mode = 'free-scrolling';
      }
    }

    function commitScrollState() {
      if (destroyed) { return; }
      var next = getMessageScrollerScrollable();
      reconcileFollowMode(next);
      // While following, the scroller is already closing any gap a chunk opened:
      // publishing it would strobe the scroll button once per chunk.
      var published = mode === 'following-bottom' ? { start: next.start, end: false } : next;
      writeStateAttributes(published);
      setScrollable(published);
    }

    function scheduleStateCommit() {
      if (stateFrame !== null) { return; }
      stateFrame = global.requestAnimationFrame(function () {
        stateFrame = null;
        commitScrollState();
      });
    }

    function scheduleVisibilitySync() {
      if (!options.onVisibility || visibilityFrame !== null) { return; }
      visibilityFrame = global.requestAnimationFrame(function () {
        visibilityFrame = null;
        if (destroyed) { return; }
        visibilityState = getMessageScrollerVisibilityState();
        options.onVisibility(visibilityState);
      });
    }

    // ---- commands ----

    function setAutoScrolling(value) {
      if (autoscrollingTimeout !== null) {
        global.clearTimeout(autoscrollingTimeout);
        autoscrollingTimeout = null;
      }
      if (autoscrolling !== value) {
        autoscrolling = value;
        commitScrollState();
      }
      if (value) {
        autoscrollingTimeout = global.setTimeout(function () {
          autoscrollingTimeout = null;
          autoscrolling = false;
          commitScrollState();
        }, AUTOSCROLLING_CLEAR_DELAY);
      }
    }

    // Writes the reserved height only; it does not move the viewport.
    function setTailSpacerHeight(height) {
      var nextHeight = Math.max(0, Math.ceil(height));
      if (spacerHeight === nextHeight) { return; }
      spacerHeight = nextHeight;
      spacer.hidden = nextHeight === 0;
      spacer.style.height = nextHeight + 'px';
      spacer.style.marginTop = nextHeight > 0 ? (-spacerGap) + 'px' : '';
    }

    function scrollToPosition(scrollTop, opts) {
      var behavior = (opts && opts.behavior) || 'auto';
      var autoscrollingNow = !!(opts && opts.autoscrolling);
      var nextScrollTop = Math.max(0, scrollTop);
      if (Math.abs(viewport.scrollTop - nextScrollTop) <= SCROLL_POSITION_EPSILON) {
        viewport.scrollTop = nextScrollTop;
        commitScrollState();
        return;
      }
      if (autoscrollingNow) { setAutoScrolling(true); }
      viewport.scrollTo({ top: nextScrollTop, behavior: reducedMotion() ? 'auto' : behavior });
      scheduleStateCommit();
    }

    function scrollToStart(opts) {
      setTailSpacerHeight(0);
      streamingTurn = null;
      mode = 'free-scrolling';
      scrollToPosition(0, { behavior: opts && opts.behavior });
      scheduleVisibilitySync();
      return true;
    }

    function scrollToEnd(opts) {
      setTailSpacerHeight(0);
      streamingTurn = null;
      mode = autoScroll ? 'following-bottom' : 'free-scrolling';
      scrollToPosition(getMaxScrollTop(viewport), { autoscrolling: true, behavior: opts && opts.behavior });
      scheduleVisibilitySync();
      return true;
    }

    // opts: { align, behavior, scrollMargin }; internal: { keepPreviousPeek }.
    function scrollToElement(element, opts, internal) {
      opts = opts || {};
      var keepPreviousPeek = !!(internal && internal.keepPreviousPeek);
      if (!content.contains(element)) { return false; }
      var margin = opts.scrollMargin === undefined ? scrollMargin : opts.scrollMargin;
      var scrollTop = getElementScrollTop(opts.align || 'start', element,
        keepPreviousPeek ? margin + scrollPreviousItemPeek : margin);
      setTailSpacerHeight(getTailSpacerHeight(scrollTop));
      // Seed the prepend anchor with the jump target so a prepend that lands
      // before this scroll settles still preserves the jumped-to row.
      prependRestore = { element: element, viewportTop: getElementViewportTop(element) };
      mode = keepPreviousPeek ? 'anchored-to-message' : 'settling-jump';
      streamingTurn = keepPreviousPeek ? element : null;
      scrollToPosition(scrollTop, { behavior: opts.behavior });
      scheduleVisibilitySync();
      return true;
    }

    function reanchorToAnchoredMessage() {
      var element = streamingTurn;
      if (!element || !element.isConnected || mode !== 'anchored-to-message') { return false; }
      // Re-run the placement so the tail spacer follows the new content height.
      return scrollToElement(element, { align: 'start' }, { keepPreviousPeek: true });
    }

    // The target row may not be there yet (a transcript loading): the request is
    // kept and flushed when its row is registered or on the next content change.
    function scrollToMessage(messageId, opts) {
      var element = messageElements.get(messageId);
      if (!element) {
        if (itemCount === 0) {
          pendingScrollToMessage = { messageId: messageId, options: opts };
          markDefaultScrollPositionApplied();
          return true;
        }
        return false;
      }
      markDefaultScrollPositionApplied();
      if (scrollToElement(element, opts)) {
        pendingScrollToMessage = null;
        return true;
      }
      pendingScrollToMessage = { messageId: messageId, options: opts };
      return true;
    }

    function flushPendingScrollToMessage() {
      var pending = pendingScrollToMessage;
      if (!pending) { return false; }
      var element = messageElements.get(pending.messageId);
      if (!element) { return false; }
      if (!scrollToElement(element, pending.options)) { return false; }
      pendingScrollToMessage = null;
      markDefaultScrollPositionApplied();
      return true;
    }

    // ---- controller: prepend, default position, content and size changes ----

    function restorePrependedAnchor() {
      var anchor = prependRestore;
      if (!anchor || !anchor.element.isConnected) { return false; }
      // Compared relative to the viewport: a no-op where native scroll anchoring
      // already handled the prepend.
      var delta = getElementViewportTop(anchor.element) - anchor.viewportTop;
      if (Math.abs(delta) <= SCROLL_POSITION_EPSILON) { return false; }
      viewport.scrollTop += delta;
      anchor.viewportTop = getElementViewportTop(anchor.element);
      scheduleStateCommit();
      scheduleVisibilitySync();
      return true;
    }

    function capturePrependAnchor() {
      var anchor = getFirstVisibleMessageItem();
      prependRestore = anchor ? { element: anchor, viewportTop: getElementViewportTop(anchor) } : null;
    }

    function schedulePendingScrollToMessageFlush() {
      if (pendingFrame !== null) { return; }
      pendingFrame = global.requestAnimationFrame(function () {
        pendingFrame = null;
        if (flushPendingScrollToMessage()) { capturePrependAnchor(); }
      });
    }

    function applyDefaultScrollPosition() {
      if (!defaultScrollPosition || defaultScrollPositionApplied || itemCount === 0) { return false; }
      var handled;
      if (defaultScrollPosition === 'last-anchor') {
        var anchor = getLastScrollAnchor(getMessageScrollerItems());
        if (!anchor) {
          handled = scrollToEnd({ behavior: 'auto' });
        } else {
          // A short last turn already fits below the anchor: open at the end.
          var fits = getContentBottom() - getElementTop(anchor) <= viewport.clientHeight;
          handled = fits ? scrollToEnd({ behavior: 'auto' })
            : scrollToElement(anchor, { align: 'start' }, { keepPreviousPeek: true });
        }
      } else {
        handled = defaultScrollPosition === 'end' ? scrollToEnd({ behavior: 'auto' }) : scrollToStart({ behavior: 'auto' });
      }
      if (!handled) { return false; }
      markDefaultScrollPositionApplied();
      return true;
    }

    function handleContentChange() {
      if (destroyed) { return; }
      var items = getMessageScrollerItems();
      var previousItemCount = itemCount;
      var previousFirstItem = firstItem;
      itemCount = items.length;
      firstItem = items[0] || null;

      // Branch order is load-bearing: first-content, prepended, appended, updated.
      (function reconcileScrollPosition() {
        if (flushPendingScrollToMessage()) { return; }
        if (previousItemCount === 0) {
          if (applyDefaultScrollPosition()) { return; }
          if (items.length > 0 && autoScroll && scrollToEnd({ behavior: 'auto' })) { return; }
          commitScrollState();
          scheduleVisibilitySync();
          return;
        }
        var previousFirstItemIndex = previousFirstItem ? items.indexOf(previousFirstItem) : -1;
        if (preserveScrollOnPrepend && previousFirstItemIndex > 0) {
          // Prepended rows are not new appends.
          restorePrependedAnchor();
          return;
        }
        var anchor;
        if (items.length > previousItemCount) {
          anchor = getNewScrollAnchor(items, previousItemCount);
          if (anchor) {
            // A batch of several anchored turns while following the end keeps
            // following instead of anchoring the first of them.
            if (autoScroll && mode === 'following-bottom' && hasMultipleNewScrollAnchors(items, previousItemCount)) {
              scrollToEnd({ behavior: 'auto' });
              return;
            }
            scrollToElement(anchor, { align: 'start' }, { keepPreviousPeek: true });
            handledScrollAnchors.add(anchor);
            return;
          }
        }
        if (items.length === previousItemCount) {
          anchor = getUnanchoredScrollAnchor(items);
          if (anchor) {
            scrollToElement(anchor, { align: 'start' }, { keepPreviousPeek: true });
            handledScrollAnchors.add(anchor);
            return;
          }
        }
        // Appends with no new anchor and content-only updates: keep following the
        // end if still there, otherwise just recommit state.
        if (mode === 'following-bottom' && autoScroll) {
          scrollToEnd({ behavior: 'auto' });
        } else {
          commitScrollState();
          scheduleVisibilitySync();
        }
      })();
      capturePrependAnchor();
    }

    // A manual scroll during an anchored streaming turn releases the anchor and
    // strands the reserved tail spacer. Drain it as the reply grows or as the
    // reader scrolls to the real bottom, and hand back to following once the
    // spacer reaches zero at the real bottom. Returns true on that hand-off.
    function drainReleasedSpacer() {
      if (!autoScroll || spacerHeight <= 0 || mode === 'following-bottom' ||
          mode === 'anchored-to-message' || mode === 'settling-jump' || autoscrolling) {
        return false;
      }
      var contentBottom = getContentBottom();
      var overlap = viewport.scrollTop + viewport.clientHeight - contentBottom;
      if (overlap <= 0) { return false; }
      // Recomputed from absolute geometry each event so the drain converges.
      var nextSpacerHeight = Math.max(0, contentBottom + spacerHeight - (viewport.scrollTop + viewport.clientHeight));
      if (nextSpacerHeight === 0) {
        scrollToEnd({ behavior: 'auto' });
        return true;
      }
      setTailSpacerHeight(nextSpacerHeight);
      return false;
    }

    function handleResize() {
      if (destroyed) { return; }
      if (mode === 'following-bottom' && autoScroll) {
        scrollToEnd({ behavior: 'auto' });
        return;
      }
      // Hold the anchored turn in place as content below it resizes.
      var previousSpacerHeight = spacerHeight;
      if (reanchorToAnchoredMessage()) {
        // Once the reply has consumed the tail spacer it fills the viewport and
        // the reader is at the live edge: hand off from the anchor to following.
        if (autoScroll && previousSpacerHeight > 0 && spacerHeight === 0) { scrollToEnd({ behavior: 'auto' }); }
        return;
      }
      if (drainReleasedSpacer()) { return; }
      scheduleStateCommit();
      scheduleVisibilitySync();
    }

    function observeVisibility() {
      if (!options.onVisibility) { return; }
      if (typeof IntersectionObserver === 'undefined') {
        scheduleVisibilitySync();
        return;
      }
      if (!observer) {
        observer = new IntersectionObserver(function (entries) {
          entries.forEach(function (entry) {
            var messageId = entry.target.dataset.messageId;
            if (!messageId) { return; }
            if (entry.isIntersecting) { visibleMessageIds.add(messageId); } else { visibleMessageIds.delete(messageId); }
          });
          scheduleVisibilitySync();
        }, {
          root: viewport,
          // The top edge shrinks to the anchoring line so a previous turn peeking
          // in the margin band is not reported as visible.
          rootMargin: (-(scrollMargin + scrollPreviousItemPeek)) + 'px 0px 0px 0px',
          threshold: [0, 0.01, 0.5, 1]
        });
      }
      messageElements.forEach(function (element) { observer.observe(element); });
      scheduleVisibilitySync();
    }

    function userScrollIntent() {
      if (mode === 'following-bottom' || mode === 'anchored-to-message' || mode === 'settling-jump') {
        // A deliberate gesture releases auto-follow, turn-anchoring and an
        // in-flight programmatic jump, so re-pinning never fights the reader.
        streamingTurn = null;
        mode = 'free-scrolling';
      }
    }

    function syncAfterScroll() {
      drainReleasedSpacer();
      commitScrollState();
      scheduleVisibilitySync();
      capturePrependAnchor();
    }

    // ---- items ----

    // Marks an element as a turn and registers it. The caller puts it in the
    // content (see `append`); registration is by the id in `messageId`.
    function registerMessage(element, messageId, scrollAnchor) {
      element.setAttribute('data-message-id', messageId);
      element.setAttribute('data-scroll-anchor', scrollAnchor ? 'true' : 'false');
      messageElements.set(messageId, element);
      if (observer) { observer.observe(element); }
      scheduleVisibilitySync();
      if (pendingScrollToMessage && pendingScrollToMessage.messageId === messageId) { schedulePendingScrollToMessageFlush(); }
    }

    function unregisterMessage(element) {
      var messageId = element.getAttribute('data-message-id');
      if (messageId && messageElements.get(messageId) === element) {
        messageElements.delete(messageId);
        visibleMessageIds.delete(messageId);
        if (observer) { observer.unobserve(element); }
        scheduleVisibilitySync();
      }
    }

    function append(element, item) {
      if (item && item.messageId) { registerMessage(element, item.messageId, !!item.scrollAnchor); }
      content.insertBefore(element, spacer);
      return element;
    }

    function remove(element) {
      unregisterMessage(element);
      element.remove();
    }

    // ---- the button ----

    function bindButton(button, direction) {
      direction = direction || 'end';
      var active = false;
      function paint(state) {
        active = direction === 'start' ? state.start : state.end;
        button.setAttribute('data-active', active ? 'true' : 'false');
        button.inert = !active;
        button.tabIndex = active ? 0 : -1;
      }
      paint(scrollable);
      scrollableListeners.push(paint);
      button.addEventListener('click', function () {
        if (!active) { return; }
        button.blur();
        if (direction === 'start') { scrollToStart({ behavior: 'smooth' }); } else { scrollToEnd({ behavior: 'smooth' }); }
      });
    }

    // ---- wiring ----

    function onKeyDown(event) {
      if (USER_SCROLL_KEYS.indexOf(event.key) >= 0) { userScrollIntent(); }
    }
    viewport.addEventListener('scroll', syncAfterScroll);
    viewport.addEventListener('wheel', userScrollIntent, { passive: true });
    viewport.addEventListener('touchmove', userScrollIntent, { passive: true });
    viewport.addEventListener('keydown', onKeyDown);

    var resizeObserver = null;
    var resizeFrame = 0;
    if (typeof ResizeObserver !== 'undefined') {
      // Coalesced into a frame: handleResize changes the spacer inside the
      // observed content, which must not happen during delivery.
      resizeObserver = new ResizeObserver(function () {
        global.cancelAnimationFrame(resizeFrame);
        resizeFrame = global.requestAnimationFrame(handleResize);
      });
      resizeObserver.observe(viewport);
      resizeObserver.observe(content);
    }

    var mutationObserver = null;
    if (typeof MutationObserver !== 'undefined') {
      mutationObserver = new MutationObserver(handleContentChange);
      mutationObserver.observe(content, { childList: true });
    }

    // The opening position is held (the viewport is hidden) until content comes.
    if (defaultScrollPosition === 'end' || defaultScrollPosition === 'last-anchor') { setPendingScroll(true); }
    handleContentChange();
    if (itemCount === 0) { clearPendingDefaultScroll(); }
    commitScrollState();
    observeVisibility();

    function destroy() {
      destroyed = true;
      viewport.removeEventListener('scroll', syncAfterScroll);
      viewport.removeEventListener('wheel', userScrollIntent);
      viewport.removeEventListener('touchmove', userScrollIntent);
      viewport.removeEventListener('keydown', onKeyDown);
      [stateFrame, visibilityFrame, pendingFrame].forEach(function (frame) {
        if (frame !== null) { global.cancelAnimationFrame(frame); }
      });
      global.cancelAnimationFrame(resizeFrame);
      if (autoscrollingTimeout !== null) { global.clearTimeout(autoscrollingTimeout); }
      if (resizeObserver) { resizeObserver.disconnect(); }
      if (mutationObserver) { mutationObserver.disconnect(); }
      if (observer) { observer.disconnect(); }
    }

    return {
      append: append,
      remove: remove,
      scrollToEnd: scrollToEnd,
      scrollToStart: scrollToStart,
      scrollToMessage: scrollToMessage,
      bindButton: bindButton,
      release: userScrollIntent,
      getScrollable: function () { return scrollable; },
      getVisibility: function () { return visibilityState; },
      isFollowing: function () { return mode === 'following-bottom'; },
      destroy: destroy
    };
  }

  global.MessageScroller = {
    create: create,
    DEFAULT_SCROLL_EDGE_THRESHOLD: DEFAULT_SCROLL_EDGE_THRESHOLD,
    DEFAULT_SCROLL_PREVIOUS_ITEM_PEEK: DEFAULT_SCROLL_PREVIOUS_ITEM_PEEK,
    DEFAULT_SCROLL_MARGIN: DEFAULT_SCROLL_MARGIN
  };
}(window));
