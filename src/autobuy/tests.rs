//! The buyer run end to end against a seller that charges nothing, a ledger
//! in memory, and pools that only count.
//!
//! No order can be placed with the real seller to see what one looks like,
//! so the seller here follows its documentation instead: an order is kept
//! under its idempotency key and answered the same way when the key comes
//! back, stock that is not there is refused with what is left, and a
//! delivery is one account a line. Faults are put in its way one at a time,
//! and each test then counts what was charged and what reached the pools.

use std::{
   collections::{
      HashMap,
      VecDeque,
   },
   sync::{
      Arc,
      Mutex,
      PoisonError,
      atomic::{
         AtomicBool,
         AtomicI64,
         AtomicU32,
         Ordering,
      },
   },
   time::Duration,
};

use futures_core::future::BoxFuture;
use serde_json::Value;

use super::{
   AutoBuy,
   Panel,
   Tone,
   engine::{
      Engine,
      Pools,
      Timing,
   },
   ledger::{
      DAY,
      Imported,
      Ledger,
      LoginJob,
      LoginStage,
      LoginTotals,
      NewLoginJob,
      NewOrder,
      Order,
      ProductVerdict,
      Stage,
      Totals,
      Trigger,
   },
   login::{
      Created,
      Format,
      JobInfo,
      LoginClient,
      LoginMeta,
   },
   plan::{
      Limits,
      LineKey,
      StockLine,
      Verdict,
   },
   seller::{
      Meta,
      OrderInfo,
      Placed,
      Seller,
      SellerError,
   },
   settings::Settings,
};
use crate::{
   api::auth::{
      SearchCapacity,
      SearchPoolCapacity,
   },
   types::AccountPool,
};

const START: i64 = 1_800_000_000;

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
   mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Something in the way of one order request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fault {
   /// The request never reaches the seller.
   Unreached,
   /// The seller carries the request out, and the answer is lost.
   AnswerLost,
   /// The seller carries it out and answers with a success that names no
   /// order.
   Garbled,
   /// The seller answers 500 without doing anything.
   ServerError,
   /// The seller refuses the order outright.
   Refused,
}

/// What a product's deliveries are made of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Goods {
   /// `user:pass:mail:auth_token:ct0:2fa`, as the operator's own purchases
   /// came.
   Accounts,
   /// `user:pass`, with nothing to sign in with.
   Passwords,
}

struct Product {
   /// As listed, `available` included.
   line:  StockLine,
   /// What is really there to sell.
   stock: u32,
   goods: Goods,
}

struct Sold {
   info: OrderInfo,
   text: String,
}

struct Shop {
   balance:       f64,
   limits:        Limits,
   products:      Vec<Product>,
   faults:        VecDeque<Fault>,
   /// Every request the seller acted on, by its key: the body and the
   /// answer, which a repeat gets again.
   answers:       HashMap<String, (String, Result<Placed, SellerError>)>,
   sold:          HashMap<String, Sold>,
   /// Active coupons: code to discount fraction (e.g. `0.10` for 10% off).
   /// Any other `couponCode` in an order body is refused with `COUPON_INVALID`.
   coupons:       HashMap<String, f64>,
   /// Every order body received by `place`, in arrival order.
   received:      Vec<(String, String)>,
   order_calls:   u32,
   charges:       u32,
   slow_delivery: bool,
   down:          bool,
   serial:        u64,
}

pub(crate) struct FakeSeller {
   shop: Mutex<Shop>,
}

fn refusal(status: u16, code: &str, available: Option<u32>) -> SellerError {
   SellerError::Api {
      status,
      code: code.to_owned(),
      message: format!("{code} from the test seller"),
      retry_after: None,
      available,
   }
}

fn unreachable() -> SellerError {
   SellerError::Transport("could not connect".to_owned())
}

impl FakeSeller {
   pub(crate) fn new(balance: f64) -> Self {
      Self {
         shop: Mutex::new(Shop {
            balance,
            limits: Limits {
               min_quantity: 1,
               max_quantity: 5000,
            },
            products: Vec::new(),
            faults: VecDeque::new(),
            answers: HashMap::new(),
            sold: HashMap::new(),
            coupons: HashMap::new(),
            received: Vec::new(),
            order_calls: 0,
            charges: 0,
            slow_delivery: false,
            down: false,
            serial: 0,
         }),
      }
   }

   /// Put `quantity` of a product on sale.
   pub(crate) fn stock_up(
      &self,
      platform: &str,
      format: &str,
      price: f64,
      quantity: u32,
      goods: Goods,
   ) -> LineKey {
      let key = LineKey::new(platform, format, "login:pass:mail:auth_token:ct0:2fa");
      let mut shop = locked(&self.shop);
      shop.products.retain(|product| product.line.key != key);
      shop.products.push(Product {
         line: StockLine {
            key:        key.clone(),
            unit_price: price,
            price_json: serde_json::Number::from_f64(price).unwrap(),
            available:  quantity,
         },
         stock: quantity,
         goods,
      });
      key
   }

   /// List more of a product than there is.
   fn overstate(&self, key: &LineKey, listed: u32) {
      for product in &mut locked(&self.shop).products {
         if &product.line.key == key {
            product.line.available = listed;
         }
      }
   }

   pub(crate) fn fault(&self, fault: Fault, times: usize) {
      let mut shop = locked(&self.shop);
      for _ in 0..times {
         shop.faults.push_back(fault);
      }
   }

   fn clear_faults(&self) {
      locked(&self.shop).faults.clear();
   }

   fn set_down(&self, down: bool) {
      locked(&self.shop).down = down;
   }

   fn set_slow_delivery(&self, slow: bool) {
      locked(&self.shop).slow_delivery = slow;
   }

   /// Finish every delivery that was held back.
   fn deliver(&self) {
      for sold in locked(&self.shop).sold.values_mut() {
         if sold.info.status == "PAID" {
            "DELIVERED".clone_into(&mut sold.info.status);
            sold.info.download_ready = true;
         }
      }
   }

   /// Give up on every delivery that was held back.
   fn fail_deliveries(&self) {
      for sold in locked(&self.shop).sold.values_mut() {
         if sold.info.status == "PAID" {
            "DELIVERY_FAILED".clone_into(&mut sold.info.status);
         }
      }
   }

   pub(crate) fn balance_now(&self) -> f64 {
      locked(&self.shop).balance
   }

   /// Orders the wallet was charged for.
   pub(crate) fn charges(&self) -> u32 {
      locked(&self.shop).charges
   }

   /// Order requests received, repeats included.
   pub(crate) fn order_calls(&self) -> u32 {
      locked(&self.shop).order_calls
   }

   /// Register a valid coupon code with `discount` fraction off (e.g. `0.10`).
   fn add_coupon(&self, code: &str, discount: f64) {
      locked(&self.shop).coupons.insert(code.to_owned(), discount);
   }

   /// Every `(idempotency_key, request_body)` received by `place`, in order.
   fn received_orders(&self) -> Vec<(String, String)> {
      locked(&self.shop).received.clone()
   }
}

impl Shop {
   fn sell(&mut self, body: &str) -> Result<Placed, SellerError> {
      let cart: Value = serde_json::from_str(body).map_err(|_| refusal(400, "EMPTY_CART", None))?;
      let discount = match cart.get("couponCode").and_then(Value::as_str) {
         Some(code) if !code.is_empty() => {
            let Some(&rate) = self.coupons.get(code) else {
               return Err(refusal(400, "COUPON_INVALID", None));
            };
            rate
         },
         _ => 0.0,
      };
      let item = &cart["cart"][0];
      let key = LineKey::new(
         item["platform"].as_str().unwrap_or_default(),
         item["formatLabel"].as_str().unwrap_or_default(),
         item["parseType"].as_str().unwrap_or_default(),
      );
      let price = item["unitPriceUsd"].as_f64().unwrap_or(-1.0);
      let quantity = u32::try_from(item["quantity"].as_u64().unwrap_or(0)).unwrap_or(0);
      let limits = self.limits;
      let Some(product) = self
         .products
         .iter_mut()
         .find(|product| product.line.key == key && product.stock > 0)
      else {
         return Err(refusal(409, "INSUFFICIENT_STOCK", Some(0)));
      };
      if (product.line.unit_price - price).abs() > 1.0e-12 {
         return Err(refusal(409, "STOCK_CHANGED", None));
      }
      if quantity < limits.min_quantity {
         return Err(refusal(400, "MIN_QTY", None));
      }
      if quantity > limits.max_quantity {
         return Err(refusal(400, "MAX_QTY", None));
      }
      if quantity > product.stock {
         // The listing catches up with what is really there.
         product.line.available = product.stock;
         return Err(refusal(409, "INSUFFICIENT_STOCK", Some(product.stock)));
      }
      let cost = (f64::from(quantity) * price * (1.0 - discount) * 100.0).round() / 100.0;
      if cost > self.balance + 1.0e-9 {
         return Err(refusal(409, "INSUFFICIENT_BALANCE", None));
      }
      product.stock -= quantity;
      product.line.available = product.stock;
      let goods = product.goods;
      self.balance -= cost;
      self.charges += 1;
      self.serial += 1;
      let serial = self.serial;
      let mut text = String::new();
      for index in 0..u64::from(quantity) {
         let number = serial * 100_000 + index;
         match goods {
            Goods::Accounts => {
               text.push_str(&format!(
                  "user{number}:pass{number}:mail{number}@example.com:{number:040x}:{number:\
                   0160x}:JBSWY3DPEHPK3PXP\n"
               ));
            },
            Goods::Passwords => text.push_str(&format!("user{number}:pass{number}\n")),
         }
      }
      let info = OrderInfo {
         id: format!("{serial:024x}"),
         code: format!("TS-{serial:04}"),
         status: if self.slow_delivery {
            "PAID"
         } else {
            "DELIVERED"
         }
         .to_owned(),
         quantity,
         total_usd: cost,
         download_ready: !self.slow_delivery,
      };
      self.sold.insert(info.id.clone(), Sold {
         info: info.clone(),
         text,
      });
      Ok(Placed {
         order:       info,
         balance_usd: Some(self.balance),
      })
   }
}

