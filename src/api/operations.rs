//! GraphQL operations as X's web client ships them right now.
//!
//! X gives an operation a new query id on most deploys and, some time later,
//! answers the old id with an empty 404, which a visitor sees as "X did not
//! return a result". The web client carries each operation's live id and the
//! feature names it sends, and the logged-in homepage carries the feature
//! values, so both are read from there. Compiled ids cover the time before the
//! first read and the operations the web client does not have.

use std::{
   collections::{
      BTreeMap,
      HashMap,
      HashSet,
   },
   mem,
   sync::{
      Arc,
      LazyLock,
      RwLock,
      atomic::{
         AtomicBool,
         Ordering,
      },
   },
};

use axum::http::{
   HeaderMap,
   HeaderValue,
};
use regex::Regex;
use serde::{
   Deserialize,
   Serialize,
};
use serde_json::Value;
use tokio::{
   fs,
   sync::Semaphore,
   task::JoinSet,
};

use super::{
   browser,
   http::{
      Egress,
      HttpClient,
   },
};

/// Operations sent from cookie sessions that the web client also sends.
/// `UserResultByIdQuery`, `MediaTimelineV2`, `AboutAccountQuery` and the
/// replies V2 query come from the Android app and keep their compiled ids.
const WEB_OPERATIONS: &[&str] = &[
   "UserByScreenName",
   "ProfileSpotlightsQuery",
   "UserTweets",
   "UserTweetsAndReplies",
   "UserRepliesTimeline",
   "UserRepostsTimeline",
   "UserArticlesTweets",
   "UserOriginalsTimeline",
   "UserHighlightsTweets",
   "UserLiveTimeline",
   "UserMedia",
   "TweetDetail",
   "TweetEditHistory",
   "Retweeters",
   "Following",
   "Followers",
   "SearchTimeline",
   "ExplorePage",
   "GenericTimelineById",
   "NFLGameHydrate",
   "SportsGameTopTimeline",
   "TweetResultsByRestIds",
   "NFLSchedule",
   "AiTrendByRestId",
   "ListByRestId",
   "ListBySlug",
   "ListLatestTweetsTimeline",
   "ListMembers",
   "AudioSpaceById",
   "BroadcastQuery",
   "CommunityQuery",
   "CommunityTweetsTimeline",
   "CommunityMediaTimeline",
   "CommunityHashtagsTimeline",
   "membersSliceTimeline_Query",
   "moderatorsSliceTimeline_Query",
];

/// Operations the web client ships as Relay artifacts, and that are sent
/// from here the way the artifact is: its variables, and the features its
/// metadata lists where it lists any.
///
/// An artifact names its id in a `params` block ([`RELAY_RE`]) where the
/// other operations have a `queryId`, so until 2026-12-18 none was found:
/// `CommunityQuery` was logged as missing from the web client on every
/// deploy and kept its compiled id. In the chunks Chrome fetched on
/// 2026-12-16 these three carry the ids compiled here, which is how they are
/// known to be the queries these requests were written for.
///
/// A name is not enough to go by. `BroadcastQuery` is in that client twice:
/// the operation sent from here, with its feature switches, and an artifact
/// with another id that takes variables Relay provides. Only what is listed
/// is read as an artifact, and never one that asks for provided variables.
const RELAY_OPERATIONS: &[&str] = &[
   "CommunityQuery",
   "membersSliceTimeline_Query",
   "moderatorsSliceTimeline_Query",
];

/// What [`operations_in`] can find. Raised when it learns to read more, so
/// that what an older build wrote down as missing, and this one can read, is
/// looked for again.
const READER: u32 = 2;

const CLIENT_WEB: &str = "https://abs.twimg.com/responsive-web/client-web";
/// Lazy chunks fetched at once while looking for an operation.
const CHUNK_FETCHES: usize = 16;
const STATE_MARKER: &str = "window.__INITIAL_STATE__=";

static OPERATION_RE: LazyLock<Regex> = LazyLock::new(|| {
   Regex::new(
      r#"queryId:"([A-Za-z0-9_-]+)",operationName:"([A-Za-z0-9_]+)",operationType:"\w+",metadata:\{featureSwitches:\[([^\]]*)\]"#,
   )
   .unwrap()
});
/// A Relay artifact's `params`: its id, its metadata, its name, and whether
/// it wants variables Relay provides.
///
/// The metadata is an object, or the name of a variable that holds one. It
/// is matched as what it is, braces within braces, and not skipped over: a
/// pattern that skips to the next `name:` pairs a mutation's id with the
/// query declared after it.
static RELAY_RE: LazyLock<Regex> = LazyLock::new(|| {
   Regex::new(
      r#"params:\{id:"([A-Za-z0-9_-]+)",metadata:([A-Za-z_$][\w$]*|\{(?:[^{}]|\{(?:[^{}]|\{[^{}]*\})*\})*\}),name:"([A-Za-z0-9_]+)",operationKind:"query",text:null(,providedVariables)?"#,
   )
   .unwrap()
});
/// The feature names in an artifact's metadata.
static RELAY_FEATURES_RE: LazyLock<Regex> =
   LazyLock::new(|| Regex::new(r"\bfeatures:\[([^\]]*)\]").unwrap());
