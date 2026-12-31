//! Canonical keys for rows kept in the `answers` table.
//!
//! Shared across HTML routes, RSS feeds, embeds, and the JSON API so every
//! surface reads and populates the same PostgreSQL rows.

pub fn thread(id: &str, sort: &str, cursor: Option<&str>) -> String {
   format!("thread|{id}|{sort}|{}", cursor.unwrap_or(""))
}

pub fn tweet(id: &str) -> String {
   format!("tweet|{id}")
}

pub fn reposters(id: &str, cursor: Option<&str>) -> String {
   format!("reposters|{id}|{}", cursor.unwrap_or(""))
}

pub fn profile_cursor(user_id: &str, cursor: &str) -> String {
   format!("profile|{user_id}|{cursor}")
}

pub fn tab(user_id: &str, kind: &str, cursor: Option<&str>) -> String {
   // A supplied but empty cursor must not join the first Reposts page's
   // in-flight fetch. Only the latter may establish an empty-tab marker.
   if kind == "reposts" && cursor == Some("") {
      return format!("tab_cursor|{user_id}|reposts|");
   }
   format!("tab|{user_id}|{kind}|{}", cursor.unwrap_or(""))
}

pub fn filtered(user_id: &str, filter: &str, sort: &str, cursor: Option<&str>) -> String {
   format!(
      "filtered|{user_id}|{filter}|{sort}|{}",
      cursor.unwrap_or("")
   )
}

pub fn follow(kind: &str, user_id: &str, count: u32, cursor: Option<&str>) -> String {
   format!("follow|{kind}|{user_id}|{count}|{}", cursor.unwrap_or(""))
}

pub fn list_meta(id: &str) -> String {
   format!("list_meta|{id}")
}

pub fn list_tweets(id: &str, cursor: Option<&str>) -> String {
   format!("list|{id}|{}", cursor.unwrap_or(""))
}

pub fn list_members(id: &str, cursor: Option<&str>) -> String {
   format!("list_members|{id}|{}", cursor.unwrap_or(""))
}

pub fn list_members_count(id: &str, count: u32, cursor: Option<&str>) -> String {
   format!("list_members|{id}|{count}|{}", cursor.unwrap_or(""))
}

pub fn list_slug(username: &str, slug: &str) -> String {
   format!(
      "list_slug|{}|{}",
      username.to_ascii_lowercase(),
      slug.to_ascii_lowercase()
   )
}

pub fn user_lists(user_id: &str, count: u32, cursor: Option<&str>) -> String {
   format!("user_lists|{user_id}|{count}|{}", cursor.unwrap_or(""))
}

pub fn list_memberships(user_id: &str, count: u32, cursor: Option<&str>) -> String {
   format!(
      "list_memberships|{user_id}|{count}|{}",
      cursor.unwrap_or("")
   )
}

pub fn community_meta(id: &str) -> String {
   format!("comm_meta|{id}")
}

pub fn community_tweets(id: &str, ranking: &str, cursor: Option<&str>) -> String {
   format!("comm|{id}|{ranking}|{}", cursor.unwrap_or(""))
}

pub fn community_media(id: &str, cursor: Option<&str>) -> String {
   format!("comm_media|{id}|{}", cursor.unwrap_or(""))
}

pub fn community_hashtag(id: &str, tag: &str, cursor: Option<&str>) -> String {
   format!(
      "comm_tag|{id}|{}|{}",
      tag.to_lowercase(),
      cursor.unwrap_or("")
   )
}

pub fn community_users(id: &str, moderators: bool, cursor: Option<&str>) -> String {
   let role = if moderators { "mods" } else { "members" };
   format!("comm_users|{id}|{role}|{}", cursor.unwrap_or(""))
}

pub fn translation(id: i64, backend: &str) -> String {
   format!("translation|{id}|en|{backend}")
}

pub fn about(username: &str) -> String {
   format!("about|{}", username.to_lowercase())
}

pub fn explore(slug: &str, cursor: Option<&str>) -> String {
   format!("explore|{slug}|{}", cursor.unwrap_or(""))
}

pub fn section(slug: &str, cursor: Option<&str>) -> String {
   format!("section|{slug}|{}", cursor.unwrap_or(""))
}

pub const fn explore_tabs() -> &'static str {
   "explore|tabs"
}

pub fn trend_story(id: &str) -> String {
   format!("trend|{id}")
}

pub fn trend_header(id: &str) -> String {
   format!("trend_hdr|{id}")
}

pub fn trend_timeline(timeline_id: &str, cursor: Option<&str>) -> String {
   format!("trendtl|{timeline_id}|{}", cursor.unwrap_or(""))
}

pub const fn nfl_schedule() -> &'static str {
   "nfl|schedule"
}

pub fn nfl_game(id: &str, page: &str) -> String {
   format!("nfl_game|{id}|{page}")
}