impl Seller for FakeSeller {
   fn meta(&self) -> BoxFuture<'_, Result<Meta, SellerError>> {
      Box::pin(async move {
         let shop = locked(&self.shop);
         if shop.down {
            return Err(unreachable());
         }
         Ok(Meta {
            username: "tester".to_owned(),
            key_id:   "0000...ffff".to_owned(),
            limits:   shop.limits,
         })
      })
   }

   fn balance(&self) -> BoxFuture<'_, Result<f64, SellerError>> {
      Box::pin(async move {
         let shop = locked(&self.shop);
         if shop.down {
            return Err(unreachable());
         }
         Ok(shop.balance)
      })
   }

   fn stock(&self) -> BoxFuture<'_, Result<Vec<StockLine>, SellerError>> {
      Box::pin(async move {
         let shop = locked(&self.shop);
         if shop.down {
            return Err(unreachable());
         }
         // A line that is sold out is left off the list, as the seller's is.
         Ok(shop
            .products
            .iter()
            .filter(|product| product.line.available > 0)
            .map(|product| product.line.clone())
            .collect())
      })
   }

   fn place<'a>(
      &'a self,
      key: &'a str,
      body: &'a str,
   ) -> BoxFuture<'a, Result<Placed, SellerError>> {
      Box::pin(async move {
         let mut shop = locked(&self.shop);
         shop.order_calls += 1;
         shop.received.push((key.to_owned(), body.to_owned()));
         if shop.down {
            return Err(unreachable());
         }
         let fault = shop.faults.pop_front();
         match fault {
            Some(Fault::Unreached) => return Err(unreachable()),
            Some(Fault::ServerError) => return Err(refusal(500, "", None)),
            Some(Fault::Refused) => return Err(refusal(409, "INSUFFICIENT_BALANCE", None)),
            _ => {},
         }
         let answer = match shop.answers.get(key) {
            Some((seen, _)) if seen != body => Err(refusal(409, "IDEMPOTENCY_KEY_CONFLICT", None)),
            Some((_, answer)) => answer.clone(),
            None => {
               let answer = shop.sell(body);
               shop
                  .answers
                  .insert(key.to_owned(), (body.to_owned(), answer.clone()));
               answer
            },
         };
         match fault {
            Some(Fault::AnswerLost) => Err(SellerError::Transport("timed out".to_owned())),
            Some(Fault::Garbled) => {
               Err(SellerError::Malformed(
                  "order accepted without an order id".to_owned(),
               ))
            },
            _ => answer,
         }
      })
   }

   fn order<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<OrderInfo, SellerError>> {
      Box::pin(async move {
         let shop = locked(&self.shop);
         if shop.down {
            return Err(unreachable());
         }
         shop
            .sold
            .get(id)
            .map(|sold| sold.info.clone())
            .ok_or_else(|| refusal(404, "ORDER_NOT_FOUND", None))
      })
   }

   fn download<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<String, SellerError>> {
      Box::pin(async move {
         let shop = locked(&self.shop);
         if shop.down {
            return Err(unreachable());
         }
         let Some(sold) = shop.sold.get(id) else {
            return Err(refusal(404, "ORDER_NOT_FOUND", None));
         };
         if sold.info.status != "DELIVERED" {
            return Err(refusal(409, "DELIVERY_NOT_READY", None));
         }
         Ok(sold.text.clone())
      })
   }
}

#[derive(Default)]
struct Books {
   settings:   Option<Settings>,
   orders:     Vec<Order>,
   products:   HashMap<LineKey, ProductVerdict>,
   login_jobs: Vec<LoginJob>,
}

/// The ledger, in memory. It can be made to stop answering.
#[derive(Default)]
pub(crate) struct MemLedger {
   books: Mutex<Books>,
   down:  AtomicBool,
}

impl MemLedger {
   pub(crate) fn store(&self, settings: Settings) {
      locked(&self.books).settings = Some(settings);
   }

   fn set_down(&self, down: bool) {
      self.down.store(down, Ordering::SeqCst);
   }

   pub(crate) fn orders(&self) -> Vec<Order> {
      locked(&self.books).orders.clone()
   }

   fn prove(&self, line: &LineKey) {
      locked(&self.books)
         .products
         .insert(line.clone(), ProductVerdict {
            verdict:    Verdict::Proven,
            note:       String::new(),
            updated_at: START,
         });
   }

   fn verdict(&self, line: &LineKey) -> Option<Verdict> {
      locked(&self.books)
         .products
         .get(line)
         .map(|product| product.verdict)
   }

   fn answer<T>(&self, work: impl FnOnce(&mut Books) -> T) -> Result<T, String> {
      if self.down.load(Ordering::SeqCst) {
         return Err("the test ledger is down".to_owned());
      }
      Ok(work(&mut locked(&self.books)))
   }
}

impl Ledger for MemLedger {
   fn load_settings(&self) -> BoxFuture<'_, Result<Option<Settings>, String>> {
      Box::pin(async move { self.answer(|books| books.settings.clone()) })
   }

   fn save_settings<'a>(
      &'a self,
      settings: &'a Settings,
      _now: i64,
   ) -> BoxFuture<'a, Result<(), String>> {
      Box::pin(async move { self.answer(|books| books.settings = Some(settings.clone())) })
   }

   fn open_order(&self, new: NewOrder) -> BoxFuture<'_, Result<Order, String>> {
      Box::pin(async move {
         self.answer(|books| {
            let id = i64::try_from(books.orders.len()).unwrap() + 1;
            let order = new.into_order(id);
            books.orders.push(order.clone());
            order
         })
      })
   }

   fn save_order<'a>(&'a self, order: &'a Order) -> BoxFuture<'a, Result<(), String>> {
      Box::pin(async move {
         self
            .answer(|books| {
               books
                  .orders
                  .iter_mut()
                  .find(|stored| stored.id == order.id)
                  .map(|stored| *stored = order.clone())
                  .ok_or_else(|| format!("order {} is not in the ledger", order.id))
            })
            .and_then(|saved| saved)
      })
   }

   fn unfinished(&self) -> BoxFuture<'_, Result<Vec<Order>, String>> {
      Box::pin(async move {
         self.answer(|books| {
            books
               .orders
               .iter()
               .filter(|order| order.stage.in_flight() || order.stage == Stage::Review)
               .cloned()
               .collect()
         })
      })
   }

   fn recent(&self, limit: u32) -> BoxFuture<'_, Result<Vec<Order>, String>> {
      Box::pin(async move {
         self.answer(|books| {
            books
               .orders
               .iter()
               .rev()
               .take(limit as usize)
               .map(|order| {
                  Order {
                     idempotency_key: String::new(),
                     request_body: String::new(),
                     delivery: None,
                     ..order.clone()
                  }
               })
               .collect()
         })
      })
   }

   fn totals(&self, now: i64) -> BoxFuture<'_, Result<Totals, String>> {
      Box::pin(async move { self.answer(|books| Totals::of(&books.orders, now)) })
   }

   fn carry(&self) -> BoxFuture<'_, Result<f64, String>> {
      Box::pin(async move {
         self.answer(|books| {
            books
               .orders
               .iter()
               .rev()
               .find_map(|order| order.split_carry)
               .unwrap_or(0.0)
         })
      })
   }

   fn verdicts(&self) -> BoxFuture<'_, Result<HashMap<LineKey, ProductVerdict>, String>> {
      Box::pin(async move { self.answer(|books| books.products.clone()) })
   }

   fn set_verdict<'a>(
      &'a self,
      line: &'a LineKey,
      verdict: Verdict,
      note: &'a str,
      now: i64,
   ) -> BoxFuture<'a, Result<(), String>> {
      Box::pin(async move {
         self.answer(|books| {
            books.products.insert(line.clone(), ProductVerdict {
               verdict,
               note: note.to_owned(),
               updated_at: now,
            });
         })
      })
   }

   fn clear_verdict<'a>(&'a self, line: &'a LineKey) -> BoxFuture<'a, Result<bool, String>> {
      Box::pin(async move { self.answer(|books| books.products.remove(line).is_some()) })
   }

   fn dismiss(&self, id: i64, now: i64) -> BoxFuture<'_, Result<bool, String>> {
      Box::pin(async move {
         self.answer(|books| {
            books
               .orders
               .iter_mut()
               .find(|order| order.id == id && order.stage == Stage::Review)
               .map(|order| {
                  order.stage = Stage::Dismissed;
                  order.updated_at = now;
                  order.delivery = None;
               })
               .is_some()
         })
      })
   }

   fn open_login_job(&self, new: NewLoginJob) -> BoxFuture<'_, Result<LoginJob, String>> {
      Box::pin(async move {
         self.answer(|books| {
            let id = i64::try_from(books.login_jobs.len()).unwrap() + 1;
            let job = new.into_job(id);
            books.login_jobs.push(job.clone());
            job
         })
      })
   }

   fn save_login_job<'a>(&'a self, job: &'a LoginJob) -> BoxFuture<'a, Result<(), String>> {
      Box::pin(async move {
         self
            .answer(|books| {
               books
                  .login_jobs
                  .iter_mut()
                  .find(|stored| stored.id == job.id)
                  .map(|stored| *stored = job.clone())
                  .ok_or_else(|| format!("login job {} is not in the ledger", job.id))
            })
            .and_then(|saved| saved)
      })
   }

   fn request_login_cancel(&self, id: i64, now: i64) -> BoxFuture<'_, Result<bool, String>> {
      Box::pin(async move {
         self.answer(|books| {
            books
               .login_jobs
               .iter_mut()
               .find(|job| {
                  job.id == id && matches!(job.stage, LoginStage::Creating | LoginStage::Running)
               })
               .map(|job| {
                  job.stage = LoginStage::Cancelling;
                  job.updated_at = now;
               })
               .is_some()
         })
      })
   }

   fn unfinished_login_jobs(&self) -> BoxFuture<'_, Result<Vec<LoginJob>, String>> {
      Box::pin(async move {
         self.answer(|books| {
            books
               .login_jobs
               .iter()
               .filter(|job| job.stage.in_flight())
               .cloned()
               .collect()
         })
      })
   }

   fn recent_login_jobs(&self, limit: u32) -> BoxFuture<'_, Result<Vec<LoginJob>, String>> {
      Box::pin(async move {
         self.answer(|books| {
            books
               .login_jobs
               .iter()
               .rev()
               .take(limit as usize)
               .map(|job| {
                  LoginJob {
                     idempotency_key: String::new(),
                     lines: None,
                     ..job.clone()
                  }
               })
               .collect()
         })
      })
   }

   fn login_totals(&self, now: i64) -> BoxFuture<'_, Result<LoginTotals, String>> {
      Box::pin(async move { self.answer(|books| LoginTotals::of(&books.login_jobs, now)) })
   }
}

struct Held {
   capacity: SearchCapacity,
   /// Every account imported, by its `auth_token`, with the pool it went to.
   accounts: HashMap<String, AccountPool>,
   /// Imported and not yet in `capacity`.
   joining:  (usize, usize),
   /// Each import asked for: the pool, and whether it was let through.
   imports:  Vec<(AccountPool, bool)>,
}

