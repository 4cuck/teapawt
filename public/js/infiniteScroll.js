// @license http://www.gnu.org/licenses/agpl-3.0.html AGPL-3.0
// SPDX-License-Identifier: AGPL-3.0-only

function getLoadMore(container) {
    return container.querySelector(":scope > .show-more:not(.timeline-item)");
}

const CARD = ".timeline-item:not(.show-more, .more-replies, .more-replies-thread)";

function itemKey(item) {
    const href = item.querySelector(":scope > .tweet-link, :scope > .unavailable-box, :scope > .trend-link")
        ?.getAttribute("href") || "";
    // A post can occur under different handles. Keep its ID as a string;
    // user and list rows have no status ID and are identified by their href.
    return href.match(/\/status\/(\d+)/)?.[1] || href;
}

function newRows(root, seen) {
    // A thread can repeat the parent but bring new replies. Deduplicate its
    // individual cards, not the entire thread based on the first link.
    for (const card of root.querySelectorAll(CARD)) {
        const key = itemKey(card);
        if (!key) continue;
        if (!seen.has(key)) {
            seen.add(key);
            continue;
        }
        const after = card.nextElementSibling;
        if (after?.matches(".show-thread, .more-replies, .more-replies-thread")) after.remove();
        if (card.previousElementSibling?.matches(".more-replies-thread")) card.previousElementSibling.remove();
        card.remove();
    }

    // Pager, footer and top links are never evidence of progress.
    const rows = [];
    for (const row of root.children) {
        if (!row.matches(CARD) && !(row.matches(".thread-line") && row.querySelector(CARD))) continue;
        if (row.previousElementSibling?.matches(".explore-section")) rows.push(row.previousElementSibling);
        rows.push(row);
        if (row.nextElementSibling?.matches(".show-thread")) rows.push(row.nextElementSibling);
    }
    return rows;
}

function setLoadMoreLabel(loadMore, text) {
    if (loadMore && loadMore.children[0]) {
        loadMore.children[0].text = text;
    }
}

// Replies inserted by scroll are not part of the original page, so htmx
// never binds them. Translate buttons are hx-get and otherwise do nothing.
function activateInserted(node) {
    if (node && window.htmx) window.htmx.process(node);
}

const GAP = 10;
// SearchTimeline normally returns about 20 entries. Scan at most two empty
// pages (roughly 40 raw tweets), then require a manual click so an all-text
// query cannot burn through account quota in the background.
const EMPTY_PAGE_LIMIT = 2;
// A gallery that fits on one screen never scrolls, so nothing would ask for
// the next page. Keep filling until it overflows, but only a few pages.
const FILL_PAGE_LIMIT = 4;

class Masonry {
    constructor(container) {
        this.container = container;
        const colSizes = {
            small:  w => Math.max(130, w * 0.11),
            medium: w => Math.max(190, Math.min(350, w * 0.22)),
            large:  w => Math.max(350, Math.min(480, w * 0.22)),
        };
        const size = container.dataset.colSize || "medium";
        this._targetWidth = colSizes[size] || colSizes.medium;
        this.colHeights = [];
        this.colCounts = [];
        this.colCount = 0;
        this._lastWidth = 0;
        this._colWidthCache = 0;
        this._items = [];
        this._revealTimer = null;
        this.container.classList.add("masonry-active");

        let resizeTimer;
        window.addEventListener("resize", () => {
            clearTimeout(resizeTimer);
            resizeTimer = setTimeout(() => this._rebuild(), 50);
        });

        let syncTimer;
        this._observer = window.ResizeObserver ? new ResizeObserver(() => {
            clearTimeout(syncTimer);
            syncTimer = setTimeout(() => this.syncHeights(), 100);
        }) : null;

        this._rebuild();
    }

    _revealAll() {
        clearTimeout(this._revealTimer);
        for (const item of this._items) item.classList.add("masonry-visible");
        if (!this.container.parentElement) return;
        for (const el of this.container.parentElement.querySelectorAll(":scope > .show-more, :scope > .top-ref, :scope > .timeline-footer"))
            el.classList.add("masonry-visible");
    }

    _pickCol() {
        return this.colHeights.reduce((min, h, i) => {
            const m = this.colHeights[min];
            return (h < m || (h === m && this.colCounts[i] < this.colCounts[min])) ? i : min;
        }, 0);
    }

    _position(items, heights, colWidth) {
        for (let i = 0; i < items.length; i++) {
            const col = this._pickCol();
            items[i].style.left = `${col * (colWidth + GAP)}px`;
            items[i].style.top = `${this.colHeights[col]}px`;
            this.colHeights[col] += heights[i] + GAP;
            this.colCounts[col]++;
        }
        this.container.style.height = `${Math.max(0, ...this.colHeights)}px`;
    }

