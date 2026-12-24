//! Compact Search Pass reads backed by the same feeds and stories as the site.

use axum::extract::State;
use serde::Serialize;

use super::{
   ApiQuery,
   Checked,
   Page,
   PageParams,
   Pass,
   Post,
   Refusal,
   Reply,
   Segment,
   TweetFields,
   UserFields,
   empty_ref,
   json_ok,
   numeric_id,
   post,
   posts_body,
};
use crate::{
   AppState,
   routes::{
      explore as feeds,
      helpers,
      sections,
      trending as stories,
   },
   types::{
      ExploreFeed,
      ExploreItem,
      ExploreTab,
      SECTIONS,
      Section,
      Trend,
      TrendStory,
      normalize_slug,
      section_named,
   },
};

pub(super) fn tab(raw: &str) -> Checked<String> {
   normalize_slug(raw).ok_or_else(|| Refusal::invalid("Invalid explore tab."))
}

pub(super) fn section(raw: &str) -> Checked<&'static Section> {
   section_named(raw)
      .ok_or_else(|| Refusal::invalid("Unknown section. GET /api/timeline lists every one."))
}

fn story_id(raw: &str) -> Checked<&str> {
   if !stories::is_story_id(raw) {
      return Err(Refusal::invalid("Invalid trending story id."));
   }
   numeric_id(raw, "a story")
}

/// The tabs of the Explore page, each named the way [`explore`] takes it.
pub(super) async fn explore_tabs(_: Pass, State(state): State<AppState>) -> Reply {
   let tabs = feeds::tabs_for(&state, &[]).await;
   Ok(json_ok(&tab_page(&tabs)))
}

pub(super) async fn explore(
   _: Pass,
   State(state): State<AppState>,
   Segment(raw): Segment,
   ApiQuery(params): ApiQuery<PageParams>,
) -> Reply {
   let slug = tab(&raw)?;
   let after = params.cursor()?;
   if slug == "for-you" && after.is_some() {
      return Err(Refusal::invalid("The for-you tab has no further pages."));
   }
   let fields = params.post_fields()?;
   let feed = feeds::load_explore(&state, &slug, after).await?;
   feeds::remember_posts(&state, &feed);
   Ok(json_ok(&explore_page(&feed, after, &fields)))
}

pub(super) async fn trending(
   _: Pass,
   State(state): State<AppState>,
   Segment(id): Segment,
   ApiQuery(params): ApiQuery<PageParams>,
) -> Reply {
   let id = story_id(&id)?;
   let after = params.cursor()?;
   let fields = params.post_fields()?;
   let story = stories::load_story_page(&state, id, after).await?;
   helpers::remember_tweets(&state, &story.tweets);
   Ok(json_ok(&story_page(&story, after, &fields)))
}

/// The sections of `/timeline`, each named the way [`timeline`] takes it.
pub(super) async fn timeline_sections(_: Pass) -> Reply {
   Ok(json_ok(&Page::new(
      SECTIONS.iter().map(SectionRow::from).collect(),
      None,
      None,
   )))
}

pub(super) async fn timeline(
   _: Pass,
   State(state): State<AppState>,
   Segment(raw): Segment,
   ApiQuery(params): ApiQuery<PageParams>,
) -> Reply {
   let section = section(&raw)?;
   let after = params.cursor()?;
   let (tweets, users) = params.post_fields()?;
   let page = sections::load(&state, section, after).await?;
   Ok(posts_body(&state, page, &tweets, &users, after))
}

#[derive(Serialize)]
struct SectionRow {
   /// What the path and the socket call `section`.
   section: &'static str,
   label:   &'static str,
   group:   &'static str,
}

impl From<&Section> for SectionRow {
   fn from(section: &Section) -> Self {
      Self {
         section: section.slug,
         label:   section.label,
         group:   section.group,
      }
   }
}

#[derive(Serialize)]
struct TabRow<'a> {
   /// What the path and the socket call `tab`.
   tab:   &'a str,
   label: &'a str,
}

fn tab_page(tabs: &[ExploreTab]) -> Page<TabRow<'_>> {
   let rows = tabs
      .iter()
      .map(|tab| {
         TabRow {
            tab:   &tab.slug,
            label: &tab.label,
         }
      })
      .collect();
   Page::new(rows, None, None)
}

/// The same topic may appear in Explore or beside a related story. Only
/// offer a story id that the HTTP and socket readers can actually follow.
#[derive(Serialize)]
struct Topic<'a> {
   name:     &'a str,
   #[serde(skip_serializing_if = "empty_ref")]
   query:    &'a str,
   #[serde(skip_serializing_if = "Option::is_none")]
   story_id: Option<&'a str>,
   #[serde(skip_serializing_if = "empty_ref")]
   category: &'a str,
   #[serde(skip_serializing_if = "empty_ref")]
   detail:   &'a str,
   #[serde(skip_serializing_if = "empty_ref")]
   image:    &'a str,
}

fn topic(trend: &Trend) -> Topic<'_> {
   Topic {
      name:     &trend.name,
      query:    &trend.query,
      story_id: story_id(&trend.story_id).ok(),
      category: &trend.category,
      detail:   &trend.detail,
      image:    &trend.image,
   }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ExploreRow<'a> {
   Header { title: &'a str },
   Trend(Topic<'a>),
   Tweet(Box<Post>),
}

fn explore_page<'a>(
   feed: &'a ExploreFeed,
   after: Option<&str>,
   (tweets, users): &(TweetFields, UserFields),
) -> Page<ExploreRow<'a>> {
   let rows = feed
      .items
      .iter()
      .map(|item| {
         match item {
            ExploreItem::Header(title) => ExploreRow::Header { title },
            ExploreItem::Trend(trend) => ExploreRow::Trend(topic(trend)),
            ExploreItem::Tweet(tweet) => {
               ExploreRow::Tweet(Box::new(post(tweet, tweets, users, false)))
            },
         }
      })
      .collect();
   let next = feed.bottom.clone().filter(|_| !feed.items.is_empty());
   Page::new(rows, next, after)
}

