//! Persistent PostgreSQL ledger of `PayGate` invoices and confirmed payouts for
//! `/admin/stats/paygate`.
//!
//! Tracks every `PayGate` crypto and card checkout created across `/donate` and
//! `/search-pass`, records callback settlement details (`coin`, `value_coin`,
//! `value_forwarded_coin`, `txid_in`, `txid_out`, `address_in`), and aggregates
//! revenue by time window, source, payment method, coin, and checkout domain.

use std::{
   collections::BTreeMap,
   env,
   sync::Arc,
   time::Duration,
};

use tokio::{
   sync::Mutex,
   time::timeout,
};
use tokio_postgres::{
   Client,
   NoTls,
};

use crate::config::PayGateDonationConfig;

const DEFAULT_URL: &str = "host=/var/run/postgresql user=teapot dbname=teapot";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const ROW_LIMIT: usize = 200;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS paygate_invoices (
   id text PRIMARY KEY,
   kind text NOT NULL,
   provider text NOT NULL,
   status text NOT NULL DEFAULT 'pending',
   requested_cents bigint NOT NULL DEFAULT 0,
   received_cents bigint NOT NULL DEFAULT 0,
   coin text NOT NULL DEFAULT '',
   value_coin text NOT NULL DEFAULT '',
   value_forwarded_coin text NOT NULL DEFAULT '',
   txid_in text NOT NULL DEFAULT '',
   txid_out text NOT NULL DEFAULT '',
   address_in text NOT NULL DEFAULT '',
   ipn_token text NOT NULL DEFAULT '',
   checkout_domain text NOT NULL DEFAULT '',
   origin text NOT NULL DEFAULT '',
   email text NOT NULL DEFAULT '',
   error_message text NOT NULL DEFAULT '',
   created_at bigint NOT NULL,
   paid_at bigint NOT NULL DEFAULT 0,
   callbacks_count integer NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS paygate_invoices_created_idx
   ON paygate_invoices (created_at DESC);
CREATE INDEX IF NOT EXISTS paygate_invoices_status_idx
   ON paygate_invoices (status, paid_at DESC);
";

#[derive(Clone)]
pub struct PayGateLedger {
   url: String,
   db:  Arc<Mutex<Option<Client>>>,
}

#[derive(Debug, Clone)]
pub struct NewInvoice<'a> {
   pub id:              &'a str,
   pub kind:            &'a str,
   pub provider:        &'a str,
   pub requested_cents: i64,
   pub checkout_domain: &'a str,
   pub origin:          &'a str,
   pub email:           &'a str,
   pub ipn_token:       &'a str,
   pub address_in:      &'a str,
}

#[derive(Debug, Clone)]
pub struct CallbackUpdate<'a> {
   pub id:                   &'a str,
   pub kind:                 &'a str,
   pub provider:             &'a str,
   pub status:               &'a str,
   pub requested_cents:      i64,
   pub received_cents:       i64,
   pub coin:                 &'a str,
   pub value_coin:           &'a str,
   pub value_forwarded_coin: &'a str,
   pub txid_in:              &'a str,
   pub txid_out:             &'a str,
   pub address_in:           &'a str,
   pub origin:               &'a str,
}

#[derive(Debug, Clone, Default)]
pub struct PayGateFilter {
   /// `"24h"`, `"7d"`, `"30d"`, or `"all"`.
   pub range:    String,
   /// `"all"`, `"paid"`, `"pending"`, `"short"`, or `"failed"`.
   pub status:   String,
   /// `"all"`, `"search_pass"`, or `"donation"`.
   pub kind:     String,
   /// `"all"`, `"paygate_crypto"`, or `"paygate_card"`.
   pub provider: String,
   /// Substring search over invoice id, coin, domain, txids, or email.
   pub query:    String,
}