/// The pools: what they hold, and every account imported into them.
pub(crate) struct FakePools {
   held:         Mutex<Held>,
   /// Imports to refuse, counted down, after `skip_first` have gone through.
   fail_imports: AtomicU32,
   skip_first:   AtomicU32,
   /// Whether an import joins the live pool as soon as the pool is told.
   joins:        AtomicBool,
   /// Run once, the next time the pool is told of an import: something that
   /// happens while a round is under way.
   meanwhile:    Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl FakePools {
   /// The search pools as they stood on 2026-12-02: 240 verified accounts
   /// and 182 just imported, all but 44 of them search-pass.
   fn new() -> Self {
      Self {
         held:         Mutex::new(Held {
            capacity: SearchCapacity {
               public: SearchPoolCapacity {
                  ready:      44,
                  recovering: 0,
                  unverified: 0,
                  overdue:    0,
               },
               pass:   SearchPoolCapacity {
                  ready:      196,
                  recovering: 0,
                  unverified: 182,
                  overdue:    0,
               },
            },
            accounts: HashMap::new(),
            joining:  (0, 0),
            imports:  Vec::new(),
         }),
         fail_imports: AtomicU32::new(0),
         skip_first:   AtomicU32::new(0),
         joins:        AtomicBool::new(true),
         meanwhile:    Mutex::new(None),
      }
   }

   /// Set how many verified accounts the two pools hold between them.
   fn set_ready(&self, ready: usize) {
      let mut held = locked(&self.held);
      held.capacity.public.ready = 0;
      held.capacity.pass.ready = ready;
   }

   fn in_pool(&self, pool: AccountPool) -> usize {
      locked(&self.held)
         .accounts
         .values()
         .filter(|&&home| home == pool)
         .count()
   }

   fn imports(&self) -> Vec<(AccountPool, bool)> {
      locked(&self.held).imports.clone()
   }
}

impl Pools for FakePools {
   fn capacity(&self) -> SearchCapacity {
      locked(&self.held).capacity
   }

   fn view_capacity(&self) -> crate::api::auth::ViewCleanCapacity {
      let held = locked(&self.held);
      let public_ready = held
         .accounts
         .values()
         .filter(|&&pool| pool == AccountPool::View)
         .count();
      let pass_ready = held
         .accounts
         .values()
         .filter(|&&pool| pool == AccountPool::ViewPass)
         .count();
      crate::api::auth::ViewCleanCapacity {
         public_ready,
         pass_ready,
      }
   }

   fn lagging(&self) -> BoxFuture<'_, Result<u64, String>> {
      Box::pin(async move {
         let held = locked(&self.held);
         Ok((held.joining.0 + held.joining.1) as u64)
      })
   }

   fn import<'a>(
      &'a self,
      text: &'a str,
      pool: AccountPool,
   ) -> BoxFuture<'a, Result<Imported, String>> {
      Box::pin(async move {
         let mut held = locked(&self.held);
         let let_through = if self.skip_first.load(Ordering::SeqCst) > 0 {
            self.skip_first.fetch_sub(1, Ordering::SeqCst);
            true
         } else if self.fail_imports.load(Ordering::SeqCst) > 0 {
            self.fail_imports.fetch_sub(1, Ordering::SeqCst);
            false
         } else {
            true
         };
         held.imports.push((pool, let_through));
         if !let_through {
            return Err("the test account database is down".to_owned());
         }
         // Read as the real import reads it, so a line counts as an account
         // here exactly when it would there.
         let (tokens, invalid) = crate::accounts::tally_import(text);
         let mut done = Imported {
            invalid: u32::try_from(invalid).unwrap(),
            ..Imported::default()
         };
         for token in tokens {
            if held.accounts.contains_key(&token) {
               done.duplicates += 1;
            } else {
               held.accounts.insert(token, pool);
               done.imported += 1;
            }
         }
         match pool {
            AccountPool::Search => held.joining.0 += done.imported as usize,
            AccountPool::SearchPass => held.joining.1 += done.imported as usize,
            AccountPool::View
            | AccountPool::ViewPass
            | AccountPool::Reserve
            | AccountPool::Selling
            | AccountPool::SellingSuspended
            | AccountPool::Sold => {},
         }
         Ok(done)
      })
   }

   fn wake(&self) {
      if let Some(happens) = locked(&self.meanwhile).take() {
         happens();
      }
      if !self.joins.load(Ordering::SeqCst) {
         return;
      }
      let mut held = locked(&self.held);
      let (public, pass) = std::mem::take(&mut held.joining);
      held.capacity.public.unverified += public;
      held.capacity.pass.unverified += pass;
   }
}

/// One X Login job the stand-in holds: what it was asked to sign in, and the
/// sessions it will hand back.
struct FakeJob {
   line_count:        u32,
   /// `username:password:2fa:auth_token:ct0` per successful line.
   results:           String,
   /// Polls that answer "running" before it completes.
   polls_before_done: u32,
   cancelled:         bool,
}

struct LoginShop {
   meta:        LoginMeta,
   down:        bool,
   /// Create failures to serve, one per call, before the real behaviour.
   fail_create: VecDeque<SellerError>,
   /// Idempotency key to job id, so a repeat returns the first job.
   by_key:      HashMap<String, String>,
   jobs:        HashMap<String, FakeJob>,
   created:     Vec<(String, Vec<String>)>,
   cancels:     Vec<String>,
   serial:      u64,
   next_token:  u64,
   /// Polls a new job answers "running" for before it completes.
   stall:       u32,
}

/// The seller's X Login service, faked: it signs nothing in, it charges
/// nothing, and it follows the documented job lifecycle.
pub(crate) struct FakeLoginClient {
   shop: Mutex<LoginShop>,
}

impl FakeLoginClient {
   pub(crate) fn new() -> Self {
      Self {
         shop: Mutex::new(LoginShop {
            meta:        LoginMeta {
               enabled:            true,
               price_per_1000_usd: 1.0,
               unit_price_usd:     0.001,
               max_job_lines:      5000,
            },
            down:        false,
            fail_create: VecDeque::new(),
            by_key:      HashMap::new(),
            jobs:        HashMap::new(),
            created:     Vec::new(),
            cancels:     Vec::new(),
            serial:      0,
            next_token:  1,
            stall:       0,
         }),
      }
   }

   /// Serve `error` on the next create call, then behave as usual.
   fn fail_create_once(&self, error: SellerError) {
      locked(&self.shop).fail_create.push_back(error);
   }

   /// New jobs answer "running" for this many polls before completing.
   fn set_stall(&self, polls: u32) {
      locked(&self.shop).stall = polls;
   }

   fn created(&self) -> Vec<(String, Vec<String>)> {
      locked(&self.shop).created.clone()
   }

   fn cancels(&self) -> Vec<String> {
      locked(&self.shop).cancels.clone()
   }
}

fn not_found() -> SellerError {
   SellerError::Api {
      status:      404,
      code:        "NOT_FOUND".to_owned(),
      message:     "Job not found.".to_owned(),
      retry_after: None,
      available:   None,
   }
}

impl LoginClient for FakeLoginClient {
   fn meta(&self) -> BoxFuture<'_, Result<LoginMeta, SellerError>> {
      Box::pin(async move {
         let shop = locked(&self.shop);
         if shop.down {
            Err(SellerError::Transport("could not connect".to_owned()))
         } else {
            Ok(shop.meta)
         }
      })
   }

   fn create<'a>(
      &'a self,
      key: &'a str,
      lines: &'a [String],
   ) -> BoxFuture<'a, Result<Created, SellerError>> {
      Box::pin(async move {
         let mut shop = locked(&self.shop);
         if shop.down {
            return Err(SellerError::Transport("could not connect".to_owned()));
         }
         if let Some(error) = shop.fail_create.pop_front() {
            return Err(error);
         }
         if lines.is_empty() {
            return Err(SellerError::Api {
               status:      400,
               code:        "NO_VALID_LINES".to_owned(),
               message:     "No valid lines.".to_owned(),
               retry_after: None,
               available:   None,
            });
         }
         if let Some(job_id) = shop.by_key.get(key) {
            return Ok(Created {
               job_id:     job_id.clone(),
               status:     "running".to_owned(),
               expires_at: Some(START + 3 * DAY),
            });
         }
         let job_id = format!("xlj_{:012x}", shop.serial);
         shop.serial += 1;
         let mut results = String::new();
         for line in lines {
            let username = line.split(':').next().unwrap_or("user");
            let token = shop.next_token;
            shop.next_token += 1;
            // A 40-hex auth_token and a 160-hex ct0, as the real tool returns,
            // so the import reads them exactly as it would a real session.
            results.push_str(&format!("{username}:pass:2fa:{token:040x}:{token:0160x}\n"));
         }
         let line_count = u32::try_from(lines.len()).unwrap();
         let stall = shop.stall;
         shop.jobs.insert(job_id.clone(), FakeJob {
            line_count,
            results,
            polls_before_done: stall,
            cancelled: false,
         });
         shop.by_key.insert(key.to_owned(), job_id.clone());
         shop.created.push((key.to_owned(), lines.to_vec()));
         Ok(Created {
            job_id,
            status: "pending".to_owned(),
            expires_at: Some(START + 3 * DAY),
         })
      })
   }

   fn job<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<JobInfo, SellerError>> {
      Box::pin(async move {
         let mut shop = locked(&self.shop);
         if shop.down {
            return Err(SellerError::Transport("could not connect".to_owned()));
         }
         let unit = shop.meta.unit_price_usd;
         let Some(job) = shop.jobs.get_mut(id) else {
            return Err(not_found());
         };
         if job.cancelled {
            return Ok(JobInfo {
               status:            "cancelled".to_owned(),
               processed:         job.line_count,
               success:           0,
               failed:            0,
               errors:            0,
               captured_usd:      0.0,
               refunded_usd:      0.0,
               results_available: false,
               expires_at:        Some(START + 3 * DAY),
            });
         }
         if job.polls_before_done > 0 {
            job.polls_before_done -= 1;
            return Ok(JobInfo {
               status:            "running".to_owned(),
               processed:         0,
               success:           0,
               failed:            0,
               errors:            0,
               captured_usd:      0.0,
               refunded_usd:      0.0,
               results_available: false,
               expires_at:        Some(START + 3 * DAY),
            });
         }
         Ok(JobInfo {
            status:            "completed".to_owned(),
            processed:         job.line_count,
            success:           job.line_count,
            failed:            0,
            errors:            0,
            captured_usd:      f64::from(job.line_count) * unit,
            refunded_usd:      0.0,
            results_available: true,
            expires_at:        Some(START + 3 * DAY),
         })
      })
   }

   fn download<'a>(
      &'a self,
      id: &'a str,
      _format: Format,
   ) -> BoxFuture<'a, Result<String, SellerError>> {
      Box::pin(async move {
         let shop = locked(&self.shop);
         if shop.down {
            return Err(SellerError::Transport("could not connect".to_owned()));
         }
         shop
            .jobs
            .get(id)
            .map(|job| job.results.clone())
            .ok_or_else(not_found)
      })
   }

   fn cancel<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), SellerError>> {
      Box::pin(async move {
         let mut shop = locked(&self.shop);
         shop.cancels.push(id.to_owned());
         if let Some(job) = shop.jobs.get_mut(id) {
            job.cancelled = true;
            job.polls_before_done = 0;
         }
         Ok(())
      })
   }
}