    _place(items, heights, n, colWidth) {
        this.colHeights = new Array(n).fill(0);
        this.colCounts = new Array(n).fill(0);
        this.colCount = n;
        this._position(items, heights, colWidth);
    }

    _rebuild() {
        const w = this.container.clientWidth;
        const n = Math.max(1, Math.floor(w / this._targetWidth(w)));
        if (n === this.colCount && w === this._lastWidth) return;

        const isFirst = this.colCount === 0;

        if (isFirst) {
            this._items = [...this.container.querySelectorAll(".timeline-item")];
        }

        this._items.sort((a, b) => {
            const idA = itemKey(a), idB = itemKey(b);
            if (idA.length !== idB.length) return idB.length - idA.length;
            return idB < idA ? -1 : idB > idA ? 1 : 0;
        });

        const colWidth = this._colWidthCache = Math.floor((w - GAP * (n - 1)) / n);
        for (const item of this._items) item.style.width = `${colWidth}px`;

        this._place(this._items, this._items.map(item => item.offsetHeight), n, colWidth);
        this._lastWidth = w;

        if (isFirst) {
            if (this._observer) this._items.forEach(item => this._observer.observe(item));
            const hasUnloaded = this._items.some(item =>
                [...item.querySelectorAll("img")].some(img => !img.complete));
            if (hasUnloaded) {
                this._revealTimer = setTimeout(() => this._revealAll(), 1000);
            } else {
                this._revealAll();
            }
        }
    }

    syncHeights() {
        this._place(this._items, this._items.map(item => item.offsetHeight), this.colCount, this._colWidthCache);
        this._revealAll();
    }

    addAll(newItems) {
        if (!newItems.length) return;
        const colWidth = this._colWidthCache;

        for (const item of newItems) {
            item.style.width = `${colWidth}px`;
            this.container.appendChild(item);
            activateInserted(item);
        }

        this._position(newItems, newItems.map(item => item.offsetHeight), colWidth);
        this._items.push(...newItems);

        if (this._observer) newItems.forEach(item => this._observer.observe(item));
    }
}

