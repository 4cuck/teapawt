//! Names of the store's counters. They are the keys of `store_minutes.counts`.
//!
//! Most are counted twice: under the plain name, and again under the name
//! followed by the age of the stored copy the answer came from (`.copy_1h`,
//! `.copy_6h`, `.copy_1d`, `.copy_3d`, `.copy_7d`, `.copy_older`).

/// A profile's first page of posts was wanted, for the page or for a feed.
pub const PROFILE_ASKED: &str = "profile.asked";
/// The handle is not one the id directory knows: X is asked as before.
pub const PROFILE_NO_ACCOUNT: &str = "profile.no_account";
/// The account has no stored page: X is asked as before.
pub const PROFILE_NO_COPY: &str = "profile.no_copy";
/// The handle now belongs to another account: X is asked as before.
pub const PROFILE_MOVED: &str = "profile.moved";
/// Served from the store. X was asked for the account record and no more.
pub const PROFILE_SERVED: &str = "profile.served";
/// Served from the store without asking X anything: X had vouched for the
/// page within its freshness window, by sending it or by sending an account
/// record that matched it.
pub const PROFILE_SERVED_FRESH: &str = "profile.served_fresh";
/// Served from the store without asking X anything, past the normal freshness
/// window because the account had been silent for a week or
/// more, and for at least fifty times as long. Also kept by how long it had
/// been silent (`.silent_30d`, `.silent_1y`, `.silent_older`), and so are the
/// two audit counters for these answers.
pub const PROFILE_SERVED_QUIET: &str = "profile.served_quiet";
/// Served from the store because X refused even the account record, for
/// want of quota.
pub const PROFILE_SERVED_X_REFUSED: &str = "profile.served_x_refused";
/// Served from the store because X, or the way to it, failed when the
/// account record was asked for.
pub const PROFILE_SERVED_X_FAILED: &str = "profile.served_x_failed";
/// X's account record said it had a newer page and X then did not send the
/// posts: the stored page was served under the new record.
pub const PROFILE_SERVED_OLD: &str = "profile.served_old";
/// A number on the account record moved: X was asked for the posts.
pub const PROFILE_CHANGED: &str = "profile.changed";
/// ...but not for the photo rail: the media count held, and the stored rail
/// with it.
pub const PROFILE_CHANGED_RAIL_KEPT: &str = "profile.changed_rail_kept";
/// The numbers matched but the copy was past the age a copy is served at.
pub const PROFILE_TOO_OLD: &str = "profile.too_old";
/// The account is now protected or suspended.
pub const PROFILE_CLOSED: &str = "profile.closed";

/// An account's record was wanted for something other than its first page
/// of posts: the header over its replies, its media or its reposts, a feed
/// of those, or the record itself.
pub const RECORD_ASKED: &str = "record.asked";
pub const RECORD_NO_ACCOUNT: &str = "record.no_account";
pub const RECORD_NO_COPY: &str = "record.no_copy";
/// The stored record was given, without asking X anything, on the terms a
/// stored page is served on without asking.
pub const RECORD_SERVED: &str = "record.served";

/// A post's page was wanted.
pub const POST_ASKED: &str = "post.asked";
pub const POST_NO_ACCOUNT: &str = "post.no_account";
pub const POST_NO_COPY: &str = "post.no_copy";
/// The author has a stored page and the post is not on it.
pub const POST_ABSENT: &str = "post.absent";
/// The stored post has replies, answers another post, or needs something
/// only its own page's call brings: X is asked.
pub const POST_NEEDS_X: &str = "post.needs_x";
/// The stored post stood alone, too long ago for its age to go by.
pub const POST_TOO_OLD: &str = "post.too_old";
/// The stored post could have been served, but X has since shown the account
/// closed or empty: X is asked, and says so.
pub const POST_CLOSED: &str = "post.closed";
/// The stored post could have been served, but X has shown nothing of the
/// account for a day: X is asked.
pub const POST_UNHEARD: &str = "post.unheard";
/// Served from the store as the post alone. X was not asked at all.
pub const POST_SERVED: &str = "post.served";