/// A buyer with everything around it faked, looked at by hand.
pub(crate) struct Rig {
   pub(crate) seller: Arc<FakeSeller>,
   pub(crate) login:  Arc<FakeLoginClient>,
   pub(crate) ledger: Arc<MemLedger>,
   pub(crate) pools:  Arc<FakePools>,
   pub(crate) handle: AutoBuy,
   clock:             Arc<AtomicI64>,
   engine:            Engine,
}

impl Rig {
   pub(crate) fn new() -> Self {
      Self::around(
         Arc::new(FakeSeller::new(32.8)),
         Arc::new(FakeLoginClient::new()),
         Arc::new(MemLedger::default()),
         Arc::new(FakePools::new()),
         Arc::new(AtomicI64::new(START)),
      )
   }

   fn around(
      seller: Arc<FakeSeller>,
      login: Arc<FakeLoginClient>,
      ledger: Arc<MemLedger>,
      pools: Arc<FakePools>,
      clock: Arc<AtomicI64>,
   ) -> Self {
      let ticking = Arc::clone(&clock);
      let (handle, engine) = AutoBuy::assemble(
         Arc::clone(&seller) as Arc<dyn Seller>,
         Arc::clone(&login) as Arc<dyn LoginClient>,
         Arc::clone(&ledger) as Arc<dyn Ledger>,
         Arc::clone(&pools) as Arc<dyn Pools>,
         Timing {
            place_attempts: 3,
            place_wait:     Duration::ZERO,
            poll_attempts:  2,
            poll_wait:      Duration::ZERO,
         },
         Arc::new(move || ticking.load(Ordering::SeqCst)),
      );
      Self {
         seller,
         login,
         ledger,
         pools,
         handle,
         clock,
         engine,
      }
   }

   /// A buyer that acts on the first low reading, with 500 accounts on sale
   /// at two cents that are already known to import.
   pub(crate) fn stocked() -> (Self, LineKey) {
      let rig = Self::new();
      rig.ledger.store(Settings {
         sustain_minutes: 0,
         ..Settings::default()
      });
      let line = rig.seller.stock_up("web", "v2", 0.02, 500, Goods::Accounts);
      rig.ledger.prove(&line);
      (rig, line)
   }

   pub(crate) async fn look(&mut self) -> Panel {
      self.engine.tick().await;
      self.handle.panel()
   }

   /// Write an X Login job down as the handle would, without waiting on a
   /// look. The next [`Self::look`] creates and carries it. Returns its id.
   async fn queue_login(&self, text: &str, public_share_percent: f64) -> i64 {
      let lines = super::login::clean_lines(text);
      self
         .ledger
         .open_login_job(NewLoginJob {
            now: self.clock.load(Ordering::SeqCst),
            idempotency_key: format!("tpl-test-{}", self.clock.load(Ordering::SeqCst)),
            lines: lines.join("\n"),
            line_count: u32::try_from(lines.len()).unwrap(),
            public_share_percent,
            destination: super::Destination::Search,
         })
         .await
         .unwrap()
         .id
   }

   fn login_job(&self, id: i64) -> LoginJob {
      locked(&self.ledger.books)
         .login_jobs
         .iter()
         .find(|job| job.id == id)
         .cloned()
         .expect("login job is in the ledger")
   }

   pub(crate) fn wait(&self, seconds: i64) {
      self.clock.fetch_add(seconds, Ordering::SeqCst);
   }

   /// The process stops and starts again. What it held in memory is gone;
   /// the ledger, the seller and the pools are as they were.
   fn restart(self) -> Self {
      Self::around(self.seller, self.login, self.ledger, self.pools, self.clock)
   }

   /// Let the buyer run by itself, as it does in the site. Returns what the
   /// routes hold.
   pub(crate) fn run(self) -> AutoBuy {
      tokio::spawn(super::run(Arc::clone(&self.handle.shared), self.engine));
      self.handle
   }

   fn imported(&self) -> (usize, usize) {
      (
         self.pools.in_pool(AccountPool::Search),
         self.pools.in_pool(AccountPool::SearchPass),
      )
   }
}

fn stages(orders: &[Order]) -> Vec<Stage> {
   orders.iter().map(|order| order.stage).collect()
}

#[tokio::test]
async fn at_the_threshold_nothing_is_bought() {
   let (mut rig, _) = Rig::stocked();
   rig.pools.set_ready(600);
   let panel = rig.look().await;
   assert_eq!((panel.tone, panel.state.as_str()), (Tone::Ok, "Healthy"));
   assert_eq!(rig.seller.order_calls(), 0);
   assert!(rig.ledger.orders().is_empty());
   // The wallet and the stock are still read and shown.
   assert_eq!(panel.seller.balance_usd, Some(32.8));
   assert_eq!(panel.seller.x_in_stock, Some(500));
   assert_eq!(panel.seller.username, "tester");
   assert!(panel.started);
}

#[tokio::test]
async fn a_low_ceiling_is_refilled_and_three_percent_goes_public() {
   let mut rig = Rig::new();
   rig.ledger.store(Settings {
      sustain_minutes: 0,
      ..Settings::default()
   });
   let line = rig.seller.stock_up("web", "v2", 0.02, 500, Goods::Accounts);

   // 240 verified accounts are 800 a minute; 690 are needed for 2300 and
   // 422 are held, so 268 are bought: ten to try the product, then the rest.
   let panel = rig.look().await;
   assert_eq!((panel.tone, panel.state.as_str()), (Tone::Ok, "Bought"));
   let summary = &panel.last_round.as_ref().unwrap().1;
   assert_eq!(
      summary,
      "Auto-buy: 268 new accounts for $5.36 in 2 orders (8 public, 260 search-pass)."
   );
   assert_eq!(rig.seller.charges(), 2);
   assert!((rig.seller.balance_now() - 27.44).abs() < 1.0e-9);
   // 3% of 268 is 8.04: eight to the public pool, 260 to paying customers.
   assert_eq!(rig.imported(), (8, 260));

   let orders = rig.ledger.orders();
   assert_eq!(stages(&orders), [Stage::Imported, Stage::Imported]);
   assert!(orders[0].trial && !orders[1].trial);
   assert_eq!((orders[0].quantity, orders[1].quantity), (10, 258));
   assert_eq!(orders[0].public.unwrap().imported, 0);
   assert_eq!(orders[1].public.unwrap().imported, 8);
   assert_eq!(orders[1].pass.unwrap().imported, 250);
   for order in &orders {
      assert_eq!(order.trigger, Trigger::Auto);
      assert!(order.charged());
      assert!(order.delivery.is_none(), "kept only until imported");
      assert_eq!(order.note, "");
      assert_eq!(order.seller_status, "DELIVERED");
   }
   assert_eq!(rig.ledger.verdict(&line), Some(Verdict::Proven));
   assert_eq!(panel.totals.day.accounts, 268);
   assert!((panel.totals.day.spent_usd - 5.36).abs() < 1.0e-9);
   assert_eq!(panel.totals.public_accounts, 8);
   assert_eq!(panel.totals.pass_accounts, 260);
   assert_eq!(panel.orders.len(), 2);

   // The new accounts wait to be verified, so the ceiling is still low.
   // They are counted, and nothing is bought a second time.
   rig.wait(3600);
   let panel = rig.look().await;
   assert_eq!(panel.state, "Waiting on the pools");
   assert_eq!(panel.shortfall, 0);
   assert_eq!(panel.capacity.owned(), 690);
   assert_eq!(rig.seller.charges(), 2);
   assert_eq!(rig.ledger.orders().len(), 2);
}

#[tokio::test]
async fn a_dip_is_acted_on_only_after_the_sustain_time() {
   let rig = Rig::new();
   let line = rig.seller.stock_up("web", "v2", 0.02, 500, Goods::Accounts);
   rig.ledger.prove(&line);
   let mut rig = rig;
   // The defaults: three minutes under the threshold first.
   let panel = rig.look().await;
   assert_eq!(panel.state, "Below threshold");
   assert_eq!(panel.below_since, Some(START));
   rig.wait(120);
   assert_eq!(rig.look().await.state, "Below threshold");
   assert_eq!(rig.seller.order_calls(), 0);

   // Back over the threshold, the clock starts again.
   rig.pools.set_ready(650);
   rig.wait(30);
   let panel = rig.look().await;
   assert_eq!(panel.state, "Healthy");
   assert_eq!(panel.below_since, None);
   rig.pools.set_ready(240);
   rig.wait(60);
   assert_eq!(rig.look().await.state, "Below threshold");
   rig.wait(179);
   assert_eq!(rig.look().await.state, "Below threshold");
   assert_eq!(rig.seller.order_calls(), 0);
   rig.wait(1);
   assert_eq!(rig.look().await.state, "Bought");
   assert_eq!(rig.seller.charges(), 1);
}

#[tokio::test]
async fn switched_off_it_watches_and_places_no_order() {
   let (mut rig, _) = Rig::stocked();
   rig.ledger.store(Settings {
      enabled: false,
      sustain_minutes: 0,
      ..Settings::default()
   });
   for _ in 0..3 {
      let panel = rig.look().await;
      assert_eq!((panel.tone, panel.state.as_str()), (Tone::Idle, "Off"));
      assert!(panel.headline.contains("268 accounts would be bought now"));
      rig.wait(600);
   }
   assert_eq!(rig.seller.order_calls(), 0);
   assert!(rig.ledger.orders().is_empty());

   // Switched on from the dashboard, the next look buys.
   rig.handle
      .save_settings(Settings {
         sustain_minutes: 0,
         ..Settings::default()
      })
      .await
      .unwrap();
   assert_eq!(rig.look().await.state, "Bought");
   assert_eq!(rig.seller.charges(), 1);
}

