//! Administrator dashboard for `PayGate` revenue, invoices, and on-demand
//! payment status checks (`/admin/stats/paygate`).

use std::fmt::Write as _;

use axum::{
   Form,
   Router,
   extract::{
      Query,
      State,
   },
   http::{
      HeaderMap,
      HeaderValue,
      StatusCode,
      header,
   },
   response::{
      Html,
      IntoResponse as _,
      Redirect,
      Response,
   },
   routing::{
      get,
      post,
   },
};
use axum_extra::extract::CookieJar;
use serde::Deserialize;

use super::import::{
   administrator,
   cross_origin,
};
use crate::{
   AppState,
   paygate,
   paygate_ledger::PayGateFilter,
   types::Prefs,
   utils::host::current_origin,
   views::admin_stats::{
      self as view,
      PAYGATE_ADMIN_PATH,
      PAYGATE_CHECK_PATH,
   },
};

#[derive(Default, Deserialize)]
struct PageQuery {
   #[serde(default)]
   range:    String,
   #[serde(default)]
   status:   String,
   #[serde(default)]
   kind:     String,
   #[serde(default)]
   provider: String,
   #[serde(default, rename = "q")]
   query:    String,
   notice:   Option<String>,
   error:    Option<String>,
}

#[derive(Default, Deserialize)]
struct CheckForm {
   #[serde(default)]
   id:     String,
   #[serde(default)]
   ticker: String,
}

pub(super) fn router() -> Router<AppState> {
   Router::new()
      .route(PAYGATE_ADMIN_PATH, get(page))
      .route(PAYGATE_CHECK_PATH, post(check_invoice))
}

fn no_store(mut response: Response) -> Response {
   response.headers_mut().insert(
      header::CACHE_CONTROL,
      HeaderValue::from_static("private, no-store"),
   );
   response
}

fn redirect_with(param: &str, message: &str) -> Response {
   let mut ser = form_urlencoded::Serializer::new(String::new());
   ser.append_pair(param, message);
   no_store(Redirect::to(&format!("{PAYGATE_ADMIN_PATH}?{}", ser.finish())).into_response())
}

async fn page(
   State(state): State<AppState>,
   jar: CookieJar,
   Query(query): Query<PageQuery>,
) -> Response {
   let theme = Prefs::from_cookies(&jar, &state.config).theme;
   if !administrator(&state, &jar).await {
      return no_store((StatusCode::FORBIDDEN, Html(view::forbidden(&theme).into_string())).into_response());
   }
   let filter = PayGateFilter {
      range:    query.range,
      status:   query.status,
      kind:     query.kind,
      provider: query.provider,
      query:    query.query,
   };
   let panel = state
      .paygate_ledger
      .panel(&state.config.donations.paygate, filter)
      .await;
   let markup = view::paygate(
      &theme,
      &panel,
      query.notice.as_deref(),
      query.error.as_deref(),
   );
   no_store(Html(markup.into_string()).into_response())
}

async fn check_invoice(
   State(state): State<AppState>,
   jar: CookieJar,
   headers: HeaderMap,
   Form(form): Form<CheckForm>,
) -> Response {
   let origin = current_origin(state.config.url_prefix());
   if cross_origin(&headers, &origin) {
      return no_store(StatusCode::FORBIDDEN.into_response());
   }
   if !administrator(&state, &jar).await {
      return no_store(StatusCode::FORBIDDEN.into_response());
   }

   let id = form.id.trim();
   if id.is_empty() {
      return redirect_with("error", "Missing invoice id.");
   }
   let row = match state.paygate_ledger.invoice(id).await {
      Ok(Some(row)) => row,
      Ok(None) => return redirect_with("error", &format!("Invoice {id} was not found.")),
      Err(err) => return redirect_with("error", &format!("Could not read invoice {id}: {err}")),
   };
   if row.ipn_token.is_empty() {
      return redirect_with("error", &format!("Invoice {id} has no saved ipn_token."));
   }

   let ticker = (!form.ticker.trim().is_empty()).then_some(form.ticker.trim());
   match paygate::check_payment_status(
      &state.config.donations.paygate,
      &row.provider,
      &row.checkout_domain,
      &row.ipn_token,
      ticker,
   )
   .await
   {
      Ok(status) => {
         let mut msg = format!("Invoice {id}: PayGate reports status={}", status.status);
         if !status.value_coin.is_empty() {
            let _ = write!(msg, ", value_coin={}", status.value_coin);
         }
         if !status.coin.is_empty() {
            let _ = write!(msg, ", coin={}", status.coin);
         }
         if !status.txid_in.is_empty() {
            let _ = write!(msg, ", txid_in={}", status.txid_in);
         }
         if !status.txid_out.is_empty() {
            let _ = write!(msg, ", txid_out={}", status.txid_out);
         }
         redirect_with("notice", &msg)
      },
      Err(err) => redirect_with("error", &format!("Status check for {id} failed: {}", err.0)),
   }
}