/// How far back from its `params` an artifact's metadata variable is set.
const RELAY_METADATA_REACH: usize = 60_000;
static QUOTED_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""([^"]*)""#).unwrap());
static MAIN_BUNDLE_RE: LazyLock<Regex> = LazyLock::new(|| {
   Regex::new(r"https://abs\.twimg\.com/responsive-web/client-web/main\.[0-9a-f]+\.js").unwrap()
});
/// webpack's chunk URL function on the homepage:
/// `(({id:"name",…})[e]||e)+"."+({id:"hash",…})[e]+"a.js"`.
static CHUNK_MAP_RE: LazyLock<Regex> = LazyLock::new(|| {
   Regex::new(r#"\(\(\{([^}]*)\}\)\[\w+\]\|\|\w+\)\+"\."\+\(\{([^}]*)\}\)\[\w+\]\+"a\.js""#)
      .unwrap()
});
static CHUNK_ENTRY_RE: LazyLock<Regex> =
   LazyLock::new(|| Regex::new(r#"(\d+):"([^"]+)""#).unwrap());

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Operation {
   id:               String,
   /// Feature names, in the order the web client sends them.
   names:            Vec<String>,
   /// The `features` query value: `names` with the homepage's values.
   #[serde(default)]
   features:         String,
   /// Lazy chunk id and URL it was found in. `None` means the main bundle.
   #[serde(default, skip_serializing_if = "Option::is_none")]
   chunk:            Option<(String, String)>,
   /// Pre-formatted `{id}/{name}` path for wire requests.
   #[serde(skip)]
   wire_path:        Arc<str>,
   /// Shared view of `features` to avoid cloning the JSON blob per call.
   #[serde(skip)]
   features_arc:     Arc<str>,
   /// Pre-encoded `features` query value matching
   /// `form_urlencoded::Serializer`.
   #[serde(skip)]
   encoded_features: Arc<str>,
}

impl Operation {
   fn populate_wire(&mut self, name: &str) {
      self.wire_path = Arc::from(format!("{}/{name}", self.id));
      self.features_arc = Arc::from(self.features.as_str());
      self.encoded_features = Arc::from(encode_form_value(&self.features));
   }
}

/// Pre-encoded live GraphQL operation path and features ready for the wire.
#[derive(Clone, Debug)]
pub struct ResolvedOperation {
   pub path:             Arc<str>,
   pub features:         Arc<str>,
   pub encoded_features: Arc<str>,
}

fn encode_form_value(value: &str) -> String {
   form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Book {
   /// Main bundle the entries were read from.
   bundle:     String,
   /// The bundle read before that one. While X rolls a deploy out its edge
   /// serves both builds, and a homepage of the older one is not a deploy.
   #[serde(default, skip_serializing_if = "String::is_empty")]
   previous:   String,
   operations: BTreeMap<String, Operation>,
   /// Operations no chunk of this build had. They are not searched for again
   /// until X deploys.
   #[serde(default)]
   absent:     Vec<String>,
   /// The [`READER`] that wrote `absent`.
   #[serde(default)]
   reader:     u32,
}

impl Book {
   /// Whether every operation the web client is read for has been looked
   /// for in it: found, or found missing.
   fn has_read_all(&self) -> bool {
      WEB_OPERATIONS.iter().all(|name| self.knows(name))
   }

   fn knows(&self, name: &str) -> bool {
      self.operations.contains_key(name) || self.absent.iter().any(|gone| gone == name)
   }
}

/// Live query ids and features, shared by every request.
#[derive(Clone)]
pub struct Operations {
   book:     Arc<RwLock<Book>>,
   path:     Arc<str>,
   /// [`Book::has_read_all`], kept where a request can ask without a lock.
   all_read: Arc<AtomicBool>,
}

impl Operations {
   /// Restore what an earlier run read, so a restart starts on live ids.
   pub fn load() -> Self {
      let path =
         std::env::var("TEAPOT_GRAPHQL_OPS_FILE").unwrap_or_else(|_| "graphql-ops.json".to_owned());
      let book = std::fs::read_to_string(&path)
         .ok()
         .and_then(|text| serde_json::from_str(&text).ok())
         .unwrap_or_default();
      Self::with_book(book, path)
   }

   fn with_book(mut book: Book, path: String) -> Self {
      for (name, operation) in &mut book.operations {
         operation.populate_wire(name);
      }
      // What a build that could read less did not find may be there to
      // find: the artifacts it could not read. Everything else it found
      // missing stays so until X deploys, and no call waits on it.
      if book.reader != READER {
         book
            .absent
            .retain(|name| !RELAY_OPERATIONS.contains(&name.as_str()));
         book.reader = READER;
      }
      let all_read = book.has_read_all();
      Self {
         book:     Arc::new(RwLock::new(book)),
         path:     path.into(),
         all_read: Arc::new(AtomicBool::new(all_read)),
      }
   }

   /// Whether `endpoint` is an operation the web client is read for and has
   /// not been yet: neither found in it nor found missing from it. That is
   /// every one of them on a first start, with nothing saved to go by, and
   /// one added to the list since the last run.
   ///
   /// Its compiled id is as old as the build, and X stops answering an old
   /// id, so a call for one of these reads the web client first
   /// ([`super::tid::TidClient::read_operations_first`]).
   pub fn unread(&self, endpoint: &str) -> bool {
      if self.all_read.load(Ordering::Relaxed) {
         return false;
      }
      let name = endpoint
         .rsplit_once('/')
         .map_or(endpoint, |(_, op_name)| op_name);
      WEB_OPERATIONS.contains(&name)
         && !self
            .book
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .knows(name)
   }

   /// Whether `home` is a homepage of a web client that has not been read:
   /// not the one the operations were read from, and not the one before it.
   /// That is X's deploy, seen by whichever account loaded its homepage
   /// first, and the operations are read again then and there rather than
   /// at the next hourly look.
   pub fn names_new_build(&self, home: &str) -> bool {
      let Some(bundle) = MAIN_BUNDLE_RE.find(home) else {
         return false;
      };
      let book = self
         .book
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      bundle.as_str() != book.bundle && bundle.as_str() != book.previous
   }

   /// `endpoint` (`id/Name`) and its features as the web client sends them
   /// now, or `None` while this operation has not been read from X's client.
   pub fn resolve(&self, endpoint: &str) -> Option<ResolvedOperation> {
      let name = endpoint
         .rsplit_once('/')
         .map_or(endpoint, |(_, op_name)| op_name);
      let book = self
         .book
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let resolved = book.operations.get(name).map(|operation| {
         ResolvedOperation {
            path:             Arc::clone(&operation.wire_path),
            features:         Arc::clone(&operation.features_arc),
            encoded_features: Arc::clone(&operation.encoded_features),
         }
      });
      drop(book);
      resolved
   }

   /// Read the operations from X's client, given the logged-in homepage.
   ///
   /// Script chunks are fetched only when X has deployed since the last read;
   /// otherwise only the feature values are refreshed.
   pub async fn learn(
      &self,
      scripts: &HttpClient,
      egress: &Egress,
      home: &str,
   ) -> Result<(), String> {
      let bundle = MAIN_BUNDLE_RE
         .find(home)
         .map(|found| found.as_str().to_owned())
         .ok_or("no main bundle on the homepage")?;
      let values = feature_values(home).ok_or("no feature switches in the homepage state")?;
      let chunks = chunk_urls(home);

      let (previous, mut absent, same_build) = {
         let book = self
            .book
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
         (
            book.operations.clone(),
            book.absent.clone(),
            book.bundle == bundle,
         )
      };
      let mut operations = previous.clone();

      if !same_build {
         let js = fetch_script(scripts, egress, &bundle).await?;
         let main = operations_in(&js);
         if main.is_empty() {
            return Err(format!("no GraphQL operations in {bundle}"));
         }
         operations.retain(|_, operation| operation.chunk.is_some());
         for (name, operation) in main {
            if WEB_OPERATIONS.contains(&name.as_str()) {
               operations.insert(name, operation);
            }
         }
         absent.clear();
      }

      // A lazy entry stands while its chunk is the same file.
      let mut hint = HashSet::new();
      operations.retain(|_, operation| {
         match &operation.chunk {
            None => true,
            Some((id, url)) => {
               hint.insert(id.clone());
               chunks.get(id) == Some(url)
            },
         }
      });

      let missing: Vec<&str> = WEB_OPERATIONS
         .iter()
         .copied()
         .filter(|name| !operations.contains_key(*name) && !absent.iter().any(|gone| gone == name))
         .collect();
      if !missing.is_empty() {
         let found = find_lazy(scripts, egress, &chunks, &missing, &hint).await;
         for name in &missing {
            match found.get(*name) {
               Some(operation) => {
                  operations.insert((*name).to_owned(), operation.clone());
               },
               None => {
                  tracing::warn!(
                     operation = name,
                     "X's web client does not have this GraphQL operation; keeping the compiled id"
                  );
                  absent.push((*name).to_owned());
               },
            }
         }
      }

      for (name, operation) in &mut operations {
         operation.features = features_json(&operation.names, &values);
         operation.populate_wire(name);
      }
      for (name, operation) in &operations {
         if let Some(old) = previous.get(name)
            && old.id != operation.id
         {
            tracing::info!(
               operation = %name,
               from = %old.id,
               to = %operation.id,
               "X moved a GraphQL operation to a new query id"
            );
         }
      }
      if !same_build {
         tracing::info!(
            bundle = %bundle,
            operations = operations.len(),
            "read GraphQL operations from X's web client"
         );
      }

      let text = {
         let mut book = self
            .book
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
         if !same_build {
            book.previous = mem::take(&mut book.bundle);
         }
         book.bundle = bundle;
         book.operations = operations;
         book.absent = absent;
         book.reader = READER;
         self.all_read.store(book.has_read_all(), Ordering::Relaxed);
         serde_json::to_string_pretty(&*book).map_err(|err| err.to_string())?
      };
      let temporary = format!("{}.tmp", self.path);
      if let Err(err) = fs::write(&temporary, text).await {
         tracing::warn!("could not save GraphQL operations: {err}");
      } else if let Err(err) = fs::rename(&temporary, &*self.path).await {
         tracing::warn!("could not save GraphQL operations: {err}");
      }
      Ok(())
   }
}

/// The headers a script of the web client is asked for with, beside the
/// ones every script fetch has.
///
/// A page's own scripts block its parser and are fetched ahead of the rest.
/// A chunk is added by the web client when it needs it, and Chrome fetches
/// such a script at its default priority: x.com's lazy chunks in the Chrome
/// 159 recording of 2026-12-16 go out with no `priority` header and stream
/// weight 147, where every chunk fetched from here had `priority: u=1` and
/// 220. Naming the default priority is how the client is told
/// (`koon-core` sends none for it). Firefox and Safari have rules of their
/// own, which are left to their profiles.
fn script_headers(url: &str, engine: browser::Engine) -> HeaderMap {
   let mut headers = HeaderMap::new();
   let chromium = matches!(
      engine,
      browser::Engine::Chrome | browser::Engine::Edge | browser::Engine::Opera
   );
   if chromium && !MAIN_BUNDLE_RE.is_match(url) {
      headers.insert("priority", HeaderValue::from_static("u=3"));
   }
   headers
}

/// Fetch one of the web client's scripts the way x.com loads it.
pub(super) async fn fetch_script(
   scripts: &HttpClient,
   egress: &Egress,
   url: &str,
) -> Result<String, String> {
   let headers = script_headers(url, browser::identity_for(egress.session).engine);
   let response = scripts
      .get_on(url, &headers, Some(egress))
      .await
      .map_err(|err| format!("fetch {url}: {err}"))?;
   let status = response.status();
   if !status.is_success() {
      return Err(format!("fetch {url}: {status}"));
   }
   response
      .text()
      .await
      .map_err(|err| format!("read {url}: {err}"))
}

/// Look for `wanted` in the lazy chunks. Chunks that held them before are
/// tried first, then every other chunk, stopping once all are found.
async fn find_lazy(
   scripts: &HttpClient,
   egress: &Egress,
   chunks: &HashMap<String, String>,
   wanted: &[&str],
   hint: &HashSet<String>,
) -> HashMap<String, Operation> {
   let (first, rest): (Vec<_>, Vec<_>) = chunks
      .iter()
      .map(|(id, url)| (id.clone(), url.clone()))
      .partition(|(id, _)| hint.contains(id));
   let mut found = scan(scripts, egress, first, wanted).await;
   if wanted.iter().any(|name| !found.contains_key(*name)) {
      let still: Vec<&str> = wanted
         .iter()
         .copied()
         .filter(|name| !found.contains_key(*name))
         .collect();
      found.extend(scan(scripts, egress, rest, &still).await);
   }
   found
}

async fn scan(
   scripts: &HttpClient,
   egress: &Egress,
   chunks: Vec<(String, String)>,
   wanted: &[&str],
) -> HashMap<String, Operation> {
   let mut found = HashMap::new();
   if chunks.is_empty() || wanted.is_empty() {
      return found;
   }
   let permits = Arc::new(Semaphore::new(CHUNK_FETCHES));
   let mut tasks = JoinSet::new();
   for (id, url) in chunks {
      let scripts = scripts.clone();
      let egress = egress.clone();
      let permits = Arc::clone(&permits);
      tasks.spawn(async move {
         let _permit = permits.acquire_owned().await.ok()?;
         let js = fetch_script(&scripts, &egress, &url).await.ok()?;
         Some((id, url, operations_in(&js)))
      });
   }
   while let Some(joined) = tasks.join_next().await {
      let Ok(Some((id, url, operations))) = joined else {
         continue;
      };
      for (name, mut operation) in operations {
         if wanted.contains(&name.as_str()) && !found.contains_key(&name) {
            operation.chunk = Some((id.clone(), url.clone()));
            found.insert(name, operation);
         }
      }
      if wanted.iter().all(|name| found.contains_key(*name)) {
         tasks.abort_all();
         break;
      }
   }
   found
}

/// Every operation definition in a script, by operation name: the ones that
/// name a `queryId` and their feature switches, and of the Relay artifacts
/// the ones in [`RELAY_OPERATIONS`], which have no features to send.
fn operations_in(js: &str) -> HashMap<String, Operation> {
   let operation = |id: &str, names: Vec<String>| {
      Operation {
         id: id.to_owned(),
         names,
         features: String::new(),
         chunk: None,
         wire_path: Arc::default(),
         features_arc: Arc::default(),
         encoded_features: Arc::default(),
      }
   };
   let mut found: HashMap<String, Operation> = OPERATION_RE
      .captures_iter(js)
      .map(|caps| {
         let names = QUOTED_RE
            .captures_iter(&caps[3])
            .map(|name| name[1].to_owned())
            .collect();
         (caps[2].to_owned(), operation(&caps[1], names))
      })
      .collect();
   for caps in RELAY_RE.captures_iter(js) {
      let name = &caps[3];
      // One that wants variables Relay provides is another query than the
      // one sent from here, whatever it is called.
      if caps.get(4).is_some() || !RELAY_OPERATIONS.contains(&name) || found.contains_key(name) {
         continue;
      }
      let start = caps.get(0).map_or(0, |whole| whole.start());
      // An artifact whose metadata cannot be read is left alone: its
      // features are not known, and the compiled operation stands.
      let Some(names) = relay_features(js, start, &caps[2]) else {
         continue;
      };
      found.insert(name.to_owned(), operation(&caps[1], names));
   }
   found
}

/// The feature names a Relay artifact sends: the `features` of its metadata,
/// in their order, and none where it has no such list.
///
/// `metadata` is the object as `params` has it, or the variable it was put
/// in where the artifact's fragment first wrote it (`metadata:i={…}`), which
/// is looked for before `params_at`. `None` when that is not found.
fn relay_features(js: &str, params_at: usize, metadata: &str) -> Option<Vec<String>> {
   let object = if metadata.starts_with('{') {
      metadata
   } else {
      let before = js.get(params_at.saturating_sub(RELAY_METADATA_REACH)..params_at)?;
      let set = format!("metadata:{metadata}={{");
      let from = before.rfind(&set)? + set.len() - 1;
      balanced(before.get(from..)?)?
   };
   Some(
      RELAY_FEATURES_RE
         .captures(object)
         .map_or_else(Vec::new, |caps| {
            QUOTED_RE
               .captures_iter(&caps[1])
               .map(|name| name[1].to_owned())
               .collect()
         }),
   )
}

/// The object `text` opens with, up to the brace that closes it. The
/// metadata of an artifact holds names and paths, and no brace in a string.
fn balanced(text: &str) -> Option<&str> {
   let mut depth = 0_usize;
   for (at, byte) in text.bytes().enumerate() {
      match byte {
         b'{' => depth += 1,
         b'}' => {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
               return text.get(..=at);
            }
         },
         _ => {},
      }
   }
   None
}

/// Lazy chunk URLs on the homepage, by webpack chunk id.
fn chunk_urls(home: &str) -> HashMap<String, String> {
   let Some(caps) = CHUNK_MAP_RE.captures(home) else {
      return HashMap::new();
   };
   let names: HashMap<&str, &str> = CHUNK_ENTRY_RE
      .captures_iter(caps.get(1).map_or("", |found| found.as_str()))
      .filter_map(|entry| Some((entry.get(1)?.as_str(), entry.get(2)?.as_str())))
      .collect();
   CHUNK_ENTRY_RE
      .captures_iter(caps.get(2).map_or("", |found| found.as_str()))
      .filter_map(|entry| {
         let id = entry.get(1)?.as_str();
         let hash = entry.get(2)?.as_str();
         let file = names.get(id).copied().unwrap_or(id);
         Some((id.to_owned(), format!("{CLIENT_WEB}/{file}.{hash}a.js")))
      })
      .collect()
}

/// Feature switch values from the homepage state, the account's own config
/// over the defaults.
fn feature_values(home: &str) -> Option<HashMap<String, bool>> {
   let start = home.find(STATE_MARKER)? + STATE_MARKER.len();
   let state: Value = serde_json::Deserializer::from_str(home.get(start..)?)
      .into_iter::<Value>()
      .next()?
      .ok()?;
   let switches = state.get("featureSwitch")?;
   let mut values = HashMap::new();
   for config in [
      switches.get("defaultConfig"),
      switches.pointer("/user/config"),
   ] {
      let Some(Value::Object(config)) = config else {
         continue;
      };
      for (name, entry) in config {
         if let Some(value) = entry.get("value") {
            values.insert(name.clone(), value.as_bool() == Some(true));
         }
      }
   }
   (!values.is_empty()).then_some(values)
}

/// `names` as the JSON object the web client sends, in its order. A name the
/// page has no value for goes out as `false`, as it does from Chrome.
fn features_json(names: &[String], values: &HashMap<String, bool>) -> String {
   let mut out = String::from("{");
   for (index, name) in names.iter().enumerate() {
      if index > 0 {
         out.push(',');
      }
      out.push_str(&Value::String(name.clone()).to_string());
      out.push(':');
      out.push_str(if values.get(name).copied().unwrap_or(false) {
         "true"
      } else {
         "false"
      });
   }
   out.push('}');
   out
}

#[cfg(test)]
mod tests {
   use super::*;

   const MAIN: &str = r#"447423(e){e.exports={queryId:"ph2fARFabkwfxqmSKQ1OPw",operationName:"SearchTimeline",operationType:"query",metadata:{featureSwitches:["rweb_video_screen_enabled","rweb_conversational_replies_downvote_enabled","articles_preview_enabled"],fieldToggles:[]}}},1(e){e.exports={queryId:"AMIBMjtxEEATh4z8V9GtRg",operationName:"UserByScreenName",operationType:"query",metadata:{featureSwitches:[],fieldToggles:["withPayments"]}}}"#;

   const HOME: &str = r#"<script src="https://abs.twimg.com/responsive-web/client-web/main.53d8c7f0078e1404a.js"></script><script>window.__INITIAL_STATE__={"featureSwitch":{"defaultConfig":{"rweb_video_screen_enabled":{"value":true},"articles_preview_enabled":{"value":false}},"user":{"config":{"rweb_video_screen_enabled":{"value":false},"articles_preview_enabled":{"value":true}}}}};window.__META_DATA__={};</script><script>t.u=e=>(({346:"bundle.NotABot",59924:"ondemand.s"})[e]||e)+"."+({346:"fa6be5fd47951aff",573:"a8b840f60117a2f3",59924:"26791a5c30a3bd19"})[e]+"a.js"</script>"#;

   #[test]
   fn reads_operations_and_their_feature_names() {
      let operations = operations_in(MAIN);
      let search = &operations["SearchTimeline"];
      assert_eq!(search.id, "ph2fARFabkwfxqmSKQ1OPw");
      assert_eq!(search.names, vec![
         "rweb_video_screen_enabled",
         "rweb_conversational_replies_downvote_enabled",
         "articles_preview_enabled",
      ]);
      assert!(operations["UserByScreenName"].names.is_empty());
   }

   #[test]
   fn features_take_the_account_config_in_web_order() {
      let values = feature_values(HOME).unwrap();
      let names = operations_in(MAIN).remove("SearchTimeline").unwrap().names;
      assert_eq!(
         features_json(&names, &values),
         r#"{"rweb_video_screen_enabled":false,"rweb_conversational_replies_downvote_enabled":false,"articles_preview_enabled":true}"#
      );
   }

   #[test]
   fn finds_the_main_bundle_and_chunk_urls() {
      assert_eq!(
         MAIN_BUNDLE_RE.find(HOME).unwrap().as_str(),
         "https://abs.twimg.com/responsive-web/client-web/main.53d8c7f0078e1404a.js"
      );
      let chunks = chunk_urls(HOME);
      assert_eq!(
         chunks["59924"],
         "https://abs.twimg.com/responsive-web/client-web/ondemand.s.26791a5c30a3bd19a.js"
      );
      assert_eq!(
         chunks["573"],
         "https://abs.twimg.com/responsive-web/client-web/573.a8b840f60117a2f3a.js"
      );
   }

   /// As the chunks Chrome fetched on 2026-12-16 declare them, cut down to
   /// what is read: a mutation ahead of `CommunityQuery`, whose metadata
   /// lists features; a slice query whose metadata is a variable its
   /// fragment set; `BroadcastQuery` as the artifact that wants provided
   /// variables; and an artifact nothing here sends as one.
   const RELAY: &str = concat!(
      r#"params:{id:"8gbhVmJhGAe7Wl9jXQRTtQ",metadata:{},name:"JoinCommunity",operationKind:"mutation",text:null}};"#,
      r#"{fragment:{argumentDefinitions:a,kind:"Fragment",metadata:null,name:"CommunityQuery",selections:[]},kind:"Request",operation:{name:"CommunityQuery"},params:{id:"-ElI1vg3dYbttVMhBhGdLw",metadata:{features:["c9s_list_members_action_api_enabled","c9s_superc9s_indication_enabled"]},name:"CommunityQuery",operationKind:"query",text:null}});"#,
      r#"kind:"Fragment",metadata:i={sliceInfoPath:["communityResults","result","members_slice","slice_info"]},name:"membersSliceTimeline_Query",selections:[{alias:"communityResults",args:t=[{kind:"Variable",name:"rest_id",variableName:"communityId"}]}]},kind:"Request",operation:{},params:{id:"woAp_YdzAdqnWDrqLTNpAw",metadata:i,name:"membersSliceTimeline_Query",operationKind:"query",text:null}};"#,
      r#"params:{id:"0oYT9GRiWUhrz5xoqFE9uw",metadata:g,name:"moderatorsSliceTimeline_Query",operationKind:"query",text:null}};"#,
      r#"params:{id:"UYbpOcpuE5MoFbrrnJOtpA",metadata:{},name:"BroadcastQuery",operationKind:"query",text:null,providedVariables:{__relay_internal__pv__x:n(1)}}};"#,
      r#"params:{id:"TzOG2twZEfhr9KmClvVVqA",metadata:{},name:"AboutAccountQuery",operationKind:"query",text:null}};"#,
   );

   #[test]
   fn reads_the_relay_artifacts_it_is_told_to_and_no_other() {
      let operations = operations_in(RELAY);
      // Its own id, not the id of the mutation declared before it, and the
      // features its metadata lists, in their order.
      let community = &operations["CommunityQuery"];
      assert_eq!(community.id, "-ElI1vg3dYbttVMhBhGdLw");
      assert_eq!(community.names, vec![
         "c9s_list_members_action_api_enabled",
         "c9s_superc9s_indication_enabled",
      ]);
      // Metadata kept in a variable is read where the fragment set it, and
      // this one lists no features.
      let members = &operations["membersSliceTimeline_Query"];
      assert_eq!(members.id, "woAp_YdzAdqnWDrqLTNpAw");
      assert!(members.names.is_empty());
      // A variable that is set nowhere says nothing of the features: the
      // artifact is left alone and the compiled operation stands.
      assert!(!operations.contains_key("moderatorsSliceTimeline_Query"));
      // Another query under a name sent from here, and one not listed.
      assert!(!operations.contains_key("BroadcastQuery"));
      assert!(!operations.contains_key("AboutAccountQuery"));
      assert!(!operations.contains_key("JoinCommunity"));
      assert_eq!(operations.len(), 2);

      // Where a script declares a name both ways, the operation with its
      // feature switches is the one these requests were written for.
      let both = format!(
         r#"{{e.exports={{queryId:"fvg7sWa5OCFUjGDxzybTyw",operationName:"CommunityQuery",operationType:"query",metadata:{{featureSwitches:["a"],fieldToggles:[]}}}}}}{RELAY}"#
      );
      assert_eq!(
         operations_in(&both)["CommunityQuery"].id,
         "fvg7sWa5OCFUjGDxzybTyw"
      );

      assert_eq!(balanced("{a:[{b:1}],c:{}} tail"), Some("{a:[{b:1}],c:{}}"));
      assert_eq!(balanced("{a:{b:1}"), None);
   }

   #[test]
   fn a_lazy_chunk_is_asked_for_at_the_default_priority() {
      let main = "https://abs.twimg.com/responsive-web/client-web/main.29218472fdaebe5fa.js";
      let chunk = "https://abs.twimg.com/responsive-web/client-web/ondemand.s.d834be152b590de6a.js";
      for engine in [
         browser::Engine::Chrome,
         browser::Engine::Edge,
         browser::Engine::Opera,
      ] {
         assert_eq!(script_headers(chunk, engine)["priority"], "u=3");
         assert!(script_headers(main, engine).is_empty());
      }
      for engine in [browser::Engine::Firefox, browser::Engine::Safari] {
         assert!(script_headers(chunk, engine).is_empty());
         assert!(script_headers(main, engine).is_empty());
      }
   }

   fn held(book: Book) -> Operations {
      Operations::with_book(book, "unused".to_owned())
   }

   #[test]
   fn an_operation_never_read_is_unread_until_the_web_client_has_been() {
      // A first start: nothing saved, so every web operation is unread, and
      // one the web client is not read for never is.
      let fresh = held(Book::default());
      assert!(fresh.unread("sWZ1gDRWJeyq091NSuyu8A/SearchTimeline"));
      assert!(fresh.unread("post:sWZ1gDRWJeyq091NSuyu8A/SearchTimeline"));
      assert!(!fresh.unread("VN33vKXrPT7p35DgNR27aw/UserResultByIdQuery"));

      // A book that names every one of them, found or found missing.
      let mut book = Book {
         reader: READER,
         ..Book::default()
      };
      for name in WEB_OPERATIONS {
         if *name == "ProfileSpotlightsQuery" {
            book.absent.push((*name).to_owned());
         } else {
            book
               .operations
               .insert((*name).to_owned(), Operation::default());
         }
      }
      let read = held(book);
      assert!(WEB_OPERATIONS.iter().all(|name| !read.unread(name)));

      // What a build that could read less wrote down as missing, and this
      // one can read, is looked for again. The rest stands: the operations
      // it found, and the one no reader has found, which no call waits on.
      let mut older = Book::default();
      for name in WEB_OPERATIONS {
         if matches!(*name, "CommunityQuery" | "ProfileSpotlightsQuery") {
            older.absent.push((*name).to_owned());
         } else {
            older
               .operations
               .insert((*name).to_owned(), Operation::default());
         }
      }
      let upgraded = held(older);
      assert!(upgraded.unread("x/CommunityQuery"));
      assert!(!upgraded.unread("x/ProfileSpotlightsQuery"));
      assert!(!upgraded.unread("x/SearchTimeline"));
   }

   #[test]
   fn a_homepage_of_a_client_not_yet_read_is_a_new_build() {
      let other = HOME.replace("main.53d8c7f0078e1404a.js", "main.29218472fdaebe5fa.js");
      // Nothing read yet: any homepage is news.
      assert!(held(Book::default()).names_new_build(HOME));
      let reading = held(Book {
         bundle: MAIN_BUNDLE_RE.find(HOME).unwrap().as_str().to_owned(),
         previous: MAIN_BUNDLE_RE.find(&other).unwrap().as_str().to_owned(),
         ..Book::default()
      });
      // The build that was read, and the one before it that X's edge still
      // serves while a deploy rolls out, are not.
      assert!(!reading.names_new_build(HOME));
      assert!(!reading.names_new_build(&other));
      assert!(
         reading.names_new_build(
            &HOME.replace("main.53d8c7f0078e1404a.js", "main.3c5079ee6be4fb07a.js")
         )
      );
      // A page with no main bundle on it, as the logged-out shell is, says
      // nothing of a deploy.
      assert!(!reading.names_new_build("<html></html>"));
   }

   #[test]
   fn resolve_swaps_in_the_live_id() {
      let operations = held(Book::default());
      assert!(
         operations
            .resolve("hyPfJYJ_XAtDYoslQc-Rgg/SearchTimeline")
            .is_none()
      );
      let features = r#"{"rweb_video_screen_enabled":false,"articles_preview_enabled":true}"#;
      let mut operation = Operation {
         id:               "ph2fARFabkwfxqmSKQ1OPw".into(),
         names:            Vec::new(),
         features:         features.into(),
         chunk:            None,
         wire_path:        Arc::default(),
         features_arc:     Arc::default(),
         encoded_features: Arc::default(),
      };
      operation.populate_wire("SearchTimeline");
      operations
         .book
         .write()
         .unwrap()
         .operations
         .insert("SearchTimeline".into(), operation);
      let resolved = operations
         .resolve("hyPfJYJ_XAtDYoslQc-Rgg/SearchTimeline")
         .unwrap();
      assert_eq!(&*resolved.path, "ph2fARFabkwfxqmSKQ1OPw/SearchTimeline");
      assert_eq!(&*resolved.features, features);
      let mut qs = form_urlencoded::Serializer::new(String::new());
      qs.append_pair("features", features);
      assert_eq!(
         format!("features={}", resolved.encoded_features),
         qs.finish()
      );
   }
}