impl PayGateFilter {
   pub fn normalized(mut self) -> Self {
      self.range = match self.range.trim().to_ascii_lowercase().as_str() {
         "24h" | "1d" => "24h".to_owned(),
         "7d" => "7d".to_owned(),
         "30d" => "30d".to_owned(),
         _ => "all".to_owned(),
      };
      self.status = match self.status.trim().to_ascii_lowercase().as_str() {
         "paid" => "paid".to_owned(),
         "sent" => "sent".to_owned(),
         "pending" => "pending".to_owned(),
         "short" => "short".to_owned(),
         "failed" => "failed".to_owned(),
         _ => "all".to_owned(),
      };
      self.kind = match self.kind.trim().to_ascii_lowercase().as_str() {
         "search_pass" | "pass" => "search_pass".to_owned(),
         "account_shop" | "accounts" | "shop" => "account_shop".to_owned(),
         "donation" | "donate" => "donation".to_owned(),
         _ => "all".to_owned(),
      };
      self.provider = match self.provider.trim().to_ascii_lowercase().as_str() {
         "paygate_crypto" | "crypto" => "paygate_crypto".to_owned(),
         "paygate_card" | "card" => "paygate_card".to_owned(),
         _ => "all".to_owned(),
      };
      self.query = self.query.trim().to_owned();
      self
   }

   pub fn cutoff_unix(&self, now: i64) -> Option<i64> {
      match self.range.as_str() {
         "24h" => Some(now - 86_400),
         "7d" => Some(now - 7 * 86_400),
         "30d" => Some(now - 30 * 86_400),
         _ => None,
      }
   }
}

#[derive(Debug, Clone, Default)]
pub struct BucketStats {
   pub created:         u64,
   pub paid:            u64,
   pub pending:         u64,
   pub short:           u64,
   pub failed:          u64,
   pub requested_cents: i64,
   pub received_cents:  i64,
}

impl BucketStats {
   pub fn add(&mut self, row: &PayGateInvoiceRow) {
      self.created += 1;
      self.requested_cents = self.requested_cents.saturating_add(row.requested_cents.max(0));
      match row.status.as_str() {
         "paid" => {
            self.paid += 1;
            self.received_cents = self.received_cents.saturating_add(row.received_cents.max(0));
         },
         "pending" | "sent" => self.pending += 1,
         "short" => {
            self.short += 1;
            self.received_cents = self.received_cents.saturating_add(row.received_cents.max(0));
         },
         "failed" => self.failed += 1,
         _ => {},
      }
   }

   pub fn conversion_percent(&self) -> f64 {
      let denom = self.created.saturating_sub(self.failed);
      if denom == 0 {
         return 0.0;
      }
      #[expect(clippy::cast_precision_loss, reason = "invoice counts fit easily in f64")]
      let pct = (self.paid as f64) * 100.0 / (denom as f64);
      pct
   }
}

#[derive(Debug, Clone)]
pub struct CoinSummary {
   pub coin:            String,
   pub payments:        u64,
   pub total_coin:      f64,
   pub total_forwarded: f64,
   pub received_cents:  i64,
   pub last_paid_at:    i64,
}

#[derive(Debug, Clone)]
pub struct DomainSummary {
   pub checkout_domain: String,
   pub api_endpoint:    String,
   pub stats:           BucketStats,
}

#[derive(Debug, Clone)]
pub struct PayGateInvoiceRow {
   pub id:                   String,
   pub kind:                 String,
   pub provider:             String,
   pub status:               String,
   pub requested_cents:      i64,
   pub received_cents:       i64,
   pub coin:                 String,
   pub value_coin:           String,
   pub value_forwarded_coin: String,
   pub txid_in:              String,
   pub txid_out:             String,
   pub address_in:           String,
   pub ipn_token:            String,
   pub checkout_domain:      String,
   pub origin:               String,
   pub email:                String,
   pub error_message:        String,
   pub created_at:           i64,
   pub paid_at:              i64,
   pub callbacks_count:      i32,
}

