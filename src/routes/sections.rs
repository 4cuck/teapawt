//! `/timeline` and `/timeline/{section}`: X's topic timelines.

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
      Redirect,
      Response,
   },
   routing::get,
};
use axum_extra::extract::CookieJar;
use serde::Deserialize;

use super::helpers;
use crate::{
   AppState,
   error::{
      Error,
      Result,
   },
   store::{
      GoodFor,
      LATER_PAGE_FOR,
      keys as store_keys,
   },
   types::{
      Prefs,
      Section,
      Timeline,
      section_named,
   },
   utils::formatters,
   views::{
      layout,
      sections as view,
   },
};

/// How long a first page is reused. These move faster than a profile does.
const FIRST_FOR: i64 = 5 * 60;
const FIRST_EDGE_TTL: u64 = 120;
/// The list of sections changes only with a build.
const INDEX_EDGE_TTL: u64 = 3600;

#[derive(Debug, Deserialize)]
struct SectionQuery {
   cursor: Option<String>,
   scroll: Option<String>,
}

pub fn router() -> Router<AppState> {
   Router::new()
      .route("/timeline", get(index))
      .route("/timeline/", get(|| async { Redirect::permanent("/timeline") }))
      .route("/timeline/{section}", get(section))
}

async fn index(State(state): State<AppState>, jar: CookieJar) -> Response {
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let markup = layout::PageLayout::new(&state.config, "Timelines", view::render_index())
      .description(
         "Read X by section: news, politics, sports, technology, music and more, without an \
          account.",
      )
      .prefs(&prefs)
      .canonical("https://x.com/home")
      .referer("/timeline")
      .render();
   let mut response = Html(markup.into_string()).into_response();
   helpers::set_edge_ttl(&mut response, INDEX_EDGE_TTL);
   response
}

async fn section(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(raw): Path<String>,
   Query(query): Query<SectionQuery>,
) -> Result<Response> {
   let section =
      section_named(&raw).ok_or_else(|| Error::NotFound("There is no such section.".into()))?;
   let path = view::section_href(section);
   if raw != section.slug {
      return Ok(Redirect::permanent(&path).into_response());
   }
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let cursor = query.cursor.as_deref().filter(|cursor| !cursor.is_empty());
   if cursor.is_some_and(|cursor| !super::trending::acceptable_cursor(cursor)) {
      return Err(Error::InvalidUrl("Invalid cursor".into()));
   }
   let timeline = match load(&state, section, cursor).await {
      Ok(timeline) => timeline,
      Err(err) => return Ok(helpers::api_error_titled(&state.config, &err, section.label)),
   };
   let continuation = cursor.is_some();
   let markup = if query.scroll.as_deref() == Some("true") {
      view::render_posts(section, &timeline, &state.config, &prefs, continuation)
   } else {
      let title = format!("{} · Timelines", section.label);
      let description = format!("The latest {} posts on X, without an account.", section.label);
      let referer = cursor.map_or_else(
         || path.clone(),
         |cursor| formatters::cursor_url(&path, cursor),
      );
      let content = view::render_section(section, &timeline, &state.config, &prefs, continuation);
      layout::PageLayout::new(&state.config, &title, content)
         .description(&description)
         .prefs(&prefs)
         .canonical("https://x.com/home")
         .referer(&referer)
         .render()
   };
   let mut response = Html(markup.into_string()).into_response();
   helpers::set_edge_ttl(
      &mut response,
      if continuation {
         helpers::CURSOR_EDGE_TTL
      } else {
         FIRST_EDGE_TTL
      },
   );
   Ok(response)
}

/// One page of a section, kept for the site and the API alike.
pub(super) async fn load(
   state: &AppState,
   section: &Section,
   cursor: Option<&str>,
) -> Result<Timeline> {
   let key = store_keys::section(section.slug, cursor);
   let good = GoodFor::Seconds(if cursor.is_some() {
      LATER_PAGE_FOR
   } else {
      FIRST_FOR
   });
   state
      .store
      .fetch_answer(&key, None, good, || async {
         let timeline = state.api.section_timeline(section.tag, cursor).await?;
         for thread in &timeline.content {
            helpers::remember_tweets(state, thread);
         }
         Ok(timeline)
      })
      .await
}
