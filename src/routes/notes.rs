use std::collections::{
   HashMap,
   HashSet,
   VecDeque,
};

use axum::{
   Router,
   extract::{
      Path,
      State,
   },
   response::{
      Html,
      IntoResponse,
   },
   routing::get,
};
use axum_extra::extract::CookieJar;
use maud::html;
use tokio::task::JoinSet;

use crate::{
   AppState,
   api::budget,
   error::Result,
   routes::helpers,
   store::{
      FIRST_PAGE_FOR,
      GoodFor,
      keys as store_keys,
   },
   types::{
      ArticleBlockType,
      ArticleEntityType,
      Prefs,
   },
   utils::formatters,
   views::{
      layout::PageLayout,
      notes as notes_view,
   },
};

pub fn router() -> Router<AppState> {
   Router::new()
      .route("/{username}/article/{id}", get(show_note))
      .route("/i/article/{id}", get(show_note_by_id))
}

/// Serves `/i/article/{id}` using only the tweet ID.
async fn show_note_by_id(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(id): Path<String>,
) -> Result<impl IntoResponse> {
   show_note_inner(state, jar, id).await
}

/// Serves `/{username}/article/{id}` with username context.
async fn show_note(
   State(state): State<AppState>,
   jar: CookieJar,
   Path((_username, id)): Path<(String, String)>,
) -> Result<impl IntoResponse> {
   show_note_inner(state, jar, id).await
}

async fn show_note_inner(state: AppState, jar: CookieJar, id: String) -> Result<impl IntoResponse> {
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let article_key = store_keys::article(&id);
   let article_good =
      helpers::numeric_owner(&id).map_or(GoodFor::Seconds(FIRST_PAGE_FOR), GoodFor::Post);
   let article = state
      .store
      .fetch_answer(&article_key, None, article_good, || {
         async {
            let (tweet, article) = state.api.get_article_tweet(&id).await?;
            state.store.keep_answer(
               &store_keys::tweet(&id),
               helpers::numeric_owner(&tweet.user.id),
               &tweet,
            );
            helpers::remember_user_id(&state, &article.user);
            Ok(article)
         }
      })
      .await?;

   // Hydrate embedded tweets via Postgres `answers` first, batching only missing
   // IDs through `TweetResultsByRestIds`, falling back to cached single-tweet
   // lookups for any IDs not returned.
   let mut seen = HashSet::new();
   let all_ids = article
      .entities
      .iter()
      .filter(|entity| entity.entity_type == ArticleEntityType::Tweet)
      .filter(|entity| !entity.tweet_id.is_empty())
      .filter(|entity| seen.insert(entity.tweet_id.clone()))
      .map(|entity| entity.tweet_id.clone())
      .collect::<Vec<_>>();

   let mut tweets = HashMap::new();
   if !all_ids.is_empty()
      && let Ok(hydrated) = helpers::get_cached_tweets_batch(&state, &all_ids).await
   {
      for tweet in hydrated {
         tweets.insert(tweet.id, tweet);
      }
   }

   let mut tweet_ids = all_ids
      .into_iter()
      .filter(|id| {
         id.parse::<i64>()
            .is_ok_and(|numeric| !tweets.contains_key(&numeric))
      })
      .collect::<VecDeque<_>>();

   let mut tasks = JoinSet::new();
   for _ in 0..8 {
      let Some(tweet_id) = tweet_ids.pop_front() else {
         break;
      };
      let state = state.clone();
      tasks.spawn(budget::scoped(async move {
         helpers::get_cached_tweet(&state, &tweet_id).await
      }));
   }
   while let Some(joined) = tasks.join_next().await {
      if let Ok(Ok(tweet)) = joined {
         tweets.insert(tweet.id, tweet);
      }
      if let Some(tweet_id) = tweet_ids.pop_front() {
         let state = state.clone();
         tasks.spawn(budget::scoped(async move {
            helpers::get_cached_tweet(&state, &tweet_id).await
         }));
      }
   }

   let content = notes_view::render_note(&article, &tweets, &state.config, Some(&prefs));

   // Build OG description from the first unstyled paragraph text
   let description = article
      .paragraphs
      .iter()
      .find(|para| para.base_type == ArticleBlockType::Unstyled && !para.text.is_empty())
      .map(|para| {
         if para.text.len() > 200 {
            let mut end = 200;
            while !para.text.is_char_boundary(end) {
               end -= 1;
            }
            format!("{}…", &para.text[..end])
         } else {
            para.text.clone()
         }
      })
      .unwrap_or_default();

   // Proxy the og:image cover through the media pipeline
   let og_image = if article.cover_image.is_empty() {
      String::new()
   } else {
      formatters::join_base(
         &crate::utils::host::current_origin(state.config.url_prefix()),
         &formatters::get_pic_url(
            &article.cover_image,
            state.config.config.base64_media,
            prefs.proxy_media,
         ),
      )
   };

   // twitter:card = summary_large_image for big cover preview in Discord/etc
   let head_extra = html! {
      @if !article.cover_image.is_empty() {
         meta name="twitter:card" content="summary_large_image";
      }
   };

   let markup = PageLayout::new(&state.config, &article.title, content)
      .prefs(&prefs)
      .description(&description)
      .og_image(&og_image)
      .head_extra(&head_extra)
      .render();

   let mut response = Html(markup.into_string()).into_response();
   helpers::set_edge_ttl(&mut response, helpers::post_edge_ttl(&id));
   Ok(response)
}