#[derive(Debug, Clone, Default)]
pub struct PayGatePanel {
   pub crypto_enabled: bool,
   pub card_enabled:   bool,
   pub wallets:        Vec<(String, String)>,
   pub all_time:       BucketStats,
   pub last_24h:       BucketStats,
   pub last_7d:        BucketStats,
   pub last_30d:       BucketStats,
   pub window:         BucketStats,
   pub search_passes:  BucketStats,
   pub account_shop:   BucketStats,
   pub donations:      BucketStats,
   pub crypto_flow:    BucketStats,
   pub card_flow:      BucketStats,
   pub by_coin:        Vec<CoinSummary>,
   pub by_domain:      Vec<DomainSummary>,
   pub invoices:       Vec<PayGateInvoiceRow>,
   pub total_matching: usize,
   pub filter:         PayGateFilter,
   pub store_error:    Option<String>,
}

fn now_unix() -> i64 {
   time::OffsetDateTime::now_utc().unix_timestamp()
}

impl PayGateLedger {
   pub fn open() -> Self {
      let url = env::var("TEAPOT_LIMITS_DATABASE_URL")
         .ok()
         .map(|value| value.trim().to_owned())
         .filter(|value| !value.is_empty())
         .unwrap_or_else(|| DEFAULT_URL.to_owned());
      Self {
         url,
         db: Arc::new(Mutex::new(None)),
      }
   }

   /// Ensure the schema exists at startup (best-effort; never blocks startup
   /// if Postgres is momentarily down).
   pub async fn init(&self) {
      if let Err(err) = self.ensure_connected().await {
         tracing::warn!("paygate ledger postgres init deferred: {err}");
      }
   }

   async fn ensure_connected(&self) -> Result<(), String> {
      let mut guard = self.db.lock().await;
      if let Some(client) = guard.as_ref()
         && !client.is_closed()
      {
         return Ok(());
      }
      let connected = timeout(CONNECT_TIMEOUT, tokio_postgres::connect(&self.url, NoTls))
         .await
         .map_err(|_| "postgres connect timed out".to_owned())?
         .map_err(|err| format!("postgres connect failed: {err}"))?;
      let (client, connection) = connected;
      tokio::spawn(async move {
         if let Err(err) = connection.await {
            tracing::warn!("paygate ledger postgres connection closed: {err}");
         }
      });
      client
         .batch_execute(SCHEMA)
         .await
         .map_err(|err| format!("postgres schema init failed: {err}"))?;
      *guard = Some(client);
      Ok(())
   }

   async fn reset_connection(&self) {
      let mut guard = self.db.lock().await;
      *guard = None;
   }

   pub async fn record_created(&self, invoice: &NewInvoice<'_>) {
      if let Err(err) = self.record_created_inner(invoice).await {
         tracing::warn!(invoice = invoice.id, "paygate ledger record_created failed: {err}");
         self.reset_connection().await;
      }
   }