#[tokio::test]
async fn sold_out_it_waits_and_buys_when_stock_comes_back() {
   let mut rig = Rig::new();
   rig.ledger.store(Settings {
      sustain_minutes: 0,
      ..Settings::default()
   });
   // What the seller listed with X sold out: mailboxes only.
   rig.seller.stock_up(
      "email",
      "Hotmail Graph | Short Lived (1-5 Hours)",
      0.0048,
      290,
      Goods::Passwords,
   );
   for _ in 0..5 {
      let panel = rig.look().await;
      assert_eq!(
         (panel.tone, panel.state.as_str()),
         (Tone::Warn, "Waiting for stock")
      );
      assert_eq!(panel.seller.x_in_stock, Some(0));
      assert_eq!(panel.seller.other_lines, 1);
      assert!(panel.products.is_empty());
      rig.wait(60);
   }
   // Not one request for the mailboxes, and no order written down.
   assert_eq!(rig.seller.order_calls(), 0);
   assert!(rig.ledger.orders().is_empty());

   // X accounts appear: the very next look orders them.
   rig.seller.stock_up("ios", "v2", 0.02, 120, Goods::Accounts);
   let panel = rig.look().await;
   assert_eq!(panel.state, "Bought");
   // All 120 there were, the trial included, and still 148 short.
   assert_eq!(rig.imported().0 + rig.imported().1, 120);
   let summary = &panel.last_round.as_ref().unwrap().1;
   assert!(
      summary.contains("Stopped short of 268: the seller has no more X accounts in stock."),
      "{summary}"
   );
   for order in rig.ledger.orders() {
      assert_eq!(order.line.platform, "ios");
   }
   assert_eq!(rig.seller.charges(), 2);
}

#[tokio::test]
async fn an_answer_lost_on_the_way_back_is_not_paid_for_twice() {
   for fault in [Fault::AnswerLost, Fault::Garbled] {
      let (mut rig, _) = Rig::stocked();
      rig.seller.fault(fault, 1);
      let panel = rig.look().await;
      assert_eq!(panel.state, "Bought", "{fault:?}");
      // Two requests reached the seller, under one key: one charge.
      assert_eq!(rig.seller.order_calls(), 2, "{fault:?}");
      assert_eq!(rig.seller.charges(), 1, "{fault:?}");
      assert!((rig.seller.balance_now() - (32.8 - 5.36)).abs() < 1.0e-9);
      assert_eq!(rig.imported(), (8, 260), "{fault:?}");
      assert_eq!(stages(&rig.ledger.orders()), [Stage::Imported]);
   }
}

#[tokio::test]
async fn a_request_that_got_no_answer_is_repeated_under_its_own_key() {
   let (mut rig, _) = Rig::stocked();
   // Three tries in the first look, none of which arrives.
   rig.seller.fault(Fault::Unreached, 3);
   let panel = rig.look().await;
   assert_eq!(
      (panel.tone, panel.state.as_str()),
      (Tone::Warn, "Order in progress")
   );
   assert!(
      panel
         .headline
         .contains("Order #1 for 268 accounts is not finished")
   );
   assert_eq!(rig.seller.order_calls(), 3);
   assert_eq!(rig.seller.charges(), 0);
   let waiting = rig.ledger.orders();
   assert_eq!(stages(&waiting), [Stage::Placing]);
   assert!(waiting[0].note.contains("repeated under the same key"));
   assert!(waiting[0].in_doubt());
   // Its full price is held against the daily budget meanwhile.
   assert!((panel.totals.committed_day_usd - 5.36).abs() < 1.0e-9);

   // A server error is no clearer, and still no second order is opened.
   rig.seller.fault(Fault::ServerError, 3);
   rig.wait(60);
   assert_eq!(rig.look().await.state, "Order in progress");
   assert_eq!(rig.ledger.orders().len(), 1);

   // The seller answers: the same order goes through, once.
   rig.wait(60);
   let panel = rig.look().await;
   assert_eq!(rig.seller.charges(), 1);
   assert_eq!(rig.imported(), (8, 260));
   let orders = rig.ledger.orders();
   assert_eq!(stages(&orders), [Stage::Imported]);
   assert_eq!(orders[0].idempotency_key, waiting[0].idempotency_key);
   assert_eq!(orders[0].request_body, waiting[0].request_body);
   // It finished as an order already on its way, so this look goes on to
   // judge the pools, which now hold enough.
   assert_eq!(panel.state, "Waiting on the pools");
}

#[tokio::test]
async fn an_order_never_answered_goes_to_an_operator_and_stops_the_buying() {
   let (mut rig, _) = Rig::stocked();
   rig.seller.fault(Fault::Unreached, 500);
   assert_eq!(rig.look().await.state, "Order in progress");
   rig.wait(29 * 60);
   assert_eq!(rig.look().await.state, "Order in progress");

   // Half an hour without a clear answer: it is not repeated any more.
   rig.wait(2 * 60);
   let calls = rig.seller.order_calls();
   let panel = rig.look().await;
   assert_eq!(
      (panel.tone, panel.state.as_str()),
      (Tone::Bad, "Needs a look")
   );
   assert_eq!(rig.seller.order_calls(), calls);
   assert!(panel.headline.contains("may have charged up to $5.36"));
   assert_eq!(panel.review().map(|order| order.id), Some(1));

   // Nothing else is bought while it waits, by the buyer or by hand.
   rig.seller.clear_faults();
   rig.wait(3600);
   assert!(!rig.handle.buy_now(50, Duration::ZERO).await.unwrap());
   let panel = rig.look().await;
   assert_eq!(panel.state, "Needs a look");
   assert!(
      panel
         .last_round
         .as_ref()
         .unwrap()
         .1
         .contains("order #1 has to be finished or dismissed first")
   );
   assert_eq!(rig.seller.order_calls(), calls);
   assert_eq!(rig.ledger.orders().len(), 1);

   // Dismissed, buying goes on. What it may have cost stays in the budget.
   assert!(rig.handle.dismiss(1).await.unwrap());
   assert!(!rig.handle.dismiss(1).await.unwrap());
   let panel = rig.look().await;
   assert_eq!(panel.state, "Bought");
   assert_eq!(rig.seller.charges(), 1);
   assert_eq!(stages(&rig.ledger.orders()), [
      Stage::Dismissed,
      Stage::Imported
   ]);
   assert!((panel.totals.committed_day_usd - 10.72).abs() < 1.0e-9);
   assert!((panel.totals.day.spent_usd - 5.36).abs() < 1.0e-9);
}

#[tokio::test]
async fn a_paid_order_is_picked_up_again_after_a_restart() {
   let (mut rig, _) = Rig::stocked();
   rig.seller.set_slow_delivery(true);
   let panel = rig.look().await;
   assert_eq!(panel.state, "Order in progress");
   assert_eq!(rig.seller.charges(), 1);
   let paid = rig.ledger.orders();
   assert_eq!(stages(&paid), [Stage::Paid]);
   assert_eq!(paid[0].seller_status, "PAID");
   assert!(
      paid[0]
         .note
         .starts_with("Paid. Waiting for the seller to deliver")
   );
   assert_eq!(rig.imported(), (0, 0));

   // Still not delivered: it is asked about, and nothing else is ordered.
   rig.wait(60);
   let panel = rig.look().await;
   assert_eq!(panel.state, "Order in progress");
   assert_eq!(rig.seller.order_calls(), 1);

   // The process restarts, and the seller delivers meanwhile.
   let mut rig = rig.restart();
   rig.seller.deliver();
   rig.wait(60);
   rig.look().await;
   assert_eq!(rig.seller.charges(), 1);
   assert_eq!(rig.seller.order_calls(), 1);
   assert_eq!(rig.imported(), (8, 260));
   assert_eq!(stages(&rig.ledger.orders()), [Stage::Imported]);
}

#[tokio::test]
async fn an_import_cut_short_is_finished_without_importing_anything_twice() {
   let (mut rig, _) = Rig::stocked();
   // The public share goes in; then the account database stops answering.
   rig.pools.skip_first.store(1, Ordering::SeqCst);
   rig.pools.fail_imports.store(2, Ordering::SeqCst);
   let panel = rig.look().await;
   assert_eq!(panel.state, "Order in progress");
   let stuck = rig.ledger.orders();
   assert_eq!(stages(&stuck), [Stage::Delivered]);
   assert_eq!(stuck[0].public.unwrap().imported, 8);
   assert!(stuck[0].pass.is_none());
   assert!(stuck[0].note.contains("could not be imported yet"));
   // The accounts are paid for, and kept until they are in.
   assert_eq!(stuck[0].delivery.as_ref().unwrap().lines().count(), 268);
   assert_eq!(rig.imported(), (8, 0));

   // Restarted with the database still down, then back.
   let mut rig = rig.restart();
   rig.wait(60);
   assert_eq!(rig.look().await.state, "Order in progress");
   rig.wait(60);
   rig.look().await;
   let done = rig.ledger.orders();
   assert_eq!(stages(&done), [Stage::Imported]);
   assert_eq!(done[0].public.unwrap().imported, 8);
   assert_eq!(done[0].pass.unwrap(), Imported {
      imported:   260,
      duplicates: 0,
      invalid:    0,
   });
   assert!(done[0].delivery.is_none());
   assert_eq!(rig.imported(), (8, 260));
   // The public share was imported once; the rest was tried three times.
   assert_eq!(rig.pools.imports(), [
      (AccountPool::Search, true),
      (AccountPool::SearchPass, false),
      (AccountPool::SearchPass, false),
      (AccountPool::SearchPass, true),
   ]);
   assert_eq!(rig.seller.charges(), 1);
}