/// Search text as it goes into a key. X ignores letter case except in `OR`,
/// which is an operator in capitals and an ordinary word otherwise. `a OR b`
/// and `a or b` are two searches, so they must not share a stored page.
fn search_text(query: &str) -> String {
   query
      .split_inclusive(|ch: char| !ch.is_alphanumeric())
      .map(|word| {
         if word.trim_end_matches(|ch: char| !ch.is_alphanumeric()) == "OR" {
            word.to_owned()
         } else {
            word.to_lowercase()
         }
      })
      .collect()
}

pub fn search(query: &str, product: &str, cursor: Option<&str>) -> String {
   format!(
      "search|{}|{product}|{}",
      search_text(query),
      cursor.unwrap_or("")
   )
}

/// Shared by the free fallback and explicit Search Pass community searches.
/// Keep these apart from live search, even with delimiters in a query or
/// cursor.
pub fn community_search(query: &str, latest: bool, cursor: Option<&str>) -> String {
   let query = search_text(query);
   format!(
      "community_search|{latest}|{}|{query}|{}",
      query.len(),
      cursor.unwrap_or("")
   )
}

pub fn search_cursor(query: &str, product: &str, cursor: &str) -> String {
   search(query, product, Some(cursor))
}

pub fn search_users(query: &str, cursor: Option<&str>) -> String {
   format!("search_users|{}|{}", search_text(query), cursor.unwrap_or(""))
}

pub fn search_users_cursor(query: &str, cursor: &str) -> String {
   search_users(query, Some(cursor))
}

pub fn search_lists(query: &str, cursor: Option<&str>) -> String {
   format!("search_lists|{}|{}", search_text(query), cursor.unwrap_or(""))
}

pub fn search_lists_count(query: &str, count: u32, cursor: Option<&str>) -> String {
   if count == 20 {
      return search_lists(query, cursor);
   }
   format!(
      "search_lists|{count}|{}|{}",
      search_text(query),
      cursor.unwrap_or("")
   )
}

pub fn article(id: &str) -> String {
   format!("article|{id}")
}

pub fn edit_history(id: &str) -> String {
   format!("edits|{id}")
}

pub fn user_by_id(id: &str) -> String {
   format!("user_id|{id}")
}

pub fn recommendations(user_id: &str) -> String {
   format!("recs|{user_id}")
}

pub fn space(id: &str) -> String {
   format!("space|{id}")
}

pub fn broadcast(id: &str) -> String {
   // The old REST rows can say "replay available" with no playlist, even
   // when used as a stale fallback. Only read the web player's answers.
   format!("broadcast|hls|{id}")
}

pub fn neg_user(username: &str) -> String {
   format!("neg|user|{}", username.to_lowercase())
}

pub fn flight_profile(username: &str, skip_rail: bool) -> String {
   format!(
      "flight|profile|{}|{}",
      username.to_lowercase(),
      u8::from(skip_rail)
   )
}

#[cfg(test)]
mod tests {
   use super::{
      community_search,
      search,
      search_lists,
      search_users,
      tab,
   };

   #[test]
   fn letter_case_joins_searches_except_for_the_or_operator() {
      let either = r#"("Football" OR "Basketball") -filter:retweets min_replies:100"#;
      assert_eq!(
         search(either, "Latest", None),
         r#"search|("football" OR "basketball") -filter:retweets min_replies:100|Latest|"#
      );
      let keys: [fn(&str) -> String; 4] = [
         |query| search(query, "Latest", None),
         |query| community_search(query, true, None),
         |query| search_users(query, None),
         |query| search_lists(query, None),
      ];
      for key in keys {
         assert_ne!(key("cats OR dogs"), key("cats or dogs"));
         assert_eq!(key("Cats OR (Dogs)"), key("cats OR (dogs)"));
         // Only the whole word is the operator.
         assert_eq!(key("ORLANDO FOR"), key("orlando for"));
      }
   }

   #[test]
   fn community_results_are_separate_by_source_order_query_and_cursor() {
      let latest = community_search("Tea", true, Some("a|b"));
      assert_eq!(latest, community_search("tea", true, Some("a|b")));
      assert_ne!(latest, search("tea", "Latest", Some("a|b")));
      assert_ne!(latest, community_search("tea", false, Some("a|b")));
      assert_ne!(latest, community_search("tea|a", true, Some("b")));
      assert_ne!(latest, community_search("tea", true, None));
   }

   #[test]
   fn only_an_absent_cursor_uses_the_first_reposts_key() {
      let first = tab("42", "reposts", None);
      assert_eq!(first, "tab|42|reposts|");
      assert_ne!(first, tab("42", "reposts", Some("")));
      assert_ne!(first, tab("42", "reposts", Some("next")));
      assert_eq!(tab("42", "media", Some("")), tab("42", "media", None));
   }
}