   async fn record_created_inner(&self, invoice: &NewInvoice<'_>) -> Result<(), String> {
      self.ensure_connected().await?;
      let now = now_unix();
      let guard = self.db.lock().await;
      let client = guard.as_ref().ok_or("no database connection")?;
      client
         .execute(
            "INSERT INTO paygate_invoices (
                id, kind, provider, status, requested_cents, ipn_token, address_in,
                checkout_domain, origin, email, created_at
             ) VALUES ($1, $2, $3, 'pending', $4, $5, $6, $7, $8, $9, $10)
             ON CONFLICT (id) DO UPDATE SET
                ipn_token = CASE WHEN EXCLUDED.ipn_token <> '' THEN EXCLUDED.ipn_token ELSE paygate_invoices.ipn_token END,
                address_in = CASE WHEN EXCLUDED.address_in <> '' THEN EXCLUDED.address_in ELSE paygate_invoices.address_in END,
                checkout_domain = CASE WHEN EXCLUDED.checkout_domain <> '' THEN EXCLUDED.checkout_domain ELSE paygate_invoices.checkout_domain END",
            &[
               &invoice.id,
               &invoice.kind,
               &invoice.provider,
               &invoice.requested_cents,
               &invoice.ipn_token,
               &invoice.address_in,
               &invoice.checkout_domain,
               &invoice.origin,
               &invoice.email,
               &now,
            ],
         )
         .await
         .map_err(|err| err.to_string())?;
      Ok(())
   }

   pub async fn record_failed(&self, invoice: &NewInvoice<'_>, error: &str) {
      if let Err(err) = self.record_failed_inner(invoice, error).await {
         tracing::warn!(invoice = invoice.id, "paygate ledger record_failed failed: {err}");
         self.reset_connection().await;
      }
   }

   async fn record_failed_inner(
      &self,
      invoice: &NewInvoice<'_>,
      error: &str,
   ) -> Result<(), String> {
      self.ensure_connected().await?;
      let now = now_unix();
      let trimmed_err: String = error.chars().take(500).collect();
      let guard = self.db.lock().await;
      let client = guard.as_ref().ok_or("no database connection")?;
      client
         .execute(
            "INSERT INTO paygate_invoices (
                id, kind, provider, status, requested_cents, checkout_domain, origin,
                email, error_message, created_at
             ) VALUES ($1, $2, $3, 'failed', $4, $5, $6, $7, $8, $9)
             ON CONFLICT (id) DO UPDATE SET
                status = CASE WHEN paygate_invoices.status = 'paid' THEN 'paid' ELSE 'failed' END,
                error_message = EXCLUDED.error_message",
            &[
               &invoice.id,
               &invoice.kind,
               &invoice.provider,
               &invoice.requested_cents,
               &invoice.checkout_domain,
               &invoice.origin,
               &invoice.email,
               &trimmed_err,
               &now,
            ],
         )
         .await
         .map_err(|err| err.to_string())?;
      Ok(())
   }

   pub async fn record_callback(&self, update: &CallbackUpdate<'_>) {
      if let Err(err) = self.record_callback_inner(update).await {
         tracing::warn!(invoice = update.id, "paygate ledger record_callback failed: {err}");
         self.reset_connection().await;
      }
   }

   async fn record_callback_inner(&self, update: &CallbackUpdate<'_>) -> Result<(), String> {
      self.ensure_connected().await?;
      let now = now_unix();
      let paid_at = if update.status == "paid" { now } else { 0 };
      let guard = self.db.lock().await;
      let client = guard.as_ref().ok_or("no database connection")?;
      client
         .execute(
            "INSERT INTO paygate_invoices (
                id, kind, provider, status, requested_cents, received_cents, coin,
                value_coin, value_forwarded_coin, txid_in, txid_out, address_in,
                origin, created_at, paid_at, callbacks_count
             ) VALUES (
                $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, 1
             )
             ON CONFLICT (id) DO UPDATE SET
                status = CASE
                   WHEN paygate_invoices.status = 'paid' THEN 'paid'
                   ELSE EXCLUDED.status
                END,
                received_cents = CASE
                   WHEN EXCLUDED.received_cents > 0 THEN EXCLUDED.received_cents
                   ELSE paygate_invoices.received_cents
                END,
                coin = CASE
                   WHEN EXCLUDED.coin <> '' THEN EXCLUDED.coin
                   ELSE paygate_invoices.coin
                END,
                value_coin = CASE
                   WHEN EXCLUDED.value_coin <> '' THEN EXCLUDED.value_coin
                   ELSE paygate_invoices.value_coin
                END,
                value_forwarded_coin = CASE
                   WHEN EXCLUDED.value_forwarded_coin <> '' THEN EXCLUDED.value_forwarded_coin
                   ELSE paygate_invoices.value_forwarded_coin
                END,
                txid_in = CASE
                   WHEN EXCLUDED.txid_in <> '' THEN EXCLUDED.txid_in
                   ELSE paygate_invoices.txid_in
                END,
                txid_out = CASE
                   WHEN EXCLUDED.txid_out <> '' THEN EXCLUDED.txid_out
                   ELSE paygate_invoices.txid_out
                END,
                address_in = CASE
                   WHEN EXCLUDED.address_in <> '' THEN EXCLUDED.address_in
                   ELSE paygate_invoices.address_in
                END,
                paid_at = CASE
                   WHEN paygate_invoices.paid_at > 0 THEN paygate_invoices.paid_at
                   WHEN EXCLUDED.paid_at > 0 THEN EXCLUDED.paid_at
                   ELSE 0
                END,
                callbacks_count = paygate_invoices.callbacks_count + 1",
            &[
               &update.id,
               &update.kind,
               &update.provider,
               &update.status,
               &update.requested_cents,
               &update.received_cents,
               &update.coin,
               &update.value_coin,
               &update.value_forwarded_coin,
               &update.txid_in,
               &update.txid_out,
               &update.address_in,
               &update.origin,
               &now,
               &paid_at,
            ],
         )
         .await
         .map_err(|err| err.to_string())?;
      Ok(())
   }

   /// Record a verified `pending=1` mempool callback (transaction broadcast,
   /// awaiting blockchain confirmation). Never settles or downgrades a paid row.
   pub async fn record_sent(&self, update: &CallbackUpdate<'_>) {
      if let Err(err) = self.record_sent_inner(update).await {
         tracing::warn!(invoice = update.id, "paygate ledger record_sent failed: {err}");
         self.reset_connection().await;
      }
   }

   async fn record_sent_inner(&self, update: &CallbackUpdate<'_>) -> Result<(), String> {
      self.ensure_connected().await?;
      let now = now_unix();
      let guard = self.db.lock().await;
      let client = guard.as_ref().ok_or("no database connection")?;
      client
         .execute(
            "INSERT INTO paygate_invoices (
                id, kind, provider, status, requested_cents, coin, value_coin,
                txid_in, address_in, origin, created_at, callbacks_count
             ) VALUES (
                $1, $2, $3, 'sent', $4, $5, $6, $7, $8, $9, $10, 1
             )
             ON CONFLICT (id) DO UPDATE SET
                status = CASE
                   WHEN paygate_invoices.status = 'pending' THEN 'sent'
                   ELSE paygate_invoices.status
                END,
                coin = CASE
                   WHEN EXCLUDED.coin <> '' THEN EXCLUDED.coin
                   ELSE paygate_invoices.coin
                END,
                value_coin = CASE
                   WHEN EXCLUDED.value_coin <> '' THEN EXCLUDED.value_coin
                   ELSE paygate_invoices.value_coin
                END,
                txid_in = CASE
                   WHEN EXCLUDED.txid_in <> '' THEN EXCLUDED.txid_in
                   ELSE paygate_invoices.txid_in
                END,
                address_in = CASE
                   WHEN EXCLUDED.address_in <> '' THEN EXCLUDED.address_in
                   ELSE paygate_invoices.address_in
                END,
                callbacks_count = paygate_invoices.callbacks_count + 1",
            &[
               &update.id,
               &update.kind,
               &update.provider,
               &update.requested_cents,
               &update.coin,
               &update.value_coin,
               &update.txid_in,
               &update.address_in,
               &update.origin,
               &now,
            ],
         )
         .await
         .map_err(|err| err.to_string())?;
      Ok(())
   }

   pub async fn status_of(&self, id: &str) -> Option<String> {
      if id.is_empty() {
         return None;
      }
      let result: Result<Option<String>, String> = async {
         self.ensure_connected().await?;
         let guard = self.db.lock().await;
         let client = guard.as_ref().ok_or("no database connection")?;
         let row = client
            .query_opt("SELECT status FROM paygate_invoices WHERE id = $1", &[&id])
            .await
            .map_err(|err| err.to_string())?;
         Ok(row.map(|r| r.get::<_, String>(0)))
      }
      .await;
      match result {
         Ok(status) => status,
         Err(err) => {
            tracing::warn!(invoice = id, "paygate ledger status_of failed: {err}");
            self.reset_connection().await;
            None
         },
      }
   }

   pub async fn is_paid(&self, id: &str) -> bool {
      self.status_of(id).await.as_deref() == Some("paid")
   }

   pub async fn invoice(&self, id: &str) -> Result<Option<PayGateInvoiceRow>, String> {
      self.ensure_connected().await?;
      let guard = self.db.lock().await;
      let client = guard.as_ref().ok_or("no database connection")?;
      let row = client
         .query_opt(
            "SELECT id, kind, provider, status, requested_cents, received_cents, coin,
                    value_coin, value_forwarded_coin, txid_in, txid_out, address_in,
                    ipn_token, checkout_domain, origin, email, error_message,
                    created_at, paid_at, callbacks_count
             FROM paygate_invoices WHERE id = $1",
            &[&id],
         )
         .await
         .map_err(|err| err.to_string())?;
      Ok(row.map(|row| row_from_pg(&row)))
   }

   pub async fn panel(
      &self,
      config: &PayGateDonationConfig,
      filter: PayGateFilter,
   ) -> PayGatePanel {
      let filter = filter.normalized();
      let mut panel = PayGatePanel {
         crypto_enabled: config.crypto_configured(),
         card_enabled: config.card_configured(),
         wallets: config
            .crypto_wallets()
            .into_iter()
            .map(|(network, address)| (network.to_owned(), address.to_owned()))
            .collect(),
         filter: filter.clone(),
         ..PayGatePanel::default()
      };

      let rows = match self.load_all_rows().await {
         Ok(rows) => rows,
         Err(err) => {
            self.reset_connection().await;
            panel.store_error = Some(err);
            return panel;
         },
      };

      aggregate_panel(&mut panel, config, &rows, now_unix());
      panel
   }

   async fn load_all_rows(&self) -> Result<Vec<PayGateInvoiceRow>, String> {
      self.ensure_connected().await?;
      let guard = self.db.lock().await;
      let client = guard.as_ref().ok_or("no database connection")?;
      let rows = client
         .query(
            "SELECT id, kind, provider, status, requested_cents, received_cents, coin,
                    value_coin, value_forwarded_coin, txid_in, txid_out, address_in,
                    ipn_token, checkout_domain, origin, email, error_message,
                    created_at, paid_at, callbacks_count
             FROM paygate_invoices
             ORDER BY created_at DESC",
            &[],
         )
         .await
         .map_err(|err| err.to_string())?;
      Ok(rows.iter().map(row_from_pg).collect())
   }
}

