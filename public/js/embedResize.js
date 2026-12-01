// @license http://www.gnu.org/licenses/agpl-3.0.html AGPL-3.0
// SPDX-License-Identifier: AGPL-3.0-only

// Runs inside an embed page. A frame cannot size itself, so the page tells
// whoever framed it how tall the post is, and widgets.js sets the frame to
// that. Adapted from the script of the same name in Nitter.
(function () {
  var embed = document.querySelector(".embed-wrapper, .embed-video");
  if (!embed) return;

  // The "Watch on …" link steps aside while the video plays.
  var video = embed.querySelector("video");
  if (video) {
    video.addEventListener("play", function () {
      embed.classList.add("video-playing");
    });
    var stopped = function () {
      embed.classList.remove("video-playing");
    };
    video.addEventListener("pause", stopped);
    video.addEventListener("ended", stopped);
  }

  // Opened in a tab of its own, the page has nobody to report a height to.
  if (window.parent === window) return;

  var lastHeight = 0;

  function sendHeight() {
    var h = Math.ceil(embed.getBoundingClientRect().height);
    if (h !== lastHeight && h > 0) {
      lastHeight = h;
      // Only a number leaves the page, so any framing site may be told.
      window.parent.postMessage(["resizeIframe", { h: h }], "*");
    }
  }

  // A plain <iframe>, with no widgets.js beside it, can ask for the height
  // over a MessageChannel instead.
  window.addEventListener("message", function (e) {
    if (e.source === window.parent && e.ports && e.ports[0]) {
      e.ports[0].postMessage(Math.ceil(embed.getBoundingClientRect().height));
    }
  });

  window.addEventListener("load", sendHeight);
  if (window.ResizeObserver) {
    new ResizeObserver(sendHeight).observe(embed);
  }
  sendHeight();
})();