#[derive(Serialize)]
struct StoryPage<'a> {
   #[serde(flatten)]
   posts: Page<Post>,
   story: StoryHeader<'a>,
}

#[derive(Serialize)]
struct StoryHeader<'a> {
   id:      &'a str,
   #[serde(skip_serializing_if = "empty_ref")]
   title:   &'a str,
   #[serde(skip_serializing_if = "empty_ref")]
   summary: &'a str,
   #[serde(skip_serializing_if = "empty_ref")]
   updated: &'a str,
   #[serde(skip_serializing_if = "Vec::is_empty")]
   related: Vec<Topic<'a>>,
}

fn story_page<'a>(
   story: &'a TrendStory,
   after: Option<&str>,
   (tweets, users): &(TweetFields, UserFields),
) -> StoryPage<'a> {
   let posts = story
      .tweets
      .iter()
      .map(|tweet| post(tweet, tweets, users, false))
      .collect();
   let next = story
      .bottom
      .clone()
      .filter(|_| !story.timeline_id.is_empty() && !story.tweets.is_empty());
   StoryPage {
      posts: Page::new(posts, next, after),
      story: StoryHeader {
         id:      &story.id,
         title:   &story.title,
         summary: &story.summary,
         updated: &story.updated,
         related: story.related.iter().map(topic).collect(),
      },
   }
}

#[cfg(test)]
mod tests {
   use serde_json::{
      json,
      to_value,
   };

   use super::*;
   use crate::types::{
      Tweet,
      merge_tabs,
   };

   const STORY: &str = "1900000000000000011";

   #[test]
   fn listed_tabs_are_ready_to_send_back_as_a_tab() {
      let found = ExploreTab {
         slug:  "business_news".into(),
         label: "Business News".into(),
      };
      let tabs = merge_tabs(&[found]);
      let body = to_value(tab_page(&tabs)).unwrap();
      let rows = body["data"].as_array().unwrap();
      assert_eq!(rows[0], json!({"tab": "for-you", "label": "For you"}));
      // A tab an account turned on is listed with the ones always there.
      for name in [
         "business_news",
         "trending",
         "news",
         "sports",
         "entertainment",
         "highlights",
      ] {
         assert!(rows.iter().any(|row| row["tab"] == name), "{name}");
      }
      for row in rows {
         let name = row["tab"].as_str().unwrap();
         assert_eq!(tab(name).unwrap(), name);
         assert!(!row["label"].as_str().unwrap().is_empty());
      }
      assert_eq!(body["meta"], json!({"result_count": rows.len()}));
   }

   #[test]
   fn topic_paths_accept_only_single_segments_and_usable_story_ids() {
      assert_eq!(tab("For_You").unwrap(), "for-you");
      assert_eq!(tab("News").unwrap(), "news");
      for invalid in [
         "",
         "..",
         "news/rss",
         "news?x",
         "news%2Ftop",
         &"x".repeat(41),
      ] {
         assert!(tab(invalid).is_err(), "{invalid}");
      }
      assert_eq!(story_id(STORY).unwrap(), STORY);
      for invalid in ["1", "19000000000000000x", "19000000000000000111"] {
         assert!(story_id(invalid).is_err(), "{invalid}");
      }
   }

   #[test]
   fn explore_topics_lead_to_story_pages_with_the_same_compact_posts() {
      let trend = Trend {
         name: "Lunar launch".into(),
         query: "Moon".into(),
         story_id: STORY.into(),
         ..Trend::default()
      };
      let tweet = Tweet {
         id: 9_007_199_254_740_993,
         text: "Liftoff".into(),
         available: true,
         ..Tweet::default()
      };
      let fields = PageParams {
         tweet_fields: Some("id,text".into()),
         ..PageParams::default()
      }
      .post_fields()
      .unwrap();
      let feed = ExploreFeed {
         items: vec![
            ExploreItem::Header("News".into()),
            ExploreItem::Trend(trend),
            ExploreItem::Tweet(Box::new(tweet.clone())),
         ],
         bottom: Some("sent".into()),
         ..ExploreFeed::default()
      };
      let rows = to_value(explore_page(&feed, Some("sent"), &fields)).unwrap();
      assert_eq!(
         rows,
         json!({
            "data": [
               {"type":"header","title":"News"},
               {"type":"trend","name":"Lunar launch","query":"Moon","story_id":STORY},
               {"type":"tweet","id":"9007199254740993","text":"Liftoff"}
            ],
            "meta":{"result_count":3}
         })
      );

      let mut story = TrendStory {
         id: STORY.into(),
         title: "Lunar launch".into(),
         tweets: vec![tweet],
         related: vec![Trend {
            name: "Space".into(),
            ..Trend::default()
         }],
         timeline_id: "internal-timeline".into(),
         bottom: Some("a+/=".into()),
         ..TrendStory::default()
      };
      assert_eq!(
         to_value(story_page(&story, None, &fields)).unwrap(),
         json!({
            "data":[{"id":"9007199254740993","text":"Liftoff"}],
            "story":{"id":STORY,"title":"Lunar launch","related":[{"name":"Space"}]},
            "meta":{"result_count":1,"cursor":"a+/="}
         })
      );
      assert!(
         story_page(&story, Some("a+/="), &fields)
            .posts
            .meta
            .cursor
            .is_none()
      );
      story.timeline_id.clear();
      assert!(
         story_page(&story, None, &fields)
            .posts
            .meta
            .cursor
            .is_none()
      );
   }
}
