//! The guest tokens of X's Android app.
//!
//! The app asks X for one when it is first started, with its bearer token
//! alone, and has it on every call from then on, those of a signed-in account
//! included: all 227 of them in the recording of 2026-12-22. The calls it
//! makes before the answer is there go without.
//!
//! An account here is a phone of its own, so it has a token of its own, asked
//! for through the exit its calls leave by. No call waits for it. Some hundreds
//! of accounts share an exit, and X counts what an address asks for, so the
//! asking is spread out ([`EXIT_GAP`]) and goes on for a while after a start.

use std::{
   collections::HashMap,
   sync::{
      Arc,
      Mutex,
      MutexGuard,
      PoisonError,
   },
   time::{
      Duration,
      Instant,
   },
};

use super::http::Egress;

/// How long X takes a token for.
const KEPT_FOR: Duration = Duration::from_hours(3);

/// The least time between two askings through one exit.
const EXIT_GAP: Duration = Duration::from_secs(10);

/// How long an account that was given none goes without asking again.
const RETRY_AFTER: Duration = Duration::from_mins(30);

/// How long nothing is asked for through an exit X would not give one to.
const EXIT_REFUSED_FOR: Duration = Duration::from_mins(15);

/// An address calls leave by, and `None` for this host's own.
type Exit = Option<(String, u16)>;

fn exit_of(via: &Egress) -> Exit {
   via.proxy
      .as_ref()
      .map(|proxy| (proxy.host.clone(), proxy.port))
}

struct Held {
   token:    Option<Arc<str>>,
   /// When to ask for the next one.
   ask_from: Instant,
}

#[derive(Default)]
struct State {
   accounts: HashMap<i64, Held>,
   /// When each exit may be asked through again.
   exits:    HashMap<Exit, Instant>,
}

/// The token each account sends, for as long as this process runs.
#[derive(Default)]
pub struct GuestTokens(Mutex<State>);

impl GuestTokens {
   fn state(&self) -> MutexGuard<'_, State> {
      self.0.lock().unwrap_or_else(PoisonError::into_inner)
   }

   /// The token the account `via` is for sends now, and whether to ask X for
   /// one through it meanwhile. The caller told to ask is the one that does.
   ///
   /// An old token goes on being sent until the next one is there. The app is
   /// never without one again once it has been given its first.
   pub fn turn(&self, via: &Egress, now: Instant) -> (Option<Arc<str>>, bool) {
      let mut state = self.state();
      let held = state.accounts.get(&via.session);
      let token = held.and_then(|held| held.token.clone());
      if held.is_some_and(|held| now < held.ask_from) {
         return (token, false);
      }
      let exit = exit_of(via);
      if state.exits.get(&exit).is_some_and(|&from| now < from) {
         return (token, false);
      }
      state.exits.insert(exit, now + EXIT_GAP);
      state.accounts.insert(via.session, Held {
         token:    token.clone(),
         ask_from: now + RETRY_AFTER,
      });
      (token, true)
   }

   /// What X answered the asking [`Self::turn`] gave out.
   pub fn answered(&self, via: &Egress, token: Option<String>, now: Instant) {
      let mut state = self.state();
      match token {
         Some(token) => {
            state.accounts.insert(via.session, Held {
               token:    Some(token.into()),
               ask_from: now + KEPT_FOR,
            });
         },
         None => {
            state.exits.insert(exit_of(via), now + EXIT_REFUSED_FOR);
         },
      }
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::api::http::{
      ProxyConfig,
      ProxyKind,
   };

   fn via(session: i64, port: u16) -> Egress {
      Egress {
         session,
         proxy: Some(ProxyConfig {
            host: "exit.example".to_owned(),
            port,
            kind: ProxyKind::Socks5,
            username: None,
            password: None,
         }),
      }
   }

   #[test]
   fn an_account_asks_once_and_sends_what_it_was_given() {
      let tokens = GuestTokens::default();
      let start = Instant::now();
      let one = via(1, 1000);
      assert_eq!(tokens.turn(&one, start), (None, true));
      // Its next calls neither wait for the answer nor ask again.
      assert_eq!(tokens.turn(&one, start), (None, false));
      tokens.answered(&one, Some("77".to_owned()), start);
      let sent = |now: Instant| {
         let (token, ask) = tokens.turn(&one, now);
         (token.as_deref().map(str::to_owned), ask)
      };
      assert_eq!(sent(start), (Some("77".to_owned()), false));
      assert_eq!(
         sent(start + KEPT_FOR - Duration::from_secs(1)),
         (Some("77".to_owned()), false)
      );
      // The old one is sent until the next is there, and after an asking that
      // came to nothing.
      let later = start + KEPT_FOR;
      assert_eq!(sent(later), (Some("77".to_owned()), true));
      assert_eq!(sent(later), (Some("77".to_owned()), false));
      tokens.answered(&one, None, later);
      assert_eq!(sent(later + EXIT_GAP), (Some("77".to_owned()), false));
      assert_eq!(sent(later + RETRY_AFTER), (Some("77".to_owned()), true));
      tokens.answered(&one, Some("78".to_owned()), later + RETRY_AFTER);
      assert_eq!(sent(later + RETRY_AFTER), (Some("78".to_owned()), false));
   }

   #[test]
   fn accounts_behind_one_exit_ask_one_after_another() {
      let tokens = GuestTokens::default();
      let start = Instant::now();
      let asks = |account: i64, port: u16, now: Instant| tokens.turn(&via(account, port), now).1;
      assert!(asks(1, 1000, start));
      assert!(!asks(2, 1000, start));
      // Another exit is another address.
      assert!(asks(3, 1001, start));
      let next = start + EXIT_GAP;
      assert!(asks(2, 1000, next));
      assert!(!asks(4, 1000, next));
      // X would not give one through this exit: nobody behind it asks for a
      // while, and those behind others do.
      tokens.answered(&via(2, 1000), None, next);
      assert!(!asks(4, 1000, next + EXIT_GAP));
      assert!(asks(5, 1001, next + EXIT_GAP));
      assert!(asks(4, 1000, next + EXIT_REFUSED_FOR));
   }
}
