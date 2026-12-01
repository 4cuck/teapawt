pub fn user(username: &str) -> String {
   format!("u:{}", username.to_lowercase())
}

pub fn profile(username: &str) -> String {
   format!("p:{}", username.to_lowercase())
}

/// One cursor page of a profile timeline.
pub fn profile_cursor(username: &str, cursor: &str) -> String {
   format!("pc:{}:{cursor}", username.to_lowercase())
}

pub fn account_context(username: &str) -> String {
   format!("ac:{}", username.to_lowercase())
}

pub fn articles_flag(user_id: &str) -> String {
   format!("af:{user_id}")
}

/// A filtered posts page: All, original posts, or highlights, recent or
/// popular.
pub fn filtered_posts(username: &str, filter: &str, sort: &str, cursor: Option<&str>) -> String {
   let name = username.to_lowercase();
   match cursor {
      Some(cursor) => format!("fp:{name}:{filter}:{sort}:{cursor}"),
      None => format!("fp:{name}:{filter}:{sort}"),
   }
}

pub fn timeline(username: &str, kind: &str) -> String {
   format!("tl:{}:{kind}", username.to_lowercase())
}

pub fn list(id: &str) -> String {
   format!("l:{id}")
}

pub fn list_tweets(id: &str, cursor: Option<&str>) -> String {
   format!("lt:{id}:{}", cursor.unwrap_or(""))
}

/// One page of a community's posts. `ranking` is the mode sent to X.
pub fn community_tweets(id: &str, ranking: &str, cursor: Option<&str>) -> String {
   format!("ct:{id}:{ranking}:{}", cursor.unwrap_or(""))
}

/// One page of an account's posts and replies.
pub fn user_replies(user_id: &str, cursor: Option<&str>) -> String {
   format!("ur:{user_id}:{}", cursor.unwrap_or(""))
}

/// One page of the accounts that reposted a post.
pub fn retweeters(id: &str, cursor: Option<&str>) -> String {
   format!("rt:{id}:{}", cursor.unwrap_or(""))
}

/// One page of who an account follows or is followed by. `kind` names the
/// call, since each returns a different shape for the same account.
pub fn user_graph(kind: &str, user_id: &str, count: u32, cursor: Option<&str>) -> String {
   format!("g:{kind}:{user_id}:{count}:{}", cursor.unwrap_or(""))
}

pub fn list_members(id: &str) -> String {
   format!("lm:{id}")
}

pub fn conversation(id: &str) -> String {
   format!("conv:{id}")
}

pub fn tweet(id: &str) -> String {
   format!("tweet:{id}")
}

pub fn translation(id: i64, backend: &str) -> String {
   format!("translation:{id}:en:{backend}")
}

pub fn rss(key: &str) -> String {
   format!("rss:{key}")
}

/// User ID to username mapping.
pub fn user_id(id: &str) -> String {
   format!("uid:{id}")
}

/// Username to user ID mapping, so a later profile can start tweets
/// immediately.
pub fn username_id(username: &str) -> String {
   format!("unid:{}", username.to_lowercase())
}

pub fn rss_user(username: &str) -> String {
   rss(&format!("user:{}", username.to_lowercase()))
}

pub fn rss_replies(username: &str) -> String {
   rss(&format!("replies:{}", username.to_lowercase()))
}

pub fn rss_media(username: &str) -> String {
   rss(&format!("media:{}", username.to_lowercase()))
}

pub fn rss_reposts(username: &str) -> String {
   rss(&format!("reposts:{}", username.to_lowercase()))
}

pub fn rss_articles(username: &str) -> String {
   rss(&format!("articles:{}", username.to_lowercase()))
}

pub fn rss_search(query: &str) -> String {
   rss(&format!("search:{}", query.to_lowercase()))
}

pub fn explore(slug: &str, cursor: Option<&str>) -> String {
   format!("explore:{slug}:{}", cursor.unwrap_or(""))
}

pub fn explore_tabs() -> String {
   "explore:tabs".to_owned()
}

pub fn nfl_schedule() -> String {
   "nfl:schedule".to_owned()
}

pub fn trend_story(id: &str) -> String {
   format!("trend:{id}")
}

pub fn trend_timeline(timeline_id: &str, cursor: Option<&str>) -> String {
   format!("trendtl:{timeline_id}:{}", cursor.unwrap_or(""))
}

pub fn search_timeline(query: &str, product: &str, cursor: Option<&str>) -> String {
   format!(
      "search:{}:{}:{}",
      query.to_lowercase(),
      product,
      cursor.unwrap_or("")
   )
}

pub fn search_users(query: &str, cursor: Option<&str>) -> String {
   format!(
      "search-users:{}:{}",
      query.to_lowercase(),
      cursor.unwrap_or("")
   )
}

pub fn search_lists(query: &str, cursor: Option<&str>) -> String {
   format!(
      "search-lists:{}:{}",
      query.to_lowercase(),
      cursor.unwrap_or("")
   )
}

pub fn rss_user_search(username: &str, query: &str) -> String {
   rss(&format!(
      "usersearch:{}:{}",
      username.to_lowercase(),
      query.to_lowercase()
   ))
}

pub fn rss_list(id: &str) -> String {
   rss(&format!("list:{id}"))
}

pub fn rss_list_slug(username: &str, slug: &str) -> String {
   rss(&format!("listslug:{}:{slug}", username.to_lowercase()))
}

pub fn rss_thread(tweet_id: &str) -> String {
   rss(&format!("thread:{tweet_id}"))
}