fn row_from_pg(row: &tokio_postgres::Row) -> PayGateInvoiceRow {
   PayGateInvoiceRow {
      id:                   row.get(0),
      kind:                 row.get(1),
      provider:             row.get(2),
      status:               row.get(3),
      requested_cents:      row.get(4),
      received_cents:       row.get(5),
      coin:                 row.get(6),
      value_coin:           row.get(7),
      value_forwarded_coin: row.get(8),
      txid_in:              row.get(9),
      txid_out:             row.get(10),
      address_in:           row.get(11),
      ipn_token:            row.get(12),
      checkout_domain:      row.get(13),
      origin:               row.get(14),
      email:                row.get(15),
      error_message:        row.get(16),
      created_at:           row.get(17),
      paid_at:              row.get(18),
      callbacks_count:      row.get(19),
   }
}

pub fn aggregate_panel(
   panel: &mut PayGatePanel,
   config: &PayGateDonationConfig,
   rows: &[PayGateInvoiceRow],
   now: i64,
) {
   let cutoff_24h = now - 86_400;
   let cutoff_7d = now - 7 * 86_400;
   let cutoff_30d = now - 30 * 86_400;
   let window_cutoff = panel.filter.cutoff_unix(now);
   let query_lower = panel.filter.query.to_ascii_lowercase();

   let mut coins: BTreeMap<String, CoinSummary> = BTreeMap::new();
   let mut domains: BTreeMap<String, DomainSummary> = BTreeMap::new();

   // Pre-seed all configured checkout domains so they appear even at 0 invoices.
   for (checkout_host, endpoint) in &config.endpoints {
      let host_key = checkout_host.trim().to_ascii_lowercase();
      if !host_key.is_empty() {
         domains.entry(host_key.clone()).or_insert_with(|| {
            DomainSummary {
               checkout_domain: host_key,
               api_endpoint:    endpoint.trim().to_owned(),
               stats:           BucketStats::default(),
            }
         });
      }
   }
   if let Some(default_checkout) = config.normalized_checkout_domain() {
      domains.entry(default_checkout.clone()).or_insert_with(|| {
         DomainSummary {
            api_endpoint:    config
               .normalized_api_endpoint_for_checkout(&default_checkout)
               .unwrap_or_default(),
            checkout_domain: default_checkout,
            stats:           BucketStats::default(),
         }
      });
   }

   for row in rows {
      let effective_ts = if row.paid_at > 0 {
         row.paid_at
      } else {
         row.created_at
      };

      // Global time-window KPIs (always unfiltered so top cards stay stable).
      panel.all_time.add(row);
      if effective_ts >= cutoff_24h {
         panel.last_24h.add(row);
      }
      if effective_ts >= cutoff_7d {
         panel.last_7d.add(row);
      }
      if effective_ts >= cutoff_30d {
         panel.last_30d.add(row);
      }

      // Apply range filter to breakdowns & coin/domain rollups.
      let in_range = window_cutoff.is_none_or(|cut| effective_ts >= cut);
      if in_range {
         panel.window.add(row);
         if row.kind == "search_pass" {
            panel.search_passes.add(row);
         } else if row.kind == "account_shop" {
            panel.account_shop.add(row);
         } else {
            panel.donations.add(row);
         }
         if row.provider == "paygate_card" {
            panel.card_flow.add(row);
         } else {
            panel.crypto_flow.add(row);
         }

         if !row.coin.is_empty() && row.received_cents > 0 {
            let entry = coins.entry(row.coin.clone()).or_insert_with(|| {
               CoinSummary {
                  coin:            row.coin.clone(),
                  payments:        0,
                  total_coin:      0.0,
                  total_forwarded: 0.0,
                  received_cents:  0,
                  last_paid_at:    0,
               }
            });
            entry.payments += 1;
            if let Ok(val) = row.value_coin.parse::<f64>()
               && val.is_finite()
            {
               entry.total_coin += val;
            }
            if let Ok(fwd) = row.value_forwarded_coin.parse::<f64>()
               && fwd.is_finite()
            {
               entry.total_forwarded += fwd;
            }
            entry.received_cents = entry.received_cents.saturating_add(row.received_cents);
            entry.last_paid_at = entry.last_paid_at.max(effective_ts);
         }

         let dom_key = if row.checkout_domain.is_empty() {
            "(unknown)".to_owned()
         } else {
            row.checkout_domain.to_ascii_lowercase()
         };
         let dom_entry = domains.entry(dom_key.clone()).or_insert_with(|| {
            DomainSummary {
               api_endpoint:    config
                  .normalized_api_endpoint_for_checkout(&dom_key)
                  .unwrap_or_default(),
               checkout_domain: dom_key,
               stats:           BucketStats::default(),
            }
         });
         dom_entry.stats.add(row);
      }

      // Apply full table filter (range + status + kind + provider + search query).
      if !in_range {
         continue;
      }
      if panel.filter.status != "all" && row.status != panel.filter.status {
         continue;
      }
      if panel.filter.kind != "all" && row.kind != panel.filter.kind {
         continue;
      }
      if panel.filter.provider != "all" && row.provider != panel.filter.provider {
         continue;
      }
      if !query_lower.is_empty() && !matches_query(row, &query_lower) {
         continue;
      }

      panel.total_matching += 1;
      if panel.invoices.len() < ROW_LIMIT {
         panel.invoices.push(row.clone());
      }
   }

   let mut by_coin: Vec<CoinSummary> = coins.into_values().collect();
   by_coin.sort_by(|left, right| {
      right
         .received_cents
         .cmp(&left.received_cents)
         .then_with(|| left.coin.cmp(&right.coin))
   });
   panel.by_coin = by_coin;

   let mut by_domain: Vec<DomainSummary> = domains.into_values().collect();
   by_domain.sort_by(|left, right| {
      right
         .stats
         .received_cents
         .cmp(&left.stats.received_cents)
         .then_with(|| right.stats.created.cmp(&left.stats.created))
         .then_with(|| left.checkout_domain.cmp(&right.checkout_domain))
   });
   panel.by_domain = by_domain;
}