/// A post's retweeters page was wanted.
pub const REPOSTERS_ASKED: &str = "reposters.asked";
pub const REPOSTERS_NO_ACCOUNT: &str = "reposters.no_account";
pub const REPOSTERS_NO_COPY: &str = "reposters.no_copy";
pub const REPOSTERS_ABSENT: &str = "reposters.absent";
/// The stored post has reposts: X is asked who.
pub const REPOSTERS_NEEDS_X: &str = "reposters.needs_x";
pub const REPOSTERS_TOO_OLD: &str = "reposters.too_old";
pub const REPOSTERS_CLOSED: &str = "reposters.closed";
pub const REPOSTERS_UNHEARD: &str = "reposters.unheard";
/// Served from the store as an empty list. X was not asked at all.
pub const REPOSTERS_SERVED: &str = "reposters.served";

/// One served answer in [`AUDIT_ONE_IN`](super::pages::AUDIT_ONE_IN) is also
/// asked of X, after it has been sent, and the two compared.
pub const AUDIT_PROFILE_SAME: &str = "audit.profile_same";
/// X's first page had a different newest post than the one served.
pub const AUDIT_PROFILE_DIFFERS: &str = "audit.profile_differs";
pub const AUDIT_POST_RIGHT: &str = "audit.post_right";
/// X's answer held more than the post that was served alone.
pub const AUDIT_POST_WRONG: &str = "audit.post_wrong";
pub const AUDIT_REPOSTERS_RIGHT: &str = "audit.reposters_right";
/// X named reposters where an empty list was served.
pub const AUDIT_REPOSTERS_WRONG: &str = "audit.reposters_wrong";
/// A profile served without asking X, put to X's account record afterwards:
/// the record still matched the stored page.
pub const AUDIT_QUIET_RIGHT: &str = "audit.quiet_right";
/// ...or it did not: a number had moved, or the account had closed.
pub const AUDIT_QUIET_WRONG: &str = "audit.quiet_wrong";
/// A number had moved, so X's posts were read as well: they were the posts
/// that had been served. An account's count moves when it replies, and when
/// a post it reposted is deleted, and neither shows on its first page.
pub const AUDIT_QUIET_POSTS_SAME: &str = "audit.quiet_posts_same";
/// ...or they were not, and the page served had been out of date.
pub const AUDIT_QUIET_POSTS_DIFFER: &str = "audit.quiet_posts_differ";
/// X did not answer the audit's question.
pub const AUDIT_UNANSWERED: &str = "audit.unanswered";

/// A first page of posts read from X and handed to the store.
pub const LIVE: &str = "live.first_page";
/// It held no post besides a pin, as a protected, suspended or empty
/// account's does: not kept.
pub const LIVE_NO_POSTS: &str = "live.no_posts";
/// It came from a timeline standing in for `UserTweets`: not kept.
pub const LIVE_STAND_IN: &str = "live.stand_in";

/// The account had no stored page: written.
pub const NEW: &str = "store.new";
/// The stored page was no longer X's page: written.
pub const REPLACED: &str = "store.replaced";
/// The stored page was still X's page, and recent: nothing written.
pub const KEPT: &str = "store.kept";
/// The stored page was still X's page but old: written again, so that it
/// outlives the day table it was in.
pub const REFRESHED: &str = "store.refreshed";
/// Rows Postgres took.
pub const WRITTEN: &str = "store.written";
/// Pages packed for writing, their bytes, and their bytes as JSON.
pub const PACKED: &str = "store.packed";
pub const BYTES: &str = "store.bytes";
pub const BYTES_JSON: &str = "store.bytes_json";
/// A page read from X was not looked at: too many already were.
pub const SHED: &str = "store.shed";
/// `.offline` when disconnected, `.busy` when all readers are occupied,
/// `.stalled` while bypassing unresponsive reads, `.timeout` for deadlines,
/// `.query` for other database errors and `.row` for invalid columns.
pub const LOOKUP_FAILED: &str = "store.lookup_failed";
/// A packed body could not be read, or did not match its lookup key.
pub const INVALID_BODY: &str = "store.invalid_body";
pub const WRITE_FAILED: &str = "store.write_failed";
/// Not written: the disk allowance is spent on today's pages alone.
pub const FULL: &str = "store.full";
/// Reads served from the bounded in-process tier and writer checks avoided.
pub const RAM_PAGE: &str = "memory.page";
pub const RAM_ANSWER: &str = "memory.answer";
pub const RAM_HEADER: &str = "memory.header";
pub const RAM_EMPTY_REPOSTS: &str = "memory.empty_reposts";
pub const WRITE_HINT: &str = "memory.write_probe_saved";

