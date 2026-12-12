function playMedia(overlay) {
    // A broadcast is a <video>, a Space an <audio>; either sits beside its overlay.
    const media = overlay.parentElement.querySelector("video, audio");
    if (!media) return;
    const url = media.getAttribute("data-url");
    if (!url) return;
    const startTime = parseFloat(media.getAttribute("data-start") || "0");
    media.setAttribute("controls", "");
    overlay.style.display = "none";

    if (window.Hls && Hls.isSupported()) {
        const hls = new Hls({ autoStartLoad: false });
        hls.loadSource(url);
        hls.attachMedia(media);
        hls.on(Hls.Events.MANIFEST_PARSED, function () {
            // A broadcast can offer 480p through 4K. Let HLS adapt instead
            // of forcing every viewer to start at the highest bitrate.
            if (!media.closest(".broadcast-player")) hls.loadLevel = hls.levels.length - 1;
            hls.startLoad(startTime);
            media.play();
        });
    } else if (media.canPlayType("application/vnd.apple.mpegurl")) {
        media.src = url;
        media.addEventListener("canplay", function () {
            if (startTime > 0) media.currentTime = startTime;
            media.play();
        });
    }
}

function playVideo(overlay) { playMedia(overlay); }

document.addEventListener("click", function (event) {
    const overlay = event.target.closest(".hls-overlay");
    if (!overlay) return;
    event.preventDefault();
    playMedia(overlay);
});
