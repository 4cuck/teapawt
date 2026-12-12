//! NFL game page opened from the Sports tab. Highlights are the play clips.

use axum::{
   Router,
   extract::{
      Path,
      Query,
      State,
   },
   response::{
      Html,
      IntoResponse as _,
      Response,
   },
   routing::get,
};
use axum_extra::extract::CookieJar;
use serde::Deserialize;

use crate::{
   AppState,
   api::{
      self,
      ScheduledGame,
   },
   error::{
      Error,
      Result,
   },
   store::{
      FIRST_PAGE_FOR,
      GoodFor,
      keys as store_keys,
   },
   types::{
      Prefs,
      Tweet,
   },
   views::{
      game as game_view,
      layout,
   },
};

#[derive(Debug, Deserialize)]
struct GameQuery {
   page: Option<String>,
}

pub fn router() -> Router<AppState> {
   Router::new().route("/i/nfl/game/{id}", get(game))
}

pub async fn sports_games(state: &AppState) -> Vec<ScheduledGame> {
   let key = store_keys::nfl_schedule();
   match state
      .store
      .fetch_answer(key, None, GoodFor::Seconds(FIRST_PAGE_FOR), || {
         async {
            let data = state.api.nfl_schedule().await?;
            let games = api::parse_nfl_schedule(&data);
            if games.is_empty() {
               tracing::debug!(shape = %api::json_skeleton(&data), "nfl schedule had no games");
            }
            Ok(games)
         }
      })
      .await
   {
      Ok(games) => games,
      Err(err) => {
         tracing::debug!("nfl schedule failed: {err}");
         Vec::new()
      },
   }
}

async fn game(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(id): Path<String>,
   Query(query): Query<GameQuery>,
) -> Result<Response> {
   if !is_game_id(&id) {
      return Err(Error::InvalidUrl("Invalid game id".into()));
   }
   let page = match query.page.as_deref() {
      Some("top") => "top",
      Some("latest") => "latest",
      Some("stats") => "stats",
      _ => "highlights",
   };
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let game_key = store_keys::nfl_game(&id, page);
   let (game, tweets) = state
      .store
      .fetch_answer(
         &game_key,
         None,
         GoodFor::Seconds(crate::store::LIVE_EVENT_FOR),
         || async {
            let mut board_fut = Box::pin(state.api.nfl_game(&id));
            let mut timeline_fut = Box::pin(state.api.sports_game_top(&id));
            let mut landed_timeline = None;
            let board = loop {
               tokio::select! {
                  res = &mut board_fut => break res?,
                  res = &mut timeline_fut, if landed_timeline.is_none() => landed_timeline = Some(res),
               }
            };
            let mut parsed = api::parse_nfl_game(&board);
            parsed.id.clone_from(&id);
            if parsed.away.abbr.is_empty() && parsed.home.abbr.is_empty() {
               tracing::debug!(
                  game = %id,
                  shape = %api::json_skeleton(&board),
                  "nfl game scoreboard was empty"
               );
            }
            let mut tweets = if page == "highlights" && !parsed.highlight_ids.is_empty() {
               let mut clips_fut = Box::pin(crate::routes::helpers::get_cached_tweets_batch(
                  &state,
                  &parsed.highlight_ids,
               ));
               let clips_res = loop {
                  tokio::select! {
                     res = &mut clips_fut => break res,
                     res = &mut timeline_fut, if landed_timeline.is_none() => landed_timeline = Some(res),
                  }
               };
               match clips_res {
                  Ok(clips) => clips,
                  Err(err) => {
                     tracing::debug!("highlight clips failed: {err}");
                     Vec::new()
                  },
               }
            } else {
               Vec::new()
            };
            if tweets.is_empty() {
               let timeline = match landed_timeline {
                  Some(res) => res,
                  None => timeline_fut.await,
               };
               if let Ok(data) = timeline {
                  tweets = api::tweets_in_timeline(&data);
               }
            }
            if page == "latest" {
               tweets.sort_by_key(|tweet| std::cmp::Reverse(tweet.time));
            }
            if page == "highlights" {
               let clips: Vec<Tweet> = tweets
                  .iter()
                  .filter(|tweet| tweet.video.is_some() || !tweet.gifs.is_empty())
                  .cloned()
                  .collect();
               if !clips.is_empty() {
                  tweets = clips;
               }
            }
            Ok((parsed, tweets))
         },
      )
      .await?;
   let content = game_view::render_game_page(&game, &tweets, page, &state.config, &prefs);
   let title = if game.away.abbr.is_empty() {
      "Game highlights".to_owned()
   } else {
      format!("{} at {} highlights", game.away.abbr, game.home.abbr)
   };
   let referer = format!("/i/nfl/game/{id}?page={page}");
   let canonical = format!("https://x.com/i/nfl/game/{id}?page={page}");
   let markup = layout::PageLayout::new(&state.config, &title, content)
      .description("Game highlights, without an account or tracking.")
      .prefs(&prefs)
      .referer(&referer)
      .canonical(&canonical)
      .render();
   let mut response = Html(markup.into_string()).into_response();
   super::helpers::set_edge_ttl(&mut response, 300);
   Ok(response)
}

fn is_game_id(id: &str) -> bool {
   (15..=20).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_digit())
}