/// A post's page was wanted from X: the post, what it answers and its
/// replies, or a later page of the replies.
pub const THREAD_ASKED: &str = "thread.asked";
/// X's answer of not long ago was served. X was not asked.
pub const THREAD_SERVED: &str = "thread.served";
/// Nothing was kept under that key: X was asked, and its answer kept.
pub const THREAD_NO_COPY: &str = "thread.no_copy";
/// The kept answer was past the time it is served for: X was asked.
pub const THREAD_TOO_OLD: &str = "thread.too_old";
/// X has shown the account closed since the answer was kept: X was asked.
pub const THREAD_CLOSED: &str = "thread.closed";
/// X refused or failed, and the kept answer was served though past its
/// time.
pub const THREAD_INSTEAD: &str = "thread.instead";
/// Answers handed to the writer, and their bytes.
pub const THREAD_KEPT: &str = "thread.kept";
pub const THREAD_BYTES: &str = "thread.bytes";

/// A list of accounts was wanted from X: who reposted a post. Counted as
/// the `thread.` counters are.
pub const PEOPLE_ASKED: &str = "people.asked";
pub const PEOPLE_SERVED: &str = "people.served";
pub const PEOPLE_NO_COPY: &str = "people.no_copy";
pub const PEOPLE_TOO_OLD: &str = "people.too_old";
pub const PEOPLE_CLOSED: &str = "people.closed";
pub const PEOPLE_INSTEAD: &str = "people.instead";
pub const PEOPLE_KEPT: &str = "people.kept";
pub const PEOPLE_BYTES: &str = "people.bytes";

/// A page of posts was wanted from X other than a profile's first: a tab,
/// or a later page of anything. Counted as the `thread.` counters are.
pub const TAB_ASKED: &str = "tab.asked";
pub const TAB_SERVED: &str = "tab.served";
pub const TAB_NO_COPY: &str = "tab.no_copy";
pub const TAB_TOO_OLD: &str = "tab.too_old";
pub const TAB_CLOSED: &str = "tab.closed";
pub const TAB_INSTEAD: &str = "tab.instead";
pub const TAB_KEPT: &str = "tab.kept";
pub const TAB_BYTES: &str = "tab.bytes";

/// Other kept answers: single tweets, lists, communities, translations,
/// account context, explore feeds, trend stories, and schedules.
pub const OTHER_ASKED: &str = "other.asked";
pub const OTHER_SERVED: &str = "other.served";
pub const OTHER_NO_COPY: &str = "other.no_copy";
pub const OTHER_TOO_OLD: &str = "other.too_old";
pub const OTHER_CLOSED: &str = "other.closed";
pub const OTHER_INSTEAD: &str = "other.instead";
pub const OTHER_KEPT: &str = "other.kept";
pub const OTHER_BYTES: &str = "other.bytes";

/// Rows of such answers Postgres took.
pub const ANSWERS_WRITTEN: &str = "answers.written";
/// Fresh answers read from the write queue before the batch finished.
/// These are already included in the corresponding `*.served` counters.
pub const PENDING_HIT: &str = "answers.pending_hit";
/// Writes skipped because the same or a newer row was already queued.
pub const PENDING_DUPLICATE: &str = "answers.pending_duplicate";

/// Concurrent duplicate requests satisfied by an in-flight singleflight leader
/// without firing a second call to X.
pub const COALESCED: &str = "store.coalesced";
/// Deterministic terminal X errors (not found, suspended, protected) answered
/// from the short-TTL negative cache without calling X again.
pub const NEG_SERVED: &str = "store.neg_served";