fn matches_query(row: &PayGateInvoiceRow, query_lower: &str) -> bool {
   [
      row.id.as_str(),
      row.coin.as_str(),
      row.checkout_domain.as_str(),
      row.origin.as_str(),
      row.txid_in.as_str(),
      row.txid_out.as_str(),
      row.address_in.as_str(),
      row.email.as_str(),
   ]
   .into_iter()
   .any(|field| field.to_ascii_lowercase().contains(query_lower))
}

#[cfg(test)]
mod tests {
   use super::*;

   fn sample_row(
      id: &str,
      kind: &str,
      provider: &str,
      status: &str,
      requested_cents: i64,
      received_cents: i64,
      coin: &str,
      checkout_domain: &str,
      created_at: i64,
      paid_at: i64,
   ) -> PayGateInvoiceRow {
      PayGateInvoiceRow {
         id: id.to_owned(),
         kind: kind.to_owned(),
         provider: provider.to_owned(),
         status: status.to_owned(),
         requested_cents,
         received_cents,
         coin: coin.to_owned(),
         value_coin: if received_cents > 0 { "10.0".into() } else { String::new() },
         value_forwarded_coin: if received_cents > 0 { "9.9".into() } else { String::new() },
         txid_in: if received_cents > 0 { "0xtxin".into() } else { String::new() },
         txid_out: if received_cents > 0 { "0xtxout".into() } else { String::new() },
         address_in: String::new(),
         ipn_token: "tok".into(),
         checkout_domain: checkout_domain.to_owned(),
         origin: "https://nitter.cf".into(),
         email: String::new(),
         error_message: String::new(),
         created_at,
         paid_at,
         callbacks_count: i32::from(paid_at > 0),
      }
   }