window.onload = function () {
    const html = document.documentElement;
    const container = document.querySelector(".replies, .timeline");
    if (!container) return;
    const containerClass = container.matches(".replies") ? ".replies" : ".timeline";
    const masonryEl = container.querySelector(".gallery-masonry");
    const masonry = masonryEl ? new Masonry(masonryEl) : null;
    const seen = new Set([...container.querySelectorAll(CARD)].map(itemKey));
    const cursors = new Set(new URLSearchParams(window.location.search).getAll("cursor"));
    let loading = false;
    let paused = false;
    let emptyPages = 0;
    let autoFilled = 0;

    function nextPage(pager) {
        const href = pager?.querySelector("a[href]")?.getAttribute("href");
        if (!href) return null;
        const url = new URL(href, document.baseURI);
        const cursor = url.searchParams.get("cursor");
        return cursor?.trim() && cursor !== "0" && !cursors.has(cursor) ? url : null;
    }

    function finish(pager, message = "No more items") {
        const end = document.createElement("h2");
        end.className = "timeline-end";
        end.textContent = message;
        pager.className = "timeline-footer";
        if (masonry) pager.classList.add("masonry-visible");
        pager.setAttribute("role", "status");
        pager.replaceChildren(end);
        loading = false;
        paused = true;
    }

    function fitsWithoutScrolling() {
        return html.scrollHeight <= html.clientHeight + 2;
    }

    // Wait until gallery images have a size, then measure. Checking too early
    // sees a short page and would keep requesting the whole timeline.
    function whenSettled(done) {
        const root = masonryEl || container;
        const pending = [...root.querySelectorAll("img")].filter(img => !img.complete);
        let finished = false;
        const finish = () => {
            if (finished) return;
            finished = true;
            if (masonry) masonry.syncHeights();
            done();
        };
        if (!pending.length) {
            finish();
            return;
        }
        let left = pending.length;
        const one = () => {
            left -= 1;
            if (left <= 0) finish();
        };
        for (const img of pending) {
            img.addEventListener("load", one, { once: true });
            img.addEventListener("error", one, { once: true });
        }
        setTimeout(finish, 1200);
    }

    function continueIfShort() {
        whenSettled(() => {
            if (!fitsWithoutScrolling() || autoFilled >= FILL_PAGE_LIMIT) return;
            autoFilled += 1;
            handleScroll();
        });
    }

    async function handleScroll(failed = 0) {
        if (loading || paused) return;
        const short = fitsWithoutScrolling();
        if (short && autoFilled >= FILL_PAGE_LIMIT) return;
        if (!short && html.scrollTop + html.clientHeight < html.scrollHeight - 3000) return;

        const loadMore = getLoadMore(container);
        if (!loadMore) return;
        const url = nextPage(loadMore);
        if (!url) return finish(loadMore);
        const cursor = url.searchParams.get("cursor");
        url.searchParams.set("scroll", "true");

        loading = true;
        setLoadMoreLabel(loadMore, "Loading...");
        try {
            const response = await fetch(url.toString());
            // An empty continuation is not proof the timeline is over. X
            // answers that way for a cursor that still has older posts.
            if (response.status === 204) {
                if (failed < 2) {
                    // Keep the cursor busy during backoff. Scroll and resize
                    // must not start new retry chains for the same page.
                    setLoadMoreLabel(loadMore, "Load more");
                    setTimeout(() => {
                        loading = false;
                        handleScroll(failed + 1);
                    }, 600);
                    return;
                }
                return finish(loadMore);
            }
            if (response.status === 503 && response.headers.get("x-teapot-search") === "cache-miss") {
                return finish(loadMore, "No more free search results are available right now. Search Pass holders can search live.");
            }
            if (response.status === 429 && response.headers.get("x-teapot-search") === "limit") {
                // Preserve the next cursor and let the reader resume manually.
                loading = false;
                paused = true;
                const quotaWindow = response.headers.get("x-teapot-search-window");
                const reason = quotaWindow === "minute" ? "Per-minute search limit reached"
                    : quotaWindow === "hour" ? "Hourly search limit reached"
                    : quotaWindow === "both" ? "Minute and hourly search limits reached"
                    : "Search limit reached";
                const seconds = Number(response.headers.get("Retry-After"));
                if (!Number.isInteger(seconds) || seconds <= 0) {
                    setLoadMoreLabel(loadMore, `${reason}. Try again later`);
                    return;
                }
                const wait = seconds < 60 ? `${seconds}s` :
                    `${Math.floor(seconds / 60)} min${seconds % 60 ? ` ${seconds % 60}s` : ""}`;
                setLoadMoreLabel(loadMore, `${reason}. Try again in ${wait}`);
                // Only the free live search page includes this offer. Keep the
                // original cursor link and reuse the server's price and limits.
                let offer;
                if (response.headers.get("content-type")?.includes("text/html")) {
                    const body = await response.text().catch(() => "");
                    offer = new DOMParser().parseFromString(body, "text/html").querySelector("aside.search-pass-offer");
                    if (offer) loadMore.before(offer);
                }
                setTimeout(() => {
                    offer?.remove();
                    setLoadMoreLabel(loadMore, "Load more");
                }, seconds * 1000);
                return;
            }
            if ((response.status >= 400 && response.status < 500) ||
                (response.redirected && new URL(response.url).searchParams.get("cursor") !== cursor)) {
                // A redirect back to page one or an access prompt needs a
                // manual visit. Keep the original link and stop auto-fetching.
                loading = false;
                paused = true;
                setLoadMoreLabel(loadMore, "Load more");
                return;
            }
            if (!response.ok) throw new Error(`HTTP ${response.status}`);

            const doc = new DOMParser().parseFromString(await response.text(), "text/html");
            const page = doc.querySelector(containerClass);
            const root = masonry ? page?.querySelector(".gallery-masonry") : page;
            if (!root || doc.querySelector(".error-panel")) throw new Error("Missing timeline");

            const notice = doc.querySelector(".search-notice");
            if (notice && !document.querySelector(".search-notice")) loadMore.before(notice);
            const items = newRows(root, seen);
            const next = getLoadMore(page);
            cursors.add(cursor);
            if (masonry) {
                masonry.syncHeights();
                masonry.addAll(items);
            } else {
                for (const item of items) {
                    container.insertBefore(item, loadMore);
                    activateInserted(item);
                }
            }

            loading = false;
            if (nextPage(next)) {
                loadMore.replaceWith(next);
                if (masonry) next.classList.add("masonry-visible");
            } else {
                finish(loadMore);
            }
            if (items.length) {
                emptyPages = 0;
                continueIfShort();
            } else if (!paused) {
                emptyPages += 1;
                if (emptyPages < EMPTY_PAGE_LIMIT) handleScroll();
                else paused = true;
            }
        } catch (err) {
            console.warn("Something went wrong.", err);
            if (failed >= 3) {
                loading = false;
                paused = true;
                setLoadMoreLabel(loadMore, "Retry");
                return;
            }
            setLoadMoreLabel(loadMore, "Load more");
            setTimeout(function () {
                loading = false;
                handleScroll(failed + 1);
            }, 1500);
        }
    }

    window.addEventListener("scroll", () => handleScroll());
    window.addEventListener("resize", () => handleScroll());
    whenSettled(() => handleScroll());
};
// @license-end
