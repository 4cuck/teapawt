// @license http://www.gnu.org/licenses/agpl-3.0.html AGPL-3.0
// SPDX-License-Identifier: AGPL-3.0-only

/**
 * Stands in for X's platform.twitter.com/widgets.js on another site.
 *
 * Load it from this instance in place of X's script and every
 * <blockquote class="twitter-tweet"> on the page becomes a frame of this
 * instance's embed page. X's script is not loaded and nothing is asked of
 * x.com. Media inside the frame still comes from X's CDN unless the
 * instance proxies it.
 *
 *   <script async src="https://INSTANCE/js/widgets.js" charset="utf-8"></script>
 *
 * Adapted from the script of the same name in Nitter.
 */
(function () {
  "use strict";

  if (window.__teapawtWidgets) return;
  window.__teapawtWidgets = true;

  var script = document.currentScript;
  if (!script || !script.src) return;
  var INSTANCE = new URL(script.src).origin;
  var INSTANCE_HOST = new URL(script.src).hostname;

  var X_HOSTS = ["twitter.com", "x.com"];
  // /{user}/status/{id}, /i/web/status/{id} and /statuses/{id}. A post id is
  // at most 19 digits: the instance refuses a longer one with a page that
  // cannot be framed, so a quote of one is left as it is.
  var STATUS_PATH = /^(?:\/([^\/]+))?(?:\/web)?\/status(?:es)?\/(\d{1,19})(?!\d)/;
  var POST_ID = /^\d{1,19}$/;
  var USERNAME = /^[A-Za-z0-9_]{1,15}$/;
  var SELECTOR = "blockquote.twitter-tweet, blockquote.twitter-video";
  var FRAME_CLASS = "teapawt-embed-frame";
  // Taller than any post; a height past it is not one an embed sent.
  var MAX_HEIGHT = 10000;

  var readyCallbacks = [];
  var eventCallbacks = {};
  var isReady = false;

  function safeCall(fn, arg) {
    try {
      fn(arg);
    } catch (e) {}
  }

  function fireEvent(name, data) {
    (eventCallbacks[name] || []).forEach(function (cb) {
      safeCall(cb, data);
    });
  }

  function isPostHost(hostname) {
    var host = hostname.replace(/^(www|mobile)\./, "");
    return X_HOSTS.indexOf(host) !== -1 || hostname === INSTANCE_HOST;
  }

  // The post a link points at: on X, or on this instance, which is what the
  // markup from this instance's own /oembed links to.
  function parseTweetUrl(url) {
    if (!url) return null;
    var parsed;
    try {
      parsed = new URL(url, document.baseURI);
    } catch (e) {
      return null;
    }
    if (!isPostHost(parsed.hostname)) return null;
    var m = STATUS_PATH.exec(parsed.pathname);
    if (!m) return null;
    return { user: m[1] && USERNAME.test(m[1]) ? m[1] : null, id: m[2] };
  }

  function themeName(theme) {
    if (theme === "dark") return "twitter_dark";
    if (theme === "light") return "twitter";
    return theme;
  }

  function createIframe(tweet, opts) {
    var url;
    if (opts.videoOnly) {
      url = INSTANCE + "/i/videos/tweet/" + tweet.id;
    } else {
      var path = tweet.user ? "/" + encodeURIComponent(tweet.user) : "/i";
      url = INSTANCE + path + "/status/" + tweet.id + "/embed";
    }
    if (opts.theme) {
      url += "?theme=" + encodeURIComponent(themeName(opts.theme));
    }

    var iframe = document.createElement("iframe");
    iframe.src = url;
    iframe.className = FRAME_CLASS;
    iframe.loading = "lazy";
    iframe.title = "Post";
    iframe.setAttribute("allowtransparency", "true");
    iframe.setAttribute("frameborder", "0");
    iframe.setAttribute("scrolling", "no");
    if (opts.videoOnly) iframe.setAttribute("allowfullscreen", "true");

    var width = parseInt(opts.width, 10) || 550;
    var margin =
      opts.align === "center"
        ? "10px auto"
        : opts.align === "right"
          ? "10px 0 10px auto"
          : "10px 0";
    iframe.style.cssText =
      "width:100%;max-width:" +
      width +
      "px;height:300px;" +
      "border:none;display:block;margin:" +
      margin;

    iframe.addEventListener("load", function () {
      fireEvent("rendered", { target: iframe });
    });

    return iframe;
  }

  function processBlockquote(bq) {
    if (bq.dataset.teapawtProcessed) return false;
    bq.dataset.teapawtProcessed = "true";

    var tweet = null;
    var links = bq.querySelectorAll("a[href]");
    // X's markup ends with the link to the post itself.
    for (var i = links.length - 1; i >= 0 && !tweet; i--) {
      tweet = parseTweetUrl(links[i].href);
    }
    if (!tweet) return false;

    var d = bq.dataset;
    var iframe = createIframe(tweet, {
      width: d.mediaMaxWidth || d.width,
      align: d.align,
      theme: d.theme,
      videoOnly: bq.classList.contains("twitter-video") || d.mediaMaxWidth !== undefined,
    });

    bq.style.display = "none";
    bq.parentNode.insertBefore(iframe, bq.nextSibling);
    return true;
  }

  function processEmbeds(root) {
    var scope = root && root.querySelectorAll ? root : document;
    var bqs = scope.querySelectorAll(SELECTOR);
    for (var i = 0; i < bqs.length; i++) processBlockquote(bqs[i]);
  }

  // An embed reports its height as ["resizeIframe", { h }]. Only a frame this
  // script made, loaded from this instance, is listened to.
  function handleResize(e) {
    if (e.origin !== INSTANCE) return;
    if (!Array.isArray(e.data) || e.data[0] !== "resizeIframe") return;
    var h = e.data[1] && e.data[1].h;
    if (typeof h !== "number" || !(h > 0) || h > MAX_HEIGHT) return;

    var frames = document.querySelectorAll("iframe." + FRAME_CLASS);
    for (var i = 0; i < frames.length; i++) {
      if (frames[i].contentWindow === e.source) {
        frames[i].style.height = Math.ceil(h) + "px";
        return;
      }
    }
  }

  function observeDOM() {
    if (!window.MutationObserver || !document.body) return;

    function matches(el) {
      return el.matches(SELECTOR) || el.querySelector(SELECTOR);
    }

    new MutationObserver(function (muts) {
      var found = muts.some(function (mut) {
        return Array.prototype.some.call(mut.addedNodes, function (n) {
          return n.nodeType === 1 && matches(n);
        });
      });
      if (found) processEmbeds();
    }).observe(document.body, { childList: true, subtree: true });
  }

  function embedTweet(id, container, opts) {
    if (!container) return Promise.reject(new Error("No container"));
    if (!POST_ID.test(String(id))) return Promise.reject(new Error("Not a post id"));
    var iframe = createIframe({ id: String(id), user: null }, opts || {});
    container.appendChild(iframe);
    return Promise.resolve(iframe);
  }

  function embedVideo(id, container, opts) {
    var options = {};
    for (var key in opts || {}) options[key] = opts[key];
    options.videoOnly = true;
    return embedTweet(id, container, options);
  }

  // The parts of X's `twttr` object that pages commonly call.
  var prevTwttr = window.twttr;
  window.twttr = {
    widgets: {
      load: processEmbeds,
      createTweet: embedTweet,
      createTweetEmbed: embedTweet,
      createVideo: embedVideo,
      loaded: true,
    },
    events: {
      bind: function (name, cb) {
        if (typeof cb !== "function") return;
        if (!eventCallbacks[name]) eventCallbacks[name] = [];
        eventCallbacks[name].push(cb);
      },
      unbind: function (name, cb) {
        if (!eventCallbacks[name]) return;
        eventCallbacks[name] = cb
          ? eventCallbacks[name].filter(function (f) {
              return f !== cb;
            })
          : [];
      },
    },
    ready: function (cb) {
      if (typeof cb !== "function") return;
      if (isReady) cb(window.twttr);
      else readyCallbacks.push(cb);
    },
    _e: [],
  };

  // Callbacks a page queued before this script ran (X's `twttr._e` pattern).
  if (prevTwttr && Array.isArray(prevTwttr._e)) {
    readyCallbacks = readyCallbacks.concat(prevTwttr._e);
  }

  // A page that still carries X's own script would have it turn the same
  // quotes into frames of X. Take the tag out before it loads.
  document
    .querySelectorAll('script[src*="platform.twitter.com"], script[src*="platform.x.com"]')
    .forEach(function (s) {
      s.remove();
    });

  function init() {
    window.addEventListener("message", handleResize);
    processEmbeds();
    observeDOM();
    isReady = true;
    readyCallbacks.forEach(function (cb) {
      safeCall(cb, window.twttr);
    });
    readyCallbacks = [];
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", init);
  } else {
    init();
  }
})();
