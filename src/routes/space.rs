//! `/i/spaces/{id}`: a Space's page.

use axum::{
   Router,
   extract::{
      Path,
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

use crate::{
   AppState,
   error::Result,
   store::{
      GoodFor,
      LIVE_EVENT_FOR,
      keys as store_keys,
   },
   types::Prefs,
   views::{
      layout,
      space as space_view,
   },
};

/// A Space's id is letters and digits, not a snowflake, so the parameter is
/// not named `id`: the id guard would refuse it.
pub fn router() -> Router<AppState> {
   Router::new()
      .route("/i/spaces/{space_id}", get(space))
      // The address X hands out when a Space is shared.
      .route("/i/spaces/{space_id}/peek", get(space))
}

async fn space(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(space_id): Path<String>,
) -> Result<Response> {
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let key = store_keys::space(&space_id);
   let space = state
      .store
      .fetch_answer(&key, None, GoodFor::Seconds(LIVE_EVENT_FOR), || {
         state.api.get_space(&space_id)
      })
      .await?;
   let content = space_view::render_space(&space, &state.config, &prefs);
   let description = space_view::describe(&space);
   let canonical = format!("https://x.com/i/spaces/{}", space.id);
   let referer = format!("/i/spaces/{}", space.id);
   let markup = layout::PageLayout::new(&state.config, &space.title, content)
      .prefs(&prefs)
      .description(&description)
      .canonical(&canonical)
      .referer(&referer)
      .render();
   let mut response = Html(markup.into_string()).into_response();
   super::helpers::set_edge_ttl(&mut response, 300);
   Ok(response)
}
