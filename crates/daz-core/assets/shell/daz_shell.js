/* Daz game shell: fullscreen cover, safe-area helpers, live-apply hooks.
   The agent may use window.DazShell or replace this file entirely. */
(function () {
  'use strict';

  var cover = document.getElementById('daz-fullscreen-cover');
  var btn = document.getElementById('daz-fullscreen-btn');

  function hideCover() {
    if (cover && cover.parentNode) cover.parentNode.removeChild(cover);
    cover = null;
  }

  function enterFullscreen() {
    var el = document.documentElement;
    var req = el.requestFullscreen || el.webkitRequestFullscreen;
    if (req) {
      try {
        var p = req.call(el);
        if (p && typeof p.catch === 'function') p.catch(function () {});
      } catch (e) { /* denied: stay windowed */ }
    }
    try {
      if (screen.orientation && screen.orientation.lock) {
        screen.orientation.lock('landscape').catch(function () {});
      }
    } catch (e) { /* unsupported */ }
    hideCover();
  }

  if (btn) btn.addEventListener('click', enterFullscreen);
  document.addEventListener('fullscreenchange', function () {
    if (document.fullscreenElement) hideCover();
  });

  window.DazShell = {
    version: 1,
    hideCover: hideCover,
    enterFullscreen: enterFullscreen,
    applyHandlers: [],
    onApply: function (fn) { this.applyHandlers.push(fn); },
    dispatchApply: function (detail) {
      var handled = false;
      for (var i = 0; i < this.applyHandlers.length; i++) {
        try {
          this.applyHandlers[i](detail);
          handled = true;
        } catch (e) {
          console.error('[daz:apply handler]', e);
        }
      }
      try {
        window.dispatchEvent(new CustomEvent('daz:apply', { detail: detail }));
        handled = true;
      } catch (e) { /* older engines */ }
      return handled;
    },
    /* Games call this (or the agent via tools) once a real game takes over. */
    markStarted: function () {
      var empty = document.getElementById('daz-empty');
      if (empty && empty.parentNode) empty.parentNode.removeChild(empty);
      document.body.removeAttribute('data-empty');
    }
  };
})();