#[tokio::test]
async fn a_product_that_does_not_import_costs_one_trial_and_is_blocked() {
   let mut rig = Rig::new();
   rig.ledger.store(Settings {
      sustain_minutes: 0,
      ..Settings::default()
   });
   // The cheapest X line has nothing to sign in with.
   let junk = rig
      .seller
      .stock_up("web", "login-pass", 0.005, 900, Goods::Passwords);
   let good = rig.seller.stock_up("web", "v2", 0.02, 500, Goods::Accounts);

   let panel = rig.look().await;
   assert_eq!(
      (panel.tone, panel.state.as_str()),
      (Tone::Warn, "Nothing bought")
   );
   // Ten of them, five cents, and no more.
   assert_eq!(rig.seller.charges(), 1);
   assert!((rig.seller.balance_now() - 32.75).abs() < 1.0e-9);
   assert_eq!(rig.imported(), (0, 0));
   assert_eq!(rig.ledger.verdict(&junk), Some(Verdict::Blocked));
   let trial = &rig.ledger.orders()[0];
   assert!(trial.trial);
   assert_eq!(trial.quantity, 10);
   assert_eq!(trial.stage, Stage::Imported);
   assert_eq!(trial.note, "10 lines are not an account.");
   let row = panel.products.iter().find(|row| row.line == junk).unwrap();
   assert_eq!(row.standing, "blocked");
   assert!(row.note.contains("only 0 of 10 delivered lines"));

   // The next round passes it over for the line that does import.
   rig.wait(5 * 60);
   let panel = rig.look().await;
   assert_eq!(panel.state, "Bought");
   assert_eq!(rig.imported(), (8, 260));
   assert_eq!(rig.ledger.verdict(&good), Some(Verdict::Proven));
   for order in &rig.ledger.orders()[1..] {
      assert_eq!(order.line, good);
   }

   // Allowed again, it is an untested product once more.
   assert!(rig.handle.allow_product(&junk).await.unwrap());
   assert!(!rig.handle.allow_product(&junk).await.unwrap());
   assert_eq!(rig.ledger.verdict(&junk), None);
}

#[tokio::test]
async fn the_daily_budget_holds_across_rounds() {
   let (mut rig, _) = Rig::stocked();
   rig.ledger.store(Settings {
      sustain_minutes: 0,
      daily_budget_usd: 1.0,
      ..Settings::default()
   });
   // A dollar a day is fifty accounts at two cents.
   let panel = rig.look().await;
   assert_eq!(rig.seller.charges(), 1);
   assert_eq!(rig.imported().0 + rig.imported().1, 50);
   let summary = &panel.last_round.as_ref().unwrap().1;
   assert!(
      summary.contains("Stopped short of 268: the $1.00 daily budget is spent."),
      "{summary}"
   );

   rig.wait(6 * 3600);
   let panel = rig.look().await;
   assert_eq!(panel.state, "Daily budget spent");
   assert_eq!(rig.seller.charges(), 1);

   // A day after the order, the budget is whole again.
   rig.wait(18 * 3600 + 1);
   assert_eq!(rig.look().await.state, "Bought");
   assert_eq!(rig.seller.charges(), 2);
   assert_eq!(rig.imported().0 + rig.imported().1, 100);
   assert!((rig.seller.balance_now() - 30.8).abs() < 1.0e-9);
}

#[tokio::test]
async fn the_wallet_reserve_is_never_spent() {
   let (mut rig, _) = Rig::stocked();
   rig.ledger.store(Settings {
      sustain_minutes: 0,
      reserve_usd: 31.0,
      ..Settings::default()
   });
   // $32.80 with $31 kept back leaves $1.80: ninety accounts.
   rig.look().await;
   assert_eq!(rig.imported().0 + rig.imported().1, 90);
   assert!((rig.seller.balance_now() - 31.0).abs() < 1.0e-9);
   rig.wait(600);
   let panel = rig.look().await;
   assert_eq!(
      (panel.tone, panel.state.as_str()),
      (Tone::Bad, "Wallet too low")
   );
   assert_eq!(rig.seller.charges(), 1);
}

#[tokio::test]
async fn stock_sold_under_an_order_is_ordered_again_at_what_is_left() {
   let (mut rig, line) = Rig::stocked();
   // 500 are listed and forty are there.
   rig.seller.stock_up("web", "v2", 0.02, 40, Goods::Accounts);
   rig.seller.overstate(&line, 500);
   let panel = rig.look().await;
   assert_eq!(panel.state, "Bought");
   let orders = rig.ledger.orders();
   assert_eq!(stages(&orders), [Stage::Failed, Stage::Imported]);
   assert_eq!((orders[0].quantity, orders[1].quantity), (268, 40));
   assert!(orders[0].note.starts_with("INSUFFICIENT_STOCK"));
   assert!(!orders[0].charged() && !orders[0].in_doubt());
   assert_eq!(rig.seller.charges(), 1);
   assert_eq!(rig.imported().0 + rig.imported().1, 40);
   assert!((rig.seller.balance_now() - 32.0).abs() < 1.0e-9);
}

#[tokio::test]
async fn a_seller_that_keeps_refusing_is_asked_less_and_less_often() {
   let (mut rig, _) = Rig::stocked();
   rig.seller.fault(Fault::Refused, 50);
   let panel = rig.look().await;
   assert_eq!(panel.state, "Nothing bought");
   assert!(
      panel
         .last_round
         .as_ref()
         .unwrap()
         .1
         .contains("order #1 was refused: INSUFFICIENT_BALANCE")
   );
   // One refused order, and the cooldown doubles: ten minutes, not five.
   rig.wait(5 * 60);
   assert_eq!(rig.look().await.state, "Cooling down");
   rig.wait(5 * 60);
   assert_eq!(rig.look().await.state, "Nothing bought");
   // Two in a row: twenty minutes.
   rig.wait(19 * 60);
   assert_eq!(rig.look().await.state, "Cooling down");
   assert_eq!(rig.ledger.orders().len(), 2);
   assert_eq!(rig.seller.charges(), 0);
   // It answers again, and the next order goes through.
   rig.seller.clear_faults();
   rig.wait(60);
   assert_eq!(rig.look().await.state, "Bought");
   assert_eq!(stages(&rig.ledger.orders()), [
      Stage::Failed,
      Stage::Failed,
      Stage::Imported
   ]);
}

#[tokio::test]
async fn a_delivery_the_seller_gives_up_on_is_closed_without_accounts() {
   let (mut rig, _) = Rig::stocked();
   rig.seller.set_slow_delivery(true);
   rig.look().await;
   rig.seller.fail_deliveries();
   rig.wait(60);
   let panel = rig.look().await;
   let orders = rig.ledger.orders();
   assert_eq!(stages(&orders), [Stage::Failed]);
   assert!(orders[0].note.contains("DELIVERY_FAILED"));
   assert!(orders[0].note.contains("refunded $5.36"));
   assert!(!orders[0].charged());
   assert_eq!(rig.imported(), (0, 0));
   // It no longer holds anything up: the round after it is judged afresh.
   assert_eq!(panel.state, "Cooling down");
   assert!(panel.totals.day.spent_usd.abs() < 1.0e-9);
}

#[tokio::test]
async fn a_paid_order_never_delivered_goes_to_an_operator_after_a_day() {
   let (mut rig, _) = Rig::stocked();
   rig.seller.set_slow_delivery(true);
   rig.look().await;
   rig.wait(DAY - 60);
   assert_eq!(rig.look().await.state, "Order in progress");
   rig.wait(120);
   let panel = rig.look().await;
   assert_eq!(panel.state, "Needs a look");
   let order = panel.review().unwrap();
   assert!(order.note.starts_with("Paid $5.36 for order TS-0001"));
   // It was charged, and counts as spent whatever becomes of it.
   assert!(order.charged());
   assert!((panel.totals.all.spent_usd - 5.36).abs() < 1.0e-9);
}

#[tokio::test]
async fn a_manual_buy_ignores_the_ceiling_and_keeps_the_caps() {
   let (mut rig, _) = Rig::stocked();
   rig.pools.set_ready(900);
   assert_eq!(rig.look().await.state, "Healthy");

   assert!(rig.handle.buy_now(0, Duration::ZERO).await.is_err());
   assert!(rig.handle.buy_now(5001, Duration::ZERO).await.is_err());
   assert!(!rig.handle.buy_now(100, Duration::ZERO).await.unwrap());
   let panel = rig.look().await;
   assert_eq!(panel.state, "Bought");
   assert_eq!(
      panel.last_round.as_ref().unwrap().1,
      "Manual buy: 100 new accounts for $2.00 in 1 order (3 public, 97 search-pass)."
   );
   assert_eq!(rig.imported(), (3, 97));
   assert_eq!(rig.ledger.orders()[0].trigger, Trigger::Manual);

   // Asked once, bought once.
   rig.wait(60);
   assert_eq!(rig.look().await.state, "Healthy");
   assert_eq!(rig.seller.charges(), 1);

   // The daily budget binds a purchase by hand as it does any other: $20
   // less the $2 spent is 900 accounts, however many are asked for.
   rig.seller
      .stock_up("web", "v2", 0.02, 5000, Goods::Accounts);
   rig.seller.shop.lock().unwrap().balance = 500.0;
   rig.handle.buy_now(5000, Duration::ZERO).await.unwrap();
   let panel = rig.look().await;
   assert_eq!(rig.imported().0 + rig.imported().1, 1000);
   assert!(
      panel
         .last_round
         .as_ref()
         .unwrap()
         .1
         .contains("the $20.00 daily budget is spent")
   );
   // 900 in orders of at most 500, the largest one order may be.
   assert_eq!(rig.seller.charges(), 3);
}

#[tokio::test]
async fn small_deliveries_still_give_the_public_pool_its_share() {
   let (mut rig, _) = Rig::stocked();
   rig.pools.set_ready(900);
   // Ten at a time is a third of an account each for the public pool.
   for _ in 0..10 {
      rig.handle.buy_now(10, Duration::ZERO).await.unwrap();
      rig.look().await;
   }
   assert_eq!(rig.imported(), (3, 97));
   let public: Vec<u32> = rig
      .ledger
      .orders()
      .iter()
      .map(|order| order.public.unwrap().imported)
      .collect();
   assert_eq!(public, [0, 0, 0, 1, 0, 0, 1, 0, 0, 1]);
}

#[tokio::test]
async fn accounts_the_pool_already_has_end_the_round() {
   let (mut rig, line) = Rig::stocked();
   rig.pools.set_ready(900);
   rig.handle.buy_now(100, Duration::ZERO).await.unwrap();
   rig.look().await;
   assert_eq!(rig.imported(), (3, 97));

   // The seller sells the same hundred again, with fifty more.
   rig.seller.shop.lock().unwrap().serial = 0;
   rig.seller.stock_up("web", "v2", 0.02, 150, Goods::Accounts);
   rig.handle.buy_now(400, Duration::ZERO).await.unwrap();
   let panel = rig.look().await;
   let summary = &panel.last_round.as_ref().unwrap().1;
   // That order is paid for, and the round stops there instead of going on
   // to buy the rest of what was asked from a seller reselling accounts.
   assert_eq!(rig.seller.charges(), 2, "{summary}");
   assert!(
      summary.contains("order #2 added only 50 new accounts from 150 lines"),
      "{summary}"
   );
   let repeat = &rig.ledger.orders()[1];
   assert_eq!(repeat.stage, Stage::Imported);
   assert_eq!(repeat.usable_lines(), 150);
   assert_eq!(repeat.new_accounts(), 50);
   assert_eq!(repeat.note, "100 were already in the pools.");
   assert_eq!(rig.imported(), (5, 145));
   // The product still imports, so it is not blocked.
   assert_eq!(rig.ledger.verdict(&line), Some(Verdict::Proven));
}