   #[test]
   fn aggregates_revenue_by_window_coin_and_domain() {
      let now = 1_800_000_000;
      let mut cfg = PayGateDonationConfig {
         checkout_domain: "checkout.xitter.cf".into(),
         api_endpoint: "api-xitter-1a2b3c4d5e6f7a8b9c0d1e2f.paygate.to".into(),
         ..PayGateDonationConfig::default()
      };
      cfg.endpoints.insert(
         "checkout.nitter.cf".into(),
         "api-nitter-1a2b3c4d5e6f7a8b9c0d1e2f.paygate.to".into(),
      );

      let rows = vec![
         sample_row(
            "ord_1",
            "search_pass",
            "paygate_crypto",
            "paid",
            670,
            680,
            "sol_sol",
            "checkout.nitter.cf",
            now - 1000,
            now - 900,
         ),
         sample_row(
            "don_1",
            "donation",
            "paygate_card",
            "paid",
            2500,
            2450,
            "polygon_usdc",
            "checkout.xitter.cf",
            now - 3 * 86_400,
            now - 3 * 86_400,
         ),
         sample_row(
            "ord_2",
            "search_pass",
            "paygate_crypto",
            "pending",
            670,
            0,
            "",
            "checkout.nitter.cf",
            now - 500,
            0,
         ),
      ];

      let mut panel = PayGatePanel {
         filter: PayGateFilter {
            range: "7d".into(),
            ..PayGateFilter::default()
         }
         .normalized(),
         ..PayGatePanel::default()
      };
      aggregate_panel(&mut panel, &cfg, &rows, now);

      assert_eq!(panel.all_time.received_cents, 3130);
      assert_eq!(panel.all_time.paid, 2);
      assert_eq!(panel.all_time.pending, 1);
      assert_eq!(panel.last_24h.received_cents, 680);
      assert_eq!(panel.last_7d.received_cents, 3130);
      assert_eq!(panel.search_passes.received_cents, 680);
      assert_eq!(panel.donations.received_cents, 2450);
      assert_eq!(panel.by_coin.len(), 2);
      assert_eq!(panel.by_coin[0].coin, "polygon_usdc");
      assert_eq!(panel.by_coin[1].coin, "sol_sol");
      assert_eq!(panel.by_domain.len(), 2);
   }
}