#[tokio::test]
async fn nothing_is_ordered_while_the_ledger_or_the_seller_is_down() {
   let (mut rig, _) = Rig::stocked();
   // The stored settings say off, and the ledger does not answer at first.
   rig.ledger.store(Settings {
      enabled: false,
      sustain_minutes: 0,
      ..Settings::default()
   });
   rig.ledger.set_down(true);
   for _ in 0..3 {
      let panel = rig.look().await;
      assert_eq!(
         (panel.tone, panel.state.as_str()),
         (Tone::Bad, "Ledger unavailable")
      );
      assert!(panel.ledger_error.is_some());
      rig.wait(60);
   }
   // The defaults in memory say on. They were not acted on.
   assert_eq!(rig.seller.order_calls(), 0);
   rig.ledger.set_down(false);
   assert_eq!(rig.look().await.state, "Off");
   assert_eq!(rig.seller.order_calls(), 0);

   // Switched on, with the ledger gone again: an order that cannot be
   // written down is not placed.
   rig.handle
      .save_settings(Settings {
         sustain_minutes: 0,
         ..Settings::default()
      })
      .await
      .unwrap();
   rig.ledger.set_down(true);
   assert_eq!(rig.look().await.state, "Ledger unavailable");
   assert_eq!(rig.seller.order_calls(), 0);
   // Settings cannot be changed while they cannot be stored.
   assert!(rig.handle.save_settings(Settings::default()).await.is_err());
   rig.ledger.set_down(false);

   // The seller down: the last stock it listed is not acted on.
   assert_eq!(rig.look().await.state, "Bought");
   rig.pools.set_ready(100);
   {
      let mut held = rig.pools.held.lock().unwrap();
      held.capacity.pass.unverified = 0;
      held.capacity.public.unverified = 0;
   }
   rig.seller.set_down(true);
   rig.wait(3600);
   let panel = rig.look().await;
   assert_eq!(
      (panel.tone, panel.state.as_str()),
      (Tone::Bad, "Seller unreachable")
   );
   assert!(panel.seller.error.is_some());
   // What it said before is still shown, marked as old.
   assert!(panel.seller.balance_usd.is_some());
   assert_eq!(rig.seller.charges(), 1);
}

#[tokio::test]
async fn an_import_that_has_not_joined_the_pool_holds_the_next_order() {
   let (mut rig, _) = Rig::stocked();
   rig.pools.joins.store(false, Ordering::SeqCst);
   assert_eq!(rig.look().await.state, "Bought");
   // The pool has not counted the 268 yet. Buying on what it shows would
   // buy them again.
   rig.wait(3600);
   let panel = rig.look().await;
   assert_eq!(panel.state, "Importing");
   assert!(
      panel
         .headline
         .contains("268 accounts imported are still joining")
   );
   assert_eq!(rig.seller.charges(), 1);

   rig.pools.joins.store(true, Ordering::SeqCst);
   rig.pools.wake();
   rig.wait(60);
   assert_eq!(rig.look().await.state, "Waiting on the pools");
   assert_eq!(rig.seller.charges(), 1);
}

#[tokio::test]
async fn switched_off_a_request_in_doubt_is_not_sent_again() {
   let (mut rig, _) = Rig::stocked();
   rig.seller.fault(Fault::Unreached, 3);
   assert_eq!(rig.look().await.state, "Order in progress");
   let calls = rig.seller.order_calls();

   let mut off = rig.handle.panel().settings;
   off.enabled = false;
   rig.handle.save_settings(off.clone()).await.unwrap();
   rig.wait(60);
   let panel = rig.look().await;
   assert_eq!(panel.state, "Order in progress");
   assert!(
      panel
         .headline
         .contains("switched off before the seller answered")
   );
   assert_eq!(rig.seller.order_calls(), calls);
   assert_eq!(rig.seller.charges(), 0);

   // Switched back on inside the half hour, it is repeated and goes through.
   off.enabled = true;
   rig.handle.save_settings(off).await.unwrap();
   rig.wait(60);
   rig.look().await;
   assert_eq!(rig.seller.charges(), 1);
   assert_eq!(stages(&rig.ledger.orders()), [Stage::Imported]);
}

#[tokio::test]
async fn switched_off_in_the_middle_of_a_round_the_next_order_is_not_placed() {
   let mut rig = Rig::new();
   rig.ledger.store(Settings {
      sustain_minutes: 0,
      ..Settings::default()
   });
   rig.seller.stock_up("web", "v2", 0.02, 500, Goods::Accounts);
   // The operator switches it off just as the trial order is imported.
   let shared = Arc::clone(&rig.handle.shared);
   *locked(&rig.pools.meanwhile) = Some(Box::new(move || {
      shared.set_settings(Settings {
         enabled: false,
         sustain_minutes: 0,
         ..Settings::default()
      });
   }));
   let panel = rig.look().await;
   // The ten of the trial were paid for and are in. The 258 were not ordered.
   assert_eq!(rig.seller.charges(), 1);
   assert_eq!(rig.seller.order_calls(), 1);
   assert_eq!(rig.imported(), (0, 10));
   let summary = &panel.last_round.as_ref().unwrap().1;
   assert!(
      summary.contains("Stopped short of 268: auto-buy was switched off."),
      "{summary}"
   );
   rig.wait(3600);
   assert_eq!(rig.look().await.state, "Off");
   assert_eq!(rig.seller.order_calls(), 1);
}

#[tokio::test]
async fn the_running_buyer_looks_when_asked_and_reports_what_it_found() {
   let (rig, _) = Rig::stocked();
   let seller = Arc::clone(&rig.seller);
   let handle = rig.run();
   assert!(!handle.panel().started);
   // No twenty-second wait: asking wakes it.
   assert!(handle.check_now(Duration::from_secs(10)).await);
   let panel = handle.panel();
   assert!(panel.started);
   assert_eq!(panel.state, "Bought");
   assert_eq!(seller.charges(), 1);

   // A purchase by hand is waited for, and has run when the call returns.
   assert!(handle.buy_now(20, Duration::from_secs(10)).await.unwrap());
   assert_eq!(seller.charges(), 2);
   assert!(
      handle
         .panel()
         .last_round
         .unwrap()
         .1
         .starts_with("Manual buy: 20 new accounts")
   );
}

#[tokio::test]
async fn without_a_seller_the_handle_says_so_and_does_nothing() {
   let idle = AutoBuy {
      shared: Arc::new(super::Shared::new(false)),
      ledger: None,
   };
   let panel = idle.panel();
   assert!(!panel.configured);
   assert_eq!(panel.state, "Not configured");
   assert!(panel.headline.contains("[autobuy]"));
   assert!(!idle.check_now(Duration::from_secs(5)).await);
   assert!(idle.buy_now(10, Duration::ZERO).await.is_err());
   assert!(idle.save_settings(Settings::default()).await.is_err());
   assert!(idle.dismiss(1).await.is_err());
}

/// Panels for the dashboard's own tests, made the way the engine makes them.
pub(crate) mod panels {
   use super::{
      Fault,
      Goods,
      Panel,
      Rig,
      Settings,
   };

   /// X sold out and the pools short: the state on the day this was written.
   pub(crate) async fn sold_out() -> Panel {
      let mut rig = Rig::new();
      rig.ledger.store(Settings {
         sustain_minutes: 0,
         ..Settings::default()
      });
      rig.seller.stock_up(
         "email",
         "Hotmail Graph | Short Lived (1-5 Hours)",
         0.0048,
         290,
         Goods::Passwords,
      );
      rig.look().await
   }

   /// Straight after a round: a trial order and the order for the rest.
   pub(crate) async fn bought() -> Panel {
      let mut rig = Rig::new();
      rig.ledger.store(Settings {
         sustain_minutes: 0,
         ..Settings::default()
      });
      rig.seller.stock_up("web", "v2", 0.02, 500, Goods::Accounts);
      rig.look().await
   }

   /// A product that did not import, and an order waiting on an operator.
   pub(crate) async fn stuck() -> Panel {
      let mut rig = Rig::new();
      rig.ledger.store(Settings {
         sustain_minutes: 0,
         ..Settings::default()
      });
      rig.seller
         .stock_up("web", "login-pass", 0.005, 900, Goods::Passwords);
      rig.seller.stock_up("ios", "v2", 0.02, 500, Goods::Accounts);
      rig.look().await;
      rig.wait(5 * 60);
      rig.seller.fault(Fault::Unreached, 500);
      rig.look().await;
      rig.wait(31 * 60);
      rig.look().await
   }

   /// No seller in the configuration file.
   pub(crate) fn unconfigured() -> Panel {
      Panel::blank(false)
   }
}

#[tokio::test]
async fn the_panels_the_dashboard_is_tested_with_are_what_they_say() {
   let sold_out = panels::sold_out().await;
   assert_eq!(sold_out.state, "Waiting for stock");
   let bought = panels::bought().await;
   assert_eq!(bought.state, "Bought");
   assert_eq!(bought.orders.len(), 2);
   let stuck = panels::stuck().await;
   assert_eq!(stuck.state, "Needs a look");
   assert_eq!(stuck.review().map(|order| order.id), Some(2));
   assert!(stuck.products.iter().any(|row| row.standing == "blocked"));
   assert!(!panels::unconfigured().configured);
}

// ── X Login: signing accounts in for their auth_token and ct0 ───────────────

fn login_lines(count: usize) -> String {
   (0..count)
      .map(|index| format!("user{index}:pass{index}:JBSWY3DPEHPK3PXP"))
      .collect::<Vec<_>>()
      .join("\n")
}

#[tokio::test]
async fn an_x_login_job_signs_accounts_in_and_splits_them_into_the_pools() {
   let mut rig = Rig::new();
   rig.ledger.store(Settings {
      sustain_minutes: 0,
      ..Settings::default()
   });
   let id = rig.queue_login(&login_lines(100), 3.0).await;

   // One look creates it, polls it to completion, and imports the sessions.
   let panel = rig.look().await;
   assert_eq!(rig.login_job(id).stage, LoginStage::Imported);
   assert_eq!(rig.imported(), (3, 97));

   let job = &panel.login.jobs[0];
   assert_eq!(job.success, 100);
   assert_eq!(job.stage, LoginStage::Imported);
   assert_eq!(job.public.unwrap().imported, 3);
   assert_eq!(job.pass.unwrap().imported, 97);
   // The brief the dashboard reads never carries the lines or the key.
   assert!(job.lines.is_none() && job.idempotency_key.is_empty());
   assert_eq!(panel.login.totals.accounts, 100);
   assert_eq!(panel.login.totals.public_accounts, 3);
   assert!((panel.login.totals.captured_usd - 0.1).abs() < 1.0e-9);
   assert_eq!(panel.login.price_per_1000_usd, Some(1.0));
   assert_eq!(panel.login.max_job_lines, Some(5000));

   // The seller was sent one job, carrying every pasted line once.
   let created = rig.login.created();
   assert_eq!(created.len(), 1);
   assert_eq!(created[0].1.len(), 100);
}

#[tokio::test]
async fn a_login_job_survives_a_restart_before_the_seller_has_it() {
   let mut rig = Rig::new();
   rig.ledger.store(Settings {
      sustain_minutes: 0,
      ..Settings::default()
   });
   // The create gets no clear answer the first time.
   rig.login
      .fail_create_once(SellerError::Transport("timed out".to_owned()));
   let id = rig.queue_login(&login_lines(10), 0.0).await;
   rig.look().await;
   assert_eq!(rig.login_job(id).stage, LoginStage::Creating);
   assert!(rig.login_job(id).lines.is_some());
   assert!(rig.login.created().is_empty());

   // The process restarts; the job is created from the record, under the same
   // key, so nothing is submitted twice.
   let mut rig = rig.restart();
   rig.look().await;
   assert_eq!(rig.login_job(id).stage, LoginStage::Imported);
   assert_eq!(rig.login.created().len(), 1);
   assert_eq!(rig.imported(), (0, 10));
}

#[tokio::test]
async fn a_running_login_job_can_be_cancelled() {
   let mut rig = Rig::new();
   rig.ledger.store(Settings {
      sustain_minutes: 0,
      ..Settings::default()
   });
   rig.login.set_stall(5);
   let id = rig.queue_login(&login_lines(20), 3.0).await;
   rig.look().await;
   assert_eq!(rig.login_job(id).stage, LoginStage::Running);
   assert_eq!(rig.imported(), (0, 0));

   assert!(rig.ledger.request_login_cancel(id, START).await.unwrap());
   rig.look().await;
   assert_eq!(rig.login_job(id).stage, LoginStage::Cancelled);
   assert!(rig.login.cancels().contains(&rig.login_job(id).job_id));
   assert_eq!(rig.imported(), (0, 0));
}

#[tokio::test]
async fn a_login_service_that_is_unreachable_is_shown_and_the_job_waits() {
   let mut rig = Rig::new();
   rig.ledger.store(Settings {
      sustain_minutes: 0,
      ..Settings::default()
   });
   locked(&rig.login.shop).down = true;
   let id = rig.queue_login(&login_lines(5), 3.0).await;
   let panel = rig.look().await;
   assert!(!panel.login.available);
   assert!(panel.login.meta_error.is_some());
   assert_eq!(rig.login_job(id).stage, LoginStage::Creating);

   // It comes good once the service answers again.
   locked(&rig.login.shop).down = false;
   let panel = rig.look().await;
   assert!(panel.login.available);
   assert_eq!(rig.login_job(id).stage, LoginStage::Imported);
}

// ── Coupon codes and fallback without coupon ──────────────────────────────

#[tokio::test]
async fn a_valid_coupon_is_attached_to_orders_and_discounts_the_cost() {
   let (mut rig, _) = Rig::stocked();
   rig.seller.add_coupon("SAVE10", 0.10);
   rig.ledger.store(Settings {
      sustain_minutes: 0,
      coupon_code: "SAVE10".to_owned(),
      ..Settings::default()
   });

   let panel = rig.look().await;
   assert_eq!(panel.state, "Bought");
   assert_eq!(rig.seller.charges(), 1);
   // 268 accounts at $0.02 = $5.36, 10% off = $4.82.
   assert!((panel.totals.day.spent_usd - 4.82).abs() < 1.0e-9);
   assert!((rig.seller.balance_now() - (32.8 - 4.82)).abs() < 1.0e-9);
   assert_eq!(rig.imported(), (8, 260));
   let received = rig.seller.received_orders();
   assert_eq!(received.len(), 1);
   assert_eq!(
      serde_json::from_str::<Value>(&received[0].1).unwrap()["couponCode"],
      serde_json::json!("SAVE10")
   );
   assert_eq!(panel.orders[0].note, "Coupon SAVE10.");
}

#[tokio::test]
async fn a_refused_coupon_falls_back_to_buying_without_coupon() {
   let mut rig = Rig::new();
   rig.ledger.store(Settings {
      sustain_minutes: 0,
      coupon_code: "B0N10".to_owned(),
      ..Settings::default()
   });
   // Untested product so the round places two orders: trial (10) + rest (258).
   rig.seller.stock_up("web", "v2", 0.02, 500, Goods::Accounts);

   let panel = rig.look().await;
   assert_eq!(panel.state, "Bought");
   // Trial with B0N10 refused (not charged), retried without coupon (charged),
   // and the remainder skips the refused coupon straight away (charged).
   assert_eq!(rig.seller.charges(), 2);
   assert_eq!(rig.imported(), (8, 260));
   assert!((panel.totals.day.spent_usd - 5.36).abs() < 1.0e-9);
   assert_eq!(panel.totals.failed_streak, 0);

   let received = rig.seller.received_orders();
   assert_eq!(received.len(), 3);
   // First request carried the coupon, second and third omitted it, and the
   // retry used a fresh idempotency key.
   assert_eq!(
      serde_json::from_str::<Value>(&received[0].1).unwrap()["couponCode"],
      serde_json::json!("B0N10")
   );
   assert_ne!(received[0].0, received[1].0);
   assert!(
      serde_json::from_str::<Value>(&received[1].1)
         .unwrap()
         .get("couponCode")
         .is_none()
   );
   assert!(
      serde_json::from_str::<Value>(&received[2].1)
         .unwrap()
         .get("couponCode")
         .is_none()
   );

   let orders = rig.ledger.orders();
   assert_eq!(stages(&orders), [
      Stage::Failed,
      Stage::Imported,
      Stage::Imported,
   ]);
   assert!(orders[0].note.contains("COUPON_INVALID"));
   assert!(orders[0].note.contains("Retried without coupon."));
   assert!(
      panel
         .headline
         .contains("Coupon B0N10 was refused; bought without it.")
   );
}

#[tokio::test]
async fn a_coupon_order_in_doubt_is_never_retried_without_coupon() {
   let (mut rig, _) = Rig::stocked();
   rig.seller.add_coupon("SAVE10", 0.10);
   rig.ledger.store(Settings {
      sustain_minutes: 0,
      coupon_code: "SAVE10".to_owned(),
      ..Settings::default()
   });
   // The seller accepts the order with the coupon, then the reply is lost.
   rig.seller.fault(Fault::AnswerLost, 1);

   let panel = rig.look().await;
   assert_eq!(panel.state, "Bought");
   // Charged ONCE (same key, same coupon body), never opened a second order.
   assert_eq!(rig.seller.charges(), 1);
   let received = rig.seller.received_orders();
   assert_eq!(received.len(), 2);
   assert_eq!(received[0].0, received[1].0);
   assert_eq!(received[0].1, received[1].1);
   assert!((panel.totals.day.spent_usd - 4.82).abs() < 1.0e-9);
}

#[tokio::test]
async fn a_stock_race_on_a_coupon_order_retries_with_the_coupon_still_attached() {
   let (mut rig, line) = Rig::stocked();
   rig.seller.add_coupon("SAVE10", 0.10);
   rig.ledger.store(Settings {
      sustain_minutes: 0,
      coupon_code: "SAVE10".to_owned(),
      ..Settings::default()
   });
   // Only 100 are really in stock while 500 are listed.
   rig.seller.stock_up("web", "v2", 0.02, 100, Goods::Accounts);
   rig.seller.overstate(&line, 500);

   let panel = rig.look().await;
   assert_eq!(panel.state, "Bought");
   assert_eq!(rig.seller.charges(), 1);
   assert_eq!(rig.imported(), (3, 97));
   // Both attempts (the 268 stock race and the 100 retry) carried the coupon.
   let received = rig.seller.received_orders();
   assert_eq!(received.len(), 2);
   for (_, body) in &received {
      assert_eq!(
         serde_json::from_str::<Value>(body).unwrap()["couponCode"],
         serde_json::json!("SAVE10")
      );
   }
   assert!((panel.totals.day.spent_usd - 1.80).abs() < 1.0e-9);
}

#[tokio::test]
async fn auto_buy_and_manual_buy_refill_view_clean_and_view_pass_pools() {
   let (mut rig, _) = Rig::stocked();
   rig.ledger.store(Settings {
      enabled: true,
      destination: super::Destination::View,
      view_threshold_accounts: 50,
      view_target_accounts: 100,
      sustain_minutes: 0,
      public_share_percent: 40.0,
      ..Settings::default()
   });

   // View pools start at 0 < 50 threshold -> auto-buys 100 and splits 40% view (public), 60% view-pass.
   let panel = rig.look().await;
   assert_eq!(panel.state, "Bought");
   assert_eq!(rig.pools.in_pool(AccountPool::View), 40);
   assert_eq!(rig.pools.in_pool(AccountPool::ViewPass), 60);
   assert_eq!(rig.pools.in_pool(AccountPool::Search), 0);
   assert_eq!(rig.pools.in_pool(AccountPool::SearchPass), 0);
   assert_eq!(panel.view_capacity.public_ready, 40);
   assert_eq!(panel.view_capacity.pass_ready, 60);
   assert!(panel.headline.contains("40 view-clean, 60 view-pass"));

   // Next look sees 100 >= 50 threshold -> Healthy, buys nothing more.
   rig.wait(600);
   let next = rig.look().await;
   assert_eq!(next.state, "Healthy");
   assert!(next.headline.contains("100 clean accounts"));
   assert_eq!(rig.seller.charges(), 1);

   // Manual buy can override destination back to Search pools without changing settings.
   *rig.handle.shared.manual.lock().unwrap() = Some((20, Some(super::Destination::Search)));
   let manual_panel = rig.look().await;
   assert_eq!(manual_panel.state, "Bought");
   assert_eq!(rig.pools.in_pool(AccountPool::Search), 8);
   assert_eq!(rig.pools.in_pool(AccountPool::SearchPass), 12);
}
